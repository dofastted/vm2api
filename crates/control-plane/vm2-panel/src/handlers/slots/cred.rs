//! Credential read routes of a slot (file reads only; the credential write flows are not ported
//! here, see the route checklist):
//!
//! * `GET /vms/:id/oauth/credential` (panel-routes.mjs:10353) — the slot's credential as a sub2api
//!   account export (`oauthToSub2apiExport`), admin-only by RBAC (tenants are denied by the ACL).
//! * `GET /vms/:id/oauth/setup-token-session` (:10183, claude-setup-token.mjs:150) — the live
//!   official setup-token login, if one is running.

use super::js::truthy;
use super::list::{service, unavailable};
use crate::handlers::RequestMeta;
use crate::response::json;
use crate::state::PanelState;
use axum::Extension;
use axum::extract::State;
use axum::response::Response;
use http::StatusCode;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::{from_serde, to_serde};

fn seg4(p: &str) -> String {
    p.split('/').nth(4).unwrap_or("").to_owned()
}

fn project_root(state: &PanelState) -> Option<PathBuf> {
    let svc = service(state)?;
    let lc = svc.lifecycle.as_ref()?;
    Some(PathBuf::from(lc.deps.store.project_root()))
}

/// `readWorkerCredentialFile(homeDir)` (the panel's own slot directory).
fn read_cred(project: &Path, id: &str) -> Option<Value> {
    if !vm2_slot::vm_file::is_valid_vm_id(id) {
        return None;
    }
    let home = project.join("vms").join(id).join("cli-home");
    vm2_oauth::credfile::read_worker_credential_file(&home)
}

/// `GET /api/panel/vms/:id/oauth/credential`.
pub async fn oauth_credential(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let Some(svc) = service(&state) else {
        return unavailable();
    };
    let id = seg4(&meta.path);
    let Some(vm) = svc.data.record(&id).await else {
        return json(
            StatusCode::NOT_FOUND,
            &json!({ "ok": false, "error": { "code": "vm_not_found", "message": "VM not found" } }),
        );
    };
    let Some(project) = project_root(&state) else {
        return super::lifecycle::no_lifecycle();
    };
    let cred = read_cred(&project, &id);
    let has_token = cred.as_ref().is_some_and(|c| {
        ["access_token", "refresh_token", "api_key"]
            .iter()
            .any(|k| truthy(c.get(*k)))
    });
    // `{ ...vm, email, account_uuid, org_uuid, max_concurrency }` with the `claude` fallbacks.
    let mut input = vm.as_object().cloned().unwrap_or_default();
    let pick = |a: &str, b: &[&str]| {
        vm.get(a)
            .filter(|v| truthy(Some(v)))
            .or_else(|| super::js::path(Some(&vm), b).filter(|v| truthy(Some(v))))
            .cloned()
    };
    for (k, p) in [
        ("email", ["claude", "email"]),
        ("account_uuid", ["claude", "account_uuid"]),
        ("org_uuid", ["claude", "org_uuid"]),
    ] {
        match pick(k, &p) {
            Some(v) => input.insert(k.into(), v),
            None => input.insert(k.into(), Value::Null),
        };
    }
    let routing = svc
        .patch_runtime
        .as_ref()
        .map(|rt| rt.routing())
        .unwrap_or(Value::Null);
    let limits = vm2_core::routing::capacity::Capacity::resolve(
        &routing,
        &vm,
        None,
        super::summary::is_codex_vm_val(&vm),
    );
    input.insert("max_concurrency".into(), limits.max_concurrency().clone());
    let to_obj = |v: Value| match from_serde(&v) {
        JsValue::Object(o) => o,
        _ => JsObject::new(),
    };
    let export = vm2_slot::package::oauth_to_sub2api_export(
        &to_obj(Value::Object(input)),
        &to_obj(cred.clone().unwrap_or(json!({}))),
        (svc.clock)(),
        None,
    );
    json(
        StatusCode::OK,
        &json!({ "ok": true, "data": {
            "vm_id": id,
            "has_token": has_token,
            "source": if cred.is_some() { json!("slot-credentials.json") } else { Value::Null },
            "export": to_serde(&JsValue::Object(export)),
        }}),
    )
}

fn read_json(p: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(p).ok()?).ok()
}

/// `readPidFile` + `pidAlive` (`process.kill(pid, 0)`; EPERM throws there, so it is "not alive").
fn pid_alive(file: &Path) -> bool {
    let Some(pid) = std::fs::read_to_string(file)
        .ok()
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|n| n.is_finite() && *n > 1.0 && n.fract() == 0.0 && *n <= i32::MAX as f64)
    else {
        return false;
    };
    // SAFETY: signal 0 delivers nothing; it only checks that the pid exists and may be signalled.
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

/// `GET /api/panel/vms/:id/oauth/setup-token-session`.
pub async fn setup_token_session(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let Some(svc) = service(&state) else {
        return unavailable();
    };
    let id = seg4(&meta.path);
    let inactive = || {
        json(
            StatusCode::OK,
            &json!({ "ok": true, "data": { "active": false, "vm_id": id } }),
        )
    };
    let Some(project) = project_root(&state) else {
        return inactive();
    };
    if !vm2_slot::vm_file::is_valid_vm_id(&id) {
        return inactive();
    }
    let dir = vm2_oauth::setup_token::setup_token_session_dir(&project, &id);
    let Some(status) = read_json(&dir.join("status.json")) else {
        return inactive();
    };
    // Node `pidAlive(process.kill(pid, 0))`: EPERM throws there, so only a signalable pid counts.
    let alive = pid_alive(&dir.join("pty.pid"));
    let expires = super::js::number(status.get("expires_at"));
    let expired = expires.is_finite() && expires != 0.0 && ((svc.clock)() as f64) > expires;
    let auth_url = super::js::string_or_empty(status.get("auth_url"));
    if auth_url.is_empty() || expired || !alive {
        return inactive();
    }
    let or = |k: &str, d: Value| {
        status
            .get(k)
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(d)
    };
    json(
        StatusCode::OK,
        &json!({ "ok": true, "data": {
            "active": true,
            "session_id": or("session_id", json!("")),
            "auth_url": auth_url,
            "expires_at": or("expires_at", json!(0)),
            "vm_id": id,
            "flavor": vm2_oauth::setup_token::SETUP_TOKEN_FLAVOR,
            "source": vm2_oauth::setup_token::SETUP_TOKEN_SOURCE,
            "status": or("status", json!("")),
            "error": or("error", Value::Null),
            "retryable": true,
        }}),
    )
}
