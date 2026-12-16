//! `POST /vms/:id/oauth/refresh` (panel-routes.mjs:10507-10708, Claude branch) over vm2-oauth's
//! refresh single writer: `refreshWorkerCredentialForVm` (server.mjs:1408) is
//! [`vm2_oauth::refresh::RefreshCoordinator::refresh_for_vm_with`] (per-slot serial + host lock +
//! `kin-worker oauth refresh --attempt-guard`; the panel never writes the rotated grant itself), the
//! vm.json mirror / revocation verdict go through the slot store on the slot queue.

use super::commit::{CommitCtx, persist_profile_hook};
use super::{commit_ctx, err, ok, read_existing, seg4, vm_not_found};
use crate::handlers::RequestMeta;
use crate::handlers::slots::js::{path, string_or_empty, truthy};
use crate::response::json;
use crate::state::PanelState;
use async_trait::async_trait;
use axum::Extension;
use axum::extract::State;
use axum::response::Response;
use http::StatusCode;
use serde_json::{Value, json};
use std::sync::Arc;
use vm2_oauth::lifecycle::{CredentialEnded, LifecycleSink, TrackerCall};
use vm2_oauth::mode::{is_api_key_mode, is_official_setup_token_mode, is_setup_token_mode};
use vm2_oauth::refresh::{EnsureOptions, RefreshVmHooks, SlotRecordWriter, SlotRef, VmUpdate};
use vm2_slot::json_bridge::from_serde;

/// vm.json transforms of the refresh path, applied on the slot queue through the vm2-slot store.
pub struct StoreRecords(pub CommitCtx);

#[async_trait]
impl SlotRecordWriter for StoreRecords {
    async fn update_vm(&self, vm_id: &str, f: VmUpdate) -> Result<(), String> {
        let cx = self.0.clone();
        let id = vm_id.to_owned();
        self.0
            .lc
            .exec
            .run(vm_id, move || async move {
                let Some(mut vm) = cx.read(&id) else {
                    return Err("vm_not_found".to_owned());
                };
                f(&mut vm);
                if cx.write(&id, &vm) {
                    Ok(())
                } else {
                    Err("vm_write_failed".to_owned())
                }
            })
            .await
            .map_err(|e| e.to_string())?
    }
}

/// The tracker calls of the refresh path (`markVmRefreshError` revocations) to the runtime's tracker.
pub struct RuntimeLifecycle(pub Arc<dyn super::port::SlotCredRuntime>);

impl LifecycleSink for RuntimeLifecycle {
    fn call(&self, call: TrackerCall) {
        self.0.lifecycle(call);
    }
}

/// `POST /api/panel/vms/:id/oauth/refresh`.
pub async fn refresh(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let cx = match commit_ctx(&state) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let id = seg4(&meta.path);
    let Some(vm) = read_existing(&cx, &id) else {
        return vm_not_found();
    };
    let rt = Arc::clone(&cx.rt);
    if vm2_slot::kind::is_codex_vm(&from_serde(&vm)) {
        return match rt.codex_refresh_credential(&vm).await {
            Ok(data) => {
                rt.invalidate_live_credentials();
                let latest = read_existing(&cx, &id);
                let acct = latest
                    .as_ref()
                    .and_then(|v| path(Some(v), &["codex", "chatgpt_account_id"]))
                    .or_else(|| path(Some(&vm), &["codex", "chatgpt_account_id"]))
                    .filter(|v| truthy(Some(v)))
                    .map(|v| string_or_empty(Some(v)))
                    .unwrap_or_else(|| id.clone());
                rt.clear_auth_cooldowns(&id, &acct);
                rt.lifecycle(TrackerCall::CredentialRefresh {
                    slot_id: id.clone(),
                    provider: "openai".into(),
                    ok: true,
                });
                let refreshed_email = latest
                    .as_ref()
                    .and_then(|v| path(Some(v), &["codex", "email"]))
                    .or_else(|| {
                        data.get("vm")
                            .and_then(|v| path(Some(v), &["codex", "email"]))
                    })
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                if let Some(ref e) = refreshed_email {
                    rt.sync_slot_metadata(&id, Some(e), false);
                }
                ok(data)
            }
            Err(e) => {
                rt.lifecycle(TrackerCall::CredentialRefresh {
                    slot_id: id.clone(),
                    provider: "openai".into(),
                    ok: false,
                });
                if e.code == "oauth_revoked" {
                    rt.lifecycle(TrackerCall::CredentialEnded(CredentialEnded {
                        slot_id: id.clone(),
                        provider: "openai".into(),
                        status: "revoked".into(),
                        reason: "oauth_revoked".into(),
                        end_detail: Some(e.message.clone()),
                        actor: "operator".into(),
                    }));
                    rt.invalidate_live_credentials();
                }
                if let Some(data) = e.data {
                    json(
                        super::st(e.status),
                        &json!({ "ok": false, "error": { "code": e.code, "message": e.message }, "data": data }),
                    )
                } else {
                    err(e.status, &e.code, &e.message)
                }
            }
        };
    }
    let mode = string_or_empty(path(Some(&vm), &["claude", "mode"]));
    if is_api_key_mode(&mode) {
        return err(
            400,
            "credential_mode_unsupported",
            "Console API Key 不能刷新",
        );
    }
    if is_official_setup_token_mode(&mode)
        || (is_setup_token_mode(&mode) && !truthy(path(Some(&vm), &["claude", "has_refresh"])))
    {
        return err(
            400,
            "credential_mode_unsupported",
            "官方 Setup Token（无 refresh）不能刷新",
        );
    }
    let slot = SlotRef {
        vm_id: id.clone(),
        home_dir: cx.home_dir(&id),
        egress: rt.egress_view(&vm),
    };
    let reap =
        vm2_oauth::revocation::normalize_dead_slot_reap_config(rt.routing().get("dead_slot_reap"));
    let hooks = RefreshVmHooks {
        machine_profile: Some(persist_profile_hook(Arc::clone(&rt))),
        now_ms: Some(Arc::clone(&cx.clock)),
    };
    let data = cx
        .oauth
        .refresh_for_vm_with(
            &slot,
            &EnsureOptions {
                force: true,
                ..Default::default()
            },
            &StoreRecords(cx.clone()),
            &RuntimeLifecycle(Arc::clone(&rt)),
            reap,
            &hooks,
        )
        .await;
    let ok_ = truthy(data.get("ok"));
    if ok_ {
        rt.invalidate_live_credentials();
        let account = path(Some(&vm), &["claude", "account_uuid"])
            .filter(|v| truthy(Some(v)))
            .map(|v| string_or_empty(Some(v)))
            .unwrap_or_else(|| id.clone());
        rt.clear_auth_cooldowns(&id, &account);
    } else if data.get("refresh_class") != Some(&json!("retryable")) {
        rt.invalidate_live_credentials();
    }
    if !ok_ || data.get("refreshed") != Some(&json!(false)) {
        rt.lifecycle(TrackerCall::CredentialRefresh {
            slot_id: id.clone(),
            provider: "anthropic".into(),
            ok: ok_,
        });
    }
    if !ok_ {
        return json(
            StatusCode::BAD_GATEWAY,
            &json!({ "ok": false, "error": data.get("error").cloned().unwrap_or(Value::Null), "data": data }),
        );
    }
    ok(data)
}
