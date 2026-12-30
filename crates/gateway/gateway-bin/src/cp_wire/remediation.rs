//! Account Remediation Reconciler, AFO Sync Outbox Dispatcher, Safe Resource Reaper,
//! Recovery Hook (`POST /api/integration/v1/remediation/recover`), and Integration Route wrapper.

use crate::cp_wire::gemini::GeminiPlane;
use crate::cp_wire::notify::ProcessNotify;
use crate::cp_wire::slots::ResyncCallback;
use async_trait::async_trait;
use hmac::{Hmac, Mac};
use http::StatusCode;
use scheduler_core::SchedulerEngine;
use scheduler_proto::{
    CredentialHealthMode, HealthCredentialReplacedRequest, HealthShadowReportResponse, NodeKey,
    UnrestRequest,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::Sha256;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::{info, warn};
use vm2_jobs::{JobOutcome, JobRunner, JobSpec, job};
use vm2_notify::templates::{
    RemediationAlertItem, render_remediation_alert_message, render_remediation_batch_summary,
};
use vm2_panel::ext::{BodySanitizer, IntegrationExt, IntegrationRoute, SanitizeError};
use vm2_panel::handlers::remediation::RemediationRecoveryHook;
use vm2_panel::notify::NotifyService;
use vm2_store::Store as Vm2Store;
use vm2_store::repos::remediation::{
    NewRemediationAction, PoolWatermark, RemediationActionRow, classify_severity,
};

pub const AFO_WEBHOOK_SETTING_KEY: &str = "afo_remediation_webhook";
pub const REAPER_CONFIG_SETTING_KEY: &str = "remediation_reaper_config";
pub const AFO_SUPPLIER_TAGS_KEY: &str = "afo_supplier_tags";
pub const MAX_OUTBOX_ATTEMPTS: i32 = 10;

/// Hot-reloadable AFO webhook config stored in `settings['afo_remediation_webhook']`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AfoWebhookConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub secret: String,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
}

fn default_timeout_ms() -> u64 {
    10_000
}

/// Hot-reloadable safe reaper config stored in `settings['remediation_reaper_config']`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReaperConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_dry_run")]
    pub dry_run: bool,
    #[serde(default = "default_grace_hours")]
    pub grace_hours: i64,
}

fn default_dry_run() -> bool {
    true
}

fn default_grace_hours() -> i64 {
    72
}

impl Default for ReaperConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            dry_run: true,
            grace_hours: 72,
        }
    }
}

/// Ownership classification resolved from `vms.origin` and `settings['afo_supplier_tags']`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnershipInfo {
    pub ownership_type: String,
    pub supplier_id: Option<String>,
    pub supplier_name: Option<String>,
}

/// Mask an email address as `ab***@domain.com` (keeping at most 2 leading chars of local part).
pub fn mask_email(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return String::new();
    }
    let Some((local, domain)) = s.split_once('@') else {
        let prefix: String = s.chars().take(2).collect();
        return format!("{prefix}***");
    };
    let prefix: String = local.chars().take(2).collect();
    format!("{prefix}***@{domain}")
}

/// Returns true when a supplier tag entry represents a platform-owned pool/group
/// (e.g. `supplier_id = "platform-self"` / `"platform-zero"` / `"__platform__"`)
/// rather than an external third-party supplier.
pub fn is_platform_owned_tag(supplier_id: Option<&str>, supplier_name: Option<&str>) -> bool {
    if let Some(sid) = supplier_id.map(str::trim).filter(|s| !s.is_empty()) {
        let lower = sid.to_ascii_lowercase();
        if lower == "__platform__"
            || lower == "platform"
            || lower.starts_with("platform-")
            || lower.starts_with("platform_")
        {
            return true;
        }
        return false;
    }
    if let Some(sname) = supplier_name.map(str::trim).filter(|s| !s.is_empty()) {
        if sname.starts_with("平台自有") {
            return true;
        }
    }
    false
}

/// Resolve account ownership from `vms.origin` and `settings['afo_supplier_tags']`.
pub fn resolve_ownership(
    platform: &str,
    node_id: &str,
    vm_id: Option<&str>,
    vm_origin: Option<&str>,
    supplier_tags: &Value,
) -> OwnershipInfo {
    let tags = supplier_tags.as_object();
    let candidate_keys: Vec<String> = match platform {
        "gemini" => vec![format!("gemini:{node_id}")],
        _ => {
            let mut ks = Vec::new();
            if let Some(vid) = vm_id.filter(|v| !v.is_empty()) {
                ks.push(format!("vm:{vid}"));
            }
            ks.push(format!("vm:{node_id}"));
            ks.push(format!("account:{node_id}"));
            ks
        }
    };

    if let Some(map) = tags {
        for key in &candidate_keys {
            if let Some(entry) = map.get(key).and_then(Value::as_object) {
                let sid = entry
                    .get("supplier_id")
                    .or_else(|| entry.get("supplierId"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let sname = entry
                    .get("supplier_name")
                    .or_else(|| entry.get("supplierName"))
                    .or_else(|| entry.get("name"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                if sid.is_some() || sname.is_some() {
                    let ownership_type = if is_platform_owned_tag(sid.as_deref(), sname.as_deref())
                    {
                        "owned"
                    } else {
                        "supplier"
                    };
                    return OwnershipInfo {
                        ownership_type: ownership_type.into(),
                        supplier_id: sid,
                        supplier_name: sname,
                    };
                }
            }
        }
    }

    if let Some(origin) = vm_origin.map(str::trim) {
        if matches!(
            origin.to_ascii_lowercase().as_str(),
            "supplier" | "afo" | "external"
        ) {
            return OwnershipInfo {
                ownership_type: "supplier".into(),
                supplier_id: None,
                supplier_name: Some(origin.to_owned()),
            };
        }
    }

    OwnershipInfo {
        ownership_type: "owned".into(),
        supplier_id: None,
        supplier_name: None,
    }
}

/// Compute HMAC-SHA256 signature over `"{timestamp}.{event_id}.{body}"` -> `"sha256=<hex>"`.
pub fn compute_afo_hmac_signature(
    secret: &str,
    timestamp: i64,
    event_id: &str,
    body: &str,
) -> String {
    let mut mac =
        <Hmac<Sha256> as Mac>::new_from_slice(secret.as_bytes()).expect("hmac accepts any key");
    mac.update(format!("{timestamp}.{event_id}.{body}").as_bytes());
    let digest = mac.finalize().into_bytes();
    let hex_sig: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("sha256={hex_sig}")
}

/// Exponential backoff in seconds: `15 * 2^(attempts - 1)`, capped at 3600s (1 hour).
pub fn outbox_backoff_secs(attempts: i32) -> i64 {
    let shift = attempts.saturating_sub(1).clamp(0, 10) as u32;
    (15i64.saturating_mul(1i64 << shift)).min(3600)
}

/// Enforce that a node with an open Class-A banned remediation action cannot be recovered
/// unless `force_unban == true`.
pub fn check_class_a_force_unban_guard(
    open_actions: &[RemediationActionRow],
    force_unban: bool,
) -> Result<(), (StatusCode, &'static str, String)> {
    if !force_unban && open_actions.iter().any(|a| a.severity_class == "A") {
        return Err((
            StatusCode::CONFLICT,
            "class_a_banned_requires_force_unban",
            "Node has an open Class-A banned remediation action; pass force_unban=true to override"
                .into(),
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn build_afo_event_base(
    event_id: &str,
    event_type: &str,
    platform: &str,
    pool: &str,
    node_type: &str,
    node_id: &str,
    vm_id: Option<&str>,
    supplier_id: Option<&str>,
    supplier_name: Option<&str>,
    evidence_summary: &str,
    actions_taken: &[String],
    pool_active: i64,
    pool_total: i64,
) -> Map<String, Value> {
    let external_id = if platform == "claude" {
        vm_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(node_id)
    } else {
        node_id
    };
    let mut obj = Map::new();
    obj.insert("event_id".into(), json!(event_id));
    obj.insert("event_type".into(), json!(event_type));
    obj.insert("platform".into(), json!(platform));
    obj.insert("pool".into(), json!(pool));
    obj.insert("node_type".into(), json!(node_type));
    obj.insert("node_id".into(), json!(node_id));
    obj.insert("external_id".into(), json!(external_id));
    if platform == "claude" {
        obj.insert("vm_id".into(), json!(vm_id));
    }
    obj.insert("supplier_id".into(), json!(supplier_id));
    obj.insert("supplier_name".into(), json!(supplier_name));
    obj.insert("supplier_user_id".into(), json!(supplier_id));
    obj.insert("evidence_summary".into(), json!(evidence_summary));
    obj.insert("remediation_action".into(), json!(actions_taken.join(",")));
    obj.insert("actions_taken".into(), json!(actions_taken));
    obj.insert("pool_active".into(), json!(pool_active));
    obj.insert("pool_total".into(), json!(pool_total));
    obj.insert(
        "pool_watermark".into(),
        json!({ "active": pool_active, "total": pool_total }),
    );
    obj
}

/// Build the AFO webhook JSON payload for `account.class_a_banned` / `account.class_b_action_required`.
#[allow(clippy::too_many_arguments)]
pub fn build_remediation_event_payload(
    event_id: &str,
    event_type: &str,
    platform: &str,
    pool: &str,
    node_type: &str,
    node_id: &str,
    vm_id: Option<&str>,
    email_masked: &str,
    ownership: &OwnershipInfo,
    severity_class: &str,
    reason_code: &str,
    evidence_summary: &str,
    action_url: &str,
    actions_taken: &[String],
    pool_active: i64,
    pool_total: i64,
) -> Value {
    build_remediation_event_payload_with_risk(
        event_id,
        event_type,
        platform,
        pool,
        node_type,
        node_id,
        vm_id,
        email_masked,
        ownership,
        severity_class,
        reason_code,
        evidence_summary,
        action_url,
        actions_taken,
        pool_active,
        pool_total,
        &[],
    )
}

/// Build the AFO webhook JSON payload with supplier remediation metadata
/// (`recommended_action` and `proxy_risk_flags`).
#[allow(clippy::too_many_arguments)]
pub fn build_remediation_event_payload_with_risk(
    event_id: &str,
    event_type: &str,
    platform: &str,
    pool: &str,
    node_type: &str,
    node_id: &str,
    vm_id: Option<&str>,
    email_masked: &str,
    ownership: &OwnershipInfo,
    severity_class: &str,
    reason_code: &str,
    evidence_summary: &str,
    action_url: &str,
    actions_taken: &[String],
    pool_active: i64,
    pool_total: i64,
    proxy_risk_flags: &[String],
) -> Value {
    let mut obj = build_afo_event_base(
        event_id,
        event_type,
        platform,
        pool,
        node_type,
        node_id,
        vm_id,
        ownership.supplier_id.as_deref(),
        ownership.supplier_name.as_deref(),
        evidence_summary,
        actions_taken,
        pool_active,
        pool_total,
    );
    let recommended_action = vm2_gemini_admin::envview::derive_recommended_action(
        false,
        reason_code,
        "",
        proxy_risk_flags,
    );
    obj.insert("email_masked".into(), json!(email_masked));
    obj.insert("ownership_type".into(), json!(ownership.ownership_type));
    obj.insert("severity_class".into(), json!(severity_class));
    obj.insert("reason_code".into(), json!(reason_code));
    obj.insert("action_url".into(), json!(action_url));
    obj.insert("recommended_action".into(), json!(recommended_action));
    obj.insert("proxy_risk_flags".into(), json!(proxy_risk_flags));
    Value::Object(obj)
}

/// Build the AFO webhook JSON payload for `account.recovered`.
#[allow(clippy::too_many_arguments)]
pub fn build_recovered_event_payload(
    event_id: &str,
    platform: &str,
    pool: &str,
    node_type: &str,
    node_id: &str,
    vm_id: Option<&str>,
    supplier_id: Option<&str>,
    supplier_name: Option<&str>,
    evidence_summary: &str,
    actions_taken: &[String],
    pool_active: i64,
    pool_total: i64,
    resolved_actions: u64,
    cleared_health_rows: u64,
    trigger_recheck: bool,
    recovered_at: i64,
) -> Value {
    let mut obj = build_afo_event_base(
        event_id,
        "account.recovered",
        platform,
        pool,
        node_type,
        node_id,
        vm_id,
        supplier_id,
        supplier_name,
        evidence_summary,
        actions_taken,
        pool_active,
        pool_total,
    );
    obj.insert("resolved_actions".into(), json!(resolved_actions));
    obj.insert("cleared_health_rows".into(), json!(cleared_health_rows));
    obj.insert("trigger_recheck".into(), json!(trigger_recheck));
    obj.insert("recovered_at".into(), json!(recovered_at));
    Value::Object(obj)
}

fn claude_related_ids(canonical: &str, vm_id: Option<&str>, raw: &str) -> Vec<String> {
    let mut ids = vec![canonical.to_owned()];
    if let Some(vid) = vm_id.filter(|v| !v.is_empty() && *v != canonical) {
        ids.push(vid.to_owned());
    }
    if !raw.is_empty() && !ids.iter().any(|id| id == raw) {
        ids.push(raw.to_owned());
    }
    ids
}

fn default_action_url(platform: &str, reason_code: &str) -> &'static str {
    match (platform, reason_code) {
        ("gemini", "verify_account") => "https://accounts.google.com/ServiceLogin",
        ("gemini", "account_banned") => "https://support.google.com/accounts/contact/disabled2",
        ("claude", "account_banned") => "https://claude.ai/",
        (
            "openai" | "codex",
            "account_banned" | "credential_revoked" | "reauth" | "verify_account",
        ) => "https://chatgpt.com/",
        _ => "",
    }
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Shared runtime backing the 3 remediation background jobs and the recovery endpoint.
pub struct RemediationRuntime {
    pub store: Vm2Store,
    pub engine: Arc<SchedulerEngine>,
    pub gemini_plane: Arc<GeminiPlane>,
    pub notify_svc: Arc<NotifyService>,
    pub notify_backend: Arc<ProcessNotify>,
    pub on_resync: ResyncCallback,
    pub public_base_url: String,
    pub http: reqwest::Client,
    pub slots: std::sync::OnceLock<Arc<crate::cp_wire::slots::SlotPlane>>,
    pub usage: std::sync::OnceLock<Arc<crate::cp_wire::usage::Usage>>,
    pub p6r: std::sync::OnceLock<Arc<crate::cp_wire::p6r::P6Runtime>>,
    /// The routing document the gateway serves right now.
    pub routing: Arc<dyn Fn() -> Value + Send + Sync>,
}

/// `failover.account_auto_stop`: off unless it is exactly `true`.
fn auto_stop_enabled(routing: &Value) -> bool {
    routing.pointer("/failover/account_auto_stop") == Some(&Value::Bool(true))
}

/// The verdicts of a platform may stop accounts only while its health mode is `enforce` and no
/// fleet-wide incident is open (`platform`: `claude`, `codex`, `gemini`).
fn may_stop(health: &HealthShadowReportResponse, platform: &str) -> bool {
    health.platforms.iter().any(|p| {
        p.platform == platform && p.mode == CredentialHealthMode::Enforce && !p.breaker_tripped
    })
}

impl RemediationRuntime {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        store: Vm2Store,
        engine: Arc<SchedulerEngine>,
        gemini_plane: Arc<GeminiPlane>,
        notify_svc: Arc<NotifyService>,
        notify_backend: Arc<ProcessNotify>,
        on_resync: ResyncCallback,
        public_base_url: Option<String>,
        routing: Arc<dyn Fn() -> Value + Send + Sync>,
    ) -> Arc<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default();
        Arc::new(Self {
            store,
            engine,
            gemini_plane,
            notify_svc,
            notify_backend,
            on_resync,
            public_base_url: public_base_url.unwrap_or_default(),
            http,
            slots: std::sync::OnceLock::new(),
            usage: std::sync::OnceLock::new(),
            p6r: std::sync::OnceLock::new(),
            routing,
        })
    }

    pub fn attach_vm_planes(
        &self,
        slots: Arc<crate::cp_wire::slots::SlotPlane>,
        usage: Arc<crate::cp_wire::usage::Usage>,
        p6r: Arc<crate::cp_wire::p6r::P6Runtime>,
    ) {
        let _ = self.slots.set(slots);
        let _ = self.usage.set(usage);
        let _ = self.p6r.set(p6r);
    }

    /// Read current `unschedulable.reason` from disk `vms/<vm_id>/vm.json`, if any.
    fn read_disk_vm_unschedulable(&self, vm_id: &str) -> (bool, Option<String>) {
        let Some(slots) = self.slots.get() else {
            return (false, None);
        };
        let Some(mut rec) = slots.vm_store.read(vm_id).ok().flatten() else {
            return (false, None);
        };
        vm2_slot::schedule_state::migrate_schedule_record(&mut rec);
        let sched_off = rec
            .get("schedule_off")
            .and_then(vm2_slot::jscompat_local::json::JsValue::as_bool)
            .unwrap_or(false);
        let reason = rec
            .get("unschedulable")
            .and_then(|u| u.get("reason"))
            .and_then(vm2_slot::jscompat_local::json::JsValue::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned);
        (sched_off, reason)
    }

    /// Clear credential/remediation `unschedulable` markers on disk `vms/<vm_id>/vm.json`
    /// without overriding an explicit operator `schedule_off: true`.
    async fn clear_disk_vm_unschedulable(&self, vm_id: &str, force_unban: bool) -> bool {
        use vm2_slot::jscompat_local::json::JsValue;
        let Some(slots) = self.slots.get() else {
            return false;
        };
        let now = vm2_jscompat::time::now_millis() as i64;
        slots
            .lifecycle
            .patch_record(vm_id, move |vm| {
                vm2_slot::schedule_state::migrate_schedule_record(vm);
                let mut mutated = false;
                if force_unban {
                    let quarantined = vm
                        .get("lifecycle")
                        .and_then(|l| l.get("state"))
                        .and_then(JsValue::as_str)
                        == Some("quarantined");
                    if quarantined {
                        vm.remove("lifecycle");
                        mutated = true;
                    }
                    if vm.get("auto_stop").is_some_and(JsValue::truthy) {
                        vm.remove("auto_stop");
                        mutated = true;
                    }
                }
                if vm.get("refresh_error").is_some_and(JsValue::truthy) {
                    vm.remove("refresh_error");
                    mutated = true;
                }
                if let Some(JsValue::Object(claude)) = vm.get_mut("claude") {
                    if claude.get("refresh_error").is_some_and(JsValue::truthy) {
                        claude.remove("refresh_error");
                        mutated = true;
                    }
                }
                if vm.get("unschedulable").is_some_and(JsValue::truthy)
                    && vm2_slot::schedule_state::apply_clear_unschedulable(vm, "recover_ok", now)
                        .is_ok()
                {
                    mutated = true;
                }
                if mutated {
                    vm2_slot::vm_file::Patch::Mutated
                } else {
                    vm2_slot::vm_file::Patch::Skip
                }
            })
            .await
            .is_ok()
    }

    /// Restore an `unschedulable` lock on disk `vms/<vm_id>/vm.json` when a live recheck fails.
    async fn restore_disk_vm_unschedulable(&self, vm_id: &str, reason: &str) {
        let Some(slots) = self.slots.get() else {
            return;
        };
        let reason_owned = reason.to_owned();
        let now = vm2_jscompat::time::now_millis() as i64;
        let _ = slots
            .lifecycle
            .patch_record(vm_id, move |vm| {
                vm2_slot::schedule_state::migrate_schedule_record(vm);
                if vm2_slot::schedule_state::apply_unschedulable(vm, &reason_owned, None, now)
                    .is_ok()
                {
                    vm2_slot::vm_file::Patch::Mutated
                } else {
                    vm2_slot::vm_file::Patch::Skip
                }
            })
            .await;
    }

    /// Execute a live credential/quota probe on a Claude or Codex VM before allowing `trigger_recheck`
    /// recovery to succeed. Returns `Err((StatusCode::CONFLICT, ...))` if the account is still broken.
    async fn verify_vm_probe_before_unlock(
        &self,
        vm_id: &str,
        is_codex: bool,
    ) -> Result<bool, (StatusCode, &'static str, String)> {
        let Some(usage) = self.usage.get() else {
            return Ok(false);
        };
        let err_code = if is_codex {
            "codex_recheck_failed"
        } else {
            "claude_recheck_failed"
        };
        let res = usage.probe_one(vm_id, true, true).await;
        if let Some(st) = res.get("status").and_then(Value::as_u64) {
            if st == 429 {
                // Rate-limited on `/usage`; defer final verdict to inference test-chat if available.
                return Ok(true);
            }
            if st >= 400 {
                let msg = res
                    .pointer("/body/error/message")
                    .or_else(|| res.pointer("/error/message"))
                    .and_then(Value::as_str)
                    .unwrap_or("live credential probe failed");
                return Err((
                    StatusCode::CONFLICT,
                    err_code,
                    format!("Recheck probe did not pass (status={st}): {msg}"),
                ));
            }
        }
        let body_or_top = res.get("body").unwrap_or(&res);
        if body_or_top.get("ok") == Some(&Value::Bool(false))
            || body_or_top.pointer("/data/ok") == Some(&Value::Bool(false))
        {
            let sub_code = body_or_top
                .pointer("/error/code")
                .and_then(Value::as_str)
                .unwrap_or("");
            if sub_code == "usage_rate_limited" {
                return Ok(true);
            }
            let msg = body_or_top
                .pointer("/error/message")
                .or_else(|| body_or_top.pointer("/data/error"))
                .and_then(Value::as_str)
                .unwrap_or("live credential probe reported failure");
            return Err((
                StatusCode::CONFLICT,
                err_code,
                format!("Recheck probe did not pass: {msg}"),
            ));
        }
        Ok(false)
    }

    async fn read_webhook_config(&self) -> AfoWebhookConfig {
        self.store
            .settings()
            .get(AFO_WEBHOOK_SETTING_KEY)
            .await
            .ok()
            .flatten()
            .and_then(|v| serde_json::from_value::<AfoWebhookConfig>(v).ok())
            .unwrap_or_default()
    }

    async fn read_reaper_config(&self) -> ReaperConfig {
        self.store
            .settings()
            .get(REAPER_CONFIG_SETTING_KEY)
            .await
            .ok()
            .flatten()
            .and_then(|v| serde_json::from_value::<ReaperConfig>(v).ok())
            .unwrap_or_default()
    }

    fn gemini_pool_watermark(&self, envs: &[Value]) -> (i64, i64) {
        let total = envs.len() as i64;
        let mut active = 0i64;
        for e in envs {
            if let Some(id) = e.get("id").and_then(Value::as_str) {
                let auth_ok = e.get("auth_state").and_then(Value::as_str) == Some("authorized");
                let sched_ok = self.gemini_plane.prefs.resolved(id)["schedulable"] != false;
                if auth_ok && sched_ok {
                    active += 1;
                }
            }
        }
        (active, total)
    }

    async fn record_outbox_delivery_failure(&self, item_id: i64, attempts: i32, err_msg: &str) {
        let next_attempts = attempts + 1;
        let dead = next_attempts >= MAX_OUTBOX_ATTEMPTS;
        let backoff = outbox_backoff_secs(next_attempts);
        warn!(
            item_id,
            attempts = next_attempts,
            dead,
            error = %err_msg,
            "[afo-outbox] webhook delivery failed"
        );
        let _ = self
            .store
            .remediation()
            .mark_outbox_failed(item_id, next_attempts, backoff, err_msg, dead)
            .await;
    }

    /// Reconciler pass (every 30s, leader-only). With `failover.account_auto_stop` off it stops
    /// nothing and records nothing.
    pub async fn run_reconciler_once(&self) -> Result<(), String> {
        if !auto_stop_enabled(&(self.routing)()) {
            return Ok(());
        }
        let health = self.engine.health_shadow_report();
        let reaper_cfg = self.read_reaper_config().await;
        let grace_hours = reaper_cfg.grace_hours.max(1);
        let supplier_tags = self
            .store
            .settings()
            .get(AFO_SUPPLIER_TAGS_KEY)
            .await
            .ok()
            .flatten()
            .unwrap_or_else(|| json!({}));

        let mut alerts: Vec<RemediationAlertItem> = Vec::new();
        let mut mutated_topology = false;

        // 1. Reconcile Claude accounts with terminal health states.
        let claude_candidates = if may_stop(&health, "claude") {
            self.store
                .remediation()
                .list_claude_terminal_candidates()
                .await
                .map_err(|e| format!("list_claude_terminal_candidates: {e}"))?
        } else {
            Vec::new()
        };

        for cand in claude_candidates {
            let Some(sev) = classify_severity(&cand.code) else {
                continue;
            };
            let committed = self
                .store
                .remediation()
                .apply_claude_account_remediation(&cand.account_id, cand.vm_id.as_deref(), sev)
                .await
                .map_err(|e| format!("apply_claude_account_remediation: {e}"))?;
            let outcome = *committed.value();
            if outcome.any_changed() {
                committed.publish(self.store.cache().as_ref());
                mutated_topology = true;
            }
            // Avoid duplicate remediation actions/alerts when we only reconciled a lagging
            // `vms.schedulable` flag for a node that already has an open action of this class.
            if self
                .store
                .remediation()
                .has_open_action_for_node("account", &cand.account_id, sev)
                .await
                .unwrap_or(false)
            {
                continue;
            }
            let mut actions_taken: Vec<String> = if sev == "A" {
                vec!["status=disabled".into(), "schedulable=0".into()]
            } else {
                vec!["schedulable=0".into()]
            };
            if outcome.vm_changed {
                actions_taken.push("vm_schedulable=0".into());
            }
            let email_masked = mask_email(cand.email.as_deref().unwrap_or(""));
            let ownership = resolve_ownership(
                "claude",
                &cand.account_id,
                cand.vm_id.as_deref(),
                cand.vm_origin.as_deref(),
                &supplier_tags,
            );
            let idempotency_key = format!(
                "claude:{}:{}:{}",
                cand.account_id, cand.code, cand.observed_at_ms
            );
            let action_url = default_action_url("claude", &cand.code).to_owned();
            let evidence_summary = format!("source={}", cand.source);
            let inserted = self
                .store
                .remediation()
                .insert_action_idempotent(&NewRemediationAction {
                    idempotency_key: idempotency_key.clone(),
                    platform: "claude".into(),
                    pool: cand.pool_name.clone(),
                    node_type: "account".into(),
                    node_id: cand.account_id.clone(),
                    email_masked: email_masked.clone(),
                    ownership_type: ownership.ownership_type.clone(),
                    supplier_id: ownership.supplier_id.clone(),
                    supplier_name: ownership.supplier_name.clone(),
                    severity_class: sev.into(),
                    reason_code: cand.code.clone(),
                    evidence_summary: evidence_summary.clone(),
                    action_url: action_url.clone(),
                    trigger_source: "reconciler".into(),
                    actions_taken_json: json!(actions_taken),
                    reclaim_after_hours: (sev == "A").then_some(grace_hours),
                })
                .await
                .map_err(|e| format!("insert_action_idempotent(claude): {e}"))?;

            if let Some(action_id) = inserted {
                let wm = self
                    .store
                    .remediation()
                    .claude_pool_watermark(&cand.pool_name)
                    .await
                    .unwrap_or(vm2_store::repos::remediation::PoolWatermark {
                        active: 0,
                        total: 0,
                    });
                let event_type = if sev == "A" {
                    "account.class_a_banned"
                } else {
                    "account.class_b_action_required"
                };
                let event_id = format!("rem_{action_id}_{}", cand.observed_at_ms);
                let payload = build_remediation_event_payload(
                    &event_id,
                    event_type,
                    "claude",
                    &cand.pool_name,
                    "account",
                    &cand.account_id,
                    cand.vm_id.as_deref(),
                    &email_masked,
                    &ownership,
                    sev,
                    &cand.code,
                    &evidence_summary,
                    &action_url,
                    &actions_taken,
                    wm.active,
                    wm.total,
                );
                let _ = self
                    .store
                    .remediation()
                    .enqueue_outbox(&event_id, event_type, &payload)
                    .await;
                alerts.push(RemediationAlertItem {
                    platform: "claude".into(),
                    pool: cand.pool_name,
                    node_id: cand.account_id,
                    email_masked,
                    ownership_type: ownership.ownership_type,
                    supplier_name: ownership.supplier_name,
                    severity_class: sev.into(),
                    reason_code: cand.code,
                    actions_taken,
                    action_url,
                    pool_active: wm.active,
                    pool_total: wm.total,
                });
            }
        }

        // 2. Reconcile Gemini environments with terminal health states.
        let gemini_candidates = if may_stop(&health, "gemini") {
            self.store
                .remediation()
                .list_gemini_terminal_candidates()
                .await
                .map_err(|e| format!("list_gemini_terminal_candidates: {e}"))?
        } else {
            Vec::new()
        };

        if !gemini_candidates.is_empty() {
            let env_list = self.gemini_plane.host.call("list", json!({})).await.ok();
            let envs_arr = env_list
                .as_ref()
                .and_then(|v| v.get("environments"))
                .and_then(Value::as_array);
            if let Some(arr) = envs_arr {
                let (mut gem_active, gem_total) = self.gemini_pool_watermark(arr);
                let shared_slash24_envs = vm2_gemini_admin::envview::shared_slash24_env_ids(
                    arr,
                    self.gemini_plane.proxy_view.as_ref(),
                    |id| self.gemini_plane.panel.env_owner_of(id),
                );
                let env_by_id: HashMap<&str, &Value> = arr
                    .iter()
                    .filter_map(|e| e.get("id").and_then(Value::as_str).map(|id| (id, e)))
                    .collect();

                for cand in gemini_candidates {
                    let Some(sev) = classify_severity(&cand.code) else {
                        continue;
                    };
                    // Skip orphan health rows not present on the live Gemini host (reaper cleans them).
                    let Some(env_val) = env_by_id.get(cand.node_id.as_str()).copied() else {
                        continue;
                    };
                    let current_auth = env_val
                        .get("auth_state")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let resolved_pref = self.gemini_plane.prefs.resolved(&cand.node_id);
                    let current_sched = resolved_pref["schedulable"] != false;
                    let current_rem_reason = resolved_pref
                        .get("remediation_reason")
                        .and_then(Value::as_str)
                        .unwrap_or("");

                    // Backfill `remediation_reason` onto already-paused Gemini environments so
                    // `envview` and `gemini_envs` never misreport a banned/verify/reauth slot as `manual_off`.
                    if !current_sched && current_rem_reason != cand.code {
                        let _ = self.gemini_plane.prefs.patch(
                            &cand.node_id,
                            &Map::from_iter([
                                ("schedulable".to_owned(), Value::Bool(false)),
                                (
                                    "remediation_reason".to_owned(),
                                    Value::String(cand.code.clone()),
                                ),
                            ]),
                        );
                        mutated_topology = true;
                    }

                    let needs_action = if sev == "A" {
                        current_auth != "disabled" || current_sched
                    } else {
                        current_sched
                    };
                    if !needs_action {
                        continue;
                    }

                    let mut actions_taken: Vec<String> = Vec::new();
                    if sev == "A" {
                        if current_auth != "disabled" {
                            if let Err(e) = self
                                .gemini_plane
                                .panel
                                .release_proxy_seat_for_env(&cand.node_id)
                                .await
                            {
                                warn!(
                                    env_id = %cand.node_id,
                                    code = %e.code(),
                                    "[remediation] failed to disable/release proxy seat for gemini env"
                                );
                            } else {
                                actions_taken.push("auth_state=disabled".into());
                                actions_taken.push("proxy_seat_released".into());
                            }
                        }
                    }
                    if current_sched {
                        let _ = self.gemini_plane.prefs.patch(
                            &cand.node_id,
                            &Map::from_iter([
                                ("schedulable".to_owned(), Value::Bool(false)),
                                (
                                    "remediation_reason".to_owned(),
                                    Value::String(cand.code.clone()),
                                ),
                            ]),
                        );
                        actions_taken.push("schedulable=0".into());
                        mutated_topology = true;
                        gem_active = (gem_active - 1).max(0);
                    }
                    if actions_taken.is_empty() {
                        continue;
                    }

                    let raw_email = env_val
                        .pointer("/account/email")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let email_masked = mask_email(raw_email);
                    let ownership =
                        resolve_ownership("gemini", &cand.node_id, None, None, &supplier_tags);
                    let idempotency_key = format!(
                        "gemini:{}:{}:{}",
                        cand.node_id, cand.code, cand.observed_at_ms
                    );
                    let action_url = default_action_url("gemini", &cand.code).to_owned();
                    let evidence_summary = format!("source={}", cand.source);
                    let inserted = self
                        .store
                        .remediation()
                        .insert_action_idempotent(&NewRemediationAction {
                            idempotency_key,
                            platform: "gemini".into(),
                            pool: cand.pool_name.clone(),
                            node_type: "gemini_env".into(),
                            node_id: cand.node_id.clone(),
                            email_masked: email_masked.clone(),
                            ownership_type: ownership.ownership_type.clone(),
                            supplier_id: ownership.supplier_id.clone(),
                            supplier_name: ownership.supplier_name.clone(),
                            severity_class: sev.into(),
                            reason_code: cand.code.clone(),
                            evidence_summary: evidence_summary.clone(),
                            action_url: action_url.clone(),
                            trigger_source: "reconciler".into(),
                            actions_taken_json: json!(actions_taken),
                            reclaim_after_hours: (sev == "A").then_some(grace_hours),
                        })
                        .await
                        .map_err(|e| format!("insert_action_idempotent(gemini): {e}"))?;

                    if let Some(action_id) = inserted {
                        let event_type = if sev == "A" {
                            "account.class_a_banned"
                        } else {
                            "account.class_b_action_required"
                        };
                        let event_id = format!("rem_{action_id}_{}", cand.observed_at_ms);
                        let proxy_id = env_val.get("proxy_id").and_then(Value::as_str);
                        let owner = self.gemini_plane.panel.env_owner_of(&cand.node_id);
                        let proxy_row = proxy_id.and_then(|pid| {
                            vm2_gemini_admin::envview::proxy_record_for(
                                self.gemini_plane.proxy_view.as_ref(),
                                pid,
                                owner.as_deref(),
                            )
                            .or_else(|| {
                                use vm2_gemini_admin::collab::ProxyPoolView;
                                self.gemini_plane.proxy_view.with_auth(pid)
                            })
                        });
                        let proxy_risk_flags = vm2_gemini_admin::envview::proxy_risk_flags_for(
                            proxy_row.as_ref(),
                            shared_slash24_envs.contains(&cand.node_id),
                        );
                        let payload = build_remediation_event_payload_with_risk(
                            &event_id,
                            event_type,
                            "gemini",
                            &cand.pool_name,
                            "gemini_env",
                            &cand.node_id,
                            None,
                            &email_masked,
                            &ownership,
                            sev,
                            &cand.code,
                            &evidence_summary,
                            &action_url,
                            &actions_taken,
                            gem_active,
                            gem_total,
                            &proxy_risk_flags,
                        );
                        let _ = self
                            .store
                            .remediation()
                            .enqueue_outbox(&event_id, event_type, &payload)
                            .await;
                        alerts.push(RemediationAlertItem {
                            platform: "gemini".into(),
                            pool: cand.pool_name,
                            node_id: cand.node_id,
                            email_masked,
                            ownership_type: ownership.ownership_type,
                            supplier_name: ownership.supplier_name,
                            severity_class: sev.into(),
                            reason_code: cand.code,
                            actions_taken,
                            action_url,
                            pool_active: gem_active,
                            pool_total: gem_total,
                        });
                    }
                }
            } else {
                warn!("[remediation] gemini host list unavailable; skipping gemini reconcile pass");
            }
        }

        // 2b. Reconcile Codex VMs with terminal health states.
        let codex_candidates = if may_stop(&health, "codex") {
            self.store
                .remediation()
                .list_codex_terminal_candidates()
                .await
                .map_err(|e| format!("list_codex_terminal_candidates: {e}"))?
        } else {
            Vec::new()
        };

        for cand in codex_candidates {
            let Some(sev) = classify_severity(&cand.code) else {
                continue;
            };
            let committed = self
                .store
                .remediation()
                .apply_codex_vm_remediation(&cand.vm_id, sev)
                .await
                .map_err(|e| format!("apply_codex_vm_remediation: {e}"))?;
            let changed = *committed.value();
            if changed {
                committed.publish(self.store.cache().as_ref());
                mutated_topology = true;
            } else if self
                .store
                .remediation()
                .has_open_action_for_node("codex_vm", &cand.vm_id, sev)
                .await
                .unwrap_or(false)
            {
                continue;
            }
            let actions_taken: Vec<String> = if sev == "A" {
                vec!["status=disabled".into(), "schedulable=0".into()]
            } else {
                vec!["schedulable=0".into()]
            };
            let email_masked = mask_email(cand.email.as_deref().unwrap_or(""));
            let ownership = resolve_ownership(
                "openai",
                &cand.vm_id,
                Some(&cand.vm_id),
                cand.vm_origin.as_deref(),
                &supplier_tags,
            );
            let idempotency_key = format!(
                "openai:{}:{}:{}",
                cand.vm_id, cand.code, cand.observed_at_ms
            );
            let action_url = default_action_url("openai", &cand.code).to_owned();
            let evidence_summary = format!("source={}", cand.source);
            let inserted = self
                .store
                .remediation()
                .insert_action_idempotent(&NewRemediationAction {
                    idempotency_key,
                    platform: "openai".into(),
                    pool: cand.pool_name.clone(),
                    node_type: "codex_vm".into(),
                    node_id: cand.vm_id.clone(),
                    email_masked: email_masked.clone(),
                    ownership_type: ownership.ownership_type.clone(),
                    supplier_id: ownership.supplier_id.clone(),
                    supplier_name: ownership.supplier_name.clone(),
                    severity_class: sev.into(),
                    reason_code: cand.code.clone(),
                    evidence_summary: evidence_summary.clone(),
                    action_url: action_url.clone(),
                    trigger_source: "reconciler".into(),
                    actions_taken_json: json!(actions_taken),
                    reclaim_after_hours: (sev == "A").then_some(grace_hours),
                })
                .await
                .map_err(|e| format!("insert_action_idempotent(openai): {e}"))?;

            if let Some(action_id) = inserted {
                let wm = self
                    .store
                    .remediation()
                    .codex_pool_watermark(&cand.pool_name)
                    .await
                    .unwrap_or(vm2_store::repos::remediation::PoolWatermark {
                        active: 0,
                        total: 0,
                    });
                let event_type = if sev == "A" {
                    "account.class_a_banned"
                } else {
                    "account.class_b_action_required"
                };
                let event_id = format!("rem_{action_id}_{}", cand.observed_at_ms);
                let payload = build_remediation_event_payload(
                    &event_id,
                    event_type,
                    "openai",
                    &cand.pool_name,
                    "codex_vm",
                    &cand.vm_id,
                    Some(&cand.vm_id),
                    &email_masked,
                    &ownership,
                    sev,
                    &cand.code,
                    &evidence_summary,
                    &action_url,
                    &actions_taken,
                    wm.active,
                    wm.total,
                );
                let _ = self
                    .store
                    .remediation()
                    .enqueue_outbox(&event_id, event_type, &payload)
                    .await;
                alerts.push(RemediationAlertItem {
                    platform: "openai".into(),
                    pool: cand.pool_name,
                    node_id: cand.vm_id,
                    email_masked,
                    ownership_type: ownership.ownership_type,
                    supplier_name: ownership.supplier_name,
                    severity_class: sev.into(),
                    reason_code: cand.code,
                    actions_taken,
                    action_url,
                    pool_active: wm.active,
                    pool_total: wm.total,
                });
            }
        }

        if mutated_topology {
            (self.on_resync)("account_remediation");
        }

        // 2c. Reconcile out-of-band recoveries (e.g. credential re-import, Gemini panel recover,
        //     or background `check_models` auto-heal) so `account_remediation_actions` never stays
        //     stale-open and AFO receives `account.recovered`.
        if let Ok(open_rows) = self.store.remediation().list_all_open_actions().await {
            if !open_rows.is_empty() {
                if let Ok(terminal_keys) =
                    self.store.remediation().list_terminal_health_keys().await
                {
                    let gemini_list = self.gemini_plane.host.call("list", json!({})).await.ok();
                    let gemini_envs = gemini_list
                        .as_ref()
                        .and_then(|v| v.get("environments"))
                        .and_then(Value::as_array);
                    let gemini_watermark = gemini_envs
                        .map(|arr| self.gemini_pool_watermark(arr))
                        .unwrap_or((0, 0));

                    for open in open_rows {
                        if terminal_keys.contains(&(open.node_type.clone(), open.node_id.clone())) {
                            continue;
                        }
                        let mut recovered_vm_id: Option<String> = None;
                        let is_healthy_now = match open.node_type.as_str() {
                            "gemini_env" => {
                                let Some(arr) = gemini_envs else {
                                    // Host temporarily unreachable: never false-recover.
                                    continue;
                                };
                                let Some(ev) = arr.iter().find(|e| {
                                    e.get("id").and_then(Value::as_str)
                                        == Some(open.node_id.as_str())
                                }) else {
                                    continue;
                                };
                                let auth_ok = ev.get("auth_state").and_then(Value::as_str)
                                    == Some("authorized");
                                let pref = self.gemini_plane.prefs.resolved(&open.node_id);
                                let sched_ok = pref["schedulable"] != false;
                                let onboarding_failed =
                                    ev.pointer("/onboarding/status").and_then(Value::as_str)
                                        == Some("failed");
                                auth_ok && sched_ok && !onboarding_failed
                            }
                            "codex_vm" => {
                                recovered_vm_id = Some(open.node_id.clone());
                                let db_ok = self
                                    .store
                                    .remediation()
                                    .codex_vm_live_schedulable(&open.node_id)
                                    .await
                                    .ok()
                                    .flatten()
                                    .unwrap_or(false);
                                let (sched_off, disk_unsched) =
                                    self.read_disk_vm_unschedulable(&open.node_id);
                                db_ok && !sched_off && disk_unsched.is_none()
                            }
                            "account" | "claude_vm" => {
                                let Some((acc_id, vm_id_opt, db_ok)) = self
                                    .store
                                    .remediation()
                                    .claude_account_live_schedulable(&open.node_id)
                                    .await
                                    .ok()
                                    .flatten()
                                else {
                                    continue;
                                };
                                if terminal_keys.contains(&("account".to_owned(), acc_id.clone())) {
                                    continue;
                                }
                                if let Some(ref vid) = vm_id_opt {
                                    if !vid.is_empty()
                                        && (terminal_keys
                                            .contains(&("claude_vm".to_owned(), vid.clone()))
                                            || terminal_keys
                                                .contains(&("account".to_owned(), vid.clone())))
                                    {
                                        continue;
                                    }
                                }
                                recovered_vm_id = vm_id_opt.filter(|s| !s.is_empty());
                                let disk_ok = match recovered_vm_id.as_deref() {
                                    Some(vid) => {
                                        let (sched_off, disk_unsched) =
                                            self.read_disk_vm_unschedulable(vid);
                                        !sched_off && disk_unsched.is_none()
                                    }
                                    None => true,
                                };
                                db_ok && disk_ok
                            }
                            _ => false,
                        };

                        if !is_healthy_now {
                            continue;
                        }
                        if !self
                            .store
                            .remediation()
                            .resolve_action_by_id(open.id)
                            .await
                            .unwrap_or(false)
                        {
                            continue;
                        }
                        if open.node_type == "gemini_env" {
                            let _ = self.gemini_plane.prefs.patch(
                                &open.node_id,
                                &Map::from_iter([("remediation_reason".to_owned(), Value::Null)]),
                            );
                        }
                        let (pool_active, pool_total) = match open.node_type.as_str() {
                            "gemini_env" => gemini_watermark,
                            "codex_vm" => {
                                let wm = self
                                    .store
                                    .remediation()
                                    .codex_pool_watermark(&open.pool)
                                    .await
                                    .unwrap_or(PoolWatermark {
                                        active: 0,
                                        total: 0,
                                    });
                                (wm.active, wm.total)
                            }
                            _ => {
                                let wm = self
                                    .store
                                    .remediation()
                                    .claude_pool_watermark(&open.pool)
                                    .await
                                    .unwrap_or(PoolWatermark {
                                        active: 0,
                                        total: 0,
                                    });
                                (wm.active, wm.total)
                            }
                        };
                        let ts = now_unix_secs();
                        let event_id = format!("rec_auto_{}_{}_{}", open.platform, open.id, ts);
                        let actions = vec!["auto_reconciled_healthy".to_owned()];
                        let payload = build_recovered_event_payload(
                            &event_id,
                            &open.platform,
                            &open.pool,
                            &open.node_type,
                            &open.node_id,
                            recovered_vm_id.as_deref(),
                            open.supplier_id.as_deref(),
                            open.supplier_name.as_deref(),
                            "auto_reconciled_recovery",
                            &actions,
                            pool_active,
                            pool_total,
                            1,
                            0,
                            false,
                            ts,
                        );
                        let _ = self
                            .store
                            .remediation()
                            .enqueue_outbox(&event_id, "account.recovered", &payload)
                            .await;
                    }
                }
            }
        }

        // 3. Dispatch Telegram notifications if enabled.
        if !alerts.is_empty() {
            let notify_cfg = self.notify_svc.config();
            if notify_cfg.get("enabled") == Some(&Value::Bool(true))
                && notify_cfg.pointer("/telegram/enabled") == Some(&Value::Bool(true))
            {
                let tg_only = vec!["telegram".to_owned()];
                if alerts.len() == 1 {
                    let msg = render_remediation_alert_message(
                        &alerts[0],
                        &notify_cfg,
                        &self.public_base_url,
                    );
                    let _ = self
                        .notify_backend
                        .dispatch_message(&notify_cfg, &msg, Some(&tg_only))
                        .await;
                } else {
                    let summary = render_remediation_batch_summary(
                        &alerts,
                        &notify_cfg,
                        &self.public_base_url,
                    );
                    let _ = self
                        .notify_backend
                        .dispatch_message(&notify_cfg, &summary, Some(&tg_only))
                        .await;
                    for item in alerts.iter().filter(|a| a.ownership_type == "supplier") {
                        let msg = render_remediation_alert_message(
                            item,
                            &notify_cfg,
                            &self.public_base_url,
                        );
                        let _ = self
                            .notify_backend
                            .dispatch_message(&notify_cfg, &msg, Some(&tg_only))
                            .await;
                    }
                }
            }
        }

        Ok(())
    }

    /// Outbox dispatcher pass (every 5s, leader-only).
    pub async fn run_outbox_dispatcher_once(&self) -> Result<(), String> {
        let cfg = self.read_webhook_config().await;
        if !cfg.enabled || cfg.url.trim().is_empty() {
            return Ok(());
        }
        if cfg.secret.trim().is_empty() {
            warn!(
                "[afo-outbox] webhook enabled with empty secret; pausing dispatch to avoid 401 dead-lettering"
            );
            return Ok(());
        }
        let rows = self
            .store
            .remediation()
            .list_due_outbox(20)
            .await
            .map_err(|e| format!("list_due_outbox: {e}"))?;
        if rows.is_empty() {
            return Ok(());
        }
        let timeout = Duration::from_millis(cfg.timeout_ms.clamp(1_000, 60_000));
        for row in rows {
            let body = serde_json::to_string(&row.payload_json).unwrap_or_else(|_| "{}".into());
            let ts = now_unix_secs();
            let sig = compute_afo_hmac_signature(&cfg.secret, ts, &row.event_id, &body);
            let res = self
                .http
                .post(cfg.url.trim())
                .timeout(timeout)
                .header("content-type", "application/json")
                .header("X-VM2-Timestamp", ts.to_string())
                .header("X-VM2-Event-Id", &row.event_id)
                .header("X-VM2-Signature", &sig)
                .body(body)
                .send()
                .await;

            match res {
                Ok(resp) if resp.status().is_success() => {
                    let _ = self.store.remediation().mark_outbox_delivered(row.id).await;
                }
                Ok(resp) => {
                    let err_text = format!("http_{}", resp.status().as_u16());
                    self.record_outbox_delivery_failure(row.id, row.attempts, &err_text)
                        .await;
                }
                Err(e) => {
                    self.record_outbox_delivery_failure(row.id, row.attempts, &e.to_string())
                        .await;
                }
            }
        }
        Ok(())
    }

    /// Safe Resource Reaper pass (hourly, leader-only).
    pub async fn run_reaper_once(&self) -> Result<(), String> {
        let cfg = self.read_reaper_config().await;
        if !cfg.enabled {
            return Ok(());
        }

        // 1. Collect live Gemini env IDs (None if host unavailable so we never false-orphan).
        let live_gemini_ids: Option<Vec<String>> = self
            .gemini_plane
            .host
            .call("list", json!({}))
            .await
            .ok()
            .and_then(|v| {
                v.get("environments").and_then(Value::as_array).map(|arr| {
                    arr.iter()
                        .filter_map(|e| e.get("id").and_then(Value::as_str).map(str::to_owned))
                        .collect()
                })
            });

        // 2. Orphan scheduler_credential_health_states cleanup.
        let orphans = self
            .store
            .remediation()
            .list_orphan_health_states(live_gemini_ids.as_deref())
            .await
            .map_err(|e| format!("list_orphan_health_states: {e}"))?;
        if !orphans.is_empty() {
            info!(
                dry_run = cfg.dry_run,
                count = orphans.len(),
                orphans = ?orphans,
                "[remediation-reaper] orphan scheduler_credential_health_states inventory"
            );
            if !cfg.dry_run {
                let deleted = self
                    .store
                    .remediation()
                    .delete_orphan_health_states(live_gemini_ids.as_deref())
                    .await
                    .map_err(|e| format!("delete_orphan_health_states: {e}"))?;
                info!(
                    deleted,
                    "[remediation-reaper] deleted orphan scheduler_credential_health_states rows"
                );
            }
        }

        // 3. Gemini host orphan dir reaper.
        match self
            .gemini_plane
            .host
            .call("reap_orphan_dirs", json!({ "dry_run": cfg.dry_run }))
            .await
        {
            Ok(res) => info!(
                dry_run = cfg.dry_run,
                result = %res,
                "[remediation-reaper] gemini reap_orphan_dirs completed"
            ),
            Err(e) => warn!(
                dry_run = cfg.dry_run,
                code = %e.code(),
                "[remediation-reaper] gemini reap_orphan_dirs skipped/failed"
            ),
        }

        // 4. Reclaim Class-A open remediation actions past grace period with ok_24h == 0.
        let due = self
            .store
            .remediation()
            .list_due_for_reclaim(100)
            .await
            .map_err(|e| format!("list_due_for_reclaim: {e}"))?;
        if !due.is_empty() {
            let due_node_ids: Vec<String> = due.iter().map(|a| a.node_id.clone()).collect();
            let ok_24h_by_node = match self
                .store
                .remediation()
                .count_ok_requests_24h_batch(&due_node_ids)
                .await
            {
                Ok(map) => map,
                Err(e) => {
                    warn!(
                        due_count = due.len(),
                        error = %e,
                        "[remediation-reaper] aborting Class-A reclaim loop: failed to query 24h ok requests (fail-closed)"
                    );
                    return Ok(());
                }
            };
            for action in due {
                let ok_24h = ok_24h_by_node.get(&action.node_id).copied().unwrap_or(0);
                if ok_24h > 0 {
                    info!(
                        action_id = action.id,
                        node_id = %action.node_id,
                        ok_24h,
                        "[remediation-reaper] skipping reclaim: node had recent 2xx traffic"
                    );
                    continue;
                }
                if cfg.dry_run {
                    info!(
                        action_id = action.id,
                        platform = %action.platform,
                        node_id = %action.node_id,
                        "[remediation-reaper] dry_run: would mark Class-A remediation reclaimed"
                    );
                } else {
                    let _ = self
                        .store
                        .remediation()
                        .mark_reclaimed(action.id, "reclaimed_after_grace")
                        .await;
                    info!(
                        action_id = action.id,
                        platform = %action.platform,
                        node_id = %action.node_id,
                        "[remediation-reaper] marked Class-A remediation reclaimed"
                    );
                }
            }
        }

        Ok(())
    }
}

#[async_trait]
impl RemediationRecoveryHook for RemediationRuntime {
    async fn recover(
        &self,
        platform: &str,
        node_id: &str,
        trigger_recheck: bool,
        force_unban: bool,
    ) -> Result<Value, (StatusCode, &'static str, String)> {
        let is_gemini = matches!(platform, "gemini" | "google");
        let is_codex = matches!(
            platform,
            "openai" | "codex" | "codex_vm" | "gpt" | "chatgpt"
        );
        let norm_platform = if is_gemini {
            "gemini"
        } else if is_codex {
            "openai"
        } else {
            "claude"
        };
        let node_type = if is_gemini {
            "gemini_env"
        } else if is_codex {
            "codex_vm"
        } else {
            "account"
        };

        // Resolve canonical `(node_id, vm_id)` when applicable.
        let (canonical_node_id, resolved_vm_id): (String, Option<String>) = if is_gemini {
            (node_id.to_owned(), None)
        } else if is_codex {
            (node_id.to_owned(), Some(node_id.to_owned()))
        } else {
            match self
                .store
                .remediation()
                .resolve_claude_account_ids(node_id)
                .await
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, "db_error", e.to_string()))?
            {
                Some((acc_id, vm_id)) => (acc_id, vm_id.filter(|v| !v.is_empty())),
                None => (node_id.to_owned(), None),
            }
        };

        // Gather open remediation actions (for Claude, check both account_id and vm_id).
        let related_claude_ids = if is_gemini || is_codex {
            Vec::new()
        } else {
            claude_related_ids(&canonical_node_id, resolved_vm_id.as_deref(), node_id)
        };
        let mut open_actions: Vec<RemediationActionRow> = self
            .store
            .remediation()
            .list_open_for_node(node_type, &canonical_node_id)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, "db_error", e.to_string()))?;
        for extra in related_claude_ids.iter().skip(1) {
            for nt in ["account", "claude_vm"] {
                if let Ok(rows) = self.store.remediation().list_open_for_node(nt, extra).await {
                    for r in rows {
                        if !open_actions.iter().any(|existing| existing.id == r.id) {
                            open_actions.push(r);
                        }
                    }
                }
            }
        }

        // Reject Class-A recovery unless `force_unban=true`.
        check_class_a_force_unban_guard(&open_actions, force_unban)?;

        let supplier_tags = self
            .store
            .settings()
            .get(AFO_SUPPLIER_TAGS_KEY)
            .await
            .ok()
            .flatten()
            .unwrap_or_else(|| json!({}));
        let fallback_ownership = resolve_ownership(
            norm_platform,
            &canonical_node_id,
            resolved_vm_id.as_deref(),
            None,
            &supplier_tags,
        );
        let pool_name = open_actions
            .first()
            .map(|a| a.pool.clone())
            .unwrap_or_default();
        let supplier_id = open_actions
            .first()
            .and_then(|a| a.supplier_id.clone())
            .or(fallback_ownership.supplier_id);
        let supplier_name = open_actions
            .first()
            .and_then(|a| a.supplier_name.clone())
            .or(fallback_ownership.supplier_name);

        let mut cleared_health: u64 = 0;
        let resolved_actions: u64;
        let reenabled: bool;
        let actions_taken: Vec<String>;
        let (pool_active, pool_total): (i64, i64);

        if is_gemini {
            // 1. Enable on Gemini host first — propagate error if host enable fails.
            self.gemini_plane
                .host
                .call("enable", json!({ "id": node_id }))
                .await
                .map_err(|e| {
                    (
                        StatusCode::BAD_GATEWAY,
                        "gemini_enable_failed",
                        format!(
                            "Failed to enable Gemini environment {node_id}: {}",
                            e.code()
                        ),
                    )
                })?;

            // 2. Clear persisted health states & unrest in SchedulerEngine before optional recheck.
            //    Keep `schedulable = false` until after `retest()` passes so a failed recheck
            //    never leaves an unhealthy environment schedulable.
            cleared_health = self
                .store
                .remediation()
                .clear_health_states_for_node("gemini_env", node_id)
                .await
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, "db_error", e.to_string()))?;
            let nk = NodeKey::new(format!("gemini_env:{node_id}"));
            let _ = self
                .engine
                .credential_replaced(HealthCredentialReplacedRequest {
                    node_key: nk.clone(),
                    ..Default::default()
                });
            let _ = self.engine.unrest(UnrestRequest {
                node_key: nk,
                clear_ban: true,
                permanent_only: false,
                credential_replaced: true,
                model_scope: None,
            });

            // 3. If trigger_recheck, run model retest and verify it succeeded and is not quarantined.
            if trigger_recheck {
                let run = self
                    .gemini_plane
                    .panel
                    .retest(node_id, None, None)
                    .await
                    .map_err(|e| {
                        let _ = self.gemini_plane.prefs.patch(
                            node_id,
                            &Map::from_iter([("schedulable".to_owned(), Value::Bool(false))]),
                        );
                        (
                            StatusCode::BAD_GATEWAY,
                            "gemini_recheck_failed",
                            format!("Gemini recheck failed to start: {}", e.code()),
                        )
                    })?;
                let still_quarantined = self.gemini_plane.panel.is_env_quarantined(node_id);
                if run.state != "completed"
                    || run.error.is_some()
                    || run.sse_error.is_some()
                    || run.timed_out
                    || run.cancelled
                    || still_quarantined
                {
                    let _ = self.gemini_plane.prefs.patch(
                        node_id,
                        &Map::from_iter([("schedulable".to_owned(), Value::Bool(false))]),
                    );
                    return Err((
                        StatusCode::CONFLICT,
                        "gemini_recheck_failed",
                        format!(
                            "Gemini recheck did not pass (state={}, quarantined={}, error={:?})",
                            run.state, still_quarantined, run.error
                        ),
                    ));
                }
            }

            // 4. Only now restore schedulable flag (clearing `remediation_reason`) and resolve open remediation actions.
            let _ = self.gemini_plane.prefs.patch(
                node_id,
                &Map::from_iter([
                    ("schedulable".to_owned(), Value::Bool(true)),
                    ("remediation_reason".to_owned(), Value::Null),
                ]),
            );
            resolved_actions = self
                .store
                .remediation()
                .resolve_open_for_node("gemini_env", node_id)
                .await
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, "db_error", e.to_string()))?;
            reenabled = true;
            actions_taken = if trigger_recheck {
                vec![
                    "auth_state=enabled".into(),
                    "schedulable=1".into(),
                    "recheck_passed".into(),
                ]
            } else {
                vec!["auth_state=enabled".into(), "schedulable=1".into()]
            };

            // Compute Gemini pool watermark (best-effort).
            let (active, total) = self
                .gemini_plane
                .host
                .call("list", json!({}))
                .await
                .ok()
                .and_then(|list_val| {
                    list_val
                        .get("environments")
                        .and_then(Value::as_array)
                        .map(|arr| self.gemini_pool_watermark(arr))
                })
                .unwrap_or((0, 0));
            pool_active = active;
            pool_total = total;
        } else if is_codex {
            // Codex VM recovery (`codex_vm:<vm_id>`).
            let (_, prev_disk_unsched) = self.read_disk_vm_unschedulable(&canonical_node_id);
            let mut defer_test_chat = false;
            if trigger_recheck {
                defer_test_chat = self
                    .verify_vm_probe_before_unlock(&canonical_node_id, true)
                    .await?;
            }

            let committed = self
                .store
                .remediation()
                .recover_codex_vm(&canonical_node_id)
                .await
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, "db_error", e.to_string()))?;
            reenabled = *committed.value();
            committed.publish(self.store.cache().as_ref());
            let _ = self
                .clear_disk_vm_unschedulable(&canonical_node_id, force_unban)
                .await;

            cleared_health = self
                .store
                .remediation()
                .clear_health_states_for_node("codex_vm", &canonical_node_id)
                .await
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, "db_error", e.to_string()))?;

            let nk = NodeKey::new(format!("codex_vm:{canonical_node_id}"));
            let _ = self
                .engine
                .credential_replaced(HealthCredentialReplacedRequest {
                    node_key: nk.clone(),
                    ..Default::default()
                });
            let _ = self.engine.unrest(UnrestRequest {
                node_key: nk,
                clear_ban: true,
                permanent_only: false,
                credential_replaced: true,
                model_scope: None,
            });

            let needs_inference_verify = trigger_recheck
                && (defer_test_chat
                    || open_actions.iter().any(|a| {
                        matches!(
                            a.reason_code.as_str(),
                            "verify_account"
                                | "location_unsupported"
                                | "client_unsupported"
                                | "account_ineligible"
                        )
                    }));
            if needs_inference_verify {
                (self.on_resync)("remediation_recheck");
                if let Some(tc) = self.p6r.get().and_then(|p| p.test_chat.get()) {
                    let chat = tc
                        .panel_test_chat(
                            &canonical_node_id,
                            &json!({ "max_tokens": 16, "timeout_ms": 20000 }),
                        )
                        .await;
                    let chat_ok = chat.get("ok") == Some(&Value::Bool(true))
                        || chat.get("status").and_then(Value::as_u64) == Some(429);
                    if !chat_ok {
                        let rollback_sev = if open_actions.iter().any(|a| a.severity_class == "A") {
                            "A"
                        } else {
                            "B"
                        };
                        if let Ok(rb) = self
                            .store
                            .remediation()
                            .apply_codex_vm_remediation(&canonical_node_id, rollback_sev)
                            .await
                        {
                            if *rb.value() {
                                rb.publish(self.store.cache().as_ref());
                            }
                        }
                        if let Some(prev) = prev_disk_unsched.as_deref() {
                            self.restore_disk_vm_unschedulable(&canonical_node_id, prev)
                                .await;
                        }
                        (self.on_resync)("remediation_recheck_rollback");
                        let msg = chat
                            .pointer("/error/message")
                            .and_then(Value::as_str)
                            .unwrap_or("live test-chat failed");
                        return Err((
                            StatusCode::CONFLICT,
                            "codex_recheck_failed",
                            format!("Codex recheck did not pass: {msg}"),
                        ));
                    }
                }
            }

            resolved_actions = self
                .store
                .remediation()
                .resolve_open_for_node("codex_vm", &canonical_node_id)
                .await
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, "db_error", e.to_string()))?;
            actions_taken = if trigger_recheck {
                vec![
                    "status=running".into(),
                    "schedulable=1".into(),
                    "vm_disk_unschedulable_cleared".into(),
                    "recheck_passed".into(),
                ]
            } else {
                vec![
                    "status=running".into(),
                    "schedulable=1".into(),
                    "vm_disk_unschedulable_cleared".into(),
                ]
            };

            let wm = self
                .store
                .remediation()
                .codex_pool_watermark(&pool_name)
                .await
                .unwrap_or(vm2_store::repos::remediation::PoolWatermark {
                    active: 0,
                    total: 0,
                });
            pool_active = wm.active;
            pool_total = wm.total;
        } else {
            // Claude dual-key recovery (`account_id` + optional `vm_id`).
            let target_vm_id = resolved_vm_id.clone().or_else(|| {
                self.slots
                    .get()
                    .and_then(|s| s.vm_store.read(&canonical_node_id).ok().flatten())
                    .map(|_| canonical_node_id.clone())
            });
            let prev_disk_unsched = target_vm_id
                .as_deref()
                .and_then(|vid| self.read_disk_vm_unschedulable(vid).1);
            let mut defer_test_chat = false;
            if trigger_recheck {
                if let Some(vid) = target_vm_id.as_deref() {
                    defer_test_chat = self.verify_vm_probe_before_unlock(vid, false).await?;
                }
            }

            let committed = self
                .store
                .remediation()
                .recover_claude_account(&canonical_node_id)
                .await
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, "db_error", e.to_string()))?;
            let outcome = *committed.value();
            reenabled = outcome.any_changed();
            committed.publish(self.store.cache().as_ref());
            if let Some(vid) = target_vm_id.as_deref() {
                let _ = self.clear_disk_vm_unschedulable(vid, force_unban).await;
            }

            // Clear `scheduler_credential_health_states` for all related Claude ids across both node_types.
            for id in &related_claude_ids {
                for nt in ["account", "claude_vm"] {
                    cleared_health += self
                        .store
                        .remediation()
                        .clear_health_states_for_node(nt, id)
                        .await
                        .map_err(|e| {
                            (StatusCode::INTERNAL_SERVER_ERROR, "db_error", e.to_string())
                        })?;
                }
            }

            // Notify SchedulerEngine for both `account:<id>` and `claude_vm:<id>`.
            for id in &related_claude_ids {
                for nk in [
                    NodeKey::new(format!("account:{id}")),
                    NodeKey::new(format!("claude_vm:{id}")),
                ] {
                    let _ = self
                        .engine
                        .credential_replaced(HealthCredentialReplacedRequest {
                            node_key: nk.clone(),
                            ..Default::default()
                        });
                    let _ = self.engine.unrest(UnrestRequest {
                        node_key: nk,
                        clear_ban: true,
                        permanent_only: false,
                        credential_replaced: true,
                        model_scope: None,
                    });
                }
            }

            let needs_inference_verify = trigger_recheck
                && (defer_test_chat
                    || open_actions.iter().any(|a| {
                        matches!(
                            a.reason_code.as_str(),
                            "verify_account"
                                | "location_unsupported"
                                | "client_unsupported"
                                | "account_ineligible"
                        )
                    }));
            if needs_inference_verify {
                if let (Some(vid), Some(tc)) = (
                    target_vm_id.as_deref(),
                    self.p6r.get().and_then(|p| p.test_chat.get()),
                ) {
                    (self.on_resync)("remediation_recheck");
                    let chat = tc
                        .panel_test_chat(vid, &json!({ "max_tokens": 16, "timeout_ms": 20000 }))
                        .await;
                    let chat_ok = chat.get("ok") == Some(&Value::Bool(true))
                        || chat.get("status").and_then(Value::as_u64) == Some(429);
                    if !chat_ok {
                        let rollback_sev = if open_actions.iter().any(|a| a.severity_class == "A") {
                            "A"
                        } else {
                            "B"
                        };
                        if let Ok(rb) = self
                            .store
                            .remediation()
                            .apply_claude_account_remediation(
                                &canonical_node_id,
                                Some(vid),
                                rollback_sev,
                            )
                            .await
                        {
                            if rb.value().any_changed() {
                                rb.publish(self.store.cache().as_ref());
                            }
                        }
                        if let Some(prev) = prev_disk_unsched.as_deref() {
                            self.restore_disk_vm_unschedulable(vid, prev).await;
                        }
                        (self.on_resync)("remediation_recheck_rollback");
                        let msg = chat
                            .pointer("/error/message")
                            .and_then(Value::as_str)
                            .unwrap_or("live test-chat failed");
                        return Err((
                            StatusCode::CONFLICT,
                            "claude_recheck_failed",
                            format!("Claude recheck did not pass: {msg}"),
                        ));
                    }
                }
            }

            // Resolve open actions for all related Claude ids.
            let mut total_resolved: u64 = 0;
            for id in &related_claude_ids {
                for nt in ["account", "claude_vm"] {
                    total_resolved += self
                        .store
                        .remediation()
                        .resolve_open_for_node(nt, id)
                        .await
                        .map_err(|e| {
                            (StatusCode::INTERNAL_SERVER_ERROR, "db_error", e.to_string())
                        })?;
                }
            }
            resolved_actions = total_resolved;
            actions_taken = if outcome.vm_changed {
                let mut v = vec![
                    "status=active".into(),
                    "schedulable=1".into(),
                    "vm_schedulable=1".into(),
                    "vm_disk_unschedulable_cleared".into(),
                ];
                if trigger_recheck {
                    v.push("recheck_passed".into());
                }
                v
            } else {
                let mut v = vec!["status=active".into(), "schedulable=1".into()];
                if target_vm_id.is_some() {
                    v.push("vm_disk_unschedulable_cleared".into());
                }
                if trigger_recheck {
                    v.push("recheck_passed".into());
                }
                v
            };

            let wm = self
                .store
                .remediation()
                .claude_pool_watermark(&pool_name)
                .await
                .unwrap_or(vm2_store::repos::remediation::PoolWatermark {
                    active: 0,
                    total: 0,
                });
            pool_active = wm.active;
            pool_total = wm.total;
        }

        // Evidence up to now must not stop the node again.
        let (stamp_type, stamp_id) = if node_type == "account" {
            (
                "claude_vm",
                resolved_vm_id.as_deref().unwrap_or(&canonical_node_id),
            )
        } else {
            (node_type, canonical_node_id.as_str())
        };
        self.store
            .remediation()
            .stamp_manual_enable(stamp_type, stamp_id)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, "db_error", e.to_string()))?;

        // Enqueue `account.recovered` into `afo_sync_outbox`.
        let ts = now_unix_secs();
        let event_id = format!("rec_{norm_platform}_{canonical_node_id}_{ts}");
        let evidence_summary = format!(
            "operator_recovery; force_unban={force_unban}, trigger_recheck={trigger_recheck}"
        );
        let payload = build_recovered_event_payload(
            &event_id,
            norm_platform,
            &pool_name,
            node_type,
            &canonical_node_id,
            resolved_vm_id.as_deref(),
            supplier_id.as_deref(),
            supplier_name.as_deref(),
            &evidence_summary,
            &actions_taken,
            pool_active,
            pool_total,
            resolved_actions,
            cleared_health,
            trigger_recheck,
            ts,
        );
        let _ = self
            .store
            .remediation()
            .enqueue_outbox(&event_id, "account.recovered", &payload)
            .await;

        (self.on_resync)("remediation_recover");

        let mut recover_proxy_risk_flags: Vec<String> = Vec::new();
        if is_gemini {
            if let Ok(list) = self.gemini_plane.host.call("list", json!({})).await {
                if let Some(arr) = list.get("environments").and_then(Value::as_array) {
                    let shared = vm2_gemini_admin::envview::shared_slash24_env_ids(
                        arr,
                        self.gemini_plane.proxy_view.as_ref(),
                        |id| self.gemini_plane.panel.env_owner_of(id),
                    );
                    let proxy_row = arr
                        .iter()
                        .find(|e| e.get("id").and_then(Value::as_str) == Some(node_id))
                        .and_then(|e| e.get("proxy_id").and_then(Value::as_str))
                        .and_then(|pid| {
                            let owner = self.gemini_plane.panel.env_owner_of(node_id);
                            vm2_gemini_admin::envview::proxy_record_for(
                                self.gemini_plane.proxy_view.as_ref(),
                                pid,
                                owner.as_deref(),
                            )
                            .or_else(|| {
                                use vm2_gemini_admin::collab::ProxyPoolView;
                                self.gemini_plane.proxy_view.with_auth(pid)
                            })
                        });
                    recover_proxy_risk_flags = vm2_gemini_admin::envview::proxy_risk_flags_for(
                        proxy_row.as_ref(),
                        shared.contains(node_id),
                    );
                }
            }
        }

        Ok(json!({
            "platform": norm_platform,
            "node_id": canonical_node_id,
            "vm_id": resolved_vm_id,
            "resolved_actions": resolved_actions,
            "cleared_health_rows": cleared_health,
            "reenabled": reenabled,
            "event_id": event_id,
            "recommended_action": "none",
            "proxy_risk_flags": recover_proxy_risk_flags,
        }))
    }
}

/// Register the 3 Leader-only remediation jobs on `JobRunner`.
pub fn register_jobs(runner: &Arc<JobRunner>, rt: Arc<RemediationRuntime>) {
    {
        let r = Arc::clone(&rt);
        runner.register(
            JobSpec::leader("account-remediation-reconciler", Duration::from_secs(30))
                .initial_delay(Duration::from_secs(15))
                .timeout(Duration::from_secs(120)),
            job(move |_ctx| {
                let r = Arc::clone(&r);
                async move {
                    r.run_reconciler_once().await?;
                    Ok(JobOutcome::Done)
                }
            }),
        );
    }
    {
        let r = Arc::clone(&rt);
        runner.register(
            JobSpec::leader("afo-sync-outbox-dispatcher", Duration::from_secs(5))
                .initial_delay(Duration::from_secs(5))
                .timeout(Duration::from_secs(60)),
            job(move |_ctx| {
                let r = Arc::clone(&r);
                async move {
                    r.run_outbox_dispatcher_once().await?;
                    Ok(JobOutcome::Done)
                }
            }),
        );
    }
    {
        let r = Arc::clone(&rt);
        runner.register(
            JobSpec::leader("account-remediation-reaper", Duration::from_secs(3600))
                .initial_delay(Duration::from_secs(300))
                .timeout(Duration::from_secs(300)),
            job(move |_ctx| {
                let r = Arc::clone(&r);
                async move {
                    r.run_reaper_once().await?;
                    Ok(JobOutcome::Done)
                }
            }),
        );
    }
}

/// Integration API extension wrapper that exposes `POST /api/integration/v1/remediation/recover`
/// (delegating to `POST /api/panel/remediation/recover` under full Integration API auth) while
/// forwarding all other extension routes to `inner`.
pub struct RemediationIntegrationExt {
    pub inner: Option<Arc<dyn IntegrationExt>>,
}

impl IntegrationExt for RemediationIntegrationExt {
    fn match_route(&self, method: &http::Method, segments: &[&str]) -> Option<IntegrationRoute> {
        if *method == http::Method::POST && segments == ["remediation", "recover"] {
            return Some(IntegrationRoute {
                panel_path: "/api/panel/remediation/recover".to_owned(),
                scopes: &["vms:write"],
                sanitizer: None,
            });
        }
        self.inner
            .as_ref()
            .and_then(|ext| ext.match_route(method, segments))
    }

    fn extra_allowed(&self, kind: &BodySanitizer) -> &'static [&'static str] {
        self.inner
            .as_ref()
            .map_or(&[], |ext| ext.extra_allowed(kind))
    }

    fn sanitize_key_write(
        &self,
        input: &Value,
        out: &mut serde_json::Map<String, Value>,
        create: bool,
    ) -> Result<(), SanitizeError> {
        match &self.inner {
            Some(ext) => ext.sanitize_key_write(input, out, create),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accounts_are_stopped_only_when_the_switch_is_on() {
        for routing in [
            json!({}),
            json!({"failover": {"max_total_attempts": 12}}),
            json!({"failover": {"account_auto_stop": false}}),
            json!({"failover": {"account_auto_stop": "true"}}),
        ] {
            assert!(!auto_stop_enabled(&routing), "{routing}");
        }
        assert!(auto_stop_enabled(
            &json!({"failover": {"account_auto_stop": true}})
        ));
    }

    #[test]
    fn verdicts_stop_accounts_only_in_enforce_mode_without_an_open_breaker() {
        let report = |mode: &str, tripped: bool| -> HealthShadowReportResponse {
            serde_json::from_value(json!({
                "ok": true,
                "platforms": [{
                    "platform": "codex", "mode": mode, "observations": 0, "diffs": 0,
                    "quarantined_nodes": 0, "breaker_tripped": tripped
                }],
                "recent_diffs": []
            }))
            .unwrap()
        };
        assert!(may_stop(&report("enforce", false), "codex"));
        assert!(!may_stop(&report("enforce", true), "codex"));
        assert!(!may_stop(&report("shadow", false), "codex"));
        assert!(!may_stop(&report("off", false), "codex"));
        assert!(!may_stop(&report("enforce", false), "claude"));
    }

    #[test]
    fn hmac_signature_matches_expected_format_and_determinism() {
        let sig1 = compute_afo_hmac_signature("s3cr3t", 1700000000, "evt_1", r#"{"ok":true}"#);
        let sig2 = compute_afo_hmac_signature("s3cr3t", 1700000000, "evt_1", r#"{"ok":true}"#);
        let sig_diff = compute_afo_hmac_signature("s3cr3t", 1700000001, "evt_1", r#"{"ok":true}"#);
        assert_eq!(sig1, sig2);
        assert_ne!(sig1, sig_diff);
        assert!(sig1.starts_with("sha256="));
        assert_eq!(sig1.len(), "sha256=".len() + 64);
    }

    #[test]
    fn masks_emails_safely() {
        assert_eq!(mask_email("alice@example.com"), "al***@example.com");
        assert_eq!(mask_email("a@b.co"), "a***@b.co");
        assert_eq!(mask_email("  bob.smith@gmail.com "), "bo***@gmail.com");
        assert_eq!(mask_email("plain-id"), "pl***");
        assert_eq!(mask_email(""), "");
    }

    #[test]
    fn resolves_ownership_from_supplier_tags_and_origin() {
        let tags = json!({
            "vm:vm-1": { "supplier_id": "sup-1", "supplier_name": "Acme" },
            "gemini:gem-2": { "supplierId": "sup-2", "name": "Beta" }
        });

        let own1 = resolve_ownership("claude", "acc-1", Some("vm-1"), Some("platform"), &tags);
        assert_eq!(own1.ownership_type, "supplier");
        assert_eq!(own1.supplier_id.as_deref(), Some("sup-1"));
        assert_eq!(own1.supplier_name.as_deref(), Some("Acme"));

        let own2 = resolve_ownership("gemini", "gem-2", None, None, &tags);
        assert_eq!(own2.ownership_type, "supplier");
        assert_eq!(own2.supplier_id.as_deref(), Some("sup-2"));
        assert_eq!(own2.supplier_name.as_deref(), Some("Beta"));

        let own3 = resolve_ownership("claude", "acc-3", Some("vm-3"), Some("afo"), &tags);
        assert_eq!(own3.ownership_type, "supplier");
        assert_eq!(own3.supplier_name.as_deref(), Some("afo"));

        let own4 = resolve_ownership("claude", "acc-4", Some("vm-4"), Some("platform"), &tags);
        assert_eq!(own4.ownership_type, "owned");
        assert_eq!(own4.supplier_id, None);
        assert_eq!(own4.supplier_name, None);

        // Platform-owned tag prefixes must resolve as `owned` while retaining tag labels.
        let platform_tags = json!({
            "vm:cf-self": { "supplier_id": "platform-self", "supplier_name": "平台自有" },
            "vm:cf-zero": { "supplier_id": "platform-zero", "supplier_name": "平台自有-零注入" },
            "vm:cf-dunder": { "supplier_id": "__platform__", "supplier_name": "Platform" },
            "vm:cf-name-only": { "supplier_name": "平台自有-测试" }
        });
        let p_self = resolve_ownership(
            "claude",
            "acc-5",
            Some("cf-self"),
            Some("platform"),
            &platform_tags,
        );
        assert_eq!(p_self.ownership_type, "owned");
        assert_eq!(p_self.supplier_id.as_deref(), Some("platform-self"));
        assert_eq!(p_self.supplier_name.as_deref(), Some("平台自有"));

        let p_zero = resolve_ownership(
            "claude",
            "acc-6",
            Some("cf-zero"),
            Some("platform"),
            &platform_tags,
        );
        assert_eq!(p_zero.ownership_type, "owned");
        assert_eq!(p_zero.supplier_id.as_deref(), Some("platform-zero"));
        assert_eq!(p_zero.supplier_name.as_deref(), Some("平台自有-零注入"));

        let p_dunder =
            resolve_ownership("claude", "acc-7", Some("cf-dunder"), None, &platform_tags);
        assert_eq!(p_dunder.ownership_type, "owned");
        assert_eq!(p_dunder.supplier_id.as_deref(), Some("__platform__"));

        let p_name = resolve_ownership(
            "claude",
            "acc-8",
            Some("cf-name-only"),
            None,
            &platform_tags,
        );
        assert_eq!(p_name.ownership_type, "owned");
        assert_eq!(p_name.supplier_name.as_deref(), Some("平台自有-测试"));
    }

    #[test]
    fn exponential_backoff_clamps_to_one_hour() {
        assert_eq!(outbox_backoff_secs(1), 15);
        assert_eq!(outbox_backoff_secs(2), 30);
        assert_eq!(outbox_backoff_secs(3), 60);
        assert_eq!(outbox_backoff_secs(4), 120);
        assert_eq!(outbox_backoff_secs(9), 3600);
        assert_eq!(outbox_backoff_secs(10), 3600);
    }

    #[test]
    fn integration_ext_matches_remediation_recover_route() {
        let ext = RemediationIntegrationExt { inner: None };
        let r = ext
            .match_route(&http::Method::POST, &["remediation", "recover"])
            .expect("route must match");
        assert_eq!(r.panel_path, "/api/panel/remediation/recover");
        assert_eq!(r.scopes, &["vms:write"]);
        assert!(
            ext.match_route(&http::Method::GET, &["remediation", "recover"])
                .is_none()
        );
    }

    #[test]
    fn webhook_payloads_include_full_afo_contract_fields() {
        let own = OwnershipInfo {
            ownership_type: "supplier".into(),
            supplier_id: Some("sup-42".into()),
            supplier_name: Some("Acme".into()),
        };
        let actions = vec!["status=disabled".to_owned(), "schedulable=0".to_owned()];

        // Claude with vm_id -> external_id = vm_id
        let claude_p = build_remediation_event_payload(
            "rem_1_100",
            "account.class_a_banned",
            "claude",
            "pool-a",
            "account",
            "acc-1",
            Some("vm-9"),
            "al***@example.com",
            &own,
            "A",
            "account_banned",
            "source=runtime_403",
            "https://claude.ai/",
            &actions,
            5,
            10,
        );
        assert_eq!(claude_p["external_id"], "vm-9");
        assert_eq!(claude_p["node_id"], "acc-1");
        assert_eq!(claude_p["vm_id"], "vm-9");
        assert_eq!(claude_p["evidence_summary"], "source=runtime_403");
        assert_eq!(
            claude_p["remediation_action"],
            "status=disabled,schedulable=0"
        );
        assert_eq!(claude_p["actions_taken"], json!(actions));
        assert_eq!(claude_p["pool_active"], 5);
        assert_eq!(claude_p["pool_total"], 10);
        assert_eq!(
            claude_p["pool_watermark"],
            json!({ "active": 5, "total": 10 })
        );
        assert_eq!(claude_p["supplier_id"], "sup-42");
        assert_eq!(claude_p["supplier_name"], "Acme");
        assert_eq!(claude_p["supplier_user_id"], "sup-42");
        assert_eq!(claude_p["recommended_action"], "replace_banned");
        assert_eq!(claude_p["proxy_risk_flags"], json!([]));

        // Gemini verify_account with proxy risk flags -> rebind_proxy_first
        let gem_risky = build_remediation_event_payload_with_risk(
            "rem_risk_100",
            "account.class_b_action_required",
            "gemini",
            "google",
            "gemini_env",
            "env-risky",
            None,
            "ge***@gmail.com",
            &own,
            "B",
            "verify_account",
            "source=runtime_403",
            "https://accounts.google.com/ServiceLogin",
            &["schedulable=0".to_owned()],
            3,
            10,
            &["shared_slash24".to_owned(), "high_risk_isp".to_owned()],
        );
        assert_eq!(gem_risky["recommended_action"], "rebind_proxy_first");
        assert_eq!(
            gem_risky["proxy_risk_flags"],
            json!(["shared_slash24", "high_risk_isp"])
        );

        // Gemini verify_account without proxy risk flags -> verify
        let gem_clean = build_remediation_event_payload_with_risk(
            "rem_clean_100",
            "account.class_b_action_required",
            "gemini",
            "google",
            "gemini_env",
            "env-clean",
            None,
            "ge***@gmail.com",
            &own,
            "B",
            "verify_account",
            "source=runtime_403",
            "https://accounts.google.com/ServiceLogin",
            &["schedulable=0".to_owned()],
            3,
            10,
            &[],
        );
        assert_eq!(gem_clean["recommended_action"], "verify");
        assert_eq!(gem_clean["proxy_risk_flags"], json!([]));

        // Claude without vm_id -> external_id falls back to account_id
        let claude_no_vm = build_remediation_event_payload(
            "rem_2_100",
            "account.class_b_action_required",
            "claude",
            "pool-a",
            "account",
            "acc-2",
            Some(""),
            "bo***@example.com",
            &own,
            "B",
            "reauth",
            "source=probe",
            "",
            &["schedulable=0".to_owned()],
            4,
            10,
        );
        assert_eq!(claude_no_vm["external_id"], "acc-2");

        // Gemini -> external_id = env_id
        let gem_p = build_remediation_event_payload(
            "rem_3_100",
            "account.class_b_action_required",
            "gemini",
            "gem-pool",
            "gemini_env",
            "env-7",
            None,
            "ge***@gmail.com",
            &own,
            "B",
            "verify_account",
            "source=model_test",
            "https://accounts.google.com/ServiceLogin",
            &["schedulable=0".to_owned()],
            3,
            8,
        );
        assert_eq!(gem_p["external_id"], "env-7");
        assert_eq!(gem_p["node_id"], "env-7");
        assert_eq!(gem_p["evidence_summary"], "source=model_test");
        assert_eq!(gem_p["remediation_action"], "schedulable=0");
        assert_eq!(gem_p["pool_active"], 3);
        assert_eq!(gem_p["pool_total"], 8);
        assert_eq!(gem_p["supplier_user_id"], "sup-42");

        // account.recovered payload
        let rec_p = build_recovered_event_payload(
            "rec_claude_acc-1_200",
            "claude",
            "pool-a",
            "account",
            "acc-1",
            Some("vm-9"),
            Some("sup-42"),
            Some("Acme"),
            "operator_recovery; force_unban=true, trigger_recheck=false",
            &["status=active".to_owned(), "schedulable=1".to_owned()],
            6,
            10,
            1,
            2,
            false,
            200,
        );
        assert_eq!(rec_p["event_type"], "account.recovered");
        assert_eq!(rec_p["external_id"], "vm-9");
        assert_eq!(rec_p["node_id"], "acc-1");
        assert_eq!(rec_p["vm_id"], "vm-9");
        assert_eq!(rec_p["remediation_action"], "status=active,schedulable=1");
        assert_eq!(rec_p["pool_active"], 6);
        assert_eq!(rec_p["pool_total"], 10);
        assert_eq!(rec_p["pool_watermark"], json!({ "active": 6, "total": 10 }));
        assert_eq!(rec_p["supplier_id"], "sup-42");
        assert_eq!(rec_p["supplier_name"], "Acme");
        assert_eq!(rec_p["supplier_user_id"], "sup-42");
        assert_eq!(
            rec_p["evidence_summary"],
            "operator_recovery; force_unban=true, trigger_recheck=false"
        );

        // Codex -> external_id = vm_id, platform = openai, node_type = codex_vm
        let codex_p = build_remediation_event_payload(
            "rem_4_100",
            "account.class_a_banned",
            "openai",
            "codex-pool",
            "codex_vm",
            "vm-codex-1",
            Some("vm-codex-1"),
            "cx***@example.com",
            &own,
            "A",
            "account_banned",
            "source=runtime_403",
            default_action_url("openai", "account_banned"),
            &actions,
            2,
            5,
        );
        assert_eq!(codex_p["platform"], "openai");
        assert_eq!(codex_p["node_type"], "codex_vm");
        assert_eq!(codex_p["external_id"], "vm-codex-1");
        assert_eq!(codex_p["action_url"], "https://chatgpt.com/");
    }

    #[test]
    fn class_a_force_unban_guard_blocks_without_flag_and_allows_override() {
        let make_row = |sev: &str| RemediationActionRow {
            id: 1,
            idempotency_key: "k".into(),
            platform: "claude".into(),
            pool: "p".into(),
            node_type: "account".into(),
            node_id: "acc-1".into(),
            email_masked: "a***@b.com".into(),
            ownership_type: "owned".into(),
            supplier_id: None,
            supplier_name: None,
            severity_class: sev.into(),
            reason_code: "account_banned".into(),
            evidence_summary: "src".into(),
            action_url: String::new(),
            trigger_source: "reconciler".into(),
            remediation_state: "open".into(),
            actions_taken_json: json!([]),
        };

        let class_a = vec![make_row("A")];
        let err = check_class_a_force_unban_guard(&class_a, false).unwrap_err();
        assert_eq!(err.0, StatusCode::CONFLICT);
        assert_eq!(err.1, "class_a_banned_requires_force_unban");

        assert!(check_class_a_force_unban_guard(&class_a, true).is_ok());

        let class_b = vec![make_row("B")];
        assert!(check_class_a_force_unban_guard(&class_b, false).is_ok());
        assert!(check_class_a_force_unban_guard(&[], false).is_ok());
    }
}
