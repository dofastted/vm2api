use axum::response::Response;
use http::StatusCode;
use serde_json::json;
pub use vm2_panel::handlers::slots::list::service;
use vm2_panel::response::json;
pub(crate) fn query_param(search: &str, name: &str) -> Option<String> {
    let q = search.strip_prefix('?').unwrap_or(search);
    url::form_urlencoded::parse(q.as_bytes())
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.into_owned())
}
pub(crate) fn unavailable() -> Response {
    json(
        StatusCode::SERVICE_UNAVAILABLE,
        &json!({ "ok": false, "error": { "code": "slot_data_unavailable", "message": "slot data source not configured" } }),
    )
}

use crate::state::{PanelState, State};
use axum::Extension;
use serde_json::Value;
use vm2_panel::{auth::AuthContext, handlers::RequestMeta};

pub(crate) async fn with_archived(
    State(state): State<PanelState>,
    meta: Extension<RequestMeta>,
    auth: Extension<AuthContext>,
) -> Response {
    let Some(svc) = service(&state) else {
        return unavailable();
    };
    let mut meta = meta.0;
    meta.headers.remove("if-none-match");
    let response = vm2_panel::handlers::slots::list::list_vms(
        axum::extract::State(state.core.clone()),
        Extension(meta),
        auth,
    )
    .await;
    if response.status() != StatusCode::OK {
        return response;
    }
    let Ok(body) = axum::body::to_bytes(response.into_body(), usize::MAX).await else {
        return vm2_panel::response::internal_error();
    };
    let Ok(mut payload) = serde_json::from_slice::<Value>(&body) else {
        return vm2_panel::response::internal_error();
    };
    if let Some(bundle) = state.plugin.slot_lifecycle.as_ref() {
        let root = crate::slot_archive::slot_archive_root(&bundle.data_dir);
        let cutoff = (svc.clock)() - crate::slot_archive::RECENT_ARCHIVED_WINDOW_MS;
        let archived: Vec<Value> = crate::slot_archive::list_slot_archive_records(&root, true, 500)
                .into_iter()
                .filter(|a| a.at_ms >= cutoff)
                .map(|a| match &a.record {
                    Ok(rec) => json!({
                        "id": a.slot_id,
                        "name": rec.pointer("/vm/display_name").or_else(|| rec.pointer("/vm/name")).cloned().unwrap_or(Value::Null),
                        "slot_code": rec.pointer("/vm/slot_code").cloned().unwrap_or(Value::Null),
                        "email": rec.pointer("/vm/claude/email").or_else(|| rec.pointer("/vm/codex/email")).cloned().unwrap_or(Value::Null),
                        "status": "archived",
                        "schedulable": false,
                        "lifecycle": {
                            "state": "archived",
                            "since": rec.get("retired_at").cloned().unwrap_or_else(|| json!(vm2_panel::jscompat_local::iso_from_ms(a.at_ms))),
                            "reason": rec.pointer("/retire/source").cloned().unwrap_or(Value::Null),
                        }
                    }),
                    Err(err) => {
                        tracing::warn!(
                            slot_id = %a.slot_id,
                            code = err.code,
                            detail = %err.detail,
                            "[slots-list] invalid archived slot record"
                        );
                        json!({
                            "id": a.slot_id,
                            "status": "archived",
                            "invalid": true,
                            "record_error": err.code,
                            "schedulable": false,
                            "lifecycle": {
                                "state": "archived",
                                "since": vm2_panel::jscompat_local::iso_from_ms(a.at_ms),
                            }
                        })
                    }
                })
                .collect();
        if let Some(data) = payload.get_mut("data").and_then(Value::as_object_mut) {
            data.insert("archived".into(), Value::Array(archived));
        }
    }
    json(StatusCode::OK, &payload)
}
