//! Slot lifecycle HTTP routes (`/api/panel/lifecycle/*`, `/api/panel/vms/:id/retire*`).
//!
//! Ports `2.0.214-reconcile-drain/admin/lifecycle-routes.mjs` and the retire/cancel endpoints
//! from `2.0.214-pool-viewer-v2/admin/panel-routes.mjs`.

use super::list::{query_param, service, unavailable};
use crate::auth::AuthContext;
use crate::body::read_json_body_or_empty;
use crate::handlers::RequestMeta;
use crate::response::json;
use crate::slot_archive::{list_slot_archive_records, slot_archive_root, slot_archive_usage};
use crate::slot_judge::{SlotJudge, SlotJudgeRuntime};
use crate::slot_reconciler::SlotReconciler;
use crate::slot_retire::{DEFAULT_DRAIN_TIMEOUT_SEC, RetireOptions, SlotRetirer};
use crate::state::PanelState;
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::response::Response;
use http::StatusCode;
use serde_json::{Map, Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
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
    state.slot_lifecycle.clone().ok_or_else(no_bundle)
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
    if !crate::app::is_valid_vm_id(&id) {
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
    if !crate::app::is_valid_vm_id(&id) {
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
    if !crate::app::is_valid_vm_id(&id) {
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
                .filter(|id| crate::app::is_valid_vm_id(id))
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
                "archived_at": rec.get("retired_at").cloned().unwrap_or_else(|| json!(crate::jscompat_local::iso_from_ms(a.at_ms))),
                "email": rec.pointer("/vm/claude/email").or_else(|| rec.pointer("/vm/codex/email")).cloned().unwrap_or(Value::Null),
                "slot_code": rec.pointer("/vm/slot_code").cloned().unwrap_or(Value::Null),
                "source": rec.pointer("/retire/source").cloned().unwrap_or(Value::Null),
                "actor": rec.pointer("/retire/actor").cloned().unwrap_or(Value::Null),
                "missing": rec.get("missing").cloned().unwrap_or_else(|| json!([])),
                "bytes": rec.get("bytes").cloned().unwrap_or(json!(a.bytes)),
                "proxy_id": rec.pointer("/proxy/id").cloned().unwrap_or(Value::Null),
                "deferred_remote": rec.get("deferred_remote").cloned().unwrap_or(Value::Null),
            }),
            Err(err) => json!({
                "slot_id": a.slot_id,
                "invalid": true,
                "record_error": err,
                "archived_at": crate::jscompat_local::iso_from_ms(a.at_ms),
                "bytes": a.bytes,
            }),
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
        return super::ops::lifecycle_reconcile(State(state), Extension(meta)).await;
    };
    if query_param(&meta.search, "run").as_deref() == Some("1") {
        let rec = b.reconciler.clone();
        tokio::spawn(async move {
            let _ = rec.scan_once().await;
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
    match last {
        None => json(
            StatusCode::NOT_FOUND,
            &json!({
                "ok": false,
                "error": {
                    "code": "inventory_not_run",
                    "message": "还没有盘点结果，加 ?run=1 开始一次（只读）",
                    "running": running,
                    "last_error": last_error
                }
            }),
        ),
        Some(r) => json(
            StatusCode::OK,
            &json!({ "ok": true, "data": r, "running": running, "last_error": last_error }),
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
        Ok(Ok(Err(err))) => json(
            StatusCode::CONFLICT,
            &json!({ "ok": false, "error": { "code": "reconcile_failed", "message": err } }),
        ),
        Ok(Err(join_err)) => json(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({ "ok": false, "error": { "code": "reconcile_panic", "message": join_err.to_string() } }),
        ),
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
    if !crate::app::is_valid_vm_id(&id) {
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
    if !crate::app::is_valid_vm_id(&id) {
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
