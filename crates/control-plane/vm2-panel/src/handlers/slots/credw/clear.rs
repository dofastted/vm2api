//! `POST /vms/:id/credential/clear` (panel-routes.mjs:7729-7944, local patch clear-credential):
//! drop the account, keep the slot and its container exactly as they are so a new account can be
//! imported into the same slot. The file removals and the vm.json rewrite run on the slot's queue
//! (Node `withVmLock(vmPath)`); kernel / scheduler / tracker effects go through [`SlotCredRuntime`].

use super::commit::CommitCtx;
use super::{actor_of, commit_ctx, err, ok, seg4, vm_not_found};
use crate::IntegrationTokenId;
use crate::auth::{AuthContext, AuthKind};
use crate::body::read_json_body_or_empty;
use crate::handlers::RequestMeta;
use crate::handlers::slots::js::{path, string_or_empty, truthy};
use crate::state::PanelState;
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::response::Response;
use serde_json::{Value, json};
use std::path::Path;
use vm2_oauth::lifecycle::{CredentialEnded, LifecycleEvent, TrackerCall};
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::{from_serde, to_serde};
use vm2_slot::vm_file::Patch;

/// `path.relative(project, file)` for a file under the project.
fn rel(project: &Path, file: &Path) -> String {
    file.strip_prefix(project)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| file.to_string_lossy().into_owned())
}

/// The record transform of the clear (`patchVmRecord(project, id, record => ...)`).
fn clear_record(record: &mut JsObject, now: i64) {
    let is_codex = vm2_slot::kind::is_codex_vm(&JsValue::Object(record.clone()));
    for k in ["email", "account_uuid", "org_uuid", "expires_at"] {
        record.set(k, JsValue::Null);
    }
    if is_codex {
        let mut codex = match record
            .get("codex")
            .and_then(|c| c.get("installation_id"))
            .filter(|v| v.truthy())
        {
            Some(iid) => JsObject::new().with("installation_id", iid.clone()),
            None => JsObject::new(),
        };
        codex.set(
            "_token_version",
            vm2_slot::package_import::next_codex_version(record),
        );
        record.set("codex", codex);
        for key in [
            "codex_usage",
            "codex_extra",
            "codex_credits",
            "reset_credits",
            "refresh_error_at",
        ] {
            record.remove(key);
        }
        record.remove("claude");
        record.remove("has_token");
        record.remove("machine_profile");
        record.remove("subscription_expires_at");
        record.remove("subscription_expires_account");
    } else {
        let codex = match record
            .get("codex")
            .and_then(|c| c.get("installation_id"))
            .filter(|v| v.truthy())
        {
            Some(iid) => JsObject::new().with("installation_id", iid.clone()),
            None => JsObject::new(),
        };
        record.set("codex", codex);
        record.set("claude", JsObject::new());
        let had_mp = matches!(record.get("machine_profile"), Some(JsValue::Object(_)))
            || matches!(record.get("machine_profile"), Some(JsValue::Array(_)))
            || record.get("machine_profile_opt_in") == Some(&JsValue::Bool(true))
            || record.get("machine_profile_mode") == Some(&JsValue::from("3os"));
        record.remove("machine_profile");
        if record.get("machine_profile_mode") == Some(&JsValue::from("3os")) {
            record.set("machine_profile_mode", "linux");
        }
        record.remove("subscription_expires_at");
        record.remove("subscription_expires_account");
        if had_mp {
            record.set("machine_profile_opt_in", true);
            if let Some(JsValue::Object(fp)) = record.get_mut("fingerprint") {
                fp.remove("device_id");
                fp.remove("os_family");
                fp.remove("macos_persona");
            }
        }
    }
    let epoch = record
        .get("slot_epoch")
        .map(|v| crate::handlers::slots::js::number(Some(&to_serde(v))))
        .filter(|n| n.is_finite() && *n != 0.0)
        .unwrap_or(0.0);
    record.set("slot_epoch", epoch + 1.0);
    for k in [
        "worker_credential",
        "refresh_status",
        "refresh_error",
        "restriction_reason",
        "restriction_until",
    ] {
        record.set(k, JsValue::Null);
    }
    record.remove("auto_stop");
    vm2_slot::schedule_state::migrate_schedule_record(record);
    let _ = vm2_slot::schedule_state::apply_unschedulable(record, "no_credential", None, now);
}

/// Strip the account from a `.claude.json` (`oauthAccount`, `userID`, `machineID`).
fn scrub_claude_json(file: &Path) {
    let Ok(raw) = std::fs::read(file) else {
        return;
    };
    let Ok(Value::Object(mut m)) = serde_json::from_slice::<Value>(&raw) else {
        return;
    };
    for k in ["oauthAccount", "userID", "machineID"] {
        m.shift_remove(k);
    }
    let text = vm2_slot::jscompat_local::json::stringify_pretty(&from_serde(&Value::Object(m)));
    let _ = vm2_slot::vm_file::write_atomic_text(&file.to_string_lossy(), &text, Some(0o600));
}

/// `POST /api/panel/vms/:id/credential/clear`.
pub async fn clear(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
    token: Option<Extension<IntegrationTokenId>>,
    body: Body,
) -> Response {
    let cx = match commit_ctx(&state) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let id = seg4(&meta.path);
    if !vm2_slot::vm_file::is_valid_vm_id(&id) || !cx.lc.deps.store.exists(&id) {
        return vm_not_found();
    }
    let _ = read_json_body_or_empty(body, 32 * 1024).await;
    let delegated = auth.kind == AuthKind::Integration;
    let token = token.map(|Extension(t)| t.0);
    let actor = actor_of(&auth);
    let (cx2, id2) = (cx.clone(), id.clone());
    let locked = cx
        .lc
        .exec
        .run(&id, move || async move {
            clear_locked(&cx2, &id2, delegated, token, &actor).await
        })
        .await;
    match locked {
        Ok(r) => r,
        Err(e) => err(409, "migration_busy", &e.to_string()),
    }
}

pub(super) async fn clear_locked(
    cx: &CommitCtx,
    id: &str,
    delegated: bool,
    token: Option<String>,
    actor: &str,
) -> Response {
    let rt = &cx.rt;
    let Some(mut prev) = cx.read(id) else {
        return vm_not_found();
    };
    if !truthy(prev.get("id")) {
        prev["id"] = json!(id);
    }
    if delegated {
        let owned = token
            .as_deref()
            .filter(|t| !t.is_empty())
            .is_some_and(|t| prev.get("integration_token_id") == Some(&json!(t)));
        if !owned {
            return err(
                403,
                "vm_not_owned",
                "Integration tokens may only clear credentials on slots they created",
            );
        }
    }
    let is_codex = vm2_slot::kind::is_codex_vm(&from_serde(&prev));
    let _guard = if is_codex {
        let guard = rt.lock_codex_clear(id).await;
        let Some(current) = cx.read(id) else {
            return vm_not_found();
        };
        if current.get("codex") != prev.get("codex") {
            return err(409, "account_changed", "槽位授权已更换");
        }
        guard
    } else {
        None
    };
    let provider = if is_codex { "openai" } else { "anthropic" };
    let prev_account = path(Some(&prev), &["claude", "account_uuid"])
        .filter(|v| truthy(Some(v)))
        .or_else(|| path(Some(&prev), &["codex", "chatgpt_account_id"]).filter(|v| truthy(Some(v))))
        .or(prev.get("account_uuid"))
        .filter(|v| truthy(Some(v)))
        .map(|v| string_or_empty(Some(v)));
    let project = cx.project();
    let slot_dir = cx.slot_dir(id);
    rt.host_wipe_credentials(&prev).await;
    let mut removed: Vec<Value> = Vec::new();
    for f in [
        slot_dir.join("codex-credentials.json"),
        slot_dir.join(vm2_slot::siwc::CREDENTIAL_FILE),
        slot_dir.join("cli-home").join(".codex").join("auth.json"),
        slot_dir
            .join("cli-home")
            .join(".claude")
            .join("credentials.json"),
        slot_dir
            .join("cli-home")
            .join(".claude")
            .join(".credentials.json"),
    ] {
        if f.exists() && std::fs::remove_file(&f).is_ok() {
            removed.push(json!(rel(&project, &f)));
        }
    }
    for r in vm2_oauth::credfile::wipe_slot_session_and_telemetry_state(&slot_dir) {
        removed.push(json!(rel(&project, &slot_dir.join(r))));
    }
    for f in [
        slot_dir.join("cli-home").join(".claude.json"),
        slot_dir
            .join("cli-home")
            .join(".claude")
            .join(".claude.json"),
    ] {
        if f.exists() {
            scrub_claude_json(&f);
        }
    }
    let now = cx.now();
    let vm = cx
        .lc
        .deps
        .store
        .patch(id, |record| {
            clear_record(record, now);
            Patch::Mutated
        })
        .ok()
        .flatten()
        .map(|o| to_serde(&JsValue::Object(o)))
        .unwrap_or_else(|| prev.clone());
    rt.delete_sticky(id).await;
    let epoch = crate::handlers::slots::js::number(vm.get("slot_epoch"));
    rt.reset_session_state(id, prev_account.as_deref(), epoch);
    let native = rt.host_native(&vm);
    if !is_codex && !native && slot_dir.join("run").join("kernel.json").exists() {
        rt.write_kernel_config(&vm, true, None);
        if rt.custom_kvm_slot(&vm) {
            rt.sync_custom_kvm(&vm, &["kernel_config"]).await;
        }
    }
    rt.invalidate_live_credentials();
    // The kernel still holds the old token in memory: stop it, then bring a credential-less kernel
    // back so the slot matches an empty slot. For Codex slots, `host_wipe_credentials` already
    // removed the account from the shared Codex kernel supervisor.
    let mut kernel = json!({ "stopped": is_codex, "restarted": false, "error": null });
    if !is_codex {
        if !native {
            let current = cx.read(id).unwrap_or_else(|| vm.clone());
            rt.kernel_slot_reset(&current, None).await;
            let restarted = rt.restart_kernel(&current).await;
            let ok = truthy(restarted.get("ok"));
            kernel["restarted"] = json!(ok);
            if !ok {
                let e = restarted
                    .get("error")
                    .filter(|v| truthy(Some(v)))
                    .or_else(|| restarted.get("reason").filter(|v| truthy(Some(v))))
                    .cloned()
                    .unwrap_or(json!("rust_kernel_restart_failed"));
                kernel["error"] = e;
            }
        } else {
            rt.trigger_kernel_slot_reset(&prev);
        }
    }
    rt.account_repo_clear_email(id);
    if let Some(pending) =
        crate::handlers::slots::summary::sanitize_auto_stop(prev.get("auto_stop"))
            .filter(|p| p.get("state") == Some(&json!("pending")))
    {
        let detected = string_or_empty(pending.get("detected_at"));
        let reason = pending
            .get("reason")
            .filter(|v| !v.is_null())
            .map(|v| string_or_empty(Some(v)));
        rt.lifecycle(TrackerCall::RecordEvent(LifecycleEvent {
            slot_id: id.to_owned(),
            provider: provider.into(),
            slot_code: Some(
                prev.get("slot_code")
                    .filter(|v| truthy(Some(v)))
                    .cloned()
                    .unwrap_or(Value::Null),
            ),
            email: Some(
                path(Some(&prev), &["claude", "email"])
                    .filter(|v| truthy(Some(v)))
                    .or_else(|| path(Some(&prev), &["codex", "email"]).filter(|v| truthy(Some(v))))
                    .or(prev.get("email"))
                    .filter(|v| truthy(Some(v)))
                    .cloned()
                    .unwrap_or(Value::Null),
            ),
            owner_user_id: Some(to_serde(&vm2_slot::proxy_pool::normalize_owner_id(Some(
                &from_serde(prev.get("owner_user_id").unwrap_or(&Value::Null)),
            )))),
            event_type: "auto_close_cancelled".into(),
            reason: Some("credential_cleared".into()),
            detail: reason.clone(),
            actor: actor.to_owned(),
            meta: json!({
                "death_reason": pending.get("reason").cloned().unwrap_or(Value::Null),
                "detected_at": pending.get("detected_at").cloned().unwrap_or(Value::Null),
                "previous_due_at": pending.get("due_at").cloned().unwrap_or(Value::Null),
            }),
            idempotency_key: format!("auto_close_cancelled:{id}:{detected}:credential_cleared"),
        }));
    }
    rt.lifecycle(TrackerCall::CredentialEnded(CredentialEnded {
        slot_id: id.to_owned(),
        provider: provider.into(),
        status: "unloaded".into(),
        reason: "credential_cleared".into(),
        end_detail: None,
        actor: actor.to_owned(),
    }));
    rt.sync_slot_metadata(id, None, true);
    let saved = cx.read(id).unwrap_or(vm);
    ok(json!({
        "cleared": { "vm_id": id, "files": removed, "kernel": kernel },
        "vm": super::summary(cx, &saved),
    }))
}
