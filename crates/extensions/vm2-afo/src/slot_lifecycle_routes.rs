//! Slot lifecycle HTTP routes (`/api/panel/lifecycle/*`, `/api/panel/vms/:id/retire*`).
//!
//! Ports `2.0.214-reconcile-drain/admin/lifecycle-routes.mjs` and the retire/cancel endpoints
//! from `2.0.214-pool-viewer-v2/admin/panel-routes.mjs`.

use crate::list::{query_param, service, unavailable};
use crate::slot_archive::{list_slot_archive_records, slot_archive_root, slot_archive_usage};
use crate::slot_judge::{SlotJudge, SlotJudgeRuntime};
use crate::slot_reconciler::SlotReconciler;
use crate::slot_retire::{DEFAULT_DRAIN_TIMEOUT_SEC, RetireOptions, SlotRetirer};
use crate::state::PanelState;
use crate::state::State;
use axum::Extension;
use axum::body::Body;
use axum::response::Response;
use http::StatusCode;
use serde_json::{Map, Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use vm2_panel::auth::AuthContext;
use vm2_panel::body::read_json_body_or_empty;
use vm2_panel::handlers::RequestMeta;
use vm2_panel::response::json;
use vm2_slot::jscompat_local::json::JsValue;
use vm2_slot::json_bridge::to_serde;

/// Bundle mounted on [`PanelState`] when slot lifecycle services are enabled.
pub struct SlotLifecycleBundle {
    pub data_dir: PathBuf,
    pub judge: Arc<SlotJudge>,
    pub judge_runtime: Arc<dyn SlotJudgeRuntime>,
    pub retirer: Arc<SlotRetirer>,
    pub reconciler: Arc<SlotReconciler>,
}

fn actor_of(auth: &AuthContext) -> String {
    let i = auth.identity();
    i.user
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| i.role.as_str().to_owned())
}

fn seg4(p: &str) -> String {
    p.split('/').nth(4).unwrap_or("").to_owned()
}

fn seg5(p: &str) -> String {
    p.split('/').nth(5).unwrap_or("").to_owned()
}

fn no_bundle() -> Response {
    json(
        StatusCode::SERVICE_UNAVAILABLE,
        &json!({
            "ok": false,
            "error": {
                "code": "slot_lifecycle_unavailable",
                "message": "slot lifecycle service not configured"
            }
        }),
    )
}

fn bundle(state: &PanelState) -> Result<Arc<SlotLifecycleBundle>, Response> {
    state.plugin.slot_lifecycle.clone().ok_or_else(no_bundle)
}

fn status_u16(code: u16) -> StatusCode {
    StatusCode::from_u16(code).unwrap_or(StatusCode::CONFLICT)
}

fn read_all_non_gemini_vms(state: &PanelState) -> Vec<Value> {
    let Some(svc) = service(state) else {
        return Vec::new();
    };
    let Some(lc) = svc.lifecycle.as_ref() else {
        return Vec::new();
    };
    vm2_slot::vm_file::scan_vm_records(&lc.deps.store.vms_dir())
        .0
        .into_iter()
        .filter(|(id, _)| !id.starts_with("gemini-") && !id.starts_with("gemini:"))
        .map(|(_, o)| to_serde(&JsValue::Object(o)))
        .collect()
}

fn read_one_vm(state: &PanelState, id: &str) -> Option<Value> {
    let svc = service(state)?;
    let lc = svc.lifecycle.as_ref()?;
    lc.deps
        .store
        .read(id)
        .ok()
        .flatten()
        .map(|o| to_serde(&JsValue::Object(o)))
}

/// `GET /api/panel/lifecycle/slots` (`?state=&class=&on_unavailable=1`).
pub async fn lifecycle_slots(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let b = match bundle(&state) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let live = b.judge_runtime.live_nodes().await;
    let state_filter = query_param(&meta.search, "state").filter(|s| !s.is_empty());
    let class_filter = query_param(&meta.search, "class").filter(|s| !s.is_empty());
    let on_unavailable = query_param(&meta.search, "on_unavailable").as_deref() == Some("1");
    let unavail_since = b.judge.unavailable_since();

    let vms = read_all_non_gemini_vms(&state);
    let all: Vec<Value> = vms
        .iter()
        .map(|vm| {
            let id = vm.get("id").and_then(Value::as_str).unwrap_or("");
            b.judge.slot_row(vm, live.get(id), false, &unavail_since)
        })
        .collect();

    let mut states_map: Map<String, Value> = Map::new();
    let mut classes_map: Map<String, Value> = Map::new();
    let mut on_but_unavailable = 0u64;
    for r in &all {
        let st = r
            .pointer("/lifecycle/state")
            .and_then(Value::as_str)
            .unwrap_or("active");
        let e = states_map.entry(st.to_owned()).or_insert_with(|| json!(0));
        *e = json!(e.as_u64().unwrap_or(0) + 1);

        let cls = r.get("class").and_then(Value::as_str).unwrap_or("unknown");
        let c = classes_map
            .entry(cls.to_owned())
            .or_insert_with(|| json!(0));
        *c = json!(c.as_u64().unwrap_or(0) + 1);

        let sched_off = r
            .get("schedule_off")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let avail = r
            .pointer("/availability/available")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !sched_off && !avail {
            on_but_unavailable += 1;
        }
    }

    let items: Vec<Value> = all
        .into_iter()
        .filter(|r| {
            if let Some(ref want) = state_filter
                && r.pointer("/lifecycle/state").and_then(Value::as_str) != Some(want.as_str())
            {
                return false;
            }
            if let Some(ref want) = class_filter
                && r.get("class").and_then(Value::as_str) != Some(want.as_str())
            {
                return false;
            }
            if on_unavailable {
                let sched_off = r
                    .get("schedule_off")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let avail = r
                    .pointer("/availability/available")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if sched_off || avail {
                    return false;
                }
            }
            true
        })
        .collect();

    json(
        StatusCode::OK,
        &json!({
            "ok": true,
            "data": {
                "items": items,
                "counts": {
                    "states": Value::Object(states_map),
                    "classes": Value::Object(classes_map),
                    "on_but_unavailable": on_but_unavailable,
                },
                "judge": b.judge.stats(),
            }
        }),
    )
}

/// `GET /api/panel/lifecycle/slots/:id`.
pub async fn lifecycle_slot_detail(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let b = match bundle(&state) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let id = seg5(&meta.path);
    let Some(vm) = read_one_vm(&state, &id) else {
        return json(
            StatusCode::NOT_FOUND,
            &json!({ "ok": false, "error": { "code": "vm_not_found", "message": "vm not found" } }),
        );
    };
    let live = b.judge_runtime.live_nodes().await;
    let unavail_since = b.judge.unavailable_since();
    let row = b.judge.slot_row(&vm, live.get(&id), true, &unavail_since);
    json(StatusCode::OK, &json!({ "ok": true, "data": row }))
}

/// `POST /api/panel/lifecycle/slots/:id/quarantine`.
pub async fn lifecycle_slot_quarantine(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let b = match bundle(&state) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let id = seg5(&meta.path);
    if !vm2_panel::app::is_valid_vm_id(&id) {
        return json(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": { "code": "invalid_vm_id", "message": "invalid vm id" } }),
        );
    }
    let body = read_json_body_or_empty(body, 8192).await;
    let note = body.get("note").and_then(Value::as_str);
    let r = b.judge.quarantine(&id, &actor_of(&auth), note).await;
    if r.get("ok").and_then(Value::as_bool) == Some(false) {
        let st = r.get("status").and_then(Value::as_u64).unwrap_or(409) as u16;
        return json(
            status_u16(st),
            &json!({
                "ok": false,
                "error": {
                    "code": r.get("code").and_then(Value::as_str).unwrap_or("lifecycle_failed"),
                    "message": r.get("error").and_then(Value::as_str).unwrap_or("failed"),
                    "recheck": r.get("recheck").cloned().unwrap_or(Value::Null),
                }
            }),
        );
    }
    json(StatusCode::OK, &json!({ "ok": true, "data": r }))
}

/// `POST /api/panel/lifecycle/slots/:id/restore`.
pub async fn lifecycle_slot_restore(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let b = match bundle(&state) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let id = seg5(&meta.path);
    if !vm2_panel::app::is_valid_vm_id(&id) {
        return json(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": { "code": "invalid_vm_id", "message": "invalid vm id" } }),
        );
    }
    let body = read_json_body_or_empty(body, 8192).await;
    let dry_run = body.get("dry_run").and_then(Value::as_bool) == Some(true);
    let r = b.judge.restore(&id, &actor_of(&auth), dry_run).await;
    if r.get("ok").and_then(Value::as_bool) == Some(false) {
        let st = r.get("status").and_then(Value::as_u64).unwrap_or(409) as u16;
        return json(
            status_u16(st),
            &json!({
                "ok": false,
                "error": {
                    "code": r.get("code").and_then(Value::as_str).unwrap_or("lifecycle_failed"),
                    "message": r.get("error").and_then(Value::as_str).unwrap_or("failed"),
                    "recheck": r.get("recheck").cloned().unwrap_or(Value::Null),
                }
            }),
        );
    }
    json(StatusCode::OK, &json!({ "ok": true, "data": r }))
}

/// `POST /api/panel/lifecycle/slots/:id/retire`.
pub async fn lifecycle_slot_retire(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let b = match bundle(&state) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let id = seg5(&meta.path);
    if !vm2_panel::app::is_valid_vm_id(&id) {
        return json(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": { "code": "invalid_vm_id", "message": "invalid vm id" } }),
        );
    }
    let body = read_json_body_or_empty(body, 8192).await;
    let force = body.get("force").and_then(Value::as_bool).unwrap_or(false);
    let skip_drain = body
        .get("skip_drain")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let out = b
        .retirer
        .retire_now(
            &id,
            RetireOptions {
                actor: actor_of(&auth),
                source: "lifecycle_page".into(),
                force,
                skip_drain,
                drain_timeout_sec: DEFAULT_DRAIN_TIMEOUT_SEC,
            },
        )
        .await;
    if !out.ok {
        return json(
            status_u16(out.status),
            &json!({
                "ok": false,
                "error": {
                    "code": out.code.unwrap_or_else(|| "lifecycle_failed".into()),
                    "message": out.error.unwrap_or_else(|| "failed".into()),
                }
            }),
        );
    }
    json(
        StatusCode::OK,
        &json!({
            "ok": true,
            "data": {
                "ok": true,
                "retire": out.retire,
                "archived": out.archived,
                "finished": out.finished,
            }
        }),
    )
}

/// `POST /api/panel/lifecycle/retire` (batch retire, `dry_run !== false` by default).
pub async fn lifecycle_retire_batch(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let b = match bundle(&state) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let body = read_json_body_or_empty(body, 65_536).await;
    let ids: Vec<String> = body
        .get("ids")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .filter(|id| vm2_panel::app::is_valid_vm_id(id))
                .take(200)
                .collect()
        })
        .unwrap_or_default();
    if ids.is_empty() {
        return json(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": { "code": "ids_required", "message": "ids required" } }),
        );
    }
    let dry_run = body.get("dry_run").and_then(Value::as_bool) != Some(false);
    let actor = actor_of(&auth);
    let mut results = Vec::with_capacity(ids.len());
    for id in ids {
        let Some(vm) = read_one_vm(&state, &id) else {
            results.push(json!({ "id": id, "ok": false, "code": "vm_not_found" }));
            continue;
        };
        if dry_run {
            results.push(json!({
                "id": id,
                "ok": true,
                "dry_run": true,
                "state": vm.pointer("/lifecycle/state").and_then(Value::as_str).unwrap_or("active"),
                "email": vm.pointer("/claude/email").or_else(|| vm.pointer("/codex/email")).cloned().unwrap_or(Value::Null),
            }));
            continue;
        }
        let r = b
            .retirer
            .begin(
                &id,
                RetireOptions {
                    actor: actor.clone(),
                    source: "lifecycle_batch".into(),
                    force: false,
                    skip_drain: false,
                    drain_timeout_sec: DEFAULT_DRAIN_TIMEOUT_SEC,
                },
            )
            .await;
        if r.ok {
            results.push(json!({ "id": id, "ok": true }));
        } else {
            results.push(json!({ "id": id, "ok": false, "code": r.code }));
        }
    }
    json(
        StatusCode::OK,
        &json!({ "ok": true, "data": { "dry_run": dry_run, "results": results } }),
    )
}

/// `GET /api/panel/lifecycle/archived`.
pub async fn lifecycle_archived(State(state): State<PanelState>) -> Response {
    let b = match bundle(&state) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let root = slot_archive_root(&b.data_dir);
    let items: Vec<Value> = list_slot_archive_records(&root, true, 500)
        .into_iter()
        .map(|a| match &a.record {
            Ok(rec) => json!({
                "slot_id": a.slot_id,
                "invalid": false,
                "archived_at": rec.get("retired_at").cloned().unwrap_or_else(|| json!(vm2_panel::jscompat_local::iso_from_ms(a.at_ms))),
                "email": rec.pointer("/vm/claude/email").or_else(|| rec.pointer("/vm/codex/email")).cloned().unwrap_or(Value::Null),
                "slot_code": rec.pointer("/vm/slot_code").cloned().unwrap_or(Value::Null),
                "source": rec.pointer("/retire/source").cloned().unwrap_or(Value::Null),
                "actor": rec.pointer("/retire/actor").cloned().unwrap_or(Value::Null),
                "missing": rec.get("missing").cloned().unwrap_or_else(|| json!([])),
                "bytes": rec.get("bytes").cloned().unwrap_or(json!(a.bytes)),
                "proxy_id": rec.pointer("/proxy/id").cloned().unwrap_or(Value::Null),
                "deferred_remote": rec.get("deferred_remote").cloned().unwrap_or(Value::Null),
            }),
            Err(err) => {
                tracing::warn!(
                    slot_id = %a.slot_id,
                    code = err.code,
                    detail = %err.detail,
                    "[lifecycle-archived] invalid archived slot record"
                );
                json!({
                    "slot_id": a.slot_id,
                    "invalid": true,
                    "record_error": err.code,
                    "archived_at": vm2_panel::jscompat_local::iso_from_ms(a.at_ms),
                    "bytes": a.bytes,
                })
            }
        })
        .collect();
    let usage = slot_archive_usage(&root);
    json(
        StatusCode::OK,
        &json!({ "ok": true, "data": { "items": items, "usage": usage } }),
    )
}

/// `GET /api/panel/lifecycle/reconcile` (`?run=1` triggers an async read-only scan).
pub async fn lifecycle_reconcile_get(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let Ok(b) = bundle(&state) else {
        // Fallback to legacy SlotOpsRuntime if bundle not mounted.
        return vm2_panel::handlers::slots::ops::lifecycle_reconcile(
            axum::extract::State(state.core),
            Extension(meta),
        )
        .await;
    };
    if query_param(&meta.search, "run").as_deref() == Some("1") {
        let rec = b.reconciler.clone();
        tokio::spawn(async move {
            let _ = rec.scan_once_guarded().await;
        });
        return json(
            StatusCode::ACCEPTED,
            &json!({
                "ok": true,
                "data": { "running": true },
                "message": "已开始盘点（只读），稍后 GET 本接口取结果"
            }),
        );
    }
    let (last, running, last_error) = b.reconciler.read_last();
    let safe_last_error = last_error
        .as_deref()
        .map(crate::slot_reconciler::sanitize_error_for_http);
    match last {
        None => json(
            StatusCode::NOT_FOUND,
            &json!({
                "ok": false,
                "error": {
                    "code": "inventory_not_run",
                    "message": "还没有盘点结果，加 ?run=1 开始一次（只读）",
                    "running": running,
                    "last_error": safe_last_error
                }
            }),
        ),
        Some(r) => json(
            StatusCode::OK,
            &json!({
                "ok": true,
                "data": r,
                "running": running,
                "last_error": safe_last_error,
                "last_tick": b.reconciler.last_tick(),
            }),
        ),
    }
}

/// `POST /api/panel/lifecycle/reconcile/fix` (`dry_run !== false` by default).
pub async fn lifecycle_reconcile_fix(State(state): State<PanelState>, body: Body) -> Response {
    let b = match bundle(&state) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let body = read_json_body_or_empty(body, 8192).await;
    let raw_classes: Vec<String> = body
        .get("classes")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    if raw_classes.is_empty() {
        return json(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": { "code": "classes_required", "message": "classes required" } }),
        );
    }
    let unsupported: Vec<String> = raw_classes
        .iter()
        .filter(|c| !crate::slot_reconciler::SUPPORTED_REPAIR_CLASSES.contains(&c.as_str()))
        .cloned()
        .collect();
    if !unsupported.is_empty() {
        let report_only = unsupported.iter().all(|c| c == "E1");
        let code = if report_only {
            "classes_required"
        } else {
            "unsupported_reconcile_class"
        };
        return json(
            StatusCode::BAD_REQUEST,
            &json!({
                "ok": false,
                "error": {
                    "code": code,
                    "message": format!("unsupported or report-only reconcile class(es): {}", unsupported.join(", ")),
                    "unsupported": unsupported,
                    "supported": crate::slot_reconciler::SUPPORTED_REPAIR_CLASSES,
                }
            }),
        );
    }
    let classes = raw_classes;
    if body.get("dry_run").and_then(Value::as_bool) != Some(false) {
        let (last, _, _) = b.reconciler.read_last();
        let items: Vec<Value> = last
            .as_ref()
            .and_then(|r| r.get("items"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter(|it| {
                        let chk = it.get("check").and_then(Value::as_str).unwrap_or("");
                        classes.iter().any(|c| c == chk)
                            && it.get("fixable").and_then(Value::as_bool) == Some(true)
                            && it.get("confirmed").and_then(Value::as_bool) == Some(true)
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let at = last
            .as_ref()
            .and_then(|r| r.pointer("/reconcile/at"))
            .cloned()
            .unwrap_or(Value::Null);
        return json(
            StatusCode::OK,
            &json!({ "ok": true, "data": { "dry_run": true, "items": items, "at": at } }),
        );
    }
    if b.judge.breaker_tripped() {
        return json(
            StatusCode::CONFLICT,
            &json!({ "ok": false, "error": { "code": "lifecycle_breaker", "message": "熔断中，先复位再修复" } }),
        );
    }
    let rec = b.reconciler.clone();
    let handle = tokio::spawn(async move { rec.run_now(Some(classes)).await });
    match tokio::time::timeout(Duration::from_secs(20), handle).await {
        Err(_) => json(
            StatusCode::ACCEPTED,
            &json!({ "ok": true, "data": { "dry_run": false, "started": true } }),
        ),
        Ok(Ok(Ok(report))) => json(
            StatusCode::OK,
            &json!({ "ok": true, "data": { "dry_run": false, "reconcile": report.get("reconcile").cloned().unwrap_or(Value::Null) } }),
        ),
        Ok(Ok(Err(err))) => {
            tracing::warn!(error = %err, "[lifecycle-reconcile-fix] reconcile failed");
            json(
                StatusCode::CONFLICT,
                &json!({
                    "ok": false,
                    "error": {
                        "code": "reconcile_failed",
                        "message": crate::slot_reconciler::sanitize_error_for_http(&err),
                    }
                }),
            )
        }
        Ok(Err(join_err)) => {
            tracing::error!(error = %join_err, "[lifecycle-reconcile-fix] reconcile task panicked");
            json(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({ "ok": false, "error": { "code": "reconcile_panic", "message": "reconcile_panic" } }),
            )
        }
    }
}

/// `POST /api/panel/lifecycle/breaker/reset`.
pub async fn lifecycle_breaker_reset(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    let b = match bundle(&state) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let breaker = b.judge.reset_breaker(&actor_of(&auth));
    json(
        StatusCode::OK,
        &json!({ "ok": true, "data": { "breaker": breaker } }),
    )
}

/// `POST /api/panel/lifecycle/judge/run`.
pub async fn lifecycle_judge_run(State(state): State<PanelState>) -> Response {
    let b = match bundle(&state) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let already = b.judge.is_running();
    let judge = b.judge.clone();
    tokio::spawn(async move {
        let _ = judge.run_once().await;
    });
    json(
        StatusCode::ACCEPTED,
        &json!({
            "ok": true,
            "data": {
                "started": !already,
                "running": true,
                "stats": b.judge.stats(),
            }
        }),
    )
}

/// `POST /api/panel/vms/:id/retire`.
pub async fn vm_retire(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let b = match bundle(&state) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let id = seg4(&meta.path);
    if !vm2_panel::app::is_valid_vm_id(&id) {
        return json(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": { "code": "invalid_vm_id", "message": "invalid vm id" } }),
        );
    }
    let body = read_json_body_or_empty(body, 8192).await;
    let force = body.get("force").and_then(Value::as_bool).unwrap_or(false);
    let skip_drain = body
        .get("skip_drain")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let drain_timeout_sec = body
        .get("drain_timeout_sec")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_DRAIN_TIMEOUT_SEC);
    let out = b
        .retirer
        .retire_now(
            &id,
            RetireOptions {
                actor: actor_of(&auth),
                source: body
                    .get("source")
                    .and_then(Value::as_str)
                    .unwrap_or("panel_retire")
                    .to_owned(),
                force,
                skip_drain,
                drain_timeout_sec,
            },
        )
        .await;
    if !out.ok {
        return json(
            status_u16(out.status),
            &json!({
                "ok": false,
                "error": {
                    "code": out.code.unwrap_or_else(|| "retire_failed".into()),
                    "message": out.error.unwrap_or_else(|| "failed".into()),
                }
            }),
        );
    }
    let st = if out.finished {
        StatusCode::OK
    } else {
        StatusCode::ACCEPTED
    };
    json(
        st,
        &json!({
            "ok": true,
            "data": {
                "id": id,
                "deleted": out.finished,
                "retiring": !out.finished,
                "archived": out.archived,
                "retire": out.retire,
            }
        }),
    )
}

/// `POST /api/panel/vms/:id/retire/cancel`.
pub async fn vm_retire_cancel(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    let b = match bundle(&state) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let id = seg4(&meta.path);
    if !vm2_panel::app::is_valid_vm_id(&id) {
        return json(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": { "code": "invalid_vm_id", "message": "invalid vm id" } }),
        );
    }
    let out = b.retirer.cancel(&id, &actor_of(&auth)).await;
    if !out.ok {
        return json(
            status_u16(out.status),
            &json!({
                "ok": false,
                "error": {
                    "code": out.code.unwrap_or_else(|| "cancel_failed".into()),
                    "message": out.error.unwrap_or_else(|| "failed".into()),
                }
            }),
        );
    }
    if service(&state).is_none() {
        return unavailable();
    }
    json(
        StatusCode::OK,
        &json!({ "ok": true, "data": { "id": id, "cancelled": true } }),
    )
}

#[cfg(test)]
mod p1_3_and_p2_2_archive_http_tests {
    use super::*;
    use crate::slot_reconciler::SlotReconcileRuntime;
    use crate::slot_retire::SlotRetireRuntime;
    use vm2_panel::PanelStateBuilder;
    use vm2_panel::auth::AuthKind;
    use vm2_panel::config::PanelConfig;
    use vm2_panel::handlers::slots::list::{SlotDataSource, SlotsService};
    use vm2_panel::handlers::slots::view::ListInputs;
    struct Routes(Arc<crate::state::Context>);
    #[async_trait::async_trait]
    impl vm2_panel::ext::PanelExtension for Routes {
        fn routes(
            &self,
        ) -> Vec<(
            vm2_panel::routes::spec::Method,
            &'static str,
            axum::routing::MethodRouter<vm2_panel::PanelState>,
        )> {
            crate::panel::routes(self.0.clone())
        }
        fn authorize(
            &self,
            m: &str,
            p: &str,
            r: vm2_panel::acl::PanelRole,
        ) -> Option<vm2_panel::acl::AclDecision> {
            crate::panel::authorize(m, p, r)
        }
        async fn pre_handle(
            &self,
            core: &vm2_panel::PanelState,
            _: &mut AuthContext,
            meta: &RequestMeta,
        ) -> Option<Response> {
            if meta.path != "/api/panel/lifecycle/reconcile" {
                return None;
            }
            Some(
                lifecycle_reconcile_get(
                    State(PanelState {
                        core: core.clone(),
                        plugin: self.0.clone(),
                    }),
                    Extension(meta.clone()),
                )
                .await,
            )
        }
    }
    use async_trait::async_trait;
    use http_body_util::BodyExt;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicI64, Ordering};
    use vm2_panel::store::{MemorySessions, MemorySettings, MemoryUsers, SettingsStore};

    struct EmptySlotData;
    #[async_trait]
    impl SlotDataSource for EmptySlotData {
        async fn records(&self) -> Vec<Value> {
            Vec::new()
        }
        async fn inputs(&self, _records: &[Value], _bypass: bool) -> ListInputs {
            ListInputs::default()
        }
    }

    struct NoopJudgeRt;
    #[async_trait]
    impl SlotJudgeRuntime for NoopJudgeRt {
        async fn live_nodes(&self) -> HashMap<String, Value> {
            HashMap::new()
        }
        async fn unrest_node(&self, _vm_id: &str) {}
        async fn probe_slot(&self, _vm_id: &str) -> Value {
            json!({ "ok": true })
        }
        async fn refresh_slot(&self, _vm_id: &str) -> Value {
            json!({ "ok": true })
        }
        async fn record_event(&self, _event: Value) {}
    }

    struct NoopRetireRt(PathBuf);
    #[async_trait]
    impl SlotRetireRuntime for NoopRetireRt {
        fn project_root(&self) -> PathBuf {
            self.0.clone()
        }
        fn data_dir(&self) -> PathBuf {
            self.0.join("data")
        }
        fn active_vm_id(&self) -> Option<String> {
            None
        }
        fn proxy_row(&self, _proxy_id: &str) -> Option<Value> {
            None
        }
        async fn wait_drain(&self, _vm_id: &str, _timeout_ms: u64) -> (bool, u64) {
            (true, 0)
        }
        async fn export_package(&self, _vm_id: &str) -> Result<Value, String> {
            Ok(json!({}))
        }
        async fn teardown_slot(
            &self,
            _vm_id: &str,
            _vm: &Value,
            _force: bool,
        ) -> Result<Value, String> {
            Ok(json!({ "ok": true }))
        }
        async fn release_proxy(
            &self,
            _vm_id: &str,
            _vm: &Value,
            _only_if_lost: bool,
        ) -> Result<Value, String> {
            Ok(json!({ "released": true }))
        }
        async fn remove_slot_files(&self, _vm_id: &str, _actor: &str) -> Result<Value, String> {
            Ok(json!({ "ok": true }))
        }
        async fn delete_vm_db(&self, _vm_id: &str) -> Result<(), String> {
            Ok(())
        }
        async fn cleanup_after_retire(&self, _vm_id: &str, _vm_snapshot: &Value) {}
        async fn record_event(&self, _event: Value) {}
    }

    struct H1HttpReconcileRt {
        archive_root: PathBuf,
        now_ms: i64,
    }
    #[async_trait]
    impl SlotReconcileRuntime for H1HttpReconcileRt {
        async fn scan_inventory(&self) -> Result<(usize, Vec<Value>), String> {
            Ok((
                1,
                vec![json!({
                    "check": "H1",
                    "id": "archive",
                    "archives": 3,
                    "bytes": 0,
                    "max_bytes": 0,
                    "expired": 1,
                    "oldest": null,
                })],
            ))
        }
        async fn fix_item(&self, item: &Value) -> Result<Value, String> {
            if item.get("check").and_then(Value::as_str) == Some("H1") {
                let rep = crate::slot_archive::prune_slot_archives_checked(
                    &self.archive_root,
                    self.now_ms,
                    1,
                    0,
                );
                let fixed = rep.removed > 0;
                return Ok(json!({
                    "fixed": fixed,
                    "skipped": !fixed,
                    "check": "H1",
                    "pruned": [rep.removed, rep.freed],
                    "skipped_pending": rep.skipped_pending,
                    "unlink_errors": rep.unlink_errors,
                    "skipped_errors": rep.skipped_errors,
                }));
            }
            Ok(json!({ "fixed": false, "skipped": true }))
        }
    }

    #[tokio::test]
    async fn p1_3_and_p2_2_archive_lists_and_h1_reconcile_flag_invalid_and_redact_paths() {
        let now_ms = 1_800_000_000_000i64;
        // Put archives within RECENT_ARCHIVED_WINDOW_MS (for /vms?include=archived) AND older than
        // 1 day (so H1 retention pruning examines them!).
        let arch_ts = now_ms - 2 * 86_400_000;
        let tmp = std::env::temp_dir().join(format!(
            "vm2-secret-archive-path-{}-{}",
            std::process::id(),
            vm2_panel::jscompat_local::now_ms()
        ));
        let data_dir = tmp.join("data");
        std::fs::create_dir_all(tmp.join("vms")).unwrap();

        let bad_cleared = crate::slot_archive::archive_slot_from_package(
            &data_dir,
            &json!({ "id": "vm-http-bad-clear", "node_id": "n1" }),
            &json!({ "type": "vm2api-vm-package", "version": 2, "vm": { "id": "vm-http-bad-clear" } }),
            None,
            &json!({ "run_id": "run-1" }),
            false,
            arch_ts,
        )
        .unwrap();
        std::fs::write(
            bad_cleared.dir.join("record.json"),
            serde_json::to_vec(&json!({
                "slot_id": "vm-http-bad-clear",
                "retired_at_ms": arch_ts,
                "deferred_remote": { "cleared_at": "broken" }
            }))
            .unwrap(),
        )
        .unwrap();

        let bad_date = crate::slot_archive::archive_slot_from_package(
            &data_dir,
            &json!({ "id": "vm-http-bad-date" }),
            &json!({ "type": "vm2api-vm-package", "version": 2, "vm": { "id": "vm-http-bad-date" } }),
            None,
            &json!({ "run_id": "run-2" }),
            false,
            arch_ts,
        )
        .unwrap();
        std::fs::write(
            bad_date.dir.join("record.json"),
            serde_json::to_vec(&json!({
                "slot_id": "vm-http-bad-date",
                "retired_at": "not-a-date"
            }))
            .unwrap(),
        )
        .unwrap();

        let corrupt = crate::slot_archive::archive_slot_from_package(
            &data_dir,
            &json!({ "id": "vm-http-corrupt" }),
            &json!({ "type": "vm2api-vm-package", "version": 2, "vm": { "id": "vm-http-corrupt" } }),
            None,
            &json!({ "run_id": "run-3" }),
            false,
            arch_ts,
        )
        .unwrap();
        std::fs::write(corrupt.dir.join("record.json"), b"{corrupt").unwrap();

        let lc = crate::test_support::stub_lifecycle_for_test(&tmp);
        let settings: Arc<dyn SettingsStore> = Arc::new(MemorySettings::default());
        let judge_rt: Arc<dyn SlotJudgeRuntime> = Arc::new(NoopJudgeRt);
        let judge = Arc::new(SlotJudge::new(
            lc.clone(),
            settings.clone(),
            judge_rt.clone(),
            None,
        ));
        let retirer = Arc::new(SlotRetirer::new(
            lc.clone(),
            Arc::new(NoopRetireRt(tmp.clone())),
        ));
        let rec_clock = Arc::new(AtomicI64::new(now_ms));
        let rec_clock_ref = Arc::clone(&rec_clock);
        let reconciler = Arc::new(SlotReconciler::new(
            settings.clone(),
            judge.clone(),
            Arc::new(H1HttpReconcileRt {
                archive_root: slot_archive_root(&data_dir),
                now_ms,
            }),
            Arc::new(move || rec_clock_ref.load(Ordering::Acquire)),
        ));
        // Confirm H1 across 2 scans so `reconcile/fix` executes it.
        let _ = reconciler.scan_once().await.unwrap();
        rec_clock.fetch_add(10 * 60 * 1000 + 1_000, Ordering::AcqRel);

        let svc = SlotsService::new(Arc::new(EmptySlotData), Arc::new(move || now_ms));
        let bundle = Arc::new(SlotLifecycleBundle {
            data_dir: data_dir.clone(),
            judge,
            judge_runtime: judge_rt,
            retirer,
            reconciler,
        });
        let state = PanelStateBuilder::new(
            PanelConfig::default(),
            settings.clone(),
            Arc::new(MemoryUsers::new()),
            Arc::new(MemorySessions::new()),
        )
        .slots(Arc::new(svc))
        .build();
        let state = PanelState::new(state, settings, Some(bundle));

        let secret_path = tmp.to_string_lossy().to_string();

        // 1. Endpoint A: `GET /api/panel/lifecycle/archived`
        let resp_a = lifecycle_archived(State(state.clone())).await;
        assert_eq!(resp_a.status(), StatusCode::OK);
        let raw_a = String::from_utf8(
            resp_a
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(
            !raw_a.contains(&secret_path),
            "Round 11 P2-2: /lifecycle/archived leaked internal path {secret_path}: {raw_a}"
        );
        let doc_a: Value = serde_json::from_str(&raw_a).unwrap();
        let items_a = doc_a["data"]["items"].as_array().unwrap();
        for (sid, expected_code) in [
            ("vm-http-bad-clear", "archive_deferred_remote_missing_node"),
            ("vm-http-bad-date", "archive_record_invalid_timestamp"),
            ("vm-http-corrupt", "archive_record_corrupt_json"),
        ] {
            let it = items_a
                .iter()
                .find(|x| x["slot_id"].as_str() == Some(sid))
                .unwrap_or_else(|| panic!("missing {sid} in /lifecycle/archived"));
            assert_eq!(
                it["invalid"],
                json!(true),
                "P1-3: {sid} must be invalid=true"
            );
            assert_eq!(it["record_error"], json!(expected_code));
        }

        // 2. Endpoint B: `GET /api/panel/vms?include=archived`
        let resp_b = crate::list::with_archived(
            State(state.clone()),
            Extension(RequestMeta {
                method: "GET".into(),
                raw_url: "/api/panel/vms?include=archived".into(),
                path: "/api/panel/vms".into(),
                search: "?include=archived".into(),
                headers: Default::default(),
                remote_addr: None,
                encrypted: false,
            }),
            Extension(AuthContext {
                kind: AuthKind::Session,
                user: Some("admin".into()),
                role: Some("admin".into()),
                user_id: Some("admin".into()),
                vm_create_quota: None,
                buyer_owner: None,
                token: String::new(),
                scope: None,
            }),
        )
        .await;
        assert_eq!(resp_b.status(), StatusCode::OK);
        let raw_b = String::from_utf8(
            resp_b
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(
            !raw_b.contains(&secret_path),
            "Round 11 P2-2: /vms?include=archived leaked internal path {secret_path}: {raw_b}"
        );
        let doc_b: Value = serde_json::from_str(&raw_b).unwrap();
        let items_b = doc_b["data"]["archived"].as_array().unwrap();
        for (sid, expected_code) in [
            ("vm-http-bad-clear", "archive_deferred_remote_missing_node"),
            ("vm-http-bad-date", "archive_record_invalid_timestamp"),
            ("vm-http-corrupt", "archive_record_corrupt_json"),
        ] {
            let it = items_b
                .iter()
                .find(|x| x["id"].as_str() == Some(sid))
                .unwrap_or_else(|| panic!("missing {sid} in /vms?include=archived"));
            assert_eq!(
                it["invalid"],
                json!(true),
                "P1-3: {sid} must be invalid=true"
            );
            assert_eq!(it["record_error"], json!(expected_code));
        }

        // 3. Endpoint C: `POST /api/panel/lifecycle/reconcile/fix` with `classes: ["H1"], dry_run: false`
        let resp_c = lifecycle_reconcile_fix(
            State(state),
            Body::from(r#"{"classes":["H1"],"dry_run":false}"#),
        )
        .await;
        assert_eq!(resp_c.status(), StatusCode::OK);
        let raw_c = String::from_utf8(
            resp_c
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(
            !raw_c.contains(&secret_path),
            "Round 11 P2-2: /lifecycle/reconcile/fix leaked internal path {secret_path}: {raw_c}"
        );
        let doc_c: Value = serde_json::from_str(&raw_c).unwrap();
        assert_eq!(doc_c["data"]["reconcile"]["fixed"]["H1"], json!(0));
        assert_eq!(doc_c["data"]["reconcile"]["skipped"], json!(1));
        assert!(
            doc_c["data"]["reconcile"]["error_count"]
                .as_u64()
                .unwrap_or(0)
                >= 3
        );
        // All 3 invalid archives MUST remain preserved untouched on disk!
        assert!(bad_cleared.dir.exists());
        assert!(bad_date.dir.exists());
        assert!(corrupt.dir.exists());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn lifecycle_routes_full_parity_including_on_disk_reconcile_last_json() {
        use tower::ServiceExt;

        let tmp = std::env::temp_dir().join(format!(
            "vm2-panel-lifecycle-parity-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let data_dir = tmp.join("data");
        let inv_dir = data_dir.join("slot-inventory");
        std::fs::create_dir_all(&inv_dir).unwrap();

        // Seed a realistic Node-generated `<data_dir>/slot-inventory/last.json` BEFORE Rust boots
        // (exact blue->green cutover scenario where Node already wrote last.json to shared data dir).
        let node_report = json!({
            "version": 2,
            "generated_at": "2026-12-19T10:29:16.010Z",
            "totals": {
                "vms": 53,
                "gemini_environments": 127,
                "proxies": 1084,
                "hosts": [
                    { "id": "local", "containers": 86, "error": null },
                    { "id": "node-d7c3910a", "containers": 24, "error": null }
                ]
            },
            "summary": { "A1": 0, "E1": 0 },
            "items": [],
            "reconcile": { "at": "2026-12-19T10:29:16.010Z", "fixed": 0, "failed": 0 }
        });
        std::fs::write(
            inv_dir.join("last.json"),
            serde_json::to_vec(&node_report).unwrap(),
        )
        .unwrap();

        let now_ms = 1_776_000_000_000i64;
        let settings: Arc<dyn SettingsStore> = Arc::new(MemorySettings::default());
        let lc = crate::test_support::stub_lifecycle_for_test(&tmp);
        let judge_rt: Arc<dyn SlotJudgeRuntime> = Arc::new(NoopJudgeRt);
        let judge = Arc::new(SlotJudge::new(
            lc.clone(),
            settings.clone(),
            judge_rt.clone(),
            None,
        ));
        let retirer = Arc::new(SlotRetirer::new(
            lc.clone(),
            Arc::new(NoopRetireRt(tmp.clone())),
        ));
        let reconciler = Arc::new(
            SlotReconciler::new(
                settings.clone(),
                judge.clone(),
                Arc::new(H1HttpReconcileRt {
                    archive_root: slot_archive_root(&data_dir),
                    now_ms,
                }),
                Arc::new(move || now_ms),
            )
            .with_data_dir(data_dir.clone()),
        );
        let svc = SlotsService::new(Arc::new(EmptySlotData), Arc::new(move || now_ms));
        let bundle = Arc::new(SlotLifecycleBundle {
            data_dir: data_dir.clone(),
            judge: judge.clone(),
            judge_runtime: judge_rt.clone(),
            retirer: retirer.clone(),
            reconciler: reconciler.clone(),
        });
        let cfg = PanelConfig {
            api_key: Some("master-parity-key".to_owned()),
            ..PanelConfig::default()
        };
        let state = PanelStateBuilder::new(
            cfg,
            settings.clone(),
            Arc::new(MemoryUsers::new()),
            Arc::new(MemorySessions::new()),
        )
        .slots(Arc::new(svc))
        .extension(Arc::new(Routes(Arc::new(crate::state::Context::new(
            settings.clone(),
            Some(bundle),
        )))))
        .build();
        let app = vm2_panel::app::panel_app(state);

        async fn send(
            app: axum::Router,
            method: &str,
            uri: &str,
            body: &str,
        ) -> (StatusCode, Value) {
            let req = http::Request::builder()
                .method(method)
                .uri(uri)
                .header("x-api-key", "master-parity-key")
                .header("content-type", "application/json")
                .body(Body::from(body.to_owned()))
                .unwrap();
            let resp = app.oneshot(req).await.unwrap();
            let status = resp.status();
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            let doc: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            (status, doc)
        }

        // 1. Cold-boot `GET /api/panel/lifecycle/reconcile` MUST return 200 with Node's on-disk `last.json`!
        let (st, doc) = send(app.clone(), "GET", "/api/panel/lifecycle/reconcile", "").await;
        assert_eq!(
            st,
            StatusCode::OK,
            "expected 200 from on-disk last.json: {doc}"
        );
        assert_eq!(doc["ok"], json!(true));
        assert_eq!(doc["data"]["version"], json!(2));
        assert_eq!(doc["data"]["totals"]["vms"], json!(53));
        assert_eq!(doc["data"]["totals"]["gemini_environments"], json!(127));
        assert_eq!(doc["data"]["totals"]["proxies"], json!(1084));

        // 2. `GET /api/panel/lifecycle/reconcile?run=1` -> 202 and persists updated last.json to disk.
        let (st, doc) = send(
            app.clone(),
            "GET",
            "/api/panel/lifecycle/reconcile?run=1",
            "",
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "expected 202 for ?run=1: {doc}");
        assert_eq!(doc["data"]["running"], json!(true));
        let mut reloaded = None;
        for _ in 0..40 {
            let fresh_rec = SlotReconciler::new(
                settings.clone(),
                judge.clone(),
                Arc::new(H1HttpReconcileRt {
                    archive_root: slot_archive_root(&data_dir),
                    now_ms,
                }),
                Arc::new(move || now_ms),
            )
            .with_data_dir(data_dir.clone());
            let (cand, _, _) = fresh_rec.read_last();
            if cand
                .as_ref()
                .is_some_and(|v| v.pointer("/totals/vms") == Some(&json!(1)))
            {
                reloaded = cand;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let reloaded = reloaded.expect(
            "fresh SlotReconciler after ?run=1 must read newly persisted last.json (updated totals.vms=1)",
        );
        assert_eq!(reloaded["totals"]["vms"], json!(1));
        assert_eq!(
            reloaded["generated_at"],
            json!(vm2_panel::jscompat_local::iso_from_ms(now_ms)),
            "persisted last.json generated_at must advance from seeded Node snapshot"
        );
        // Blocker 3 (2.0.233 cutover): the Rust report is Node's `last.json`, key for key and in
        // Node's order (`buildInventory` + CLI `root`/`collect_errors` + runner `duration_ms` +
        // reconciler `reconcile`), never the old stripped Rust-only shape.
        let keys: Vec<&str> = reloaded
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            [
                "version",
                "generated_at",
                "totals",
                "coverage",
                "not_covered",
                "summary",
                "dead_by_class",
                "items",
                "dead",
                "root",
                "collect_errors",
                "duration_ms",
                "reconcile"
            ],
            "last.json top-level keys"
        );
        assert_eq!(reloaded["version"], json!(2));
        for k in ["vms", "gemini_environments", "proxies", "hosts"] {
            assert!(
                reloaded["totals"].get(k).is_some(),
                "totals.{k} missing: {}",
                reloaded["totals"]
            );
        }
        let rec_keys: Vec<&str> = reloaded["reconcile"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            rec_keys,
            [
                "at",
                "duration_ms",
                "manual",
                "autofix",
                "fixes_skipped",
                "fixed",
                "new_orphans"
            ]
        );
        assert_eq!(
            reloaded["reconcile"]["autofix"]
                .as_object()
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            ["A1", "A2", "A2_full", "B4", "C2", "D1", "D3", "H1"]
        );
        for it in reloaded["items"].as_array().unwrap() {
            for k in [
                "check",
                "id",
                "seen_count",
                "first_seen",
                "confirmed",
                "fixable",
            ] {
                assert!(it.get(k).is_some(), "item.{k} missing: {it}");
            }
            for k in ["detail", "scans", "first_seen_at"] {
                assert!(it.get(k).is_none(), "Rust-only item.{k} leaked: {it}");
            }
        }
        let (st, doc) = send(app.clone(), "GET", "/api/panel/lifecycle/reconcile", "").await;
        assert_eq!(st, StatusCode::OK);
        let wrapper: Vec<&str> = doc
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            wrapper,
            ["ok", "data", "running", "last_error", "last_tick"]
        );

        // 3-11. Exercise EVERY remaining `/api/panel/lifecycle/*` route for full route parity.
        let (st, _) = send(
            app.clone(),
            "POST",
            "/api/panel/lifecycle/reconcile/fix",
            r#"{"classes":["H1"],"dry_run":true}"#,
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        let (st, _) = send(app.clone(), "GET", "/api/panel/lifecycle/slots", "").await;
        assert_eq!(st, StatusCode::OK);

        let (st, doc) = send(
            app.clone(),
            "GET",
            "/api/panel/lifecycle/slots/vm-missing",
            "",
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        assert_eq!(doc["error"]["code"], json!("vm_not_found"));

        let (st, doc) = send(
            app.clone(),
            "POST",
            "/api/panel/lifecycle/slots/vm-missing/quarantine",
            r#"{"note":"test"}"#,
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        assert_eq!(doc["error"]["code"], json!("vm_not_found"));

        let (st, doc) = send(
            app.clone(),
            "POST",
            "/api/panel/lifecycle/slots/vm-missing/restore",
            "{}",
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        assert_eq!(doc["error"]["code"], json!("vm_not_found"));

        let (st, doc) = send(
            app.clone(),
            "POST",
            "/api/panel/lifecycle/slots/vm-missing/retire",
            "{}",
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        assert_eq!(doc["error"]["code"], json!("vm_not_found"));

        let (st, doc) = send(
            app.clone(),
            "POST",
            "/api/panel/lifecycle/retire",
            r#"{"ids":["vm-missing"],"dry_run":true}"#,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "batch retire dry_run: {doc}");

        let (st, _) = send(app.clone(), "GET", "/api/panel/lifecycle/archived", "").await;
        assert_eq!(st, StatusCode::OK);

        let (st, _) = send(
            app.clone(),
            "POST",
            "/api/panel/lifecycle/breaker/reset",
            "{}",
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        let (st, _) = send(app, "POST", "/api/panel/lifecycle/judge/run", "{}").await;
        assert_eq!(st, StatusCode::ACCEPTED);

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
