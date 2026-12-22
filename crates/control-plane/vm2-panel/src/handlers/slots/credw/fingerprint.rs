//! `POST /vms/:id/reset-fingerprint` (panel-routes.mjs:7945-8059): give the slot a new generated
//! workstation fingerprint (keeping the physical machine id), reseed the 3-OS machine profile for an
//! account slot, rewrite the live credential's public machine profile through vm2-oauth's single
//! writer, and republish to the kernel.
//!
//! The fingerprint pack comes from vm2-slot's [`vm2_slot::lifecycle::remove::IdentitySource`]
//! (`assignComputerFingerprint`; its production implementation is S2b's). The record work runs on the
//! slot's queue (Node `withVmLock(vmPath)`); never touches the slot's exit or id.

use super::commit::CommitCtx;
use super::{commit_ctx, msg, ok, seg4};
use crate::handlers::RequestMeta;
use crate::handlers::slots::js::{path, string_or_empty, trim, truthy};
use crate::state::PanelState;
use axum::Extension;
use axum::extract::State;
use axum::response::Response;
use serde_json::{Value, json};
use vm2_oauth::credfile::{MachineProfileSource, to_public_slot_machine_profile};
use vm2_slot::jscompat_local::json::JsValue;
use vm2_slot::json_bridge::{from_serde, to_serde};

fn opt_str(v: Option<&Value>) -> Option<String> {
    v.filter(|x| truthy(Some(x)))
        .map(|x| string_or_empty(Some(x)))
}

fn bump(v: Option<&Value>) -> f64 {
    let n = crate::handlers::slots::js::number(v);
    (if n.is_finite() && n != 0.0 { n } else { 0.0 }) + 1.0
}

/// `POST /api/panel/vms/:id/reset-fingerprint`.
pub async fn reset_fingerprint(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let cx = match commit_ctx(&state) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let id = seg4(&meta.path);
    if !vm2_slot::vm_file::is_valid_vm_id(&id) {
        return msg(404, "vm not found");
    }
    let (cx2, id2) = (cx.clone(), id.clone());
    match cx
        .lc
        .exec
        .run(&id, move || async move { reset_locked(&cx2, &id2).await })
        .await
    {
        Ok(r) => r,
        Err(e) => super::err(409, "migration_busy", &e.to_string()),
    }
}

async fn reset_locked(cx: &CommitCtx, id: &str) -> Response {
    let rt = &cx.rt;
    let Some(mut vm) = cx.read(id) else {
        return msg(404, "vm not found");
    };
    let prev_machine = trim(&string_or_empty(path(
        Some(&vm),
        &["fingerprint", "guest_machine_id"],
    )))
    .to_owned();
    let prev_obj = match from_serde(&vm) {
        JsValue::Object(o) => o,
        _ => Default::default(),
    };
    // `assignComputerFingerprint` throws when kin-computer fails; the route has no catch, so
    // server.mjs answers its generic 500 and nothing is written (P6-17).
    let mut generated = match cx.lc.deps.identity.computer_pack(&prev_obj) {
        Ok(g) => g,
        Err(e) => {
            tracing::warn!(vm = id, code = %e.code, "reset-fingerprint: computer pack failed: {}", e.message);
            return crate::response::internal_error();
        }
    };
    // Only the kernel restarts below; the guest keeps the user it was created with.
    vm2_slot::kind::keep_guest_user(&prev_obj, &mut generated);
    let physical = {
        let g = generated
            .get("guest_machine_id")
            .filter(|v| v.truthy())
            .map(JsValue::to_js_string)
            .unwrap_or_else(|| prev_machine.clone());
        trim(&g).to_owned()
    };
    let gen_v = to_serde(&JsValue::Object(generated.clone()));
    vm["timezone"] = gen_v.get("timezone").cloned().unwrap_or(Value::Null);
    vm["locale"] = gen_v.get("locale").cloned().unwrap_or(Value::Null);
    if gen_v.get("timezone").is_none() {
        vm.as_object_mut().map(|m| m.shift_remove("timezone"));
    }
    if gen_v.get("locale").is_none() {
        vm.as_object_mut().map(|m| m.shift_remove("locale"));
    }
    let mut fp = to_serde(&JsValue::Object(
        vm2_slot::lifecycle::remove::apply_generated_fingerprint(&Default::default(), &generated),
    ));
    if !physical.is_empty() {
        fp["guest_machine_id"] = json!(physical);
    }
    vm["fingerprint"] = fp;
    // `vm.updated_at = generated.reset_at` (undefined → dropped).
    match gen_v.get("reset_at") {
        Some(v) => vm["updated_at"] = v.clone(),
        None => {
            vm.as_object_mut().map(|m| m.shift_remove("updated_at"));
        }
    }
    let home = cx.home_dir(id);
    let codex = vm2_slot::kind::is_codex_vm(&from_serde(&vm));
    let account = path(Some(&vm), &["claude", "account_uuid"])
        .filter(|v| truthy(Some(v)))
        .is_some()
        || path(Some(&vm), &["claude", "email"])
            .filter(|v| truthy(Some(v)))
            .is_some()
        || truthy(vm.get("machine_profile"));
    if !codex && account {
        vm["slot_epoch"] = json!(bump(vm.get("slot_epoch")));
        vm["profile_generation"] = json!(bump(vm.get("profile_generation")));
        let c = vm.get("claude").cloned();
        let hint = |k: &str| opt_str(path(c.as_ref(), &[k])).or_else(|| opt_str(vm.get(k)));
        let (acct, email, org) = (hint("account_uuid"), hint("email"), hint("org_uuid"));
        let tz = opt_str(vm.get("timezone"));
        let ensured = rt.ensure_machine_profile(
            &mut vm,
            acct.as_deref(),
            email.as_deref(),
            org.as_deref(),
            tz.as_deref(),
            true,
        );
        if ensured.profile.is_some() {
            vm["machine_profile_opt_in"] = json!(true);
        }
        if let Some(n) = ensured
            .profile
            .as_ref()
            .and_then(|p| p.get("reseed_nonce"))
            .filter(|v| truthy(Some(v)))
        {
            vm["profile_reseed_nonce"] = n.clone();
        }
        if !physical.is_empty() && vm.get("fingerprint").is_some_and(Value::is_object) {
            vm["fingerprint"]["guest_machine_id"] = json!(physical);
        }
        rt.sync_claude_profile_json(&vm, false);
        if let (Some(mut live), Some(profile)) = (
            vm2_oauth::credfile::read_worker_credential_file(&home),
            ensured.profile.clone(),
        ) {
            if rt.kernel_supports_machine_profile(&vm, None) {
                live["machineProfile"] = to_public_slot_machine_profile(&profile);
                let _ = cx
                    .write_credential(id, &live, MachineProfileSource::Explicit(profile))
                    .await;
            } else {
                if let Some(m) = live.as_object_mut() {
                    m.shift_remove("machineProfile");
                    m.shift_remove("machine_profile");
                }
                let _ = cx
                    .write_credential(id, &live, MachineProfileSource::Exclude)
                    .await;
            }
        }
        let account_id = opt_str(path(c.as_ref(), &["account_uuid"]))
            .or_else(|| opt_str(vm.get("account_uuid")));
        let epoch = crate::handlers::slots::js::number(vm.get("slot_epoch"));
        rt.reset_session_state(id, account_id.as_deref(), epoch);
    }
    cx.write(id, &vm);
    if !physical.is_empty() {
        rt.write_guest_machine_id(id, &physical);
    }
    rt.apply_official_fingerprint(id);
    if let Some(fresh) = cx.read(id) {
        vm = fresh;
    }
    rt.sync_identity_timezone(&vm, None).await;
    if !codex && !rt.host_native(&vm) {
        let slot_dir = cx.slot_dir(id);
        if slot_dir.join("run").join("kernel.json").exists() {
            rt.write_kernel_config(&vm, true, None);
        }
        let _ = rt.host_sync_credentials(&vm).await;
        rt.host_sync_claude_profile(&vm).await;
        if rt.custom_kvm_slot(&vm) {
            rt.sync_custom_kvm(&vm, &["credentials", "kernel_config", "managed_preset"])
                .await;
        }
        rt.kernel_slot_reset(&vm, None).await;
        rt.restart_kernel(&vm).await;
    }
    ok(json!({ "id": id, "fingerprint": vm.get("fingerprint").cloned().unwrap_or(Value::Null) }))
}
