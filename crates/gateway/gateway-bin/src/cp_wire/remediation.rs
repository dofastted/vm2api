//! Account Remediation Reconciler, AFO Sync Outbox Dispatcher, Safe Resource Reaper,
//! Recovery Hook (`POST /api/integration/v1/remediation/recover`), and Integration Route wrapper.

use crate::cp_wire::gemini::GeminiPlane;
use crate::cp_wire::notify::ProcessNotify;
use crate::cp_wire::slots::ResyncCallback;
use async_trait::async_trait;
use hmac::{Hmac, Mac};
use http::StatusCode;
use scheduler_core::SchedulerEngine;
use scheduler_proto::{HealthCredentialReplacedRequest, NodeKey, UnrestRequest};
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
use vm2_store::repos::remediation::{NewRemediationAction, classify_severity};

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
                    return OwnershipInfo {
                        ownership_type: "supplier".into(),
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

fn default_action_url(platform: &str, reason_code: &str) -> &'static str {
    match (platform, reason_code) {
        ("gemini", "verify_account") => "https://accounts.google.com/ServiceLogin",
        ("gemini", "account_banned") => "https://support.google.com/accounts/contact/disabled2",
        ("claude", "account_banned") => "https://claude.ai/",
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
}

impl RemediationRuntime {
    pub fn new(
        store: Vm2Store,
        engine: Arc<SchedulerEngine>,
        gemini_plane: Arc<GeminiPlane>,
        notify_svc: Arc<NotifyService>,
        notify_backend: Arc<ProcessNotify>,
        on_resync: ResyncCallback,
        public_base_url: Option<String>,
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
        })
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

    /// Reconciler pass (every 30s, leader-only).
    pub async fn run_reconciler_once(&self) -> Result<(), String> {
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
        let claude_candidates = self
            .store
            .remediation()
            .list_claude_terminal_candidates()
            .await
            .map_err(|e| format!("list_claude_terminal_candidates: {e}"))?;

        for cand in claude_candidates {
            let Some(sev) = classify_severity(&cand.code) else {
                continue;
            };
            let committed = self
                .store
                .remediation()
                .apply_claude_account_remediation(&cand.account_id, sev)
                .await
                .map_err(|e| format!("apply_claude_account_remediation: {e}"))?;
            let changed = *committed.value();
            if changed {
                committed.publish(self.store.cache().as_ref());
                mutated_topology = true;
            }
            let actions_taken: Vec<String> = if sev == "A" {
                vec!["status=disabled".into(), "schedulable=0".into()]
            } else {
                vec!["schedulable=0".into()]
            };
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
                    evidence_summary: format!("source={}", cand.source),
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
                let payload = json!({
                    "event_id": event_id,
                    "event_type": event_type,
                    "platform": "claude",
                    "pool": cand.pool_name,
                    "node_type": "account",
                    "node_id": cand.account_id,
                    "vm_id": cand.vm_id,
                    "email_masked": email_masked,
                    "ownership_type": ownership.ownership_type,
                    "supplier_id": ownership.supplier_id,
                    "supplier_name": ownership.supplier_name,
                    "severity_class": sev,
                    "reason_code": cand.code,
                    "action_url": action_url,
                    "actions_taken": actions_taken,
                    "pool_watermark": { "active": wm.active, "total": wm.total },
                });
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
        let gemini_candidates = self
            .store
            .remediation()
            .list_gemini_terminal_candidates()
            .await
            .map_err(|e| format!("list_gemini_terminal_candidates: {e}"))?;

        if !gemini_candidates.is_empty() {
            let env_list = self
                .gemini_plane
                .host
                .call("list", json!({}))
                .await
                .ok();
            let envs_arr = env_list
                .as_ref()
                .and_then(|v| v.get("environments"))
                .and_then(Value::as_array);
            let mut env_by_id: HashMap<String, &Value> = HashMap::new();
            let mut gem_total: i64 = 0;
            let mut gem_active: i64 = 0;
            if let Some(arr) = envs_arr {
                gem_total = arr.len() as i64;
                for e in arr {
                    if let Some(id) = e.get("id").and_then(Value::as_str) {
                        env_by_id.insert(id.to_owned(), e);
                        let auth_ok = e.get("auth_state").and_then(Value::as_str) == Some("authorized");
                        let sched_ok = self.gemini_plane.prefs.resolved(id)["schedulable"] != false;
                        if auth_ok && sched_ok {
                            gem_active += 1;
                        }
                    }
                }
            }

            for cand in gemini_candidates {
                let Some(sev) = classify_severity(&cand.code) else {
                    continue;
                };
                let env_val = env_by_id.get(&cand.node_id).copied();
                let current_auth = env_val
                    .and_then(|e| e.get("auth_state"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let current_sched = self.gemini_plane.prefs.resolved(&cand.node_id)["schedulable"] != false;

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
                        &Map::from_iter([("schedulable".to_owned(), Value::Bool(false))]),
                    );
                    actions_taken.push("schedulable=0".into());
                    mutated_topology = true;
                    gem_active = (gem_active - 1).max(0);
                }

                let raw_email = env_val
                    .and_then(|e| e.pointer("/account/email"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let email_masked = mask_email(raw_email);
                let ownership = resolve_ownership(
                    "gemini",
                    &cand.node_id,
                    None,
                    None,
                    &supplier_tags,
                );
                let idempotency_key = format!(
                    "gemini:{}:{}:{}",
                    cand.node_id, cand.code, cand.observed_at_ms
                );
                let action_url = default_action_url("gemini", &cand.code).to_owned();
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
                        evidence_summary: format!("source={}", cand.source),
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
                    let payload = json!({
                        "event_id": event_id,
                        "event_type": event_type,
                        "platform": "gemini",
                        "pool": cand.pool_name,
                        "node_type": "gemini_env",
                        "node_id": cand.node_id,
                        "email_masked": email_masked,
                        "ownership_type": ownership.ownership_type,
                        "supplier_id": ownership.supplier_id,
                        "supplier_name": ownership.supplier_name,
                        "severity_class": sev,
                        "reason_code": cand.code,
                        "action_url": action_url,
                        "actions_taken": actions_taken,
                        "pool_watermark": { "active": gem_active, "total": gem_total },
                    });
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
        }

        if mutated_topology {
            (self.on_resync)("account_remediation");
        }

        // 3. Dispatch Telegram notifications if enabled.
        if !alerts.is_empty() {
            let notify_cfg = self.notify_svc.config();
            if notify_cfg.get("enabled") == Some(&Value::Bool(true))
                && notify_cfg.pointer("/telegram/enabled") == Some(&Value::Bool(true))
            {
                let tg_only = vec!["telegram".to_owned()];
                if alerts.len() == 1 {
                    let msg =
                        render_remediation_alert_message(&alerts[0], &notify_cfg, &self.public_base_url);
                    let _ = self
                        .notify_backend
                        .dispatch_message(&notify_cfg, &msg, Some(&tg_only))
                        .await;
                } else {
                    let summary =
                        render_remediation_batch_summary(&alerts, &notify_cfg, &self.public_base_url);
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
                    let _ = self
                        .store
                        .remediation()
                        .mark_outbox_delivered(row.id)
                        .await;
                }
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    let err_text = format!("http_{status}");
                    let next_attempts = row.attempts + 1;
                    let dead = next_attempts >= MAX_OUTBOX_ATTEMPTS;
                    let backoff = outbox_backoff_secs(next_attempts);
                    warn!(
                        event_id = %row.event_id,
                        attempts = next_attempts,
                        dead,
                        status,
                        "[afo-outbox] webhook delivery failed"
                    );
                    let _ = self
                        .store
                        .remediation()
                        .mark_outbox_failed(row.id, next_attempts, backoff, &err_text, dead)
                        .await;
                }
                Err(e) => {
                    let next_attempts = row.attempts + 1;
                    let dead = next_attempts >= MAX_OUTBOX_ATTEMPTS;
                    let backoff = outbox_backoff_secs(next_attempts);
                    warn!(
                        event_id = %row.event_id,
                        attempts = next_attempts,
                        dead,
                        error = %e,
                        "[afo-outbox] webhook request error"
                    );
                    let _ = self
                        .store
                        .remediation()
                        .mark_outbox_failed(row.id, next_attempts, backoff, &e.to_string(), dead)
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
                v.get("environments")
                    .and_then(Value::as_array)
                    .map(|arr| {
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
        for action in due {
            let ok_24h = self
                .store
                .remediation()
                .count_ok_requests_24h(&action.node_id)
                .await
                .unwrap_or(0);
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
    ) -> Result<Value, (StatusCode, &'static str, String)> {
        let is_gemini = matches!(platform, "gemini" | "google");
        let norm_platform = if is_gemini { "gemini" } else { "claude" };
        let node_type = if is_gemini { "gemini_env" } else { "account" };

        let resolved_actions = self
            .store
            .remediation()
            .resolve_open_for_node(node_type, node_id)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, "db_error", e.to_string()))?;

        let mut cleared_health = self
            .store
            .remediation()
            .clear_health_states_for_node(node_type, node_id)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, "db_error", e.to_string()))?;
        if !is_gemini {
            cleared_health += self
                .store
                .remediation()
                .clear_health_states_for_node("claude_vm", node_id)
                .await
                .unwrap_or(0);
        }

        // Notify SchedulerEngine (`credential_replaced` + `unrest(clear_ban=true)`).
        let node_keys: Vec<NodeKey> = if is_gemini {
            vec![NodeKey::new(format!("gemini_env:{node_id}"))]
        } else {
            vec![
                NodeKey::new(format!("claude_vm:{node_id}")),
                NodeKey::new(format!("account:{node_id}")),
            ]
        };
        for nk in node_keys {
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

        // Re-enable account / Gemini environment.
        let mut reenabled = false;
        if is_gemini {
            let _ = self.gemini_plane.prefs.patch(
                node_id,
                &Map::from_iter([("schedulable".to_owned(), Value::Bool(true))]),
            );
            let _ = self
                .gemini_plane
                .host
                .call("enable", json!({ "id": node_id }))
                .await;
            reenabled = true;
            if trigger_recheck {
                let _ = self.gemini_plane.panel.retest(node_id, None, None).await;
            }
        } else {
            let committed = self
                .store
                .remediation()
                .recover_claude_account(node_id)
                .await
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, "db_error", e.to_string()))?;
            reenabled = *committed.value();
            committed.publish(self.store.cache().as_ref());
        }

        // Enqueue `account.recovered` into `afo_sync_outbox`.
        let ts = now_unix_secs();
        let event_id = format!("rec_{norm_platform}_{node_id}_{ts}");
        let payload = json!({
            "event_id": event_id,
            "event_type": "account.recovered",
            "platform": norm_platform,
            "node_type": node_type,
            "node_id": node_id,
            "resolved_actions": resolved_actions,
            "cleared_health_rows": cleared_health,
            "trigger_recheck": trigger_recheck,
            "recovered_at": ts,
        });
        let _ = self
            .store
            .remediation()
            .enqueue_outbox(&event_id, "account.recovered", &payload)
            .await;

        (self.on_resync)("remediation_recover");

        Ok(json!({
            "platform": norm_platform,
            "node_id": node_id,
            "resolved_actions": resolved_actions,
            "cleared_health_rows": cleared_health,
            "reenabled": reenabled,
            "event_id": event_id,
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
        assert!(ext
            .match_route(&http::Method::GET, &["remediation", "recover"])
            .is_none());
    }
}
