//! `POST /api/panel/vms/create` (panel-routes.mjs:8870-9627) over vm2-slot's S6b create
//! (`SlotLifecycle::create` + a [`RecordFactory`]). The panel keeps the route-level parts: the
//! tenant create quota, the admin supplier-tag check and write, the id request, and the response
//! (`publicVmBootView` + slot code / kernel / dataplane / owner + supplier, `allocated_proxy`,
//! `start_error`, `proxy_error`). Record assembly, id allocation, exit, seed and start are vm2-slot's.

use super::js::truthy;
use super::lifecycle::{
    attach_supplier, no_lifecycle, public_allocated_proxy, public_vm_boot_view,
};
use super::list::{service, unavailable};
use super::summary::{normalize_owner, summarize_vm_with_routing};
use crate::acl::PanelRole;
use crate::auth::AuthContext;
use crate::body::read_json_body;
use crate::handlers::RequestMeta;
use crate::response::json;
use crate::state::PanelState;
use async_trait::async_trait;
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use http::StatusCode;
use serde_json::{Value, json};
use std::sync::Arc;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::{from_serde, to_serde};
use vm2_slot::lifecycle::create::{Caller, CreateSpec, RecordFactory};

/// The vm2d side of a create.
#[async_trait]
pub trait SlotCreateRuntime: Send + Sync {
    /// The record factory for this request (vm2-slot `BodyFactory` over the vm2d `CreateEnv`, with
    /// the routing config and the AFO defaults resolved).
    async fn factory(&self, body: &JsObject, caller: Caller) -> Box<dyn RecordFactory + '_>;
    /// Ids a new slot must not take: account rows of deleted slots (`accountQuota.snapshot()`).
    fn historic_ids(&self) -> Vec<String>;
    async fn codex_id_in_use(&self, id: &str) -> Result<bool, String>;
    /// `panelUsers.getById(id).vm_create_quota` (`None` = no such user).
    fn user_vm_create_quota(&self, id: &str) -> Option<f64>;
    /// `afoBackendModeStore.getConfig().enabled`.
    fn afo_enabled(&self) -> bool;
    /// `parseSupplierTagInput(body, ...)` validation → `Err((status, code, message))`.
    fn check_supplier(
        &self,
        body: &Value,
        owner: Option<&str>,
    ) -> Result<(), (u16, String, String)>;
    /// `supplierTagStore.applyFromBody('vm', id, body, ...)` → the stored tag.
    fn apply_supplier(&self, vm_id: &str, body: &Value, owner: Option<&str>) -> Option<Value>;
    /// The pool row bound to the new slot's exit (`publicAllocatedProxy` input), if any.
    fn exit_row(&self, vm_id: &str, proxy_id: &str) -> Option<Value>;
}

fn err(status: u16, body: Value) -> Response {
    json(
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        &body,
    )
}

/// `clampVmCreateQuota(value, 0)`.
fn clamp_quota(v: Option<f64>) -> f64 {
    match v {
        Some(n) if n.is_finite() => n.trunc().clamp(0.0, 1000.0),
        _ => 0.0,
    }
}

/// `POST /api/panel/vms/create`.
pub async fn create(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
    token: Option<Extension<crate::IntegrationTokenId>>,
    body: Body,
) -> Response {
    let Some(svc) = service(&state) else {
        return unavailable();
    };
    let Some(lc) = svc.lifecycle.clone() else {
        return no_lifecycle();
    };
    let Some(rt) = svc.create_runtime.clone() else {
        return err(
            503,
            json!({ "ok": false, "error": { "code": "slot_create_unavailable", "message": "slot create runtime not configured" } }),
        );
    };
    let body = match read_json_body(body, 32 * 1024).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let ident = auth.identity();
    let role = ident.role;
    let user_id = normalize_owner(
        auth.user_id
            .as_ref()
            .map(|s| Value::String(s.clone()))
            .as_ref(),
    );
    if role == PanelRole::User {
        let records = svc.data.records().await;
        let used = records
            .iter()
            .filter(|v| {
                user_id.is_some()
                    && normalize_owner(v.get("owner_user_id")) == user_id
                    && super::summary::vm_origin_of(v) == "user_created"
            })
            .count() as f64;
        let quota = clamp_quota(user_id.as_deref().and_then(|u| rt.user_vm_create_quota(u)));
        if user_id.is_none() || quota <= 0.0 || used >= quota {
            return err(
                403,
                json!({ "ok": false, "error": { "code": "vm_create_quota_exceeded", "message": "自建虚拟机数量已达上限" } }),
            );
        }
    }
    let body_owner = normalize_owner(body.get("owner_user_id"));
    if role == PanelRole::Admin {
        if let Err((s, c, m)) = rt.check_supplier(&body, body_owner.as_deref()) {
            return err(
                s,
                json!({ "ok": false, "error": { "code": c, "message": m } }),
            );
        }
    }
    let js_body = match from_serde(&body) {
        JsValue::Object(o) => o,
        _ => JsObject::new(),
    };
    // createBindSubscription: master key, or a same-origin admin session.
    let bind = auth.is_master_kind()
        || (!auth.has_api_key_kind()
            && role == PanelRole::Admin
            && ident.user.as_deref().is_some_and(|u| !u.is_empty())
            && meta.same_origin_post(state.config.base_url.as_deref()));
    let caller = Caller {
        role: role.as_str().to_owned(),
        user_id: user_id.clone(),
        bind_subscription: bind,
        integration_token_id: token.map(|Extension(t)| t.0),
    };
    let spec = CreateSpec {
        requested_id: body
            .get("id")
            .filter(|v| truthy(Some(v)))
            .map(|v| super::js::string(Some(v))),
        historic_ids: rt.historic_ids(),
        ..CreateSpec::default()
    };
    if let Some(raw) = &spec.requested_id
        && vm2_slot::kind::is_codex_vm(&JsValue::Object(js_body.clone()))
    {
        let id = vm2_slot::lifecycle::create::sanitize_requested_id(raw);
        let occupied = match rt.codex_id_in_use(&id).await {
            Ok(found) => found || spec.historic_ids.contains(&id),
            Err(message) => return err(503, json!({"ok":false,"error":{"message":message}})),
        };
        if occupied {
            return err(409, json!({"ok":false,"error":{"message":"vm id exists"}}));
        }
    }
    let factory = rt.factory(&js_body, caller).await;
    let done = match lc.create(spec, factory.as_ref()).await {
        Ok(d) => d,
        Err(e) => {
            // Node answers these two with `{ message }` only.
            if matches!(e.code.as_str(), "invalid_id" | "vm_id_exists") {
                return err(
                    e.status,
                    json!({ "ok": false, "error": { "message": e.message } }),
                );
            }
            // These three carry Node's `type` (and `param` for the name), from the route's own bodies.
            let mut error = json!({ "code": e.code, "message": e.message });
            if matches!(
                e.code.as_str(),
                "invalid_runtime_type" | "invalid_name" | "invalid_machine"
            ) {
                error = json!({ "type": "invalid_request_error", "code": e.code, "message": e.message });
                if e.code == "invalid_name" {
                    error["param"] = json!("name");
                }
            }
            return err(e.status, json!({ "ok": false, "error": error }));
        }
    };
    drop(factory);
    let id = done
        .extra
        .get("id")
        .map(JsValue::to_js_string)
        .unwrap_or_default();
    let vm = done
        .vm
        .as_ref()
        .map(|o| to_serde(&JsValue::Object(o.clone())))
        .unwrap_or(Value::Null);
    let routing = svc.data.routing();
    let summary = summarize_vm_with_routing(&vm, (svc.clock)() as f64, routing.as_ref());
    let tag = if role == PanelRole::Admin {
        let owner = normalize_owner(vm.get("owner_user_id"));
        rt.apply_supplier(&id, &body, owner.as_deref())
    } else {
        None
    };
    let mut view = public_vm_boot_view(&summary);
    let g = |k: &str| summary.get(k).cloned().unwrap_or(Value::Null);
    let nullish = |v: Value| if v.is_null() { Value::Null } else { v };
    view["slot_code"] = nullish(g("slot_code"));
    view["slot_seq"] = nullish(g("slot_seq"));
    view["kernel"] = super::js::or_null(&[summary.get("kernel")]);
    view["dataplane"] = super::js::or_null(&[summary.get("dataplane")]);
    view["owner_user_id"] = nullish(g("owner_user_id"));
    // Host Codex create: the sanitized Linux computer profile (`savedComputerProfile`).
    if let Some(p) = done.extra.get("computer_profile").filter(|v| v.truthy()) {
        view["computer_profile"] = to_serde(p);
    }
    let row = vm
        .get("proxy")
        .and_then(|p| p.get("id"))
        .and_then(Value::as_str)
        .and_then(|pid| rt.exit_row(&id, pid));
    let allocated = match vm
        .get("proxy")
        .filter(|p| p.get("id").is_some_and(|i| truthy(Some(i))))
    {
        Some(p) => public_allocated_proxy(Some(p), row.as_ref()),
        None => Value::Null,
    };
    let mut data = json!({
        "vm": attach_supplier(view, tag.as_ref()),
        "allocated_proxy": allocated,
    });
    for k in ["start_error", "proxy_error", "computer_profile"] {
        if let Some(v) = done.extra.get(k).filter(|v| v.truthy()) {
            data[k] = to_serde(v);
        }
    }
    if let Some(v) = done
        .extra
        .get("active_pointer_error")
        .filter(|v| v.truthy())
    {
        let raw = v.to_js_string();
        tracing::warn!(vm_id = %id, error = %raw, "[slot-create] failed to persist active.json pointer");
        let sanitized = raw
            .split(':')
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("active_pointer_update_failed");
        data["active_pointer_error"] = json!(sanitized);
    }
    json(StatusCode::OK, &json!({ "ok": true, "data": data }))
}

/// Keep the shared pointer type nameable by vm2d.
pub type CreateRuntimeHandle = Arc<dyn SlotCreateRuntime>;
