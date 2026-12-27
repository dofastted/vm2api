//! `commitImportedOauth` (oauth/import-commit.mjs:256-736, Claude slots): commit an imported OAuth /
//! API-key / setup-token grant onto a slot. Node injects it as `ctx.commitImportedOauth`; here the
//! record and credential-file parts run in the panel (vm.json through the vm2-slot store, the
//! credential through vm2-oauth's single writer `RefreshCoordinator::import_credential`, which also
//! holds the host lock and Go's `credentials.json.lock`), and every execution-layer effect is a
//! [`SlotCredRuntime`] call in Node's order.

use super::port::SlotCredRuntime;
use crate::handlers::slots::js::{path, truthy};
use serde_json::{Map, Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use vm2_oauth::credfile::{MachineProfileSource, WriteOptions, to_public_slot_machine_profile};
use vm2_oauth::import::{PersistOptions, imported_credential_from_oauth, persist_oauth_to_vm};
use vm2_oauth::lifecycle::{CredentialLoaded, TrackerCall, derive_credential_key};
use vm2_oauth::mode::{
    can_official_usage, credential_mode_from_oauth, is_official_setup_token_mode,
    is_setup_token_mode, normalize_credential_mode,
};
use vm2_oauth::refresh::{CREDENTIAL_NEWER_ON_DISK, RefreshCoordinator, SlotRef};
use vm2_oauth::worker::EgressView;
use vm2_slot::jscompat_local::json::JsValue;
use vm2_slot::json_bridge::{from_serde, to_serde};
use vm2_slot::lifecycle::SlotLifecycle;

/// What the commit needs from the panel.
#[derive(Clone)]
pub struct CommitCtx {
    pub rt: Arc<dyn SlotCredRuntime>,
    pub lc: Arc<SlotLifecycle>,
    pub oauth: Arc<RefreshCoordinator>,
    pub clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    /// Pause between credential import attempts (Node: 100 ms, 30 attempts).
    pub import_retry_ms: u64,
}

impl CommitCtx {
    pub fn now(&self) -> i64 {
        (self.clock)()
    }
    pub fn project(&self) -> PathBuf {
        PathBuf::from(self.lc.deps.store.project_root())
    }
    pub fn slot_dir(&self, id: &str) -> PathBuf {
        self.project().join("vms").join(id)
    }
    pub fn home_dir(&self, id: &str) -> PathBuf {
        self.slot_dir(id).join("cli-home")
    }
    pub fn read(&self, id: &str) -> Option<Value> {
        self.lc
            .deps
            .store
            .read(id)
            .ok()
            .flatten()
            .map(|o| to_serde(&JsValue::Object(o)))
    }
    pub fn write(&self, id: &str, v: &Value) -> bool {
        match from_serde(v) {
            JsValue::Object(o) => self.lc.deps.store.write(id, &o).is_ok(),
            _ => false,
        }
    }
    /// `patchVmRecord(project, id, fields)` → the written record.
    pub fn patch(&self, id: &str, fields: Value) -> Option<Value> {
        let JsValue::Object(f) = from_serde(&fields) else {
            return None;
        };
        self.lc
            .deps
            .store
            .patch_assign(id, &f)
            .ok()
            .flatten()
            .map(|o| to_serde(&JsValue::Object(o)))
    }
    /// The single writer's view of a slot for a credential write.
    pub fn slot_ref(&self, id: &str) -> SlotRef {
        SlotRef {
            vm_id: id.to_owned(),
            home_dir: self.home_dir(id),
            egress: EgressView::Unbound,
        }
    }
    /// `writeWorkerCredentialFile(homeDir, cred, opts)` through the single writer.
    pub async fn write_credential(
        &self,
        id: &str,
        cred: &Value,
        profile: MachineProfileSource,
    ) -> Result<bool, String> {
        self.write_credential_guarded(id, cred, profile, false)
            .await
            .map_err(|e| e.message)
    }

    /// Guarded credential write supporting `refuse_if_newer` (prevents stale external exports from
    /// overwriting a fresher rotated refresh token on the same account).
    pub async fn write_credential_guarded(
        &self,
        id: &str,
        cred: &Value,
        profile: MachineProfileSource,
        refuse_if_newer: bool,
    ) -> Result<bool, vm2_oauth::mode::CodedError> {
        let opts = WriteOptions {
            machine_profile: profile,
            inherit_subscription_type: true,
            now_ms: Some(self.now()),
        };
        self.oauth
            .import_credential_guarded(&self.slot_ref(id), cred, &opts, refuse_if_newer)
            .await
            .map(|p| p.is_some())
    }
}

/// `commitImportedOauth(options)` arguments.
#[derive(Clone, Debug, Default)]
pub struct CommitArgs {
    pub vm_id: String,
    pub oauth: Value,
    pub source: String,
    /// `body.name` (only applied when it differs from the record).
    pub name: Option<Value>,
    pub skip_official_cc: bool,
    pub actor: String,
    pub load_source: String,
    /// The guest attempt to settle (`finishOAuthImport`).
    pub attempt: Option<String>,
    /// `fromNativeLogin` (slot-shell.mjs:650): the grant came from the native `claude auth login`
    /// terminal, which already authenticated inside the live guest.
    pub from_native_login: bool,
    /// Explicitly bypass same-account `credential_newer_on_disk` guard (default `false`).
    pub force_overwrite: bool,
    /// Explicitly bypass cross-slot duplicate `refresh_token` conflict refusal (default `false`).
    pub allow_duplicate_refresh: bool,
}

/// `commitImportedOauth` result.
#[derive(Clone, Debug, PartialEq)]
pub struct Committed {
    pub ok: bool,
    pub status: Option<u16>,
    pub error: Value,
    pub official_cc_bootstrap: Value,
    pub telemetry_error: Option<Value>,
    /// Non-fatal dual-write advisory when another active schedulable slot holds the same OAuth account.
    pub dual_write_warning: Option<Value>,
}

impl Committed {
    fn fail(status: Option<u16>, error: Value) -> Self {
        Self {
            ok: false,
            status,
            error,
            official_cc_bootstrap: Value::Null,
            telemetry_error: None,
            dual_write_warning: None,
        }
    }
}

fn s(v: Option<&Value>) -> String {
    crate::handlers::slots::js::string_or_empty(v)
}

fn opt_str(v: Option<&Value>) -> Option<String> {
    v.filter(|x| truthy(Some(x))).map(|x| s(Some(x)))
}

fn lower_trim(v: Option<&Value>) -> Option<String> {
    let t = crate::handlers::slots::js::trim(&s(v)).to_lowercase();
    (!t.is_empty()).then_some(t)
}

/// `Object.assign(target, src)` for JSON objects.
pub fn assign(target: &mut Value, src: &Value) {
    if let (Some(t), Some(s)) = (target.as_object_mut(), src.as_object()) {
        for (k, v) in s {
            t.insert(k.clone(), v.clone());
        }
    }
}

fn set(target: &mut Value, k: &str, v: Value) {
    if !target.is_object() {
        *target = json!({});
    }
    if let Some(m) = target.as_object_mut() {
        m.insert(k.into(), v);
    }
}

/// `normalizeWarmupConfig(routing.warmup)` → `(enabled, target_rpm)`.
fn warmup_config(raw: Option<&Value>) -> (bool, f64) {
    let src = raw.filter(|v| v.is_object());
    let g = |k: &str| src.and_then(|s| s.get(k));
    let enabled = match g("enabled") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(v) => matches!(
            crate::handlers::slots::js::trim(&s(Some(v)))
                .to_lowercase()
                .as_str(),
            "true" | "1" | "yes" | "on"
        ),
    };
    let n = crate::handlers::slots::js::number(g("target_rpm"));
    let target = if !n.is_finite() || n <= 0.0 {
        30.0
    } else {
        n.clamp(1.0, 200.0)
    };
    (enabled, target)
}

/// `startWarmup(vm, { targetRpm, config })` (pool/account-warmup.mjs:83).
fn start_warmup(vm: &mut Value, target: f64, now_iso: &str) {
    let restarted = path(Some(vm), &["policy", "warmup"])
        .is_some_and(|w| w.is_object() && truthy(w.get("started_at")));
    if !vm.get("policy").is_some_and(Value::is_object) {
        set(vm, "policy", json!({}));
    }
    let policy = vm
        .get_mut("policy")
        .and_then(Value::as_object_mut)
        .expect("policy object");
    policy.insert(
        "warmup".into(),
        json!({
            "started_at": now_iso,
            "target_rpm": target,
            "accumulated_minutes": 0,
            "base_success_requests": 0,
            "events": [{ "at": now_iso, "kind": if restarted { "restart" } else { "start" }, "target_rpm": target }],
        }),
    );
    policy.insert("maxRpm".into(), json!(target));
    policy.insert("rpmOverride".into(), json!(true));
}

/// The `ensureVmSlotMachineProfile` call `persistOauthToVm` makes (oauth-credentials.mjs:1343).
pub fn persist_profile_hook(rt: Arc<dyn SlotCredRuntime>) -> vm2_oauth::import::MachineProfileHook {
    Arc::new(move |vm: &mut Value| {
        let c = vm.get("claude").cloned();
        let tz = crate::handlers::slots::summary::valid_timezone(path(
            Some(vm),
            &["proxy", "geo", "timezone"],
        ))
        .or_else(|| crate::handlers::slots::summary::valid_timezone(vm.get("timezone")));
        let ensured = rt.ensure_machine_profile(
            vm,
            opt_str(path(c.as_ref(), &["account_uuid"])).as_deref(),
            opt_str(path(c.as_ref(), &["email"])).as_deref(),
            opt_str(path(c.as_ref(), &["org_uuid"])).as_deref(),
            tz.as_deref(),
            false,
        );
        if let Some(p) = ensured.profile {
            if !truthy(vm.get("timezone")) && truthy(p.get("timezone")) {
                set(vm, "timezone", p["timezone"].clone());
            }
            if !truthy(vm.get("locale")) && truthy(p.get("locale")) {
                set(vm, "locale", p["locale"].clone());
            }
        }
    })
}

fn iso(ms: i64) -> String {
    vm2_slot::util::iso_from_ms(ms)
}

/// `commitImportedOauth({ vmId, vmPath, existing, oauth, ... })` → result; `existing` is updated in
/// place like Node's (the routes summarize it afterwards).
/// `prepare_slot` errors of the exit gate (`"proxy_required: …"` / `"proxy_unavailable: …"`):
/// the boot was refused before any container was touched.
fn exit_refusal_code(message: &str) -> Option<&'static str> {
    ["proxy_required", "proxy_unavailable"]
        .into_iter()
        .find(|c| message.starts_with(&format!("{c}:")))
}

pub async fn commit_imported_oauth(
    cx: &CommitCtx,
    existing: &mut Value,
    args: CommitArgs,
) -> Committed {
    let mut result = commit_grant(cx, existing, &args).await;
    if let Some(attempt) = &args.attempt {
        let observer = cx.rt.finish_oauth_import(attempt, result.ok).await;
        if let Some(e) = observer.filter(|v| truthy(Some(v))) {
            result.telemetry_error = Some(e);
        }
    }
    result
}

/// SAFEFIX H1: the refusal of an import onto a slot whose exit binding is inconsistent.
fn desynced_refusal() -> Committed {
    Committed::fail(
        Some(409),
        json!({
            "code": "proxy_desynced",
            "message": "slot exit binding is inconsistent (the proxy pool lists this slot under another exit); rebind it explicitly, then import again",
        }),
    )
}

enum CrossSlotConflict {
    None,
    /// Hard conflict: another live slot holds the exact same single-use `refresh_token` digest.
    DuplicateRefreshToken {
        conflict_slot_id: String,
    },
    /// Soft warning: another live schedulable slot holds a refreshable OAuth grant for the same `account_uuid`.
    DuplicateActiveAccount {
        conflict_slot_id: String,
    },
}

fn detect_cross_slot_oauth_conflict(
    cx: &CommitCtx,
    target_vm_id: &str,
    incoming_rt: &str,
    next_account_uuid: Option<&str>,
) -> CrossSlotConflict {
    let incoming_rt_trimmed = incoming_rt.trim();
    let incoming_rt_digest = if incoming_rt_trimmed.is_empty() {
        String::new()
    } else {
        vm2_oauth::journal::token_digest(incoming_rt_trimmed)
    };
    let next_uuid_lower = next_account_uuid
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(str::to_ascii_lowercase);
    if incoming_rt_digest.is_empty() && next_uuid_lower.is_none() {
        return CrossSlotConflict::None;
    }
    let (records, _) = vm2_slot::vm_file::scan_vm_records(&cx.lc.deps.store.vms_dir());
    let mut account_conflict: Option<String> = None;
    for (other_id, obj) in records {
        if other_id == target_vm_id {
            continue;
        }
        let other = to_serde(&JsValue::Object(obj));
        let status = crate::handlers::slots::js::trim(&s(other.get("status"))).to_lowercase();
        if matches!(status.as_str(), "deleted" | "deleting" | "stopped") {
            continue;
        }
        // Exact single-use refresh_token collisions are refused even if the other live slot is
        // temporarily marked `unschedulable` (e.g. AFO slot_judge quarantine) so a later restore
        // or background refresh never races on the same grant.
        if !incoming_rt_digest.is_empty()
            && let Some(other_cred) =
                vm2_oauth::credfile::read_worker_credential_file(&cx.home_dir(&other_id))
        {
            let other_rt_raw = s(other_cred
                .get("refresh_token")
                .or_else(|| other_cred.get("refreshToken")));
            let other_rt = crate::handlers::slots::js::trim(&other_rt_raw);
            if !other_rt.is_empty()
                && vm2_oauth::journal::token_digest(other_rt) == incoming_rt_digest
            {
                return CrossSlotConflict::DuplicateRefreshToken {
                    conflict_slot_id: other_id,
                };
            }
        }
        if truthy(other.get("unschedulable")) {
            continue;
        }
        if account_conflict.is_none()
            && !incoming_rt_digest.is_empty()
            && let Some(target_uuid) = &next_uuid_lower
            && truthy(path(Some(&other), &["claude", "has_refresh"]))
        {
            let other_uuid = opt_str(
                path(Some(&other), &["claude", "account_uuid"])
                    .filter(|v| truthy(Some(v)))
                    .or(other.get("account_uuid")),
            )
            .map(|u| u.trim().to_ascii_lowercase());
            if other_uuid.as_deref() == Some(target_uuid.as_str()) {
                account_conflict = Some(other_id);
            }
        }
    }
    match account_conflict {
        Some(conflict_slot_id) => CrossSlotConflict::DuplicateActiveAccount { conflict_slot_id },
        None => CrossSlotConflict::None,
    }
}

/// Same-account pre-flight staleness check mirroring SAFEFIX M3 (`package_import.rs`) so periodic
/// external sync loops (`afo-second-link`, `sub2api-account-export`) never boot a slot or clobber
/// a fresher rotated `refresh_token` on disk — including when the incoming payload omits
/// `expires_at` (`0`) or carries an `exported_at` older than `vm.claude.refreshed_at`.
fn stale_same_slot_import_reason(
    disk: &Value,
    incoming: &Value,
    raw_oauth: &Value,
    existing_vm: &Value,
    now_ms: i64,
) -> Option<&'static str> {
    if vm2_oauth::credfile::credential_newer_on_disk(disk, incoming) {
        return Some(
            "the slot's credential on disk is newer than the one being written (refreshed since); not overwritten",
        );
    }
    let rt_of = |v: &Value| {
        crate::handlers::slots::js::trim(&s(v
            .get("refresh_token")
            .or_else(|| v.get("refreshToken"))))
        .to_owned()
    };
    let d_rt = rt_of(disk);
    let i_rt = rt_of(incoming);
    if d_rt.is_empty() || i_rt.is_empty() || d_rt == i_rt {
        return None;
    }
    let d_exp = vm2_oauth::credfile::expires_at_to_ms(
        disk.get("expires_at").or_else(|| disk.get("expiresAt")),
    );
    let i_exp = vm2_oauth::credfile::expires_at_to_ms(
        incoming
            .get("expires_at")
            .or_else(|| incoming.get("expiresAt")),
    );
    if i_exp <= 0.0 && d_exp > now_ms as f64 {
        return Some(
            "the slot's credential on disk is live and unexpired while incoming credential lacks expires_at; pass force_overwrite=true to replace",
        );
    }
    let refreshed_ms = path(Some(existing_vm), &["claude", "refreshed_at"])
        .and_then(Value::as_str)
        .and_then(vm2_oauth::js::date_parse);
    let exported_ms = raw_oauth
        .get("exported_at")
        .or_else(|| incoming.get("exported_at"))
        .and_then(|v| {
            v.as_str().and_then(vm2_oauth::js::date_parse).or_else(|| {
                v.as_f64()
                    .filter(|n| n.is_finite() && *n > 0.0)
                    .map(|n| n as i64)
            })
        });
    if let (Some(r), Some(e)) = (refreshed_ms, exported_ms)
        && r > e
    {
        return Some(
            "the slot's credential on disk was refreshed after this export; not overwritten",
        );
    }
    None
}

async fn commit_grant(cx: &CommitCtx, existing: &mut Value, args: &CommitArgs) -> Committed {
    let rt = &cx.rt;
    let vm_id = args.vm_id.as_str();
    let oauth = &args.oauth;
    // SAFEFIX H1: refuse before anything is wiped or written (a native login boots nothing).
    if !args.from_native_login && rt.exit_binding_conflict(existing) {
        return desynced_refusal();
    }
    let prev_uuid = opt_str(
        path(Some(existing), &["claude", "account_uuid"])
            .filter(|v| truthy(Some(v)))
            .or(existing.get("account_uuid")),
    );
    let prev_email = lower_trim(
        path(Some(existing), &["claude", "email"])
            .filter(|v| truthy(Some(v)))
            .or(existing.get("email")),
    );
    let mut imported = imported_credential_from_oauth(oauth, existing, cx.now());
    let next_uuid = opt_str(imported.get("account_uuid"));
    let incoming_rt = crate::handlers::slots::js::trim(&s(imported
        .get("refresh_token")
        .or_else(|| oauth.get("refresh_token"))))
    .to_owned();
    let mut dual_write_warning: Option<Value> = None;
    match detect_cross_slot_oauth_conflict(cx, vm_id, &incoming_rt, next_uuid.as_deref()) {
        CrossSlotConflict::DuplicateRefreshToken { conflict_slot_id }
            if !args.allow_duplicate_refresh =>
        {
            tracing::warn!(
                vm_id = %vm_id,
                conflict_slot_id = %conflict_slot_id,
                source = %args.source,
                "refusing OAuth import: refresh_token already active on another slot"
            );
            return Committed::fail(
                Some(409),
                json!({
                    "code": "duplicate_refresh_token_conflict",
                    "conflict_slot_id": conflict_slot_id,
                    "message": format!(
                        "该 refresh_token 已在活跃槽位 {conflict_slot_id} 中使用，已拒绝双写导入以避免单次轮换令牌并发刷新吊销"
                    ),
                }),
            );
        }
        CrossSlotConflict::DuplicateActiveAccount { conflict_slot_id } => {
            tracing::warn!(
                vm_id = %vm_id,
                conflict_slot_id = %conflict_slot_id,
                source = %args.source,
                "OAuth import shares account_uuid with another active refreshable slot (dual-write risk)"
            );
            dual_write_warning = Some(json!({
                "code": "duplicate_active_oauth_account",
                "conflict_slot_id": conflict_slot_id,
                "source": args.source,
            }));
        }
        _ => {}
    }
    let next_email = lower_trim(imported.get("email"));
    let mut swapped = match (&prev_uuid, &next_uuid) {
        (Some(p), Some(n)) => p != n,
        (None, _) => matches!((&prev_email, &next_email), (Some(p), Some(n)) if p != n),
        _ => false,
    };
    if next_uuid.is_some() || next_email.is_some() || truthy(existing.get("machine_profile")) {
        let tz_hint = opt_str(
            path(Some(existing), &["proxy", "geo", "timezone"])
                .filter(|v| truthy(Some(v)))
                .or(existing.get("timezone")),
        );
        let ensured = rt.ensure_machine_profile(
            existing,
            next_uuid.as_deref(),
            opt_str(imported.get("email")).as_deref(),
            opt_str(imported.get("org_uuid")).as_deref(),
            tz_hint.as_deref(),
            false,
        );
        if ensured.account_changed && (prev_uuid.is_some() || prev_email.is_some()) {
            swapped = true;
        }
        if let Some(p) = &ensured.profile {
            if truthy(p.get("timezone")) {
                set(existing, "timezone", p["timezone"].clone());
            }
            if truthy(p.get("locale")) {
                set(existing, "locale", p["locale"].clone());
            }
        }
    }
    // Same-account external re-imports enforce `refuse_if_newer` before booting/touching the slot
    // (and again under the coordinator's locks in `write_credential_guarded` below) so periodic
    // stale `afo-second-link` / `sub2api-account-export` pushes cannot overwrite a rotated RT.
    let refuse_if_newer = !swapped && !args.from_native_login && !args.force_overwrite;
    if refuse_if_newer
        && let Some(disk) = vm2_oauth::credfile::read_worker_credential_file(&cx.home_dir(vm_id))
        && let Some(reason) =
            stale_same_slot_import_reason(&disk, &imported, oauth, existing, cx.now())
    {
        tracing::warn!(
            vm_id = %vm_id,
            source = %args.source,
            "refusing stale OAuth import pre-flight: slot already holds a newer rotated credential on disk"
        );
        return Committed::fail(
            Some(409),
            json!({
                "code": CREDENTIAL_NEWER_ON_DISK,
                "message": reason,
            }),
        );
    }
    let slot_dir = cx.slot_dir(vm_id);
    if swapped {
        rt.host_wipe_credentials(existing).await;
        vm2_oauth::credfile::wipe_slot_session_and_telemetry_state(&slot_dir);
    }
    if truthy(path(Some(existing), &["machine_profile", "device_id"])) {
        rt.sync_claude_profile_json(existing, swapped);
    }
    rt.adopt_pool_proxy(vm_id, existing);
    // Kernel readiness (KIN_CRS_MOCK is never set in vm2d). import-commit.mjs:335: the native
    // login terminal already authenticated in the live guest; saving its grant must not depend on
    // (or restart) an inference worker that may still be waiting for credentials.
    let native_login = args.from_native_login;
    let mut health: Option<Value> = None;
    let (desynced, legacy, ready) = if native_login {
        (false, false, true)
    } else {
        let desynced = rt.proxy_desynced(existing);
        if desynced {
            // SAFEFIX H1 (vm2d DIFFERENCES P6R-H1): Node reloads here (`reloadSlotReady`), a boot
            // that skips the exit gate. Nothing is booted: the slot keeps its container and exit;
            // the operator rebinds explicitly (proxies bind / allocate) and imports again.
            return desynced_refusal();
        }
        let legacy = rt.host_native(existing);
        health = if legacy {
            None
        } else {
            rt.kernel_health(existing, None).await
        };
        let ready = if legacy {
            let sock = s(path(Some(existing), &["runtime", "worker_socket"]));
            !sock.is_empty() && std::path::Path::new(&sock).exists()
        } else {
            rt.kernel_reachable(health.as_ref()) || rt.kernel_busy(health.as_ref())
        };
        (desynced, legacy, ready)
    };
    if desynced || !ready {
        let boot = rt.prepare_slot(existing, desynced || legacy).await;
        let runtime = match boot {
            Ok(r) => r,
            // The exit gate refused the boot (no exit / bound exit unusable): 409 with its code.
            Err(message) if exit_refusal_code(&message).is_some() => {
                let code = exit_refusal_code(&message).unwrap_or_default();
                return Committed::fail(Some(409), json!({ "code": code, "message": message }));
            }
            Err(message) => {
                return Committed::fail(
                    Some(502),
                    json!({ "code": "worker_start_failed", "message": message }),
                );
            }
        };
        match cx.patch(vm_id, json!({ "runtime": runtime, "status": "running" })) {
            Some(written) => assign(existing, &written),
            None => {
                set(existing, "runtime", runtime);
                set(existing, "status", json!("running"));
            }
        }
        if !legacy {
            if let Some(h) = rt.kernel_health(existing, None).await {
                health = Some(h);
            }
        }
    }
    // import-commit.mjs:373: a native login with no kernel evidence at all (no active CRAG
    // manifest, no live process, no observed capabilities or version) keeps the slot's profile.
    let no_kernel_evidence = native_login
        && !rt.active_crag_manifest(existing)
        && !rt.kernel_process_up(health.as_ref())
        && !matches!(
            health
                .as_ref()
                .and_then(|h| h.get("capabilities"))
                .or_else(|| path(Some(existing), &["workerStatus", "capabilities"])),
            Some(Value::Array(_))
        )
        && !health
            .as_ref()
            .is_some_and(|h| truthy(h.get("software_version")) || truthy(h.get("version")));
    let supports = if no_kernel_evidence {
        truthy(existing.get("machine_profile"))
    } else {
        rt.kernel_supports_machine_profile(existing, health.as_ref())
    };
    let include = truthy(existing.get("machine_profile")) && supports;
    let profile_src = if include {
        let mp = existing
            .get("machine_profile")
            .cloned()
            .unwrap_or(Value::Null);
        set(
            &mut imported,
            "machineProfile",
            to_public_slot_machine_profile(&mp),
        );
        MachineProfileSource::Explicit(mp)
    } else {
        if let Some(m) = imported.as_object_mut() {
            m.shift_remove("machineProfile");
        }
        MachineProfileSource::Exclude
    };
    // importWorkerCredential: up to 30 attempts, 100 ms apart.
    // Re-checked atomically under host + go locks via `refuse_if_newer`.
    let mut imported_ok = false;
    for attempt in 0..30 {
        let wrote = cx
            .write_credential_guarded(vm_id, &imported, profile_src.clone(), refuse_if_newer)
            .await;
        match wrote {
            Ok(true) => {
                if rt.host_sync_credentials(existing).await.is_ok() {
                    imported_ok = true;
                    break;
                }
            }
            Err(e) if e.code == CREDENTIAL_NEWER_ON_DISK => {
                tracing::warn!(
                    vm_id = %vm_id,
                    source = %args.source,
                    "refusing stale OAuth import: slot already holds a newer rotated credential on disk"
                );
                return Committed::fail(
                    Some(409),
                    json!({
                        "code": CREDENTIAL_NEWER_ON_DISK,
                        "message": e.message,
                    }),
                );
            }
            _ => {}
        }
        if attempt < 29 && cx.import_retry_ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(cx.import_retry_ms)).await;
        }
    }
    if !imported_ok {
        return Committed::fail(
            Some(500),
            json!({
                "type": "worker_error",
                "code": "worker_credential_import_failed",
                "message": "凭证导入未完成，请检查 VM 连接后重试面板导入",
            }),
        );
    }
    // withVmLock(vmPath): persistOauthToVm, cooldowns, account rebind, warm-up, name.
    let mode_raw = {
        let m = s(imported.get("mode"));
        if m.is_empty() {
            credential_mode_from_oauth(oauth).to_owned()
        } else {
            m
        }
    };
    let setup_registration = is_official_setup_token_mode(&mode_raw)
        || (is_setup_token_mode(&mode_raw)
            && (oauth.get("oauth_registration") == Some(&json!("console"))
                || oauth.get("flavor") == Some(&json!("setup_token"))));
    let mut to_persist = imported.clone();
    {
        let source = if !args.source.is_empty() {
            json!(args.source)
        } else {
            opt_str(oauth.get("source"))
                .map(Value::String)
                .unwrap_or(json!("sessionKey-cookie-auth"))
        };
        let ty = imported
            .get("type")
            .filter(|v| truthy(Some(v)))
            .or(imported.get("mode"))
            .cloned()
            .unwrap_or(Value::Null);
        let m = to_persist.as_object_mut().expect("credential object");
        m.insert("source".into(), source);
        m.insert("mode".into(), json!(mode_raw));
        m.insert("type".into(), ty);
        m.insert(
            "oauth_registration".into(),
            json!(if setup_registration {
                "console"
            } else {
                "oauth"
            }),
        );
    }
    let rt2 = Arc::clone(&cx.rt);
    let (cx2, id2, actor) = (cx.clone(), vm_id.to_owned(), args.actor.clone());
    let (prev_uuid2, next_uuid2) = (prev_uuid.clone(), next_uuid.clone());
    let imported_key = vm2_schedcfg::claude::resolve_account_session_key(&imported);
    let name = args.name.clone();
    let locked = cx
        .lc
        .exec
        .run(vm_id, move || async move {
            let cx = cx2;
            let id = id2.as_str();
            let now = cx.now();
            if let Some(mut vm) = cx.read(id) {
                let calls = persist_oauth_to_vm(
                    &mut vm,
                    &to_persist,
                    &PersistOptions {
                        accept_live_grant: true,
                        operator_import: true,
                        actor: Some(if actor.is_empty() {
                            "operator".into()
                        } else {
                            actor
                        }),
                        machine_profile: Some(persist_profile_hook(Arc::clone(&rt2))),
                    },
                    now,
                );
                cx.write(id, &vm);
                for c in calls {
                    rt2.lifecycle(c);
                }
            }
            let fresh = cx.read(id);
            let account_id = fresh
                .as_ref()
                .filter(|vm| truthy(vm.pointer("/claude/account_uuid")))
                .map(vm2_schedcfg::claude::resolve_account_session_key)
                .or_else(|| (!imported_key.is_empty()).then_some(imported_key))
                .unwrap_or_else(|| id.to_owned());
            rt2.clear_auth_cooldowns(id, &account_id);
            if truthy(path(fresh.as_ref(), &["claude", "account_uuid"])) {
                rt2.rebind_account(
                    &account_id,
                    id,
                    opt_str(path(fresh.as_ref(), &["claude", "email"])).as_deref(),
                );
            }
            let mut warmup_started = false;
            let (enabled, target) = warmup_config(rt2.routing().get("warmup"));
            if enabled
                && next_uuid2.is_some()
                && next_uuid2 != prev_uuid2
                && let Some(mut rec) = cx.read(id)
            {
                start_warmup(&mut rec, target, &iso(now));
                cx.write(id, &rec);
                rt2.set_max_rpm(&account_id, target);
                warmup_started = true;
            }
            let refreshed = cx.read(id).unwrap_or(Value::Null);
            let renamed = match name.filter(|n| truthy(Some(n))) {
                Some(n) if refreshed.get("name") != Some(&n) => {
                    let written = cx.patch(id, json!({ "name": n.clone() }));
                    Some((written.unwrap_or(refreshed.clone()), n))
                }
                _ => None,
            };
            (refreshed, renamed, warmup_started)
        })
        .await;
    let (refreshed, renamed, warmup_started) = match locked {
        Ok(v) => v,
        Err(e) => {
            return Committed::fail(
                Some(409),
                json!({ "code": "migration_busy", "message": e.to_string() }),
            );
        }
    };
    match renamed {
        Some((written, n)) => {
            assign(existing, &written);
            set(existing, "name", n);
        }
        None => assign(existing, &refreshed),
    }
    let account_key = truthy(path(Some(existing), &["claude", "account_uuid"]))
        .then(|| vm2_schedcfg::claude::resolve_account_session_key(existing));
    rt.credential_imported(vm_id, account_key.as_deref()).await;
    // Slot registry + lifecycle.
    let email = opt_str(path(Some(existing), &["claude", "email"]))
        .or_else(|| opt_str(imported.get("email")));
    let ensured_slot = rt.ensure_slot(
        vm_id,
        email.as_deref(),
        opt_str(existing.get("name")).as_deref(),
    );
    let mode = opt_str(imported.get("mode"))
        .or_else(|| opt_str(path(Some(existing), &["claude", "mode"])))
        .unwrap_or_else(|| credential_mode_from_oauth(oauth).to_owned());
    let account = opt_str(path(Some(existing), &["claude", "account_uuid"]))
        .or_else(|| opt_str(imported.get("account_uuid")));
    let secret = [
        imported.get("api_key"),
        imported.get("refresh_token"),
        imported.get("access_token"),
        oauth.get("refresh_token"),
        oauth.get("access_token"),
    ]
    .into_iter()
    .find_map(opt_str);
    let key = derive_credential_key(
        "anthropic",
        account.as_deref(),
        None,
        email.as_deref(),
        secret.as_deref(),
        Some(&mode),
    )
    .unwrap_or_else(|| format!("anthropic:slot:{vm_id}"));
    let load_source = [&args.load_source, &args.source]
        .into_iter()
        .find(|v| !v.is_empty())
        .cloned()
        .or_else(|| opt_str(oauth.get("source")))
        .unwrap_or_else(|| {
            if native_login {
                "native_login".into()
            } else {
                "oauth_import".into()
            }
        });
    rt.lifecycle(TrackerCall::CredentialLoaded(CredentialLoaded {
        slot_id: vm_id.to_owned(),
        provider: "anthropic".into(),
        credential_key: key,
        auth_method: mode.clone(),
        external_account_id: account,
        email: email.clone(),
        owner_user_id: opt_str(existing.get("owner_user_id")),
        load_source: Some(load_source),
        actor: Some(if args.actor.is_empty() {
            "operator".into()
        } else {
            args.actor.clone()
        }),
        slot_code: ensured_slot
            .as_ref()
            .and_then(|v| opt_str(v.get("slot_code"))),
        healthy: existing.get("schedulable") != Some(&json!(false)),
    }));
    rt.sync_claude_profile_json(existing, false);
    let mp_tz = path(Some(existing), &["machine_profile", "timezone"]).cloned();
    if let Some(tz) = mp_tz.filter(|v| truthy(Some(v))) {
        if existing.get("timezone") != Some(&tz) {
            let mut fields = Map::new();
            fields.insert("timezone".into(), tz.clone());
            let loc = path(Some(existing), &["machine_profile", "locale"]).cloned();
            if let Some(l) = loc.clone().filter(|v| truthy(Some(v))) {
                fields.insert("locale".into(), l);
            }
            match cx.patch(vm_id, Value::Object(fields)) {
                Some(p) => assign(existing, &p),
                None => {
                    set(existing, "timezone", tz);
                    if let Some(l) = loc.filter(|v| truthy(Some(v))) {
                        set(existing, "locale", l);
                    }
                }
            }
        }
    }
    rt.sync_identity_timezone(existing, None).await;
    rt.write_seed_files(existing, None, None);
    let native = rt.host_native(existing);
    if !native {
        // import-commit.mjs:557: `publish: !fromNativeLogin`.
        rt.write_kernel_config(
            existing,
            !native_login,
            health.as_ref().and_then(|h| h.get("capabilities")),
        );
    }
    rt.host_sync_claude_profile(existing).await;
    if swapped {
        let epoch = crate::handlers::slots::js::number(existing.get("slot_epoch"));
        let next = if epoch.is_finite() { epoch } else { 0.0 } + 1.0;
        match cx.patch(vm_id, json!({ "slot_epoch": next })) {
            Some(p) => assign(existing, &p),
            None => set(existing, "slot_epoch", json!(next)),
        }
        rt.delete_sticky(vm_id).await;
        rt.reset_session_state(vm_id, prev_uuid.as_deref(), next);
    }
    if warmup_started {
        rt.sync_config_now("warmup_start").await;
    }
    let client_sync = rt.client_credentials_sync(existing).await;
    if !truthy(client_sync.get("ok")) {
        let status = client_sync
            .get("status")
            .and_then(Value::as_u64)
            .map(|n| n as u16);
        return Committed::fail(
            status,
            client_sync.get("error").cloned().unwrap_or(Value::Null),
        );
    }
    if existing.get("schedulable") != Some(&json!(false)) {
        rt.unrest_node(vm_id).await;
    }
    let mut swap_health = health.clone();
    if swapped && swap_health.is_none() && !native {
        swap_health = rt.kernel_health(existing, Some(800)).await;
    }
    let principal = crate::handlers::slots::js::trim(&s(swap_health.as_ref().and_then(|h| {
        h.get("principal_account_uuid")
            .filter(|v| truthy(Some(v)))
            .or_else(|| path(Some(h), &["principal", "principal_account_uuid"]))
    })))
    .to_owned();
    let drifted = !principal.is_empty()
        && next_uuid.as_deref().is_some_and(|n| {
            principal.to_lowercase() != crate::handlers::slots::js::trim(n).to_lowercase()
        });
    let live_up = rt.kernel_reachable(swap_health.as_ref()) || rt.kernel_busy(swap_health.as_ref());
    if (swapped || drifted) && !native {
        // import-commit.mjs:622: a native login only resets a kernel that is up.
        if live_up || !native_login {
            rt.kernel_slot_reset(existing, swap_health.as_ref()).await;
        }
        if live_up {
            let n = |k: &str| {
                let v =
                    crate::handlers::slots::js::number(swap_health.as_ref().and_then(|h| h.get(k)));
                if v.is_finite() { v } else { 0.0 }
            };
            let jobs =
                rt.wrap_hop_inflight(existing) + n("active") + n("waiting") + n("active_requests");
            if rt.kernel_busy(swap_health.as_ref()) || jobs > 0.0 {
                rt.reload_kernel_when_idle(existing);
            } else {
                rt.restart_kernel(existing).await;
            }
        }
    }
    let cc_unsupported = !rt.host_supports_official_cc(existing);
    let skip_cc = args.skip_official_cc
        || cc_unsupported
        || normalize_credential_mode(&mode_raw) != vm2_oauth::mode::CREDENTIAL_OAUTH;
    let official_cc = if skip_cc {
        json!({
            "scheduled": false,
            "reason": if cc_unsupported {
                "remote_unsupported"
            } else if args.skip_official_cc {
                "credential_edit"
            } else {
                "credential_mode_unsupported"
            },
        })
    } else {
        rt.schedule_official_cc(
            vm_id,
            &mode_raw,
            opt_str(imported.get("account_uuid")).as_deref(),
            opt_str(imported.get("email")).as_deref(),
        )
    };
    if !truthy(official_cc.get("scheduled")) && can_official_usage(&mode_raw) {
        rt.probe_usage(vm_id);
    }
    Committed {
        ok: true,
        status: None,
        error: Value::Null,
        official_cc_bootstrap: official_cc,
        telemetry_error: None,
        dual_write_warning,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_same_slot_import_blocks_older_dateless_and_pre_refresh_exports() {
        let now_ms = 1_700_000_000_000_i64;
        let disk = json!({
            "access_token": "sk-ant-oat01-live",
            "refresh_token": "sk-ant-ort01-rotated-v2",
            "expires_at": now_ms + 3_600_000,
        });
        let existing_vm = json!({
            "claude": { "refreshed_at": "2026-12-27T16:00:00Z" }
        });

        // 1. Older expires_at -> refused
        let older = json!({
            "refresh_token": "sk-ant-ort01-stale-v1",
            "expires_at": now_ms + 1_000_000,
        });
        assert!(
            stale_same_slot_import_reason(&disk, &older, &older, &existing_vm, now_ms).is_some()
        );

        // 2. Dateless (expires_at = 0 / missing) over unexpired live rotated RT -> refused
        let dateless = json!({
            "refresh_token": "sk-ant-ort01-stale-v1",
            "expires_at": 0,
        });
        assert!(
            stale_same_slot_import_reason(&disk, &dateless, &dateless, &existing_vm, now_ms)
                .is_some()
        );

        // 3. Export timestamp older than vm.claude.refreshed_at -> refused
        let older_export = json!({
            "refresh_token": "sk-ant-ort01-stale-v1",
            "expires_at": now_ms + 4_000_000,
            "exported_at": "2026-12-27T15:00:00Z",
        });
        assert!(
            stale_same_slot_import_reason(
                &disk,
                &older_export,
                &older_export,
                &existing_vm,
                now_ms
            )
            .is_some()
        );

        // 4. Same refresh_token (idempotent re-sync) -> allowed
        let same_rt = json!({
            "refresh_token": "sk-ant-ort01-rotated-v2",
            "expires_at": 0,
        });
        assert!(
            stale_same_slot_import_reason(&disk, &same_rt, &same_rt, &existing_vm, now_ms)
                .is_none()
        );

        // 5. Fresher rotated token (newer expires_at, no stale exported_at) -> allowed
        let fresher = json!({
            "refresh_token": "sk-ant-ort01-rotated-v3",
            "expires_at": now_ms + 7_200_000,
        });
        assert!(
            stale_same_slot_import_reason(&disk, &fresher, &fresher, &existing_vm, now_ms)
                .is_none()
        );

        // 6. Expired disk credential can be replaced even by dateless manual paste
        let expired_disk = json!({
            "refresh_token": "sk-ant-ort01-expired",
            "expires_at": now_ms - 60_000,
        });
        assert!(
            stale_same_slot_import_reason(&expired_disk, &dateless, &dateless, &json!({}), now_ms)
                .is_none()
        );
    }
}
