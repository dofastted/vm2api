//! Schedule-state and bookkeeping routes of a slot: they only rewrite record fields, on the slot's
//! serial queue, through vm2-slot's schedule helpers (`schedule_state`), plus scheduler / account
//! notifications through [`SlotSchedRuntime`].
//!
//! * `POST /vms/:id/schedulable` (panel-routes.mjs:7356) — `setScheduleOff`
//! * `POST /vms/schedule/hold` / `resume` (:7332 / :7347) — maintenance hold on every schedulable slot
//! * `POST /vms/:id/auto-stop/cancel` (:9858) — `buildAutoStopCancelled`
//! * `PATCH /vms/:id/owner` (:6302) — `persistVmOwner`
//! * `POST /vms/:id/activate` / `deactivate` (:7450 / :7465) — legacy active pointer
//! * `POST /vms/:id/cooldown/clear` (:7425, panel-api.mjs:392) and `circuit/reset` (:7438, :507)
//! * `GET /vms/fleet-status` (:5477) — vm2-slot `fleet::fleet_status`

use super::js::{or, string_or_empty, trim, truthy};
use super::lifecycle::no_lifecycle;
use super::list::{service, unavailable};
use super::summary::{normalize_owner, summarize_auto_stop, summarize_vm};
use crate::acl::PanelRole;
use crate::auth::AuthContext;
use crate::body::{read_json_body, read_json_body_or_empty};
use crate::handlers::RequestMeta;
use crate::response::json;
use crate::state::PanelState;
use async_trait::async_trait;
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::response::Response;
use http::StatusCode;
use serde_json::{Map, Value, json};
use std::sync::Arc;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::to_serde;
use vm2_slot::lifecycle::SlotLifecycle;
use vm2_slot::schedule_state::{
    apply_clear_hold, apply_schedule_off, migrate_schedule_record, runtime_hold_tag,
};
use vm2_slot::vm_file::Patch;

mod drain;
pub use drain::recover_pending_drains;

/// Scheduler / account side effects of the schedule routes (vm2d glue).
#[async_trait]
pub trait SlotSchedRuntime: Send + Sync {
    async fn lock_codex_schedule(&self, id: &str) -> Option<tokio::sync::OwnedMutexGuard<()>>;
    fn owns_codex(&self, vm: &Value) -> bool;
    fn unrest_codex(&self, vm: &Value, clear_ban: bool) -> bool;
    /// `schedulerRuntime.unrestNode(formatNodeKey('claude_vm', id))`.
    async fn unrest_node(&self, vm_id: &str);
    /// `schedulerRuntime.unrestNode(formatNodeKey(nodeType, id), { clearBan })`.
    async fn unrest_node_with_options(&self, vm_id: &str, clear_ban: bool) {
        let _ = clear_ban;
        self.unrest_node(vm_id).await;
    }
    /// A person enabled this slot or lifted its ban: automatic stops made before now are undone
    /// and only newer evidence may stop it again.
    async fn manual_enabled(&self, vm_id: &str) {
        let _ = vm_id;
    }
    /// `poolScheduler.notifyCapacity(key)`.
    fn notify_capacity(&self, key: &str);
    /// `waitForSlotDrain(poolScheduler, ids)` → `(drained, inflight)`.
    async fn wait_drained(&self, ids: &[String]) -> (bool, f64);
    /// `clearVmCooldown`'s runtime part: clear account cooldowns / usage 429 flags / stale header
    /// blocks for these keys, release sticky sessions → `(runtime_cleared, usage_flag_cleared, headers_refreshed)`.
    async fn clear_account_cooldowns(
        &self,
        vm: &Value,
        keys: &[String],
    ) -> Result<(u32, u32, u32), StatusCode>;
    /// `panelUsers.getById(id)` exists.
    fn user_exists(&self, id: &str) -> bool;
    /// `afoBackendModeStore.getConfig().allow_external_owner_ids`.
    fn allow_external_owner_ids(&self) -> bool;
    /// `supplierTagStore.get('vm', id)`.
    fn supplier_tag(&self, vm_id: &str) -> Option<Value>;
    /// `accountQuota.ensure(...)` + `reloadActiveVm` after the active pointer moved.
    fn active_changed(&self, vm_id: Option<&str>);
    /// `lifecycleTracker.recordEvent` / `onCredentialStateChange` (camelCase Node payloads).
    fn lifecycle_event(&self, kind: &str, event: Value);
}

fn seg4(p: &str) -> String {
    p.split('/').nth(4).unwrap_or("").to_owned()
}

fn obj_value(o: &JsObject) -> Value {
    to_serde(&JsValue::Object(o.clone()))
}

fn changed_grant() -> Response {
    json(
        StatusCode::CONFLICT,
        &json!({"ok":false,"error":{"code":"account_changed","message":"授权已变更，请刷新后重试"}}),
    )
}

fn same_grant(expected: &Value, current: &JsObject) -> bool {
    let actual = obj_value(current);
    super::summary::is_codex_vm_val(&actual)
        && ["/codex/_token_version", "/codex/chatgpt_account_id"]
            .iter()
            .all(|path| expected.pointer(path) == actual.pointer(path))
}

async fn lock_schedule(
    rt: Option<&dyn SlotSchedRuntime>,
    id: &str,
    codex: bool,
) -> Option<tokio::sync::OwnedMutexGuard<()>> {
    if codex {
        return rt?.lock_codex_schedule(id).await;
    }
    None
}

fn actor_of(auth: &AuthContext) -> String {
    let i = auth.identity();
    i.user
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| i.role.as_str().to_owned())
}

fn vm_not_found_make() -> Response {
    json(
        StatusCode::NOT_FOUND,
        &json!({ "ok": false, "error": { "type": "not_found_error", "code": "vm_not_found", "message": "vm not found" } }),
    )
}

fn ctx(
    state: &PanelState,
) -> Result<(Arc<super::list::SlotsService>, Arc<SlotLifecycle>), Response> {
    let svc = service(state).ok_or_else(unavailable)?;
    let lc = svc.lifecycle.clone().ok_or_else(no_lifecycle)?;
    Ok((svc, lc))
}

fn now_ms(lc: &SlotLifecycle) -> i64 {
    lc.deps.clock.now_ms()
}

/// `POST /api/panel/vms/:id/siwc/enabled`.
///
/// This is deliberately separate from the ordinary schedule switch. The former chooses whether
/// a signed-in ChatGPT credential may enter the SIWC pool, while the latter records a manual
/// scheduling hold that also applies to ordinary Codex credentials.
pub async fn siwc_enabled(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let (svc, lc) = match ctx(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let id = seg4(&meta.path);
    let body = read_json_body_or_empty(body, 8192).await;
    let Some(enabled) = body.get("enabled").and_then(Value::as_bool) else {
        return json(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": { "code": "siwc_enabled_required", "message": "enabled required" } }),
        );
    };
    let id2 = id.clone();
    let lc2 = lc.clone();
    let rt = svc.sched_runtime.clone();
    let out = lc
        .exec
        .run(&id, move || async move {
            let Some(current) = lc2.deps.store.read(&id2).ok().flatten() else {
                return vm_not_found_make();
            };
            let cur = obj_value(&current);
            if !cur
                .pointer("/codex/siwc")
                .is_some_and(Value::is_object)
            {
                return json(
                    StatusCode::CONFLICT,
                    &json!({ "ok": false, "error": { "code": "siwc_not_configured", "message": "槽位没有 SIWC 凭据" } }),
                );
            }
            let _guard = lock_schedule(rt.as_deref(), &id2, true).await;
            let saved = match lc2.deps.store.patch(&id2, |vm| {
                let mut codex = match vm.get("codex") {
                    Some(JsValue::Object(value)) => value.clone(),
                    _ => return Patch::Skip,
                };
                let mut siwc = match codex.get("siwc") {
                    Some(JsValue::Object(value)) => value.clone(),
                    _ => return Patch::Skip,
                };
                siwc.set("enabled", enabled);
                codex.set("siwc", siwc);
                vm.set("codex", codex);
                vm.set(
                    "updated_at",
                    vm2_store::jscompat_local::iso_from_ms(now_ms(&lc2)),
                );
                Patch::Mutated
            }) {
                Ok(Some(saved)) => saved,
                Ok(None) => return vm_not_found_make(),
                Err(_) => return crate::response::internal_error(),
            };
            if let Some(r) = rt.as_ref() {
                r.notify_capacity(&id2);
            }
            let stored = obj_value(&saved);
            json(
                StatusCode::OK,
                &json!({ "ok": true, "data": {
                    "id": id2,
                    "enabled": stored.pointer("/codex/siwc/enabled").and_then(Value::as_bool).unwrap_or(false),
                }}),
            )
        })
        .await;
    out.unwrap_or_else(|e| busy(&e.to_string()))
}

static RECOVERABLE_DEAD: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"(?i)oauth_revoked|oauth_invalid_grant|invalid_grant|token has been revoked|token_revoked|invalidated oauth token|credential_refresh_failed").expect("re")
});

static CREDENTIAL_FAILURE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"(?i)oauth_revoked|oauth_invalid_grant|invalid_grant|refresh_token_missing|token has been revoked|token_revoked|invalidated oauth token").expect("re")
});

/// `POST /api/panel/vms/:id/schedulable`.
pub async fn schedulable(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let (svc, lc) = match ctx(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let id = seg4(&meta.path);
    let body = read_json_body_or_empty(body, 8192).await;
    let actor = actor_of(&auth);
    let lc2 = lc.clone();
    let id2 = id.clone();
    let rt = svc.sched_runtime.clone();
    let out = lc
        .exec
        .run(&id, move || async move {
            let Some(current) = lc2.deps.store.read(&id2).ok().flatten() else {
                return vm_not_found_make();
            };
            let Some(Value::Bool(on)) = body.get("schedulable").cloned() else {
                return json(StatusCode::BAD_REQUEST, &json!({ "ok": false, "error": { "message": "schedulable required" } }));
            };
            let cur = obj_value(&current);
            let is_codex = super::summary::is_codex_vm_val(&cur);
            let _guard = lock_schedule(rt.as_deref(), &id2, is_codex).await;
            if is_codex && on && (cur["id"].as_str() != Some(id2.as_str())
                || rt.as_ref().is_some_and(|r| !r.owns_codex(&cur))) {
                return changed_grant();
            }
            let watchdog = lc2.deps.watchdog.clone();
            let mut active_runtime_hold = false;
            let refresh_err = if is_codex {
                or(&[
                    cur.get("refresh_error"),
                    super::js::path(Some(&cur), &["codex", "refresh_error"]),
                ])
            } else {
                or(&[
                    super::js::path(Some(&cur), &["claude", "refresh_error"]),
                    cur.get("refresh_error"),
                ])
            };
            let blob = format!(
                "{} {}",
                string_or_empty(refresh_err),
                string_or_empty(cur.get("schedule_disabled_reason"))
            );
            if on && CREDENTIAL_FAILURE.is_match(&blob) {
                return json(
                    StatusCode::CONFLICT,
                    &json!({ "ok": false, "error": { "code": "credential_unavailable", "message": "凭证已失效或吊销，请重新导入凭证后再开启调度" } }),
                );
            }
            let reason = if on {
                None
            } else {
                Some(or(&[body.get("reason")]).filter(|v| truthy(Some(v))).map(|v| string_or_empty(Some(v))).unwrap_or_else(|| "disabled".into()))
            };
            let now = now_ms(&lc2);
            let mut cancelled: Option<JsObject> = None;
            let mut before = None;
            let saved = lc2.deps.store.patch(&id2, |vm| {
                if is_codex && !same_grant(&cur, vm) { return Patch::Skip; }
                if on && is_slot_runtime_maintenance_hold(vm) && watchdog.is_held(&id2) {
                    active_runtime_hold = true;
                    return Patch::Skip;
                }
                if is_codex && on { before = Some(vm.clone()); }
                migrate_schedule_record(vm);
                let pending = vm2_slot::lifecycle::pending_auto_stop(vm);
                if on && should_clear_runtime_hold_for_schedulable(vm, watchdog.is_held(&id2)) {
                    let tag = vm
                        .get("schedule_hold")
                        .and_then(|h| h.get("detail"))
                        .and_then(|d| d.get("tag"))
                        .and_then(JsValue::as_str);
                    if let Some(tag) = tag {
                        apply_clear_hold(vm, "maintenance", Some(&JsValue::from(tag)), now);
                    }
                }
                apply_schedule_off(vm, !on, reason.as_deref(), now, true);
                if on && pending.is_some() && vm2_slot::lifecycle::pending_auto_stop(vm).is_none() {
                    cancelled = pending;
                }
                Patch::Mutated
            });
            let Some(saved) = saved.ok().flatten() else {
                return vm_not_found_make();
            };
            if active_runtime_hold {
                return json(
                    StatusCode::CONFLICT,
                    &json!({ "ok": false, "error": { "code": "maintenance_in_progress", "message": "槽位正在维护中，请等待维护操作完成" }, "data": { "id": id2, "schedulable": false } }),
                );
            }
            if is_codex && !same_grant(&cur, &saved) { return changed_grant(); }
            let summary = summarize_vm(&obj_value(&saved), now as f64);
            let clear_ban = body.get("clear_ban").and_then(Value::as_bool).unwrap_or(false);
            let healthy = summary.get("schedulable") != Some(&Value::Bool(false));
            if let Some(original) = before && healthy && rt.as_ref().is_some_and(|r| !r.unrest_codex(&cur, clear_ban)) {
                // Topology can advance independently of the refresh mutex. Undo
                // only fields still carrying our values, never a replacement.
                let undo = lc2.deps.store.update(&id2, |vm| {
                    if !same_grant(&cur, vm) { return false; }
                    for key in original.keys().chain(saved.keys()) {
                        if vm.get(key) == saved.get(key) && saved.get(key) != original.get(key) {
                            if let Some(value) = original.get(key) {
                                vm.set(key, value.clone());
                            } else {
                                vm.remove(key);
                            }
                        }
                    }
                    true
                });
                if undo.is_err() { return crate::response::internal_error(); }
                return changed_grant();
            }
            if let (Some(p), Some(r)) = (&cancelled, rt.as_ref()) {
                r.lifecycle_event("record_event", auto_close_event(&saved, &id2, p, "schedule_reopened", &actor));
            }
            if let Some(r) = rt.as_ref() {
                if on {
                    r.manual_enabled(&id2).await;
                }
                if on && healthy {
                    if !is_codex {
                        r.unrest_node_with_options(&id2, clear_ban).await;
                    }
                } else {
                    r.notify_capacity(&id2);
                }
                let provider = if is_codex { "openai" } else { "anthropic" };
                r.lifecycle_event(
                    "credential_state_change",
                    json!({ "slotId": id2, "provider": provider, "isHealthy": healthy, "state": if healthy { "ok" } else { "disabled" }, "actor": actor }),
                );
            }
            json(
                StatusCode::OK,
                &json!({ "ok": true, "data": {
                    "id": id2,
                    "schedulable": summary.get("schedulable") != Some(&Value::Bool(false)),
                    "schedule_manual": summary.get("schedule_manual") == Some(&Value::Bool(true)),
                    "schedule_disabled_reason": super::js::or_null(&[summary.get("schedule_disabled_reason")]),
                    "status": super::js::or_null(&[summary.get("status")]),
                }}),
            )
        })
        .await;
    out.unwrap_or_else(|e| busy(&e.to_string()))
}

fn busy(msg: &str) -> Response {
    json(
        StatusCode::CONFLICT,
        &json!({ "ok": false, "error": { "code": "migration_busy", "message": msg } }),
    )
}

fn auto_close_event(
    vm: &JsObject,
    id: &str,
    pending: &JsObject,
    reason: &str,
    actor: &str,
) -> Value {
    let p = obj_value(pending);
    json!({
        "slotId": id,
        "provider": "anthropic",
        "slotCode": vm.get("slot_code").filter(|v| v.truthy()).map(to_serde).unwrap_or(Value::Null),
        "email": to_serde(&vm2_slot::lifecycle::vm_email(vm)),
        "ownerUserId": to_serde(&vm2_slot::lifecycle::normalize_owner_id(vm.get("owner_user_id"))),
        "eventType": "auto_close_cancelled",
        "reason": reason,
        "detail": p.get("reason"),
        "actor": actor,
        "meta": { "death_reason": p.get("reason"), "detected_at": p.get("detected_at"), "previous_due_at": p.get("due_at") },
        "idempotencyKey": format!("auto_close_cancelled:{id}:{}:{reason}", string_or_empty(p.get("detected_at"))),
    })
}

const KERNEL_UPDATE_HOLD: &str = "kernel_update";

fn hold_reason(body: &Value) -> String {
    let raw = or(&[body.get("reason")])
        .filter(|v| truthy(Some(v)))
        .map(|v| string_or_empty(Some(v)))
        .unwrap_or_else(|| KERNEL_UPDATE_HOLD.into());
    String::from_utf16_lossy(&raw.encode_utf16().take(64).collect::<Vec<u16>>())
}

fn is_maintenance_hold(vm: &JsObject, tag: &str) -> bool {
    let hold = vm.get("schedule_hold");
    if hold.and_then(|h| h.get("reason")).and_then(JsValue::as_str) == Some("maintenance") {
        return hold
            .and_then(|h| h.get("detail"))
            .and_then(|d| d.get("tag"))
            .and_then(JsValue::as_str)
            == Some(tag);
    }
    vm.get("schedulable") == Some(&JsValue::Bool(false))
        && vm.get("schedule_disabled_reason").and_then(JsValue::as_str) == Some(tag)
}

fn is_slot_runtime_maintenance_hold(vm: &JsObject) -> bool {
    vm.get("schedule_hold").and_then(runtime_hold_tag).is_some()
}

fn is_resume_candidate(vm: &JsObject, requested_tag: &str, active: bool) -> bool {
    if active {
        return false;
    }
    if let Some(operation) = vm.get("kernel_operation").and_then(|op| op.get("id"))
        && vm
            .get("schedule_hold")
            .and_then(|h| h.get("detail"))
            .and_then(|d| d.get("tag"))
            == Some(operation)
    {
        return false;
    }
    (requested_tag == "maintenance" && is_slot_runtime_maintenance_hold(vm))
        || is_maintenance_hold(vm, requested_tag)
}

fn should_clear_runtime_hold_for_schedulable(vm: &JsObject, active: bool) -> bool {
    is_slot_runtime_maintenance_hold(vm) && !active
}

fn maintenance_clear_tag(vm: &JsObject, requested_tag: &str) -> JsValue {
    if requested_tag == "maintenance"
        && let Some(tag) = vm.get("schedule_hold").and_then(runtime_hold_tag)
    {
        return JsValue::from(tag);
    }
    JsValue::from(requested_tag)
}

async fn resume_one(
    lc: &Arc<SlotLifecycle>,
    id: &str,
    tag: &str,
    expected: Option<JsValue>,
) -> bool {
    let (lc2, id2, tag2) = (lc.clone(), id.to_owned(), tag.to_owned());
    lc.exec
        .run(id, move || async move {
            let now = now_ms(&lc2);
            let mut cleared = false;
            let saved = lc2.deps.store.patch(&id2, |vm| {
                if vm.get("schedule_hold") != expected.as_ref()
                    || !is_resume_candidate(vm, &tag2, lc2.deps.watchdog.is_held(&id2))
                {
                    return Patch::Skip;
                }
                migrate_schedule_record(vm);
                if vm
                    .get("schedule_hold")
                    .and_then(|h| h.get("reason"))
                    .and_then(JsValue::as_str)
                    != Some("maintenance")
                {
                    return Patch::Skip;
                }
                let clear_tag = maintenance_clear_tag(vm, &tag2);
                apply_clear_hold(vm, "maintenance", Some(&clear_tag), now);
                cleared = vm.get("schedule_hold").is_none();
                Patch::Mutated
            });
            cleared
                && saved
                    .ok()
                    .flatten()
                    .is_some_and(|v| v.get("schedulable") != Some(&JsValue::Bool(false)))
        })
        .await
        .unwrap_or(false)
}

/// `POST /api/panel/vms/schedule/hold`.
pub async fn schedule_hold(State(state): State<PanelState>, body: Body) -> Response {
    let (svc, lc) = match ctx(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let body = read_json_body_or_empty(body, 8192).await;
    let tag = hold_reason(&body);
    let success = |paused: usize| {
        json(
            StatusCode::OK,
            &json!({ "ok": true, "data": { "paused": paused, "inflight": 0, "drained": true } }),
        )
    };
    let mut candidates = vm2_slot::vm_file::scan_vm_records(&lc.deps.store.vms_dir())
        .0
        .into_iter()
        .filter(|(_, vm)| vm.get("schedulable") != Some(&JsValue::Bool(false)))
        .peekable();
    if candidates.peek().is_none() {
        return success(0);
    }
    let mut pending = match drain::PendingDrain::begin(lc.deps.store.clone()) {
        Ok(pending) => pending,
        Err(e) => {
            tracing::warn!(kind = ?e.kind(), "[slots] cannot start panel drain");
            return crate::response::internal_error();
        }
    };
    for (id, _) in candidates {
        if pending.hold(&lc, id, &tag).await.is_err() {
            tracing::warn!("[slots] failed to acquire panel hold, rolling back batch");
            return crate::response::internal_error();
        }
    }
    let paused = pending.ids().len();
    let (drained, inflight) = match svc.sched_runtime.as_ref() {
        Some(r) => r.wait_drained(pending.ids()).await,
        None => (true, 0.0),
    };
    if !drained {
        let restored = pending.rollback();
        return json(
            StatusCode::CONFLICT,
            &json!({ "ok": false, "error": { "code": "slots_busy", "message": "在途请求未结束，已恢复调度" }, "data": { "paused": paused, "restored": restored, "inflight": inflight, "drained": false } }),
        );
    }
    if let Err(e) = pending.commit() {
        tracing::warn!(kind = ?e.kind(), "[slots] cannot commit panel drain");
        return crate::response::internal_error();
    }
    success(paused)
}

/// `POST /api/panel/vms/schedule/resume`.
pub async fn schedule_resume(State(state): State<PanelState>, body: Body) -> Response {
    let (_svc, lc) = match ctx(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let body = read_json_body_or_empty(body, 8192).await;
    let tag = hold_reason(&body);
    let mut restored = 0;
    for (id, vm) in vm2_slot::vm_file::scan_vm_records(&lc.deps.store.vms_dir()).0 {
        if !is_resume_candidate(&vm, &tag, lc.deps.watchdog.is_held(&id)) {
            continue;
        }
        if resume_one(&lc, &id, &tag, vm.get("schedule_hold").cloned()).await {
            restored += 1;
        }
    }
    json(
        StatusCode::OK,
        &json!({ "ok": true, "data": { "restored": restored } }),
    )
}

/// `POST /api/panel/vms/:id/auto-stop/cancel`.
pub async fn auto_stop_cancel(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    let (svc, lc) = match ctx(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let id = seg4(&meta.path);
    let actor = actor_of(&auth);
    let (lc2, id2) = (lc.clone(), id.clone());
    let rt = svc.sched_runtime.clone();
    let out = lc
        .exec
        .run(&id, move || async move {
            let Some(cur) = lc2.deps.store.read(&id2).ok().flatten() else {
                return json(StatusCode::NOT_FOUND, &json!({ "ok": false, "error": { "code": "vm_not_found", "message": "vm not found" } }));
            };
            let now = now_ms(&lc2);
            let Some(pending) = vm2_slot::lifecycle::pending_auto_stop(&cur) else {
                return json(
                    StatusCode::OK,
                    &json!({ "ok": true, "data": { "cancelled": false, "auto_stop": summarize_auto_stop(cur.get("auto_stop").map(to_serde).as_ref(), now as f64) } }),
                );
            };
            // buildAutoStopCancelled: `{ ...sanitizeAutoStop(existing), state: 'cancelled', cancelled_at,
            // cancelled_by, cancel_reason }` (dead-slot-reaper.mjs:380).
            let cur_v = obj_value(&cur);
            let mut rec = match super::summary::sanitize_auto_stop(cur_v.get("auto_stop")) {
                Some(Value::Object(m)) => m,
                _ => Map::new(),
            };
            let at = vm2_slot::util::iso_from_ms(now);
            let by = {
                let t = trim(&actor);
                if t.is_empty() { "operator".to_owned() } else { String::from_utf16_lossy(&t.encode_utf16().take(64).collect::<Vec<u16>>()) }
            };
            rec.insert("state".into(), json!("cancelled"));
            rec.insert("cancelled_at".into(), json!(at));
            rec.insert("cancelled_by".into(), json!(by));
            rec.insert("cancel_reason".into(), json!("operator_cancel"));
            let rec = Value::Object(rec);
            let mut next = cur.clone();
            next.set("auto_stop", vm2_slot::json_bridge::from_serde(&rec));
            next.set("updated_at", at.clone());
            if lc2.deps.store.write(&id2, &next).is_err() {
                return json(StatusCode::NOT_FOUND, &json!({ "ok": false, "error": { "code": "vm_not_found", "message": "vm not found" } }));
            }
            if let Some(r) = rt.as_ref() {
                let p = obj_value(&pending);
                r.lifecycle_event(
                    "record_event",
                    json!({
                        "slotId": id2, "provider": "anthropic",
                        "slotCode": cur.get("slot_code").filter(|v| v.truthy()).map(to_serde).unwrap_or(Value::Null),
                        "email": to_serde(&vm2_slot::lifecycle::vm_email(&cur)),
                        "ownerUserId": to_serde(&vm2_slot::lifecycle::normalize_owner_id(cur.get("owner_user_id"))),
                        "eventType": "auto_close_cancelled", "reason": "operator_cancel", "detail": p.get("reason"), "actor": by,
                        "meta": { "death_reason": p.get("reason"), "detected_at": p.get("detected_at"), "previous_due_at": p.get("due_at") },
                        "idempotencyKey": format!("auto_close_cancelled:{id2}:{}:{at}", string_or_empty(p.get("detected_at"))),
                        "createdAt": at,
                    }),
                );
            }
            json(
                StatusCode::OK,
                &json!({ "ok": true, "data": { "cancelled": true, "auto_stop": summarize_auto_stop(Some(&rec), now as f64) } }),
            )
        })
        .await;
    out.unwrap_or_else(|e| busy(&e.to_string()))
}

/// `PATCH /api/panel/vms/:id/owner`.
pub async fn owner(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    if auth.identity().role != PanelRole::Admin {
        return json(
            StatusCode::FORBIDDEN,
            &json!({ "ok": false, "error": { "code": "forbidden", "message": crate::acl::MSG_FORBIDDEN_DEFAULT } }),
        );
    }
    let (svc, lc) = match ctx(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let id = seg4(&meta.path);
    let body = read_json_body_or_empty(body, 8192).await;
    let (lc2, id2) = (lc.clone(), id.clone());
    let rt = svc.sched_runtime.clone();
    let out = lc
        .exec
        .run(&id, move || async move {
            let Some(cur) = lc2.deps.store.read(&id2).ok().flatten() else {
                return json(StatusCode::NOT_FOUND, &json!({ "ok": false, "error": { "message": "vm not found" } }));
            };
            let raw = if body.get("user_id").is_some() { body.get("user_id") } else { body.get("owner_user_id") };
            let next = match raw {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) if s.is_empty() => None,
                other => normalize_owner(other),
            };
            if let (Some(o), Some(r)) = (&next, rt.as_ref()) {
                if !r.allow_external_owner_ids() && !r.user_exists(o) {
                    return json(StatusCode::NOT_FOUND, &json!({ "ok": false, "error": { "message": "user not found" } }));
                }
            }
            let prev = cur.get("origin").filter(|v| v.truthy()).map(JsValue::to_js_string).unwrap_or_else(|| "platform".into());
            if next.is_none() && prev == "user_created" {
                return json(
                    StatusCode::BAD_REQUEST,
                    &json!({ "ok": false, "error": { "code": "cannot_unassign_user_created", "message": "自建 VM 不能收回进平台池，请删除" } }),
                );
            }
            let origin = match &next {
                None => "platform".to_owned(),
                Some(_) if prev == "user_created" => prev.clone(),
                Some(_) => "admin_assigned".to_owned(),
            };
            let n2 = next.clone();
            let saved = lc2.deps.store.patch(&id2, move |vm| {
                vm.set("owner_user_id", n2.map(JsValue::from).unwrap_or(JsValue::Null));
                vm.set("origin", origin);
                Patch::Mutated
            });
            let Some(saved) = saved.ok().flatten() else {
                return json(StatusCode::NOT_FOUND, &json!({ "ok": false, "error": { "message": "vm not found" } }));
            };
            let summary = summarize_vm(&obj_value(&saved), now_ms(&lc2) as f64);
            let tag = rt.as_ref().and_then(|r| r.supplier_tag(&id2));
            json(StatusCode::OK, &json!({ "ok": true, "data": { "vm": with_supplier(summary, tag.as_ref()) } }))
        })
        .await;
    out.unwrap_or_else(|e| busy(&e.to_string()))
}

fn with_supplier(v: Value, tag: Option<&Value>) -> Value {
    let norm = super::view::sanitize_stored_tag(tag);
    let mut m = match v {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    m.insert("supplier".into(), norm.clone().unwrap_or(Value::Null));
    m.insert(
        "supplier_id".into(),
        norm.as_ref()
            .and_then(|n| n.get("supplier_id").cloned())
            .unwrap_or(Value::Null),
    );
    m.insert(
        "supplier_name".into(),
        norm.as_ref()
            .and_then(|n| n.get("supplier_name").cloned())
            .unwrap_or(Value::Null),
    );
    Value::Object(m)
}

fn active_path(lc: &SlotLifecycle) -> String {
    format!("{}/active.json", lc.deps.store.vms_dir())
}

fn active_id(lc: &SlotLifecycle) -> Option<String> {
    let text = std::fs::read_to_string(active_path(lc)).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    v.get("active_vm")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// `POST /api/panel/vms/:id/activate`.
pub async fn activate(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let (svc, lc) = match ctx(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let id = seg4(&meta.path);
    if !lc.deps.store.exists(&id) {
        return vm_not_found_make();
    }
    let at = vm2_slot::util::iso_from_ms(now_ms(&lc));
    let text = vm2_slot::jscompat_local::json::stringify_pretty(
        &vm2_slot::json_bridge::from_serde(&json!({ "active_vm": id, "updated_at": at })),
    );
    let path = active_path(&lc);
    // P1-6 (N2): Hold shared `active.json` pointer lock across atomic write AND runtime notification
    // so concurrent D3 stale-pointer cleanup can never race and remove a newly activated live slot.
    let write_ok = vm2_slot::vm_file::with_active_pointer_lock(&path, |_| {
        if !lc.deps.store.exists(&id) {
            return Ok(false);
        }
        vm2_slot::vm_file::write_atomic_text(&path, &text, None)?;
        if let Some(r) = svc.sched_runtime.as_ref() {
            r.active_changed(Some(&id));
        }
        Ok::<_, std::io::Error>(true)
    });
    match write_ok {
        Ok(Ok(true)) => {}
        Ok(Ok(false)) => return vm_not_found_make(),
        Ok(Err(_)) | Err(_) => return crate::response::internal_error(),
    }
    json(
        StatusCode::OK,
        &json!({ "ok": true, "data": { "ok": true, "active_vm": id, "runtime": "docker-container", "kernel": "mixed-os-docker" } }),
    )
}

fn remove_active_pointer_locked(locked_path: &std::path::Path) -> std::io::Result<()> {
    match std::fs::remove_file(locked_path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// `POST /api/panel/vms/:id/deactivate`.
pub async fn deactivate(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let (svc, lc) = match ctx(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let id = seg4(&meta.path);
    if !lc.deps.store.exists(&id) {
        return vm_not_found_make();
    }
    let path = active_path(&lc);
    let cur = match vm2_slot::vm_file::with_active_pointer_lock(&path, |locked_path| {
        if active_id(&lc).as_deref() == Some(id.as_str()) {
            remove_active_pointer_locked(locked_path)?;
            if let Some(r) = svc.sched_runtime.as_ref() {
                r.active_changed(None);
            }
        }
        Ok::<_, std::io::Error>(active_id(&lc))
    }) {
        Ok(Ok(v)) => v,
        Ok(Err(_)) | Err(_) => return crate::response::internal_error(),
    };
    json(
        StatusCode::OK,
        &json!({ "ok": true, "data": { "ok": true, "active_vm": cur } }),
    )
}

pub async fn clear_cooldown_for_vm(
    store: &vm2_slot::vm_file::VmStore,
    id: &str,
    vm: JsObject,
    rt: Option<&dyn SlotSchedRuntime>,
    keys: &[String],
    clear_ban: bool,
) -> Result<(JsObject, (u32, u32, u32)), Response> {
    let v = obj_value(&vm);
    let codex = super::summary::is_codex_vm_val(&v);
    if codex && v["id"].as_str() != Some(id) {
        return Err(changed_grant());
    }
    let _guard = lock_schedule(rt, id, codex).await;
    if codex
        && !store
            .read(id)
            .ok()
            .flatten()
            .is_some_and(|r| same_grant(&v, &r))
    {
        return Err(changed_grant());
    }
    let counts = match rt {
        Some(r) => r
            .clear_account_cooldowns(&v, keys)
            .await
            .map_err(|status| {
                if status == StatusCode::CONFLICT {
                    changed_grant()
                } else {
                    crate::response::internal_error()
                }
            })?,
        None => (0, 0, 0),
    };
    let (_, park_reason) = super::summary::read_vm_temp_park(&v, store.now_ms() as f64);
    let dead = RECOVERABLE_DEAD.is_match(&string_or_empty(Some(&park_reason)));
    let refreshed = if codex {
        let record = store
            .patch(id, |r| {
                if !same_grant(&v, r) || dead {
                    return Patch::Skip;
                }
                strip_vm_record_cooldown_fields(r);
                Patch::Mutated
            })
            .map_err(|_| crate::response::internal_error())?
            .ok_or_else(vm_not_found_make)?;
        if !same_grant(&v, &record) || rt.is_some_and(|r| !r.unrest_codex(&v, clear_ban)) {
            return Err(changed_grant());
        }
        record
    } else if dead {
        vm
    } else {
        store
            .patch(id, |r| {
                strip_vm_record_cooldown_fields(r);
                Patch::Mutated
            })
            .ok()
            .flatten()
            .unwrap_or(vm)
    };
    if !codex && let Some(r) = rt {
        r.unrest_node_with_options(id, clear_ban).await;
    }
    if clear_ban && let Some(r) = rt {
        r.manual_enabled(id).await;
    }
    Ok((refreshed, counts))
}

/// `POST /api/panel/vms/:id/cooldown/clear` (`clearVmCooldown`, panel-api.mjs:392).
pub async fn cooldown_clear(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let (svc, lc) = match ctx(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let id = seg4(&meta.path);
    let body = read_json_body_or_empty(body, 8192).await;
    let clear_ban = body
        .get("clear_ban")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let (lc2, id2) = (lc.clone(), id.clone());
    let rt = svc.sched_runtime.clone();
    let data = svc.data.clone();
    let out = lc
        .exec
        .run(&id, move || async move {
            let Some(vm) = lc2.deps.store.read(&id2).ok().flatten() else {
                return json(
                    StatusCode::NOT_FOUND,
                    &json!({ "ok": false, "error": { "type": "not_found_error", "code": "vm_not_found", "message": format!("VM '{id2}' not found") } }),
                );
            };
            let v = obj_value(&vm);
            let inputs = data.inputs(std::slice::from_ref(&v), false).await;
            let accounts = inputs.account_snapshot.as_ref().and_then(|s| s.get("accounts")).and_then(Value::as_array).cloned().unwrap_or_default();
            let acc = super::view::find_account(&accounts, &v).cloned();
            let mut keys: Vec<String> = Vec::new();
            let key = vm2_schedcfg::claude::resolve_account_session_key(&v);
            let scoped = vm2_sched_helpers::claude::scoped_identity(&key).is_some();
            let key = Value::String(key);
            let selected = acc.as_ref().and_then(|a| a.get("account_id"));
            let ids = if scoped {
                [Some(&key), None]
            } else {
                [v.get("account_uuid"), v.pointer("/claude/account_uuid")]
            };
            for k in ids.into_iter().chain([selected, v.get("id")]) {
                if truthy(k) {
                    let s = super::js::string(k);
                    if !keys.contains(&s) {
                        keys.push(s);
                    }
                }
            }
            let (refreshed, (rc, uf, hr)) = match clear_cooldown_for_vm(&lc2.deps.store, &id2, vm, rt.as_deref(), &keys, clear_ban).await {
                Ok(result) => result,
                Err(response) => return response,
            };
            if let Some(r) = rt.as_ref() {
                let key = acc
                    .as_ref()
                    .and_then(|a| a.get("account_id"))
                    .filter(|x| truthy(Some(x)))
                    .map(|x| super::js::string(Some(x)))
                    .unwrap_or_else(|| id2.clone());
                r.notify_capacity(&key);
            }
            let rv = obj_value(&refreshed);
            json(
                StatusCode::OK,
                &json!({ "ok": true, "data": {
                    "id": id2, "cleared": true, "refreshed": true, "cooldown_until": null, "cooldown_reason": null,
                    "temp_unschedulable_until": super::js::or_null(&[
                        rv.get("temp_unschedulable_until"),
                        super::js::path(Some(&rv), &["claude", "temp_unschedulable_until"]),
                        super::js::path(Some(&rv), &["codex", "temp_unschedulable_until"]),
                        super::js::path(Some(&rv), &["codex", "extra", "temp_unschedulable_until"]),
                    ]),
                    "temp_unschedulable_reason": super::js::or_null(&[
                        rv.get("temp_unschedulable_reason"),
                        super::js::path(Some(&rv), &["claude", "temp_unschedulable_reason"]),
                        super::js::path(Some(&rv), &["codex", "temp_unschedulable_reason"]),
                        super::js::path(Some(&rv), &["codex", "extra", "temp_unschedulable_reason"]),
                    ]),
                    "runtime_cleared": rc, "usage_flag_cleared": uf, "headers_refreshed": hr,
                }}),
            )
        })
        .await;
    out.unwrap_or_else(|e| busy(&e.to_string()))
}

/// `POST /api/panel/vms/:id/circuit/reset` (`resetVmCircuit`, panel-api.mjs:507).
pub async fn circuit_reset(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let (svc, lc) = match ctx(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let raw = seg4(&meta.path);
    let id = crate::jscompat_local::decode_uri_component(&raw).unwrap_or(raw);
    let Some(vm) = lc.deps.store.read(&id).ok().flatten() else {
        return json(
            StatusCode::NOT_FOUND,
            &json!({ "ok": false, "error": { "type": "not_found_error", "code": "vm_not_found", "message": format!("VM '{id}' not found") } }),
        );
    };
    let v = obj_value(&vm);
    let inputs = svc.data.inputs(std::slice::from_ref(&v), false).await;
    let account_id = inputs
        .slot_account_uuids
        .get(&id)
        .cloned()
        .or_else(|| {
            super::js::path(Some(&v), &["claude", "account_uuid"])
                .filter(|x| truthy(Some(x)))
                .map(|x| super::js::string(Some(x)))
        })
        .unwrap_or_else(|| id.clone());
    let unrested = match svc.sched_runtime.as_ref() {
        Some(r) => {
            if super::summary::is_codex_vm_val(&v) {
                let _guard = r.lock_codex_schedule(&id).await;
                if !lc
                    .deps
                    .store
                    .read(&id)
                    .ok()
                    .flatten()
                    .is_some_and(|rec| same_grant(&v, &rec))
                    || !r.unrest_codex(&v, false)
                {
                    return changed_grant();
                }
            } else {
                r.unrest_node(&id).await;
            }
            r.notify_capacity(&account_id);
            true
        }
        None => false,
    };
    json(
        StatusCode::OK,
        &json!({ "ok": true, "data": { "id": id, "unrested": unrested, "circuit": {
            "account_id": account_id, "state": "closed", "failures": 0, "threshold": 0, "open_until": null, "open_ms": 0, "source": "rust_scheduler",
        }}}),
    )
}

/// Request body of [`maintain`]: switches only. Sizes are decided on the record inside the
/// command, never taken from the caller's preview. Only an explicit `"dry_run": false` changes
/// anything: the command stops slots and rewrites disks.
fn maintain_options(body: &Value) -> Option<vm2_slot::maintain::Options> {
    let body = body.as_object()?;
    let flag = |k: &str| match body.get(k) {
        None => Some(false),
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => None,
    };
    let components = match body.get("components") {
        None | Some(Value::Null) => None,
        Some(Value::Array(a)) => Some(
            a.iter()
                .map(|v| v.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()?,
        ),
        Some(_) => return None,
    };
    let disk_warn_pct = match body.get("disk_warn_pct") {
        None | Some(Value::Null) => vm2_slot::maintain::DEFAULT_DISK_WARN_PCT,
        Some(v) => v.as_f64().filter(|n| (50.0..=99.0).contains(n))?,
    };
    Some(vm2_slot::maintain::Options {
        apply: match body.get("dry_run") {
            None => false,
            Some(Value::Bool(dry_run)) => !dry_run,
            Some(_) => return None,
        },
        components: vm2_slot::maintain::normalize_components(components.as_deref())?,
        disk_warn_pct,
        no_resize: flag("no_resize")?,
        recreate_outdated: flag("recreate_outdated")?,
    })
}

/// `POST /api/panel/vms/:id/maintain`: the per-slot part of `vm-maintain`, run inside the
/// gateway so that record writes and disk expansion are serialized with the slot's other work.
pub async fn maintain(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let (_svc, lc) = match ctx(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let raw = seg4(&meta.path);
    let id = crate::jscompat_local::decode_uri_component(&raw).unwrap_or(raw);
    let body = match read_json_body(body, 8192).await {
        Ok(v) => v,
        Err(e) => return json(e.status, &e.body),
    };
    let Some(options) = maintain_options(&body) else {
        return json(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": { "code": "maintain_invalid_request", "message": "maintain request is invalid" } }),
        );
    };
    match lc
        .execute(&id, vm2_slot::lifecycle::SlotCmd::Maintain { options })
        .await
    {
        Ok(done) => {
            let item = done.extra.get("item").map(to_serde).unwrap_or(Value::Null);
            json(StatusCode::OK, &json!({ "ok": true, "data": item }))
        }
        Err(e) => json(
            StatusCode::from_u16(e.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            &json!({ "ok": false, "error": { "code": e.code, "message": e.message } }),
        ),
    }
}

/// `GET /api/panel/vms/fleet-status`.
pub async fn fleet_status(State(state): State<PanelState>) -> Response {
    let (_svc, lc) = match ctx(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let items: Vec<Value> = vm2_slot::fleet::fleet_status(&lc)
        .iter()
        .map(obj_value)
        .collect();
    json(
        StatusCode::OK,
        &json!({ "ok": true, "data": { "items": items } }),
    )
}

/// Remove recoverable cooldown / temporary-park fields from both Claude and Codex VM records.
fn strip_vm_record_cooldown_fields(r: &mut vm2_slot::jscompat_local::json::JsObject) {
    if let Some(JsValue::Object(c)) = r.get_mut("claude") {
        c.remove("temp_unschedulable_until");
        c.remove("temp_unschedulable_reason");
    }
    if let Some(JsValue::Object(cx)) = r.get_mut("codex") {
        cx.remove("temp_unschedulable_until");
        cx.remove("temp_unschedulable_reason");
        cx.remove("limited_until");
        cx.remove("codex_limited_until");
        if let Some(JsValue::Object(ex)) = cx.get_mut("extra") {
            ex.remove("codex_limited_until");
            ex.remove("temp_unschedulable_until");
            ex.remove("temp_unschedulable_reason");
        }
    }
    r.remove("temp_unschedulable_until");
    r.remove("temp_unschedulable_reason");
    r.remove("codex_limited_until");
}

#[cfg(test)]
mod maintain_request_tests {
    use super::*;

    #[test]
    fn only_an_explicit_dry_run_false_applies() {
        for body in [
            json!({}),
            json!({ "dry_run": true }),
            json!({ "components": ["disk"] }),
        ] {
            assert!(!maintain_options(&body).unwrap().apply, "{body}");
        }
        assert!(
            maintain_options(&json!({ "dry_run": false }))
                .unwrap()
                .apply
        );
        for body in [
            json!(null),
            json!([]),
            json!({ "dry_run": "false" }),
            json!({ "dry_run": null }),
            json!({ "dry_run": false, "components": ["nope"] }),
            json!({ "dry_run": false, "disk_warn_pct": 10 }),
        ] {
            assert!(maintain_options(&body).is_none(), "{body}");
        }
    }
}

#[cfg(test)]
mod p1_5_deactivate_tests {
    use super::*;

    #[test]
    fn p1_5_deactivate_propagates_non_not_found_unlink_error() {
        let tmp = std::env::temp_dir().join(format!(
            "kin-p1-5-deact-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(tmp.join("active.json/nested")).unwrap();
        // Unlinking a directory fails (EISDIR / EPERM) — MUST propagate as Err, never Ok!
        assert!(
            remove_active_pointer_locked(&tmp.join("active.json")).is_err(),
            "P1-5: non-NotFound unlink error must propagate"
        );
        // Missing file succeeds idempotently.
        assert!(remove_active_pointer_locked(&tmp.join("missing.json")).is_ok());
        // Regular file is removed cleanly.
        let regular = tmp.join("ok.json");
        std::fs::write(&regular, b"{}").unwrap();
        assert!(remove_active_pointer_locked(&regular).is_ok());
        assert!(!regular.exists());
        let _ = std::fs::remove_dir_all(&tmp);
    }
}

#[cfg(test)]
mod cooldown_clear_tests {
    use super::strip_vm_record_cooldown_fields;
    use serde_json::json;
    use vm2_slot::jscompat_local::json::JsValue;
    use vm2_slot::json_bridge::{from_serde, to_serde};

    #[test]
    fn strip_vm_record_cooldown_fields_clears_codex_extra_and_preserves_usage_windows() {
        let JsValue::Object(mut rec) = from_serde(&json!({
            "id": "cx-1",
            "platform": "openai",
            "temp_unschedulable_until": 1_800_000_060_000_i64,
            "temp_unschedulable_reason": "rate_limited",
            "codex_limited_until": "2026-12-19T00:01:00.000Z",
            "codex": {
                "limited_until": "2026-12-19T00:01:00.000Z",
                "temp_unschedulable_until": 1_800_000_060_000_i64,
                "temp_unschedulable_reason": "rate_limited",
                "extra": {
                    "codex_limited_until": "2026-12-19T00:01:00.000Z",
                    "temp_unschedulable_until": 1_800_000_060_000_i64,
                    "temp_unschedulable_reason": "rate_limited",
                    "codex_7d_reset_at": "2026-12-25T00:00:00.000Z"
                }
            }
        })) else {
            panic!("expected JsObject");
        };
        strip_vm_record_cooldown_fields(&mut rec);
        let out = to_serde(&JsValue::Object(rec));
        assert!(out.get("temp_unschedulable_until").is_none());
        assert!(out.get("temp_unschedulable_reason").is_none());
        assert!(out.get("codex_limited_until").is_none());
        assert!(out.pointer("/codex/limited_until").is_none());
        assert!(out.pointer("/codex/temp_unschedulable_until").is_none());
        assert!(out.pointer("/codex/temp_unschedulable_reason").is_none());
        assert!(out.pointer("/codex/extra/codex_limited_until").is_none());
        assert!(
            out.pointer("/codex/extra/temp_unschedulable_until")
                .is_none()
        );
        assert!(
            out.pointer("/codex/extra/temp_unschedulable_reason")
                .is_none()
        );
        assert_eq!(
            out.pointer("/codex/extra/codex_7d_reset_at"),
            Some(&json!("2026-12-25T00:00:00.000Z"))
        );
    }
}

#[cfg(test)]
mod drain_tests {
    use super::*;
    use crate::handlers::slots::credw::refresh::admin_refresh_tests::test_lifecycle;
    use crate::handlers::slots::{ListInputs, SlotDataSource, SlotsService};
    use std::time::Duration;
    use tokio::io::AsyncWriteExt;
    use tokio::sync::Notify;
    use tokio::time::timeout;

    #[derive(Default)]
    struct Drain {
        entered: Notify,
        result: parking_lot::Mutex<Option<bool>>,
    }

    #[async_trait]
    impl SlotDataSource for Drain {
        async fn records(&self) -> Vec<Value> {
            unreachable!()
        }
        async fn inputs(&self, _: &[Value], _: bool) -> ListInputs {
            unreachable!()
        }
    }

    #[async_trait]
    impl SlotSchedRuntime for Drain {
        async fn wait_drained(&self, ids: &[String]) -> (bool, f64) {
            if ids.is_empty() {
                return (true, 0.0);
            }
            assert_eq!(ids, ["vm-a", "vm-b"]);
            if let Some(drained) = *self.result.lock() {
                return (drained, if drained { 0.0 } else { 1.0 });
            }
            self.entered.notify_one();
            std::future::pending().await
        }
        async fn lock_codex_schedule(&self, _: &str) -> Option<tokio::sync::OwnedMutexGuard<()>> {
            unreachable!()
        }
        fn owns_codex(&self, _: &Value) -> bool {
            unreachable!()
        }
        fn unrest_codex(&self, _: &Value, _: bool) -> bool {
            unreachable!()
        }
        async fn unrest_node(&self, _: &str) {
            unreachable!()
        }
        fn notify_capacity(&self, _: &str) {
            unreachable!()
        }
        async fn clear_account_cooldowns(
            &self,
            _: &Value,
            _: &[String],
        ) -> Result<(u32, u32, u32), StatusCode> {
            unreachable!()
        }
        fn user_exists(&self, _: &str) -> bool {
            unreachable!()
        }
        fn allow_external_owner_ids(&self) -> bool {
            unreachable!()
        }
        fn supplier_tag(&self, _: &str) -> Option<Value> {
            unreachable!()
        }
        fn active_changed(&self, _: Option<&str>) {
            unreachable!()
        }
        fn lifecycle_event(&self, _: &str, _: Value) {
            unreachable!()
        }
    }

    struct Fixture {
        lc: Arc<SlotLifecycle>,
        drain: Arc<Drain>,
    }

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(vm2_slot::lifecycle::power::uuid_v4());
            std::fs::create_dir_all(root.join("vms")).unwrap();
            let lc = test_lifecycle(&root);
            for id in ["vm-a", "vm-b"] {
                let mut vm = JsObject::new();
                vm.set("id", id);
                vm.set("schedulable", true);
                lc.deps.store.write(id, &vm).unwrap();
            }
            Self {
                lc,
                drain: Arc::default(),
            }
        }

        fn state(&self) -> PanelState {
            let mut slots = SlotsService::new(self.drain.clone(), Arc::new(|| 0))
                .with_lifecycle(self.lc.clone());
            slots.sched_runtime = Some(self.drain.clone());
            crate::state::PanelStateBuilder::new(
                crate::config::PanelConfig::from_env(crate::config::Env::from_pairs([(
                    "VM2API_ADMIN_USER",
                    "admin",
                )])),
                Arc::new(crate::store::MemorySettings::new()),
                Arc::new(crate::store::MemoryUsers::new()),
                Arc::new(crate::store::MemorySessions::new()),
            )
            .slots(Arc::new(slots))
            .build()
        }

        fn records(&self) -> [Value; 2] {
            ["vm-a", "vm-b"].map(|id| obj_value(&self.lc.deps.store.read(id).unwrap().unwrap()))
        }

        async fn draining(&self) -> tokio::task::JoinHandle<Response> {
            let task = tokio::spawn(schedule_hold(State(self.state()), Body::empty()));
            timeout(Duration::from_secs(3), self.drain.entered.notified())
                .await
                .unwrap();
            task
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            std::fs::remove_dir_all(self.lc.deps.store.project_root()).unwrap();
        }
    }

    #[tokio::test]
    async fn disconnect_during_drain_restores_both_slots() {
        let f = Fixture::new();
        let path = "/api/panel/vms/schedule/hold";
        let app = axum::Router::new()
            .route(path, axum::routing::post(schedule_hold))
            .with_state(f.state());
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client
            .write_all(
                format!("POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\n{{}}")
                    .as_bytes(),
            )
            .await
            .unwrap();
        timeout(Duration::from_secs(3), f.drain.entered.notified())
            .await
            .unwrap();
        for vm in f.records() {
            assert_eq!(vm["schedulable"], false);
            assert_eq!(vm["schedule_disabled_reason"], "maintenance");
        }
        drop(client);
        let restored = timeout(Duration::from_secs(3), async {
            while f
                .records()
                .iter()
                .any(|vm| vm["schedulable"] != true || vm.get("schedule_hold").is_some())
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        server.abort();
        assert!(restored.is_ok(), "after disconnect: {:?}", f.records());
    }

    async fn data(response: Response, status: StatusCode) -> Value {
        assert_eq!(response.status(), status);
        let body = axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap();
        serde_json::from_slice::<Value>(&body).unwrap()["data"].take()
    }

    #[tokio::test]
    async fn restart_recovers_only_an_interrupted_drain() {
        // Run the real handler in a child so process exit bypasses every Rust destructor.
        const CHILD_DIR: &str = "VM2_PANEL_TEST_DRAIN_DIR";
        if let Ok(dir) = std::env::var(CHILD_DIR) {
            assert!(dir.len() == 36 && dir.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-'));
            let f = std::mem::ManuallyDrop::new(Fixture {
                lc: test_lifecycle(&std::env::temp_dir().join(dir)),
                drain: Arc::default(),
            });
            let _task = f.draining().await;
            std::process::exit(0);
        }
        let f = Fixture::new();
        let store = &f.lc.deps.store;
        let task = f.draining().await;
        let active = f.records();
        recover_pending_drains(store).unwrap();
        assert_eq!(f.records(), active);
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let child = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!(
                    "{}::restart_recovers_only_an_interrupted_drain",
                    module_path!().split_once("::").unwrap().1
                ),
            ])
            .env(
                CHILD_DIR,
                std::path::Path::new(store.project_root())
                    .file_name()
                    .unwrap(),
            )
            .status()
            .await
            .unwrap();
        assert!(child.success());
        assert!(f.records().iter().all(|vm| vm["schedulable"] == false));
        recover_pending_drains(store).unwrap();
        assert!(f.records().iter().all(|vm| vm["schedulable"] == true));
        *f.drain.result.lock() = Some(true);
        let response = schedule_hold(State(f.state()), Body::from(r#"{"reason":"custom"}"#)).await;
        assert_eq!(data(response, StatusCode::OK).await["paused"], 2);
        recover_pending_drains(store).unwrap();
        for vm in f.records() {
            assert_eq!(vm["schedule_hold"]["detail"]["tag"], "custom");
            assert_eq!(vm["schedulable"], false);
        }
    }

    #[tokio::test]
    async fn timeout_restores_only_held_slots_and_preserves_manual_pause() {
        let f = Fixture::new();
        *f.drain.result.lock() = Some(false);
        let result = schedule_hold(State(f.state()), Body::empty()).await;
        assert_eq!(
            data(result, StatusCode::CONFLICT).await,
            json!({"paused":2,"restored":2,"drained":false,"inflight":1.0})
        );
        assert!(f.records().iter().all(|vm| vm["schedulable"] == true));
        *f.drain.result.lock() = None;
        let task = f.draining().await;
        f.lc.deps
            .store
            .patch("vm-a", |vm| {
                apply_schedule_off(vm, true, Some("manual"), 100, true);
                Patch::Mutated
            })
            .unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let [a, b] = f.records();
        assert!(a.get("schedule_hold").is_none());
        assert_eq!(a["schedule_disabled_reason"], "manual");
        assert_eq!(a["schedulable"], false);
        assert_eq!(b["schedulable"], true);
    }

    #[tokio::test]
    async fn cancelled_batch_and_stale_resume_leave_same_tag_success_intact() {
        let f = Fixture::new();
        let old = f.draining().await;
        let snapshot =
            f.lc.read_record("vm-a")
                .unwrap()
                .get("schedule_hold")
                .cloned();
        let resume = || schedule_resume(State(f.state()), Body::empty());
        assert_eq!(data(resume().await, StatusCode::OK).await["restored"], 2);
        *f.drain.result.lock() = Some(true);
        let held = schedule_hold(State(f.state()), Body::empty()).await;
        assert_eq!(data(held, StatusCode::OK).await["paused"], 2);
        let current = f.records();
        assert!(!resume_one(&f.lc, "vm-a", KERNEL_UPDATE_HOLD, snapshot).await);
        old.abort();
        assert!(old.await.unwrap_err().is_cancelled());
        recover_pending_drains(&f.lc.deps.store).unwrap();
        assert_eq!(f.records(), current);
        assert_eq!(data(resume().await, StatusCode::OK).await["restored"], 2);
    }

    #[tokio::test]
    async fn overlapping_holds_recheck_the_slot_after_queueing() {
        let f = Fixture::new();
        *f.drain.result.lock() = Some(true);
        let (first, second) = tokio::join!(
            biased;
            schedule_hold(State(f.state()), Body::empty()),
            schedule_hold(State(f.state()), Body::from(r#"{"reason":"other"}"#)),
        );
        assert_eq!(data(first, StatusCode::OK).await["paused"], 2);
        assert_eq!(data(second, StatusCode::OK).await["paused"], 0);
        for vm in f.records() {
            assert_eq!(vm["schedule_hold"]["detail"]["tag"], KERNEL_UPDATE_HOLD);
        }
    }

    #[tokio::test]
    async fn cancel_while_queued_does_not_allow_a_late_hold() {
        let f = Fixture::new();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let queue = f.lc.exec.clone();
        let blocker = tokio::spawn(async move {
            queue
                .run("vm-b", || async move { rx.await.unwrap() })
                .await
                .unwrap()
        });
        let task = tokio::spawn(schedule_hold(State(f.state()), Body::empty()));
        timeout(Duration::from_secs(3), async {
            while f.lc.exec.pending("vm-b") < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(f.records()[0]["schedulable"], false);
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        tx.send(()).unwrap();
        blocker.await.unwrap();
        f.lc.exec.run("vm-b", || async {}).await.unwrap();
        assert!(
            f.records()
                .iter()
                .all(|vm| vm["schedulable"] == true && vm.get("schedule_hold").is_none())
        );
    }

    #[tokio::test]
    async fn runtime_cleanup_restores_a_committed_panel_hold_even_after_restart() {
        let f = Fixture::new();
        *f.drain.result.lock() = Some(true);
        let held = schedule_hold(State(f.state()), Body::empty()).await;
        assert_eq!(data(held, StatusCode::OK).await["paused"], 2);
        let before = f.records();
        let (tag, prev) = f.lc.maintenance_enter("vm-a").await.unwrap();
        f.lc.maintenance_leave("vm-a", &tag, prev).await;
        // Lose the second operation's in-memory snapshot as on restart. The runtime
        // orphan recovery path must expose the previously committed panel hold again.
        f.lc.maintenance_enter("vm-b").await.unwrap();
        let orphan =
            schedule_resume(State(f.state()), Body::from(r#"{"reason":"maintenance"}"#)).await;
        assert_eq!(data(orphan, StatusCode::OK).await["restored"], 0);
        for (after, original) in f.records().iter().zip(before) {
            assert_eq!(after["schedule_hold"], original["schedule_hold"]);
            assert_eq!(after["schedulable"], false);
            assert!(after.get("suspended_panel_hold").is_none());
        }
    }

    #[tokio::test]
    async fn rollback_during_runtime_and_install_does_not_resurrect_a_hold() {
        use vm2_slot::lifecycle::kernel_op::{begin_journal, clear_install_hold};
        let f = Fixture::new();
        let task = f.draining().await;
        let (tag, previous) = f.lc.maintenance_enter("vm-a").await.unwrap();
        f.lc.deps
            .store
            .patch("vm-b", |vm| {
                begin_journal(vm, KERNEL_UPDATE_HOLD, &Default::default(), false, 100);
                Patch::Mutated
            })
            .unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let resumed = schedule_resume(State(f.state()), Body::empty()).await;
        assert_eq!(data(resumed, StatusCode::OK).await["restored"], 0);
        let [a, b] = f.records();
        assert_eq!(a["schedule_hold"]["detail"]["tag"], tag);
        assert_eq!(b["schedule_hold"]["detail"]["tag"], KERNEL_UPDATE_HOLD);
        f.lc.maintenance_leave("vm-a", &tag, previous).await;
        f.lc.deps
            .store
            .patch("vm-b", |vm| {
                clear_install_hold(vm, 200);
                Patch::Mutated
            })
            .unwrap();
        assert!(
            f.records()
                .iter()
                .all(|vm| vm["schedulable"] == true && vm.get("schedule_hold").is_none())
        );
    }
}

#[cfg(test)]
mod orphan_maintenance_lock_tests {
    use super::*;

    fn hold(reason: &str, tag: &str) -> JsObject {
        let mut detail = JsObject::new();
        detail.set("tag", tag);
        let mut h = JsObject::new();
        h.set("reason", reason);
        h.set("detail", detail);
        h
    }

    #[test]
    fn maintenance_resume_reclaims_only_inactive_runtime_holds() {
        let orphan = {
            let mut vm = JsObject::new();
            vm.set("schedule_hold", hold("maintenance", "slot-runtime:orphan"));
            vm
        };
        assert!(is_resume_candidate(&orphan, "maintenance", false));
        assert!(!is_resume_candidate(&orphan, "maintenance", true));
        assert!(is_resume_candidate(&orphan, "slot-runtime:orphan", false));
        assert!(!is_resume_candidate(&orphan, "slot-runtime:other", false));
        let clear_tag = maintenance_clear_tag(&orphan, "maintenance");
        let mut resumed = orphan.clone();
        apply_clear_hold(&mut resumed, "maintenance", Some(&clear_tag), 0);
        assert!(resumed.get("schedule_hold").is_none());

        let non_maintenance = {
            let mut vm = JsObject::new();
            vm.set("schedule_hold", hold("proxy", "slot-runtime:orphan"));
            vm
        };
        assert!(!is_resume_candidate(&non_maintenance, "maintenance", false));
    }

    #[test]
    fn schedulable_recovery_reports_active_runtime_holds_and_clears_orphans() {
        let mut vm = JsObject::new();
        vm.set("schedule_hold", hold("maintenance", "slot-runtime:orphan"));
        assert!(should_clear_runtime_hold_for_schedulable(&vm, false));
        assert!(!should_clear_runtime_hold_for_schedulable(&vm, true));

        vm.set(
            "schedule_hold",
            hold("kernel_update", "slot-runtime:orphan"),
        );
        assert!(!should_clear_runtime_hold_for_schedulable(&vm, false));
    }
}
