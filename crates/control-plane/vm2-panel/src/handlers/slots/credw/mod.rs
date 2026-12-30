//! Credential-writing and seed routes of a slot (package P6b; Node `admin/panel-routes.mjs`):
//!
//! | route | Node | here |
//! |---|---|---|
//! | `PUT /vms/:id/oauth/credential` | :10379 | edit.rs |
//! | `POST /vms/:id/oauth/to-setup-token` | :10423 | edit.rs |
//! | `POST /vms/:id/credential/clear` | :7729 | clear.rs |
//! | `POST /vms/:id/oauth/refresh` | :10507 | refresh.rs |
//! | `POST /vms/:id/oauth/generate-auth-url` | :10123 | authlink.rs |
//! | `POST /vms/:id/oauth/exchange-code` | :10207 | authlink.rs |
//! | `POST /vms/import` | :9924 | import.rs |
//! | `POST /codex/batch/preview`, `GET /codex/batch/capacity` | — | batch.rs |
//! | `GET /vms/:id/seed-settings` | :8267 | seed.rs |
//! | `PUT /vms/:id/seed-settings` | :8300 | seed.rs |
//! | `POST /vms/:id/reset-fingerprint` | :7945 | fingerprint.rs |
//!
//! The import commit (`ctx.commitImportedOauth`, oauth/import-commit.mjs) is [`commit`]; the
//! execution layer is [`port::SlotCredRuntime`]. Credential files are written only by vm2-oauth's
//! [`vm2_oauth::refresh::RefreshCoordinator`] (single writer, host lock + Go file lock).

pub mod account_import;
pub mod authlink;
pub mod batch;
pub mod clear;
pub mod commit;
pub mod edit;
pub mod fingerprint;
pub mod import;
pub mod port;
pub mod refresh;
pub mod seed;

use super::list::{service, unavailable};
use crate::auth::AuthContext;
use crate::response::json;
use crate::state::PanelState;
use axum::response::Response;
use commit::CommitCtx;
use http::StatusCode;
use serde_json::{Map, Value, json};
use std::sync::Arc;
use vm2_slot::jscompat_local::json::JsValue;
use vm2_slot::json_bridge::to_serde;

pub(crate) fn seg4(p: &str) -> String {
    p.split('/').nth(4).unwrap_or("").to_owned()
}

pub(crate) fn st(s: u16) -> StatusCode {
    StatusCode::from_u16(s).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
}

pub(crate) fn ok(data: Value) -> Response {
    json(StatusCode::OK, &json!({ "ok": true, "data": data }))
}

pub(crate) fn err(status: u16, code: &str, message: &str) -> Response {
    json(
        st(status),
        &json!({ "ok": false, "error": { "code": code, "message": message } }),
    )
}

pub(crate) fn msg(status: u16, message: &str) -> Response {
    json(
        st(status),
        &json!({ "ok": false, "error": { "message": message } }),
    )
}

pub(crate) fn vm_not_found() -> Response {
    err(404, "vm_not_found", "VM not found")
}

/// `panelIdentity(req).user || panelIdentity(req).role || 'operator'`.
pub(crate) fn actor_of(auth: &AuthContext) -> String {
    let i = auth.identity();
    let user = i.user.filter(|u| !u.is_empty());
    match user {
        Some(u) => u,
        None => {
            let r = i.role.as_str().to_owned();
            if r.is_empty() { "operator".into() } else { r }
        }
    }
}

/// The commit context of a request (503 when vm2d did not wire the P6b services).
pub(crate) fn commit_ctx(state: &PanelState) -> Result<CommitCtx, Response> {
    let svc = service(state).ok_or_else(unavailable)?;
    let unwired = || {
        json(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({ "ok": false, "error": { "code": "slot_credential_unavailable", "message": "slot credential runtime not configured" } }),
        )
    };
    let (Some(rt), Some(oauth), Some(lc)) = (
        svc.cred_runtime.clone(),
        svc.oauth.clone(),
        svc.lifecycle.clone(),
    ) else {
        return Err(unwired());
    };
    Ok(CommitCtx {
        rt,
        lc,
        oauth,
        clock: Arc::clone(&svc.clock),
        import_retry_ms: svc.import_retry_ms,
    })
}

/// `getVm` / `JSON.parse(readFileSync(vmPath))` with `existing.id = existing.id || id`.
pub(crate) fn read_existing(cx: &CommitCtx, id: &str) -> Option<Value> {
    if !vm2_slot::vm_file::is_valid_vm_id(id) {
        return None;
    }
    let mut v = cx
        .lc
        .deps
        .store
        .read(id)
        .ok()
        .flatten()
        .map(|o| to_serde(&JsValue::Object(o)))?;
    if !super::js::truthy(v.get("id")) {
        if let Some(m) = v.as_object_mut() {
            m.insert("id".into(), json!(id));
        }
    }
    Some(v)
}

/// `{ vm: summarizeVm(existing), oauth_email, has_refresh, official_cc_bootstrap, telemetry_error? }`
/// (`has_refresh` is left out when the record has none, like `JSON.stringify` drops `undefined`).
pub(crate) fn committed_answer(
    cx: &CommitCtx,
    existing: &Value,
    vm: Value,
    official_cc: Value,
    telemetry_error: Option<Value>,
    email_or_null: bool,
) -> Map<String, Value> {
    let _ = cx;
    let mut d = Map::new();
    d.insert("vm".into(), vm);
    let email = super::js::path(Some(existing), &["claude", "email"]).cloned();
    let email = if email_or_null {
        email
            .filter(|v| super::js::truthy(Some(v)))
            .unwrap_or(Value::Null)
    } else {
        email.unwrap_or(Value::Null)
    };
    d.insert("oauth_email".into(), email);
    if let Some(h) = super::js::path(Some(existing), &["claude", "has_refresh"]) {
        d.insert("has_refresh".into(), h.clone());
    }
    d.insert(
        "official_cc_bootstrap".into(),
        if super::js::truthy(Some(&official_cc)) {
            official_cc
        } else {
            Value::Null
        },
    );
    if let Some(t) = telemetry_error {
        d.insert("telemetry_error".into(), t);
    }
    d
}

/// `summarizeVm(existing, project, routing)`.
pub(crate) fn summary(cx: &CommitCtx, existing: &Value) -> Value {
    super::summary::summarize_vm(existing, cx.now() as f64)
}
