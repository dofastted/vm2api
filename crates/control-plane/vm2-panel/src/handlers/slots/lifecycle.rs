//! Slot lifecycle routes over the vm2-slot service layer (S6): start, stop, reload, recover, delete,
//! reset and PATCH. Each request becomes one [`SlotCmd`] on the slot's serial queue
//! ([`SlotLifecycle::execute`], Node's `withVmLock`); this module only maps the request to the
//! command and the outcome to Node's response bodies (panel-routes.mjs :9629 start, :9781 stop,
//! :6205 reload, :9738 recover, :7492 DELETE, :7601 reset, :6443 PATCH).
//!
//! The record writes, exit rules (never a silent rebind), recycle bin, PG mirror, lifecycle events,
//! scheduler and watchdog calls are vm2-slot's; their equivalence with Node is proven by vm2-slot's
//! `golden_s6_ops` (same 26 scenarios through the real Node routes).

use super::js::{or_null, truthy};
use super::list::{service, unavailable};
use super::summary::summarize_vm_with_routing;
use crate::acl::PanelRole;
use crate::auth::AuthContext;
use crate::body::read_json_body_or_empty;
use crate::handlers::RequestMeta;
use crate::response::json;
use crate::state::PanelState;
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::response::Response;
use http::StatusCode;
use serde_json::{Map, Value, json};
use std::sync::Arc;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::{from_serde, obj_from_serde, to_serde};
use vm2_slot::lifecycle::{ResetMode, SlotCmd, SlotLifecycle, StartBy, StepError};

/// `GATEWAY_CAPABILITIES.runtime` / `.kernel` (vm/execution-context.mjs:14).
const GATEWAY_RUNTIME: &str = "docker-container";
const GATEWAY_KERNEL: &str = "mixed-os-docker";

fn obj_value(o: &JsObject) -> Value {
    to_serde(&JsValue::Object(o.clone()))
}

/// `p.split('/')[4]` (raw id segment).
fn seg4(p: &str) -> String {
    p.split('/').nth(4).unwrap_or("").to_owned()
}

fn actor_of(auth: &AuthContext) -> String {
    let i = auth.identity();
    i.user
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| i.role.as_str().to_owned())
}

fn status(s: u16) -> StatusCode {
    StatusCode::from_u16(s).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
}

/// `{ ok:false, error:{ code, message } }` (start / recover / reset failures).
fn step_fail(e: &StepError) -> Response {
    json(
        status(e.status),
        &json!({ "ok": false, "error": { "code": e.code, "message": e.message } }),
    )
}

/// `{ ok:false, error:{ message } }` (stop / delete validation, where Node sends no code).
fn message_fail(code: u16, message: &str) -> Response {
    json(
        status(code),
        &json!({ "ok": false, "error": { "message": message } }),
    )
}

/// `publicVmBootView(summarizeVm(vm))` (panel-api.mjs:243).
pub fn public_vm_boot_view(summary: &Value) -> Value {
    json!({
        "id": summary.get("id").cloned(),
        "name": summary.get("name").cloned(),
        "status": super::js::or(&[summary.get("status")]).filter(|v| truthy(Some(v))).cloned().unwrap_or(json!("unknown")),
        "platform": or_null(&[summary.get("platform")]),
        "family": or_null(&[summary.get("family")]),
        "inference_engine": or_null(&[summary.get("inference_engine")]),
        "persona_preset": or_null(&[summary.get("persona_preset")]),
        "schedulable": summary.get("schedulable") != Some(&Value::Bool(false)),
        "schedule_disabled_reason": or_null(&[summary.get("schedule_disabled_reason")]),
        "runtime_type": super::js::or(&[summary.get("runtime_type")]).filter(|v| truthy(Some(v))).cloned().unwrap_or_else(|| json!(super::summary::runtime_kind(summary))),
        "machine": or_null(&[summary.get("machine")]),
    })
}

/// `publicRuntimeView(runtime) || GATEWAY_CAPABILITIES.runtime`.
pub fn public_runtime_view(rt: Option<&Value>) -> Value {
    match rt {
        Some(Value::Object(_)) => json!({
            "type": or_null(&[super::js::at(rt, "type")]),
            "worker": or_null(&[super::js::at(rt, "worker")]),
            "egress": or_null(&[super::js::at(rt, "egress")]),
        }),
        Some(Value::String(s)) if !s.is_empty() => Value::String(s.clone()),
        _ => json!(GATEWAY_RUNTIME),
    }
}

pub(crate) fn attach_supplier(v: Value, tag: Option<&Value>) -> Value {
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

fn lifecycle_of(
    state: &PanelState,
) -> Option<(Arc<super::list::SlotsService>, Arc<SlotLifecycle>)> {
    let svc = service(state)?;
    let lc = svc.lifecycle.clone()?;
    Some((svc, lc))
}

pub(crate) fn no_lifecycle() -> Response {
    json(
        StatusCode::SERVICE_UNAVAILABLE,
        &json!({ "ok": false, "error": { "code": "slot_lifecycle_unavailable", "message": "slot lifecycle service not configured" } }),
    )
}

/// `POST /api/panel/vms/:id/start` (panel-routes.mjs:9629-9737).
pub async fn start(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    let Some((svc, lc)) = lifecycle_of(&state) else {
        return if service(&state).is_none() {
            unavailable()
        } else {
            no_lifecycle()
        };
    };
    let id = seg4(&meta.path);
    let identity = auth.identity();
    // bindSubscription: master key, or a same-origin admin session.
    let bind = auth.is_master_kind()
        || (!auth.has_api_key_kind()
            && identity.role == PanelRole::Admin
            && identity.user.as_deref().is_some_and(|u| !u.is_empty())
            && meta.same_origin_post(state.config.base_url.as_deref()));
    let cmd = SlotCmd::Start {
        by: StartBy::Start,
        bind_subscription: bind,
        actor: actor_of(&auth),
    };
    match lc.execute(&id, cmd).await {
        Err(e) => step_fail(&e),
        Ok(done) => {
            let vm = done.vm.as_ref().map(obj_value).unwrap_or(Value::Null);
            let routing = svc.data.routing();
            let summary = summarize_vm_with_routing(&vm, (svc.clock)() as f64, routing.as_ref());
            let tag = svc.data.supplier_tag(&id).await;
            // vm2-slot reports the boot outcome as `boot_ok` (its `Boot` keeps no engine/action);
            // the console reads `boot.rust_ok` / `boot.rust.{error,reason,code}` only
            // (web/src/features/vm/detail-today.ts). DIFFERENCES P6-01.
            let boot = done
                .extra
                .get("boot")
                .map(to_serde)
                .unwrap_or_else(|| json!({ "ok": true }));
            // `allocated_proxy` exposes the bound exit without credentials; the exit never changes on
            // start, so this is the record's exit (publicAllocatedProxy shape).
            let row = match vm
                .get("proxy")
                .and_then(|p| p.get("id"))
                .and_then(Value::as_str)
            {
                Some(pid) => svc.data.exit_row(&id, pid).await,
                None => None,
            };
            let allocated = public_allocated_proxy(vm.get("proxy"), row.as_ref());
            json(
                StatusCode::OK,
                &json!({ "ok": true, "data": {
                    "vm": attach_supplier(public_vm_boot_view(&summary), tag.as_ref()),
                    "allocated_proxy": allocated,
                    "runtime": public_runtime_view(vm.get("runtime")),
                    "kernel": GATEWAY_KERNEL,
                    "boot": boot,
                }}),
            )
        }
    }
}

/// `POST /api/panel/vms/:id/stop` (panel-routes.mjs:9781-9857).
pub async fn stop(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    let Some((svc, lc)) = lifecycle_of(&state) else {
        return if service(&state).is_none() {
            unavailable()
        } else {
            no_lifecycle()
        };
    };
    let id = seg4(&meta.path);
    match lc
        .execute(
            &id,
            SlotCmd::Stop {
                actor: actor_of(&auth),
            },
        )
        .await
    {
        // Node: 404 `{ message: 'vm not found' }`, 500 `{ message: halt.error || 'runtime stop failed' }`.
        Err(e) if e.status == 404 => message_fail(404, "vm not found"),
        Err(e) => message_fail(e.status, &e.message),
        Ok(done) => {
            let vm = done.vm.as_ref().map(obj_value).unwrap_or(Value::Null);
            let routing = svc.data.routing();
            let summary = summarize_vm_with_routing(&vm, (svc.clock)() as f64, routing.as_ref());
            let tag = svc.data.supplier_tag(&id).await;
            // `publicSlotBoot(halt)`: `{ ok, action }` (engine / rust_ok are undefined for a stop).
            let halt = done.extra.get("halt_view").map(to_serde).unwrap_or_else(|| {
                json!({ "ok": true, "action": done.extra.get("halt").map(to_serde).unwrap_or(Value::Null) })
            });
            json(
                StatusCode::OK,
                &json!({ "ok": true, "data": {
                    "vm": attach_supplier(summary, tag.as_ref()),
                    "runtime": public_runtime_view(vm.get("runtime")),
                    "kernel": GATEWAY_KERNEL,
                    "halt": halt,
                }}),
            )
        }
    }
}

/// `POST /api/panel/vms/:id/reload` (panel-routes.mjs:6205-6216).
pub async fn reload(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let Some((_svc, lc)) = lifecycle_of(&state) else {
        return if service(&state).is_none() {
            unavailable()
        } else {
            no_lifecycle()
        };
    };
    let id = seg4(&meta.path);
    match lc.execute(&id, SlotCmd::Reload).await {
        Err(e) if e.status == 404 => message_fail(404, "vm not found"),
        Err(e) => json(
            status(e.status),
            &json!({ "ok": false, "error": { "message": e.message, "code": e.code } }),
        ),
        Ok(done) => {
            // `reloadSlotReady`'s result: `{ ok, action, runtime? }`.
            let mut reload = Map::new();
            reload.insert("ok".into(), json!(true));
            reload.insert(
                "action".into(),
                done.extra
                    .get("action")
                    .map(to_serde)
                    .unwrap_or(Value::Null),
            );
            if let Some(rt) = done.extra.get("runtime") {
                reload.insert("runtime".into(), to_serde(rt));
            }
            let reload = Value::Object(reload);
            json(
                StatusCode::OK,
                &json!({ "ok": true, "data": { "id": id, "reload": reload } }),
            )
        }
    }
}

fn diagnosis_has_checks(v: Option<&JsValue>) -> bool {
    v.and_then(JsValue::as_object)
        .and_then(|d| d.get("checks"))
        .and_then(JsValue::as_array)
        .is_some()
}

fn ensure_diagnosis_checks(r: &mut JsObject) {
    if diagnosis_has_checks(r.get("diagnosis")) {
        return;
    }
    let fallback_ok = r
        .get("diagnosis")
        .and_then(JsValue::as_object)
        .and_then(|d| d.get("ok"))
        .and_then(|v| match v {
            JsValue::Bool(b) => Some(*b),
            _ => None,
        })
        .or_else(|| match r.get("diagnosis_ok") {
            Some(JsValue::Bool(b)) => Some(*b),
            _ => None,
        })
        .or_else(|| match r.get("ok") {
            Some(JsValue::Bool(b)) => Some(*b),
            _ => None,
        })
        .unwrap_or(false);
    let mut diag = r
        .get("diagnosis")
        .and_then(JsValue::as_object)
        .cloned()
        .unwrap_or_default();
    if diag.get("vm_id").is_none()
        && let Some(vm_id) = r.get("vm_id").cloned()
    {
        diag.set("vm_id", vm_id);
    }
    if diag.get("ok").is_none() {
        diag.set("ok", fallback_ok);
    }
    if diag.get("first_failure").is_none() {
        diag.set("first_failure", JsValue::Null);
    }
    diag.set("checks", JsValue::Array(Vec::new()));
    r.set("diagnosis", diag);
}

/// `POST /api/panel/vms/:id/recover` (panel-routes.mjs:9738-9779): the recovery report.
pub async fn recover(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    let Some((svc, lc)) = lifecycle_of(&state) else {
        return if service(&state).is_none() {
            unavailable()
        } else {
            no_lifecycle()
        };
    };
    let id = seg4(&meta.path);
    let internal = auth.identity().role == PanelRole::Admin;
    match lc.execute(&id, SlotCmd::Recover { internal }).await {
        Err(e) => step_fail(&e),
        Ok(done) => {
            // Node's report `{ vm_id, ok, duration_ms, steps, diagnosis }` (vm2-slot also carries
            // `diagnosis_ok`, an internal field). `SlotRuntime::diagnose` may carry only a summary
            // `{ ok }` in `raw`; enrich with `SlotOpsRuntime::diagnose` so `/recover` returns the
            // same full `checks` list as `GET /vms/:id/diagnose`.
            let mut r = done.extra.clone();
            if !diagnosis_has_checks(r.get("diagnosis")) {
                if let Some(ops) = svc.ops_runtime.as_ref() {
                    let vm = match done.vm.as_ref().map(obj_value) {
                        Some(v) => Some(v),
                        None => svc.data.record(&id).await,
                    };
                    if let Some(vm) = vm {
                        let full = ops.diagnose(&vm, internal).await;
                        if full.get("checks").is_some_and(Value::is_array) {
                            let report_ok = r.get("ok") == Some(&JsValue::Bool(true));
                            let diag_ok = full.get("ok") == Some(&Value::Bool(true));
                            r.set("ok", report_ok && diag_ok);
                            r.set("diagnosis", from_serde(&full));
                        }
                    }
                }
                ensure_diagnosis_checks(&mut r);
            }
            r.remove("diagnosis_ok");
            let mut o = JsObject::new();
            for k in ["vm_id", "ok", "duration_ms", "steps", "diagnosis"] {
                if let Some(v) = r.get(k) {
                    o.set(k, v.clone());
                }
            }
            json(
                StatusCode::OK,
                &json!({ "ok": true, "data": obj_value(&o) }),
            )
        }
    }
}

/// `DELETE /api/panel/vms/:id` (panel-routes.mjs:7492-7600).
pub async fn delete(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    let Some((_svc, lc)) = lifecycle_of(&state) else {
        return if service(&state).is_none() {
            unavailable()
        } else {
            no_lifecycle()
        };
    };
    let id = seg4(&meta.path);
    if !crate::app::is_valid_vm_id(&id) {
        return message_fail(400, "invalid vm id");
    }
    // denyIfUserCannotDeleteVm: only admins delete (super/user reached here through the ACL).
    if auth.identity().role != PanelRole::Admin {
        return json(
            StatusCode::FORBIDDEN,
            &crate::response::make_error_body(
                "permission_error",
                "forbidden",
                crate::acl::MSG_FORBIDDEN_DEFAULT,
            ),
        );
    }
    let force = super::list::query_param(&meta.search, "force").as_deref() == Some("1");
    match lc
        .execute(
            &id,
            SlotCmd::Delete {
                force,
                actor: actor_of(&auth),
            },
        )
        .await
    {
        Err(e) if e.status == 404 => message_fail(404, "vm not found"),
        Err(e) if e.code == "active_vm" => {
            message_fail(409, "cannot delete active VM, switch active first")
        }
        Err(e) if e.code == "invalid_vm_id" => message_fail(400, "invalid vm id"),
        Err(e) => step_fail(&e),
        Ok(done) => {
            let mut data = Map::new();
            data.insert("deleted".into(), json!(id));
            if done.extra.get("reclaim_pending") == Some(&JsValue::Bool(true)) {
                data.insert("reclaim_pending".into(), json!(true));
            }
            // vm2d extras (24 h recycle bin, plan §6.1 U3; DIFFERENCES P6-03).
            if let Some(t) = done.extra.get("trash_entry") {
                data.insert("trash_entry".into(), to_serde(t));
            }
            if let Some(t) = done.extra.get("trash_expires_at_ms") {
                data.insert("trash_expires_at_ms".into(), to_serde(t));
            }
            if let Some(err) = done
                .extra
                .get("active_pointer_error")
                .filter(|v| v.truthy())
            {
                let raw = err.to_js_string();
                tracing::warn!(vm_id = %id, error = %raw, "[slot-delete] failed to clear active.json pointer");
                let sanitized = raw
                    .split(':')
                    .next()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("active_pointer_clear_failed");
                data.insert("active_pointer_error".into(), json!(sanitized));
            }
            json(
                StatusCode::OK,
                &json!({ "ok": true, "data": Value::Object(data) }),
            )
        }
    }
}

/// `POST /api/panel/vms/:id/reset` (panel-routes.mjs:7601-7730).
pub async fn reset(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let Some((svc, lc)) = lifecycle_of(&state) else {
        return if service(&state).is_none() {
            unavailable()
        } else {
            no_lifecycle()
        };
    };
    let id = seg4(&meta.path);
    let body = read_json_body_or_empty(body, 32 * 1024).await;
    let mode = if body.get("mode").and_then(Value::as_str) == Some("keep") {
        ResetMode::Keep
    } else {
        ResetMode::Traits
    };
    let mode_s = if mode == ResetMode::Keep {
        "keep"
    } else {
        "traits"
    };
    let now = (svc.clock)() as f64;
    match lc
        .execute(
            &id,
            SlotCmd::Reset {
                mode,
                actor: actor_of(&auth),
            },
        )
        .await
    {
        Err(e) if e.status == 404 => message_fail(404, "vm not found"),
        Err(e) => {
            // Rebuild failures after a destroy carry the slot view and the destroy action.
            let vm = lc.deps.store.read(&id).ok().flatten();
            let mut err = Map::new();
            if e.code == "proxy_required" || e.code == "proxy_unavailable" {
                err.insert("code".into(), json!(e.code));
                err.insert("message".into(), json!(e.message));
            } else {
                err.insert("message".into(), json!(e.message));
                err.insert("code".into(), json!(e.code));
            }
            let mut out = Map::new();
            out.insert("ok".into(), json!(false));
            out.insert("error".into(), Value::Object(err));
            if let Some(destroyed) = lc.take_reset_failure(&id) {
                if let Some(v) = vm {
                    let routing = svc.data.routing();
                    out.insert(
                        "vm".into(),
                        summarize_vm_with_routing(&obj_value(&v), now, routing.as_ref()),
                    );
                }
                out.insert("destroyed".into(), json!(destroyed));
            }
            json(status(e.status), &Value::Object(out))
        }
        Ok(done) => {
            let vm = done.vm.as_ref().map(obj_value).unwrap_or(Value::Null);
            let routing = svc.data.routing();
            let mut data = Map::new();
            data.insert(
                "vm".into(),
                summarize_vm_with_routing(&vm, now, routing.as_ref()),
            );
            data.insert(
                "destroyed".into(),
                done.extra
                    .get("destroyed")
                    .map(to_serde)
                    .unwrap_or(Value::Null),
            );
            data.insert("recreated".into(), json!(true));
            data.insert("mode".into(), json!(mode_s));
            let key = if done.status == 200
                && done.extra.get("start_failed") == Some(&JsValue::Bool(true))
            {
                "runtime"
            } else {
                "boot"
            };
            data.insert(
                key.into(),
                done.extra
                    .get("boot")
                    .map(to_serde)
                    .unwrap_or_else(|| json!({ "ok": true })),
            );
            json(
                StatusCode::OK,
                &json!({ "ok": true, "data": Value::Object(data) }),
            )
        }
    }
}

/// `publicAllocatedProxy(proxyPool, bound, ...)` fallback shape (no pool row lookup): never
/// carries SOCKS credentials.
pub(crate) fn public_allocated_proxy(record: Option<&Value>, row: Option<&Value>) -> Value {
    let Some(rec) = record.filter(|b| truthy(Some(b))) else {
        return Value::Null;
    };
    // `bound` = the pool row (`{ ...row, enabled, status }`) when known, else the record's exit.
    let merged = match row {
        Some(Value::Object(r)) => {
            let mut m = super::js::clone_obj(Some(rec));
            for (k, v) in r {
                m.insert(k.clone(), v.clone());
            }
            Value::Object(m)
        }
        _ => rec.clone(),
    };
    let b = &merged;
    let g = |k: &str| super::js::at(Some(b), k);
    let local = g("kind").and_then(Value::as_str) == Some("local")
        || g("scheme").and_then(Value::as_str) == Some("local");
    let mut m = Map::new();
    m.insert("id".into(), or_null(&[g("id")]));
    m.insert("host".into(), or_null(&[g("host")]));
    m.insert("port".into(), super::js::coalesce_null(&[g("port")]));
    m.insert(
        "has_auth".into(),
        json!(truthy(g("username")) || truthy(g("password")) || truthy(g("has_auth"))),
    );
    m.insert("status".into(), super::js::coalesce_null(&[g("status")]));
    m.insert("enabled".into(), super::js::coalesce_null(&[g("enabled")]));
    m.insert(
        "scheme".into(),
        super::js::or(&[g("scheme")])
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(json!(if local { "local" } else { "socks5" })),
    );
    m.insert(
        "kind".into(),
        super::js::or(&[g("kind"), g("scheme")])
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(json!("socks5")),
    );
    Value::Object(m)
}

/// Cast an incoming JSON body to the lifecycle layer's JS object (PATCH).
pub fn js_body(v: &Value) -> JsObject {
    match v {
        Value::Object(m) => obj_from_serde(m),
        _ => match from_serde(v) {
            JsValue::Object(o) => o,
            _ => JsObject::new(),
        },
    }
}

#[cfg(test)]
mod routing_summary_tests {
    use super::*;
    use crate::handlers::slots::list::SlotDataSource;
    use crate::handlers::slots::view::ListInputs;
    use async_trait::async_trait;

    struct RoutingSlotData {
        routing: Value,
    }

    #[async_trait]
    impl SlotDataSource for RoutingSlotData {
        async fn records(&self) -> Vec<Value> {
            Vec::new()
        }
        async fn inputs(&self, _records: &[Value], _bypass: bool) -> ListInputs {
            ListInputs::default()
        }
        fn routing(&self) -> Option<Value> {
            Some(self.routing.clone())
        }
    }

    #[test]
    fn summarize_codex_slot_with_data_source_routing_propagates_quota() {
        let data = RoutingSlotData {
            routing: json!({
                "codex": {
                    "quota": {
                        "max_sessions": 9,
                        "max_concurrency": 4,
                    }
                }
            }),
        };
        let vm = json!({
            "id": "vm-cx-quota",
            "platform": "openai",
            "codex_kernel": true,
            "runtime": { "type": "host" },
        });
        let without_routing = summarize_vm_with_routing(&vm, 1_700_000_000_000.0, None);
        let routing = data.routing();
        let with_routing = summarize_vm_with_routing(&vm, 1_700_000_000_000.0, routing.as_ref());

        assert_ne!(without_routing["max_sessions"], json!(9));
        assert_eq!(with_routing["max_sessions"], json!(9));
        assert_eq!(
            with_routing["scheduling_inherited"]["max_sessions"],
            json!(9)
        );
        assert_eq!(with_routing["quota_policy"]["max_sessions"], json!(9));
    }
}

#[cfg(test)]
mod recover_diagnosis_tests {
    use super::*;
    use crate::auth::{AuthContext, AuthKind};
    use crate::config::{Env, PanelConfig};
    use crate::handlers::slots::list::{SlotDataSource, SlotsService};
    use crate::handlers::slots::ops::{Answer, OpsError, SlotOpsRuntime};
    use crate::handlers::slots::view::ListInputs;
    use crate::state::PanelStateBuilder;
    use crate::store::{MemorySessions, MemorySettings, MemoryUsers};
    use async_trait::async_trait;
    use axum::body::to_bytes;
    use std::path::Path;
    use std::sync::Mutex;
    use vm2_slot::env::SlotEnv;
    use vm2_slot::exit_control::{BootKind, ControlError, ExitAudit};
    use vm2_slot::lifecycle::remove::IdentitySource;
    use vm2_slot::lifecycle::{
        Boot, BoxFut, CredentialPort, Deps, Destroy, Diagnosis, ExitPort, Halt,
        LifecycleSink as SlotLifecycleSink, PanelPort, Reloaded, SchedulerPort, SlotLifecycle,
        SlotRuntime, StartOpts, VmPgMirror, WatchdogPort,
    };
    use vm2_slot::trash::SlotTrash;
    use vm2_slot::util::SystemClock;
    use vm2_slot::vm_file::VmStore;
    use vm2_store::repos::credential_lifecycles::LifecycleScope;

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

    struct SummaryOnlyRt {
        raw: JsValue,
    }

    impl SlotRuntime for SummaryOnlyRt {
        fn start_ready<'a>(&'a self, _vm: &'a JsObject, _opts: StartOpts) -> BoxFut<'a, Boot> {
            Box::pin(async {
                Boot {
                    ok: true,
                    ..Boot::default()
                }
            })
        }
        fn stop<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Halt> {
            Box::pin(async {
                Halt {
                    ok: true,
                    action: "stopped".into(),
                    ..Halt::default()
                }
            })
        }
        fn reload<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Reloaded> {
            Box::pin(async { Reloaded::default() })
        }
        fn destroy<'a>(&'a self, _vm: &'a JsObject, _reclaim: bool) -> BoxFut<'a, Destroy> {
            Box::pin(async { Destroy::default() })
        }
        fn diagnose<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Diagnosis> {
            let raw = self.raw.clone();
            Box::pin(async move {
                Diagnosis {
                    ok: true,
                    checks: vec![("kernel".into(), "ok".into(), None)],
                    raw,
                }
            })
        }
        fn seed_fresh_home<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Result<(), StepError>> {
            Box::pin(async { Ok(()) })
        }
        fn check_crag_license(&self, _vm: &JsObject) -> Result<(), StepError> {
            Ok(())
        }
        fn fill_timezone<'a>(&'a self, _vm_id: &'a str) -> BoxFut<'a, ()> {
            Box::pin(async {})
        }
        fn wait_drained<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Result<(), StepError>> {
            Box::pin(async { Ok(()) })
        }
    }

    struct StubExit;
    impl ExitPort for StubExit {
        fn boot(
            &self,
            _vm_id: &str,
            _kind: BootKind,
            _owner: Option<&str>,
        ) -> Result<Option<ExitAudit>, ControlError> {
            Ok(None)
        }
        fn create_exit(
            &self,
            _vm_id: &str,
            _owner: Option<&str>,
        ) -> Result<Option<ExitAudit>, ControlError> {
            Ok(None)
        }
        fn slot_deleted(&self, _vm_id: &str) {}
        fn release_create(&self, _vm_id: &str) {}
    }

    struct StubMirror;
    impl VmPgMirror for StubMirror {
        fn upsert<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
        fn delete<'a>(&'a self, _vm_id: &'a str) -> BoxFut<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
    }

    struct StubEvents;
    impl SlotLifecycleSink for StubEvents {
        fn record_event(&self, _event: JsObject) {}
        fn credential_state_change(&self, _event: JsObject) {}
        fn credential_ended(&self, _event: JsObject) {}
    }

    struct StubSched;
    impl SchedulerPort for StubSched {
        fn unrest_codex(&self, _id: &str, _original: &JsObject) -> bool {
            true
        }
        fn unrest_node(&self, _node_key: &str) {}
        fn notify_capacity(&self, _key: &str) {}
        fn delete_sticky(&self, _node_type: &str, _node_id: &str) {}
        fn mark_slot_inactive(&self, _vm_id: &str, _provider: &str) {}
        fn reset_session_state(
            &self,
            _vm_id: &str,
            _account_id: Option<&str>,
            _epoch: Option<f64>,
        ) {
        }
    }

    struct StubWd;
    impl WatchdogPort for StubWd {
        fn hold(&self, _vm_id: &str, _tag: &str) {}
        fn release(&self, _vm_id: &str, _tag: &str) {}
        fn reset(&self, _vm_id: &str) -> bool {
            false
        }
        fn release_install_hold(&self, _vm_id: &str) {}
    }

    struct StubCred;
    impl CredentialPort for StubCred {
        fn has_schedulable_credential(&self, _vm: &JsObject) -> bool {
            true
        }
        fn invalidate_live_cache(&self) {}
    }

    struct StubPanel;
    impl PanelPort for StubPanel {
        fn supplier_tag_remove(&self, _vm_id: &str) {}
        fn test_schedule_remove(&self, _vm_id: &str) {}
        fn active_cleared(&self) {}
    }

    struct StubIdentity;
    impl IdentitySource for StubIdentity {
        fn computer_pack(&self, _prev: &JsObject) -> Result<JsObject, StepError> {
            Ok(JsObject::new())
        }
        fn regenerate_machine(&self, _machine: Option<&JsObject>) -> JsObject {
            JsObject::new()
        }
        fn project_profile(&self, _p: &JsObject, fp: &JsObject) -> JsObject {
            fp.clone()
        }
        fn rotate_machine_profile(
            &self,
            _prev: &JsObject,
            _nonce: &str,
            _tz: &JsValue,
            _loc: Option<&JsValue>,
        ) -> JsObject {
            JsObject::new()
        }
        fn nonce_hex(&self) -> String {
            "0123456789abcdef".into()
        }
    }

    struct StubOps {
        diagnosis: Value,
        calls: Mutex<Vec<(String, bool)>>,
    }

    #[async_trait]
    impl SlotOpsRuntime for StubOps {
        fn routing(&self) -> Value {
            json!({})
        }
        fn afo_view(&self) -> Value {
            json!({})
        }
        fn afo_config(&self) -> Value {
            json!({})
        }
        fn afo_update(&self, _body: &Value) -> Result<Value, OpsError> {
            unreachable!()
        }
        fn supplier_tags(&self, _kind: &str) -> Vec<(String, Value)> {
            Vec::new()
        }
        async fn gemini_envs(&self) -> Vec<Value> {
            Vec::new()
        }
        fn supplier_apply(
            &self,
            _vm_id: &str,
            _body: &Value,
            _fallback_owner: Option<&str>,
            _default_source: &str,
        ) -> Result<Option<Value>, OpsError> {
            unreachable!()
        }
        fn supplier_tag(&self, _vm_id: &str) -> Option<Value> {
            None
        }
        fn user_exists(&self, _id: &str) -> bool {
            false
        }
        fn success_count_since(&self, _vm_id: &str, _since: Option<&str>) -> f64 {
            0.0
        }
        fn set_max_rpm_for_vm(&self, _vm_id: &str, _rpm: f64) {}
        fn scheduler_config_changed(&self, _reason: &str) {}
        fn account_limits(&self, _vm: &Value, _concurrency: bool, _rpm: bool) {}
        fn test_schedule_get(&self, _vm_id: &str) -> Value {
            Value::Null
        }
        fn test_schedule_save(&self, _vm_id: &str, _body: &Value) -> Result<Value, OpsError> {
            unreachable!()
        }
        fn test_schedule_remove(&self, _vm_id: &str) {}
        fn test_schedule_default(&self) -> Value {
            Value::Null
        }
        fn test_schedule_save_default(&self, _schedule: &Value) -> Result<Value, OpsError> {
            unreachable!()
        }
        fn test_schedule_clear_default(&self) {}
        fn test_schedule_sync(&self, _body: &Value) -> Result<Value, OpsError> {
            Ok(json!({}))
        }
        async fn lifecycle_slots(&self, _owner: &str) -> Option<(Vec<String>, Vec<String>)> {
            None
        }
        async fn lifecycles(
            &self,
            _filters: &Value,
            _scope: &LifecycleScope,
            _with_summary: bool,
        ) -> Option<Value> {
            None
        }
        fn usage_history(&self) -> Option<Value> {
            None
        }
        async fn lifecycle_events(
            &self,
            _filters: &Value,
            _scope: &LifecycleScope,
        ) -> Option<Value> {
            None
        }
        fn health(
            &self,
            _vm_id: &str,
            _now: i64,
            _slots: u32,
            _slot_min: u32,
            _since: &str,
        ) -> Option<(Value, Value)> {
            None
        }
        async fn diagnose(&self, vm: &Value, internal: bool) -> Value {
            let status = vm
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            self.calls.lock().unwrap().push((status, internal));
            self.diagnosis.clone()
        }
        async fn exit_probe(&self, _vm: &Value) -> Value {
            json!({})
        }
        async fn credentials_sync(&self, _vm: &Value) -> Result<(), Answer> {
            Ok(())
        }
        async fn collect_identity(&self, _vm: &Value) -> Value {
            json!({})
        }
        async fn usage_query(&self, _vm: Option<&Value>, _force_reconcile: bool) -> Answer {
            Answer::ok(json!({}))
        }
        async fn probe_one(&self, _vm_id: &str) -> Answer {
            Answer::ok(json!({}))
        }
        async fn probe_all(&self, _hop: &Value, _force: &Value) -> Value {
            json!({})
        }
        async fn claude_reset_query(&self, _vm_id: &str) -> Answer {
            Answer::ok(json!({}))
        }
        async fn claude_reset_redeem(
            &self,
            _vm_id: &str,
            _idempotency_key: Option<&str>,
            _card: &Value,
        ) -> Answer {
            Answer::ok(json!({}))
        }
        async fn test_models(&self, _vm_id: &str, _platform: &str, _refresh: bool) -> Value {
            json!({})
        }
        fn health_monitor_config(&self) -> Option<Value> {
            None
        }
        fn health_monitor_snapshot(&self) -> Option<Value> {
            None
        }
        fn health_monitor_snapshots(&self) -> Option<Value> {
            None
        }
        async fn health_monitor_run(&self, _platform: &str, _model: Option<&str>) -> Value {
            json!({})
        }
        async fn platform_catalog(&self) -> Value {
            json!({})
        }
        fn usage_monitor_config(&self) -> Option<Value> {
            None
        }
        fn usage_monitor_snapshot(&self) -> Option<Value> {
            None
        }
        async fn usage_monitor_run(&self) -> Value {
            json!({})
        }
        fn inventory(&self) -> (Option<Value>, bool, Value) {
            (None, false, Value::Null)
        }
        fn inventory_start(&self) {}
        async fn reconcile_fingerprint(&self, _vm_id: &str) -> Value {
            json!({})
        }
        async fn create_options(&self) -> Value {
            json!({})
        }
        async fn test_chat(&self, _vm_id: &str, _args: &Value) -> Value {
            json!({})
        }
        async fn count_tokens(&self, _vm_id: &str, _body: &Value, _timeout_ms: f64) -> Value {
            json!({})
        }
        async fn desktop_status(&self, _vm: &Value) -> Result<Value, String> {
            Ok(json!({}))
        }
        async fn desktop_set(&self, _vm_id: &str, _enabled: bool) -> Value {
            json!({})
        }
    }

    fn make_lifecycle(dir: &Path, raw: JsValue) -> Arc<SlotLifecycle> {
        let root_str = dir.to_string_lossy().to_string();
        let clock = Arc::new(SystemClock);
        let store = Arc::new(VmStore::new(root_str.clone(), clock.clone()));
        let trash = Arc::new(SlotTrash::new(root_str.clone(), clock.clone()));
        SlotLifecycle::new(Deps {
            project_root: root_str,
            store,
            trash,
            runtime: Arc::new(SummaryOnlyRt { raw }),
            exit: Arc::new(StubExit),
            mirror: Arc::new(StubMirror),
            events: Arc::new(StubEvents),
            scheduler: Arc::new(StubSched),
            watchdog: Arc::new(StubWd),
            credentials: Arc::new(StubCred),
            panel: Arc::new(StubPanel),
            identity: Arc::new(StubIdentity),
            clock,
            env: SlotEnv::empty(),
            recover_settle_ms: 0,
            cluster: None,
        })
    }

    fn make_state(svc: SlotsService) -> PanelState {
        PanelStateBuilder::new(
            PanelConfig::from_env(Env::from_pairs([
                ("VM2API_API_KEY", "test-master-key"),
                ("VM2API_ADMIN_USER", "admin"),
                ("VM2API_ADMIN_PASSWORD", "test-admin-pass"),
            ])),
            Arc::new(MemorySettings::new()),
            Arc::new(MemoryUsers::new()),
            Arc::new(MemorySessions::new()),
        )
        .slots(Arc::new(svc))
        .build()
    }

    async fn call_recover(state: PanelState, vm_id: &str, auth: AuthContext) -> Value {
        let path = format!("/api/panel/vms/{vm_id}/recover");
        let meta = RequestMeta {
            method: "POST".into(),
            raw_url: path.clone(),
            path,
            search: String::new(),
            headers: crate::node_headers::NodeHeaders::default(),
            remote_addr: None,
            encrypted: false,
        };
        let resp = recover(State(state), Extension(meta), Extension(auth)).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn recover_enriches_summary_only_runtime_diagnosis_with_ops_checks() {
        let dir = std::env::temp_dir().join(format!(
            "vm2-panel-recover-enrich-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("vms")).unwrap();
        std::fs::write(
            dir.join("vms/vm-01.json"),
            r#"{"id":"vm-01","status":"running","platform":"openai","codex_kernel":true,"runtime":{"type":"host"}}"#,
        )
        .unwrap();

        let ops = Arc::new(StubOps {
            diagnosis: json!({
                "vm_id": "vm-01",
                "checked_at": "2026-12-23T00:00:00.000Z",
                "ok": true,
                "engine": "codex",
                "placement": "local",
                "first_failure": null,
                "checks": [
                    {
                        "id": "record",
                        "label": "槽位状态",
                        "status": "ok",
                        "code": null,
                        "message": "记录为运行中"
                    },
                    {
                        "id": "kernel",
                        "label": "内核",
                        "status": "ok",
                        "code": null,
                        "message": "内核在线"
                    }
                ]
            }),
            calls: Mutex::new(Vec::new()),
        });
        let svc = SlotsService::new(Arc::new(EmptySlotData), Arc::new(|| 1_700_000_000_000))
            .with_lifecycle(make_lifecycle(&dir, from_serde(&json!({ "ok": true }))))
            .with_ops_runtime(ops.clone());
        let state = make_state(svc);

        let admin_body = call_recover(state.clone(), "vm-01", AuthContext::master()).await;
        assert_eq!(admin_body["ok"], json!(true));
        assert_eq!(admin_body["data"]["ok"], json!(true));
        assert_eq!(
            admin_body["data"]["diagnosis"]["checks"]
                .as_array()
                .map(Vec::len),
            Some(2)
        );
        assert_eq!(
            admin_body["data"]["diagnosis"]["checks"][1]["id"],
            json!("kernel")
        );

        let user_auth = AuthContext {
            scope: None,
            kind: AuthKind::Session,
            user: Some("u1".into()),
            role: Some("user".into()),
            user_id: Some("u1".into()),
            vm_create_quota: None,
            buyer_owner: None,
            token: "tok".into(),
        };
        let _ = call_recover(state, "vm-01", user_auth).await;
        let calls = ops.calls.lock().unwrap().clone();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            calls,
            vec![("running".into(), true), ("running".into(), false)]
        );
    }

    #[tokio::test]
    async fn recover_propagates_failing_ops_diagnosis_and_normalizes_unwired_fallback() {
        let dir = std::env::temp_dir().join(format!(
            "vm2-panel-recover-fallback-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("vms")).unwrap();
        std::fs::write(
            dir.join("vms/vm-02.json"),
            r#"{"id":"vm-02","status":"running","platform":"openai","codex_kernel":true,"runtime":{"type":"host"}}"#,
        )
        .unwrap();

        let failing_ops = Arc::new(StubOps {
            diagnosis: json!({
                "vm_id": "vm-02",
                "checked_at": "2026-12-23T00:00:00.000Z",
                "ok": false,
                "engine": "codex",
                "placement": "local",
                "first_failure": "credential",
                "checks": [
                    {
                        "id": "credential",
                        "label": "凭证",
                        "status": "error",
                        "code": "no_credential",
                        "message": "未导入可用凭证；请登录 / 导入凭证"
                    }
                ]
            }),
            calls: Mutex::new(Vec::new()),
        });
        let failing_state = make_state(
            SlotsService::new(Arc::new(EmptySlotData), Arc::new(|| 1_700_000_000_000))
                .with_lifecycle(make_lifecycle(&dir, from_serde(&json!({ "ok": true }))))
                .with_ops_runtime(failing_ops),
        );
        let failed = call_recover(failing_state, "vm-02", AuthContext::master()).await;
        assert_eq!(failed["data"]["ok"], json!(false));
        assert_eq!(failed["data"]["diagnosis"]["ok"], json!(false));
        assert_eq!(
            failed["data"]["diagnosis"]["first_failure"],
            json!("credential")
        );
        assert_eq!(
            failed["data"]["diagnosis"]["checks"][0]["code"],
            json!("no_credential")
        );

        let unwired_state = make_state(
            SlotsService::new(Arc::new(EmptySlotData), Arc::new(|| 1_700_000_000_000))
                .with_lifecycle(make_lifecycle(&dir, from_serde(&json!({ "ok": true })))),
        );
        let unwired = call_recover(unwired_state, "vm-02", AuthContext::master()).await;
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(unwired["data"]["diagnosis"]["checks"], json!([]));
        assert_eq!(unwired["data"]["diagnosis"]["ok"], json!(true));
    }
}
