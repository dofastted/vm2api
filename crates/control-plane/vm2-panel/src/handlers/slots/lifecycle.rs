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

/// `POST /api/panel/vms/:id/recover` (panel-routes.mjs:9738-9779): the recovery report.
pub async fn recover(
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
    let internal = auth.identity().role == PanelRole::Admin;
    match lc.execute(&id, SlotCmd::Recover { internal }).await {
        Err(e) => step_fail(&e),
        Ok(done) => {
            // Node's report `{ vm_id, ok, duration_ms, steps, diagnosis }` (vm2-slot also carries
            // `diagnosis_ok`, an internal field).
            let mut r = done.extra.clone();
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
    if let Some(bundle) = state.slot_lifecycle.as_ref() {
        let out = bundle
            .retirer
            .retire_now(
                &id,
                crate::slot_retire::RetireOptions {
                    actor: actor_of(&auth),
                    source: "delete".into(),
                    force,
                    skip_drain: force,
                    drain_timeout_sec: if force {
                        0
                    } else {
                        crate::slot_retire::DEFAULT_DRAIN_TIMEOUT_SEC
                    },
                },
            )
            .await;
        if !out.ok {
            return match out.code.as_deref() {
                Some("vm_not_found") => message_fail(404, "vm not found"),
                Some("active_vm") => {
                    message_fail(409, "cannot delete active VM, switch active first")
                }
                _ => json(
                    status(out.status),
                    &json!({
                        "ok": false,
                        "error": {
                            "code": out.code.unwrap_or_else(|| "retire_failed".into()),
                            "message": out.error.unwrap_or_else(|| "retire failed".into()),
                        }
                    }),
                ),
            };
        }
        let mut data = Map::new();
        data.insert("deleted".into(), json!(id));
        if !out.finished {
            data.insert("retiring".into(), json!(true));
            if let Some(r) = out.retire {
                data.insert("retire".into(), r);
            }
            return json(
                StatusCode::ACCEPTED,
                &json!({ "ok": true, "data": Value::Object(data) }),
            );
        }
        return json(
            StatusCode::OK,
            &json!({ "ok": true, "data": Value::Object(data) }),
        );
    }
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

    #[tokio::test]
    async fn p2_1_fallback_delete_http_handler_surfaces_sanitized_active_pointer_error() {
        use crate::auth::AuthKind;
        use crate::config::PanelConfig;
        use crate::handlers::slots::list::SlotsService;
        use crate::state::PanelStateBuilder;
        use crate::store::{MemorySessions, MemorySettings, MemoryUsers};
        use http_body_util::BodyExt;
        use vm2_slot::env::SlotEnv;
        use vm2_slot::exit_control::{BootKind, ControlError, ExitAudit};
        use vm2_slot::lifecycle::remove::IdentitySource;
        use vm2_slot::lifecycle::{
            Boot, BoxFut, CredentialPort, Deps, Destroy, Diagnosis, ExitPort, Halt, LifecycleSink,
            PanelPort, Reloaded, SchedulerPort, SlotLifecycle, SlotRuntime, StartOpts, StepError,
            VmPgMirror, WatchdogPort,
        };
        use vm2_slot::trash::SlotTrash;
        use vm2_slot::util::SystemClock;
        use vm2_slot::vm_file::VmStore;

        struct DestroyOkRt;
        impl SlotRuntime for DestroyOkRt {
            fn start_ready<'a>(&'a self, _vm: &'a JsObject, _opts: StartOpts) -> BoxFut<'a, Boot> {
                Box::pin(async { Boot::default() })
            }
            fn stop<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Halt> {
                Box::pin(async { Halt::default() })
            }
            fn reload<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Reloaded> {
                Box::pin(async { Reloaded::default() })
            }
            fn destroy<'a>(&'a self, _vm: &'a JsObject, _reclaim: bool) -> BoxFut<'a, Destroy> {
                Box::pin(async {
                    Destroy {
                        ok: true,
                        action: "removed".into(),
                        ..Destroy::default()
                    }
                })
            }
            fn diagnose<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Diagnosis> {
                Box::pin(async {
                    Diagnosis {
                        ok: true,
                        checks: Vec::new(),
                        raw: JsValue::Null,
                    }
                })
            }
            fn seed_fresh_home<'a>(
                &'a self,
                _vm: &'a JsObject,
            ) -> BoxFut<'a, Result<(), StepError>> {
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
        struct NoopExit;
        impl ExitPort for NoopExit {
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
        struct NoopMirror;
        impl VmPgMirror for NoopMirror {
            fn upsert<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Result<(), String>> {
                Box::pin(async { Ok(()) })
            }
            fn delete<'a>(&'a self, _vm_id: &'a str) -> BoxFut<'a, Result<(), String>> {
                Box::pin(async { Ok(()) })
            }
        }
        struct NoopEv;
        impl LifecycleSink for NoopEv {
            fn record_event(&self, _event: JsObject) {}
            fn credential_state_change(&self, _event: JsObject) {}
            fn credential_ended(&self, _event: JsObject) {}
        }
        struct NoopSched;
        impl SchedulerPort for NoopSched {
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
        struct NoopWd;
        impl WatchdogPort for NoopWd {
            fn hold(&self, _vm_id: &str, _tag: &str) {}
            fn release(&self, _vm_id: &str, _tag: &str) {}
            fn reset(&self, _vm_id: &str) -> bool {
                false
            }
            fn release_install_hold(&self, _vm_id: &str) {}
        }
        struct NoopCred;
        impl CredentialPort for NoopCred {
            fn has_schedulable_credential(&self, _vm: &JsObject) -> bool {
                false
            }
            fn invalidate_live_cache(&self) {}
        }
        struct NoopPanel;
        impl PanelPort for NoopPanel {
            fn supplier_tag_remove(&self, _vm_id: &str) {}
            fn test_schedule_remove(&self, _vm_id: &str) {}
            fn active_cleared(&self) {}
        }
        struct NoopId;
        impl IdentitySource for NoopId {
            fn ensure_codex_identity(
                &self,
                _id: &str,
                _vm: &JsObject,
                _explicit_geo: Option<&JsValue>,
                _proxy_geo: Option<&JsValue>,
                _proxy_ip: Option<&str>,
            ) -> Result<Option<JsObject>, StepError> {
                Ok(None)
            }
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

        let tmp = std::env::temp_dir().join(format!(
            "vm2-del-http-p21-{}-{}",
            std::process::id(),
            crate::jscompat_local::now_ms()
        ));
        let vms = tmp.join("vms");
        std::fs::create_dir_all(vms.join("vm-del-lockerr")).unwrap();
        std::fs::write(
            vms.join("vm-del-lockerr.json"),
            r#"{"id":"vm-del-lockerr","name":"del-test","status":"stopped"}"#,
        )
        .unwrap();
        std::fs::write(vms.join("active.json"), r#"{"active_vm":"vm-del-lockerr"}"#).unwrap();
        // Force `.active.json.lock` open failure by replacing it with a directory!
        std::fs::create_dir_all(vms.join(".active.json.lock")).unwrap();

        let root_str = tmp.to_string_lossy().to_string();
        let clock = Arc::new(SystemClock);
        let store = Arc::new(VmStore::new(root_str.clone(), clock.clone()));
        let trash = Arc::new(SlotTrash::new(root_str.clone(), clock.clone()));
        let lc = SlotLifecycle::new(Deps {
            project_root: root_str,
            store,
            trash,
            runtime: Arc::new(DestroyOkRt),
            exit: Arc::new(NoopExit),
            mirror: Arc::new(NoopMirror),
            events: Arc::new(NoopEv),
            scheduler: Arc::new(NoopSched),
            watchdog: Arc::new(NoopWd),
            credentials: Arc::new(NoopCred),
            panel: Arc::new(NoopPanel),
            identity: Arc::new(NoopId),
            clock,
            env: SlotEnv::empty(),
            recover_settle_ms: 0,
            cluster: None,
        });
        let mut svc = SlotsService::new(
            Arc::new(RoutingSlotData { routing: json!({}) }),
            Arc::new(crate::jscompat_local::now_ms),
        );
        svc.lifecycle = Some(lc);
        let state = PanelStateBuilder::new(
            PanelConfig::default(),
            Arc::new(MemorySettings::new()),
            Arc::new(MemoryUsers::new()),
            Arc::new(MemorySessions::new()),
        )
        .slots(Arc::new(svc))
        .build();

        let resp = delete(
            State(state),
            Extension(RequestMeta {
                method: "DELETE".into(),
                raw_url: "/api/panel/vms/vm-del-lockerr".into(),
                path: "/api/panel/vms/vm-del-lockerr".into(),
                search: String::new(),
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
                key_scope: None,
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let doc: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            doc["data"]["active_pointer_error"],
            json!("active_pointer_lock_open_failed"),
            "P2-1: fallback delete HTTP response must surface sanitized active_pointer_error: {doc}"
        );
        // `active.json` was NOT unlinked because lock acquisition failed!
        assert!(vms.join("active.json").is_file());

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
