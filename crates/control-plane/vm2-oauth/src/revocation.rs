//! Refresh outcome classification and the vm.json verdict for dead grants.
//!
//! Ports oauth-credentials.mjs `classifyCredentialRefresh` (:1633), `refreshErrorCodeOf` (:1660),
//! `markVmRefreshError` (:1705), `clearUpgradeRequired` (:1679); server.mjs `publicCredentialRefreshResult`
//! (:1355); transport/go-worker-client.mjs `credentialSummary`; transport/kernel-router.mjs
//! `credentialEnsureFailure` verdict (:215); and the parts of pool/schedule-state.mjs (`applyUnschedulable`,
//! `deriveScheduleFields`, `migrateScheduleRecord`) and vm/dead-slot-reaper.mjs (`sanitizeAutoStop`,
//! `applyAutoStopPending`, `normalizeDeathReason`, ...) that the verdict writes.
//!
//! The transforms work on the parsed vm.json (`serde_json::Value`); the slot actor (vm2-slot) owns the file
//! write, exactly once per command. A fatal verdict parks the slot `unschedulable` and arms `auto_stop`.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::js::{self, or, truthy};
use crate::lifecycle::{CredentialEnded, LifecycleEvent, TrackerCall};
use crate::mode;

pub const REFRESH_SKEW_MS: f64 = 5.0 * 60.0 * 1000.0;
pub const PROACTIVE_REFRESH_SKEW_MS: f64 = 15.0 * 60.0 * 1000.0;

/// `needsRefresh(expiresAt, now, skewMs)`.
pub fn needs_refresh(expires_at: Option<&Value>, now_ms: f64, skew_ms: f64) -> bool {
    let ms = crate::credfile::expires_at_to_ms(expires_at);
    if ms == 0.0 {
        return true;
    }
    ms - now_ms <= skew_ms
}

static WORKER_TRANSPORT_CODES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(worker_output_invalid|worker_exec_failed|worker_timeout|worker_output_limit|credential_pull_failed|credential_sync_failed)$",
    )
    .expect("regex")
});
static FATAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"invalid_grant|invalid_refresh_token|refresh_token_missing|refresh token not found|token has been revoked|token_revoked|invalidated oauth token|oauth_revoked|oauth_no_refresh").expect("regex")
});
static RETRYABLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"timeout|transport|network|temporar|worker_unavailable|worker_timeout|worker_socket",
    )
    .expect("regex")
});

fn error_code(result: &Value) -> String {
    js::str_or_empty(or(&[
        js::get(result.get("error"), "code"),
        result.get("error_code"),
    ]))
}

fn unguarded_transport_failure(result: &Value) -> bool {
    result.get("attempt_guard") == Some(&json!(false))
        && WORKER_TRANSPORT_CODES.is_match(&error_code(result))
}

/// Refresh outcome class: `refreshed` | `already_fresh` | `fatal` | `retryable` | `failed`.
pub fn classify_credential_refresh(result: &Value) -> &'static str {
    if truthy(result.get("ok")) {
        return if truthy(result.get("refreshed")) {
            "refreshed"
        } else {
            "already_fresh"
        };
    }
    let code = error_code(result);
    // The worker sent this token once without a usable answer; only re-authorization resolves it.
    if code == "refresh_outcome_unknown" || unguarded_transport_failure(result) {
        return "failed";
    }
    let message = js::str_or_empty(or(&[
        js::get(result.get("error"), "message"),
        result.get("message"),
        result.get("error"),
    ]));
    let status = js::num_or_zero(result.get("status"));
    let blob = format!("{code} {message}").to_lowercase();
    if FATAL.is_match(&blob) {
        return "fatal";
    }
    if status == 429.0
        || status >= 500.0
        || matches!(
            code.as_str(),
            "credential_required" | "proxy_required" | "oauth_duplicate_refresh_token"
        )
        || WORKER_TRANSPORT_CODES.is_match(&code)
        || RETRYABLE.is_match(&blob)
    {
        return "retryable";
    }
    "failed"
}

static RE_INVALID_GRANT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)invalid_grant").expect("regex"));
static RE_INVALID_RT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)invalid_refresh_token").expect("regex"));
static RE_RT_MISSING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)refresh_token_missing|refresh token not found").expect("regex")
});
static RE_REVOKED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)token has been revoked|token_revoked|invalidated oauth token|oauth_revoked")
        .expect("regex")
});

/// `refreshErrorCodeOf`: the code persisted as `vm.claude.refresh_error`.
pub fn refresh_error_code_of(result: &Value) -> String {
    if unguarded_transport_failure(result) {
        return "worker_upgrade_required".into();
    }
    let code = error_code(result).trim().to_string();
    let message = js::str_or_empty(or(&[
        js::get(result.get("error"), "message"),
        result.get("message"),
    ]));
    let blob = format!("{code} {message}");
    if RE_INVALID_GRANT.is_match(&blob) {
        return "invalid_grant".into();
    }
    if RE_INVALID_RT.is_match(&blob) {
        return "invalid_refresh_token".into();
    }
    if RE_RT_MISSING.is_match(&blob) {
        return "refresh_token_missing".into();
    }
    if RE_REVOKED.is_match(&blob) {
        return "oauth_revoked".into();
    }
    if code.is_empty() {
        "credential_refresh_failed".into()
    } else {
        code
    }
}

/// `credentialSummary(credential, now)` (go-worker-client.mjs).
pub fn credential_summary(credential: &Value, now_ms: f64) -> Value {
    let expires_at = match credential.get("expires_at") {
        None => Value::Null,
        Some(v) => v.clone(),
    };
    let e = js::to_number(Some(&expires_at));
    let expires_at_ms = if js::truthy(Some(&js::num(e))) && e < 10_000_000_000.0 {
        e * 1000.0
    } else {
        e
    };
    let mode_raw = js::str_or_empty(or(&[credential.get("type"), credential.get("mode")]));
    let nn = |v: Option<&Value>| {
        v.filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(Value::Null)
    };
    let has_access = match credential.get("has_access") {
        Some(v) if !v.is_null() => v.clone(),
        _ => json!(truthy(or(&[
            credential.get("access_token"),
            credential.get("api_key")
        ]))),
    };
    let has_refresh = match credential.get("has_refresh") {
        Some(v) if !v.is_null() => v.clone(),
        _ => json!(truthy(credential.get("refresh_token"))),
    };
    json!({
        "type": nn(or(&[credential.get("type"), credential.get("mode")])),
        "mode": nn(or(&[credential.get("mode"), credential.get("type")])),
        "account_uuid": nn(credential.get("account_uuid")),
        "org_uuid": nn(credential.get("org_uuid")),
        "scope": nn(credential.get("scope")),
        "auth_scheme": nn(credential.get("auth_scheme")),
        "has_access": has_access,
        "has_refresh": has_refresh,
        "needs_refresh": if mode::is_api_key_mode(&mode_raw) { false } else { needs_refresh(Some(&expires_at), now_ms, REFRESH_SKEW_MS) },
        "expires_at": expires_at,
        "ttl_seconds": if expires_at_ms.is_finite() && expires_at_ms > 0.0 {
            js::num(((expires_at_ms - now_ms) / 1000.0).ceil().max(0.0))
        } else {
            Value::Null
        },
        "generation": nn(credential.get("_token_version")),
    })
}

/// `publicCredentialRefreshResult(vmId, result, { force })` (server.mjs:1355): what the panel and the monitor see.
pub fn public_credential_refresh_result(vm_id: &str, result: &Value, force: bool) -> Value {
    let refresh_class = classify_credential_refresh(result);
    let empty = json!({});
    let credential = result
        .get("credential")
        .filter(|v| truthy(Some(v)))
        .unwrap_or(&empty);
    let nullish = |v: Option<&Value>| v.cloned().unwrap_or(Value::Null);
    let mut out = json!({
        "ok": truthy(result.get("ok")),
        "vm_id": vm_id,
        "refresh_owner": "go-slot-worker",
        "proxy_required": true,
        "force": force,
        "refreshed": truthy(result.get("refreshed")),
        "shared": truthy(result.get("shared")),
        "refresh_class": refresh_class,
        "credential": {
            "has_access": truthy(credential.get("has_access")),
            "has_refresh": truthy(credential.get("has_refresh")),
            "needs_refresh": truthy(credential.get("needs_refresh")),
            "expires_at": nullish(credential.get("expires_at")),
            "ttl_seconds": nullish(credential.get("ttl_seconds")),
            "generation": nullish(credential.get("generation")),
        },
    });
    if !truthy(result.get("ok")) {
        let derived = refresh_error_code_of(result);
        let code = if derived == "worker_upgrade_required" {
            derived
        } else {
            let c = js::get(result.get("error"), "code");
            if truthy(c) {
                js::to_string(c)
            } else {
                "credential_refresh_failed".into()
            }
        };
        let message = match code.as_str() {
            "refresh_outcome_unknown" => {
                "An earlier refresh with this credential has no recorded result; re-authorize the slot"
            }
            "worker_upgrade_required" => {
                "The slot worker cannot guard refresh retries; update kin-worker on this node"
            }
            _ => match refresh_class {
                "fatal" => "OAuth credential was rejected",
                "retryable" => "OAuth credential refresh is temporarily unavailable",
                _ => "OAuth credential refresh failed",
            },
        };
        if let Some(m) = out.as_object_mut() {
            m.insert("error".into(), json!({ "code": code, "message": message }));
        }
    }
    out
}

/// Inference-path verdict on a failed pre-inference refresh (kernel-router.mjs:215 `credentialEnsureFailure`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnsureFailureVerdict {
    pub fatal: bool,
    pub revoked: bool,
    /// The error code returned to the client.
    pub code: String,
}

static ENSURE_FATAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)invalid_grant|oauth_revoked|token has been revoked|token_revoked|invalidated oauth token|refresh_token_missing")
        .expect("regex")
});

/// The classification half of `credentialEnsureFailure(result, ensured)`.
pub fn ensure_failure_verdict(ensured_error: Option<&Value>) -> EnsureFailureVerdict {
    let error = match ensured_error {
        Some(e @ Value::Object(_)) => e.clone(),
        _ => json!({}),
    };
    let raw_str = match ensured_error {
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    };
    let blob = format!(
        "{} {} {}",
        js::str_or_empty(error.get("code")),
        js::str_or_empty(error.get("message")),
        raw_str
    );
    let fatal = ENSURE_FATAL.is_match(&blob);
    let revoked = RE_REVOKED.is_match(&blob);
    let code = if fatal {
        if revoked {
            "oauth_revoked".to_string()
        } else {
            let c = js::str_or_empty(error.get("code"));
            if c.is_empty() {
                "invalid_grant".into()
            } else {
                c
            }
        }
    } else {
        let c = js::str_or_empty(error.get("code"));
        if c.is_empty() {
            "credential_refresh_failed".into()
        } else {
            c
        }
    };
    EnsureFailureVerdict {
        fatal,
        revoked,
        code,
    }
}

// ---------------------------------------------------------------------------------------------------------
// schedule-state.mjs (subset): the two unschedulable reasons a refresh verdict writes, plus legacy migration.

const UNSCHEDULABLE_REASONS: &[&str] = &[
    "no_credential",
    "account_missing",
    "account_disabled",
    "oauth_revoked",
    "oauth_invalid_grant",
    "oauth_no_refresh",
    "oauth_cleared",
    "oauth_expired",
    "credential_refresh_failed",
    "credential_blocked",
    "organization_disabled",
    "upstream_billing_required",
    "license_crag_host_over_quota",
    "account_verification",
    "proxy_required",
    "proxy_desynced",
    "runtime_start_failed",
    "maintenance_failed",
    "circuit_escalated",
    "legacy_unknown",
    "vm_stopped",
    "vm_dead",
    "vm_error",
    "vm_disabled",
];

pub fn is_unschedulable_reason(code: &str) -> bool {
    UNSCHEDULABLE_REASONS.contains(&code)
}

const HOLD_MAINTENANCE: &str = "maintenance";
const HOLD_PROXY: &str = "proxy_cooldown";
const NO_TICKET_REASONS: [&str; 2] = ["no_credential", "oauth_cleared"];

static LEGACY_HOLD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(kernel_update|[a-z_]*_worker_reload)$").expect("regex"));
static LEGACY_PROXY_HOLD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(egress_down|proxy_probe_failed|\|proxy=)").expect("regex"));
static LEGACY_DROP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(quota_\d+[mhd]|account_quota_exhausted|rate_limited|quota_refresh_failed)")
        .expect("regex")
});
static LEGACY_START_FAILED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)runtime start failed|start|boot|container|docker|kernel").expect("regex")
});
static PROXY_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\|proxy=([^|\s]+)").expect("regex"));

fn obj(vm: &mut Value) -> &mut Map<String, Value> {
    if !vm.is_object() {
        *vm = json!({});
    }
    match vm {
        Value::Object(m) => m,
        _ => unreachable!("normalized above"),
    }
}

fn stamp(vm: &mut Value, now_ms: i64) {
    let iso = js::iso_from_ms(now_ms);
    let m = obj(vm);
    m.insert("schedule_updated_at".into(), json!(iso));
    m.insert("updated_at".into(), json!(iso));
}

fn reason_of(v: Option<&Value>) -> Option<Value> {
    js::get(v, "reason").filter(|r| truthy(Some(r))).cloned()
}

/// `deriveScheduleFields(vm, { preserveStatus })`.
pub fn derive_schedule_fields(vm: &mut Value, preserve_status: bool) {
    let off = vm.get("schedule_off") == Some(&json!(true));
    let bad = reason_of(vm.get("unschedulable"));
    let hold = reason_of(vm.get("schedule_hold"));
    let schedulable = !off && bad.is_none() && hold.is_none();
    let off_reason = or(&[vm.get("schedule_off_reason"), Some(&json!("disabled"))])
        .cloned()
        .unwrap_or(json!("disabled"));
    let status = js::str_or_empty(vm.get("status")).to_lowercase();
    let m = obj(vm);
    m.insert("schedulable".into(), json!(schedulable));
    m.insert("schedule_manual".into(), json!(off));
    let disabled = bad
        .or(if off { Some(off_reason) } else { hold })
        .unwrap_or(Value::Null);
    m.insert("schedule_disabled_reason".into(), disabled);
    if schedulable && status == "paused" {
        m.insert("status".into(), json!("running"));
    }
    if !preserve_status && !schedulable && status == "running" {
        m.insert("status".into(), json!("paused"));
    }
}

/// `applyUnschedulable(vm, reason, detail)`.
pub fn apply_unschedulable(
    vm: &mut Value,
    reason: &str,
    detail: Option<Value>,
    now_ms: i64,
) -> Result<(), String> {
    if !is_unschedulable_reason(reason) {
        return Err(format!("not an unschedulable reason: {reason}"));
    }
    let detail = detail.filter(|d| truthy(Some(d))).unwrap_or(Value::Null);
    obj(vm).insert(
        "unschedulable".into(),
        json!({ "reason": reason, "detail": detail, "at": js::iso_from_ms(now_ms) }),
    );
    stamp(vm, now_ms);
    derive_schedule_fields(vm, true);
    Ok(())
}

/// `applyClearUnschedulable(vm, { by })` for the two system callers here (`credential_import`, `credential_present`).
pub fn apply_clear_unschedulable(vm: &mut Value, by: &str, now_ms: i64) {
    let Some(un) = vm.get("unschedulable").filter(|v| truthy(Some(v))) else {
        return;
    };
    if by == "credential_present"
        && !NO_TICKET_REASONS.contains(&js::str_or_empty(un.get("reason")).as_str())
    {
        return;
    }
    let m = obj(vm);
    m.shift_remove("unschedulable");
    if js::get(m.get("auto_stop"), "state") == Some(&json!("pending")) {
        m.shift_remove("auto_stop");
    }
    stamp(vm, now_ms);
    derive_schedule_fields(vm, true);
}

fn slice(s: &str, n: usize) -> String {
    js::slice_utf16(s, n)
}

/// `migrateScheduleRecord(vm)`: one-shot, idempotent upgrade of pre-four-state records.
pub fn migrate_schedule_record(vm: &mut Value) -> bool {
    if !vm.is_object() {
        return false;
    }
    if vm.get("schedule_off") == Some(&json!(true))
        || truthy(vm.get("unschedulable"))
        || truthy(vm.get("schedule_hold"))
    {
        return false;
    }
    if vm.get("schedulable") != Some(&json!(false)) {
        return false;
    }
    let reason = js::str_or_empty(vm.get("schedule_disabled_reason"))
        .trim()
        .to_string();
    let at = or(&[vm.get("schedule_updated_at"), Some(&Value::Null)])
        .cloned()
        .unwrap_or(Value::Null);
    let detail = or(&[vm.get("schedule_disabled_detail"), Some(&Value::Null)])
        .cloned()
        .unwrap_or(Value::Null);
    let m = obj(vm);
    if m.get("schedule_manual") == Some(&json!(true))
        || reason == "disabled"
        || reason == "stopped"
        || reason.is_empty()
    {
        m.insert("schedule_off".into(), json!(true));
        if !reason.is_empty() && reason != "disabled" {
            m.insert("schedule_off_reason".into(), json!(slice(&reason, 64)));
        }
    } else if is_unschedulable_reason(&reason) {
        m.insert(
            "unschedulable".into(),
            json!({ "reason": reason, "detail": detail, "at": at }),
        );
    } else if reason == "slot SOCKS5 proxy is required" {
        m.insert(
            "unschedulable".into(),
            json!({ "reason": "proxy_required", "detail": { "message": reason }, "at": at }),
        );
    } else if LEGACY_HOLD.is_match(&reason) {
        m.insert(
            "schedule_hold".into(),
            json!({ "reason": HOLD_MAINTENANCE, "detail": { "tag": reason }, "at": at }),
        );
    } else if LEGACY_PROXY_HOLD.is_match(&reason) {
        let proxy_id = PROXY_ID
            .captures(&reason)
            .and_then(|c| c.get(1))
            .map(|m| json!(m.as_str()))
            .unwrap_or(Value::Null);
        m.insert(
            "schedule_hold".into(),
            json!({ "reason": HOLD_PROXY, "detail": { "tag": proxy_id, "message": reason }, "at": at }),
        );
    } else if LEGACY_DROP.is_match(&reason) {
        // Quota parks live on temp_unschedulable_* and are re-derived live.
    } else if LEGACY_START_FAILED.is_match(&reason) {
        m.insert(
            "unschedulable".into(),
            json!({ "reason": "runtime_start_failed", "detail": { "message": slice(&reason, 240) }, "at": at }),
        );
    } else {
        m.insert(
            "unschedulable".into(),
            json!({ "reason": "legacy_unknown", "detail": { "raw": slice(&reason, 240) }, "at": at }),
        );
    }
    derive_schedule_fields(vm, true);
    true
}

// ---------------------------------------------------------------------------------------------------------
// dead-slot-reaper.mjs (subset)

const DEFAULT_DELAY_SEC: f64 = 3600.0;
const DEFAULT_SCAN_SEC: f64 = 30.0;
static REASON_CODE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9._-]{0,63}$").expect("regex"));
const HARD_DOWN: [&str; 4] = ["stopped", "dead", "error", "disabled"];
const BANNED_REASONS: [&str; 10] = [
    "organization_disabled",
    "account_disabled",
    "account_banned",
    "account_suspended",
    "account_tos_disabled",
    "permanent_ban",
    "gemini_account_suspended",
    "tos_violation",
    "account_deactivated",
    "workspace_deactivated",
];
const EXCLUDED_NON_TERMINAL: [&str; 34] = [
    "account_verification",
    "account_verification_required",
    "verification_required",
    "validation_required",
    "gemini_account_verification_required",
    "location_unsupported",
    "gemini_location_unsupported",
    "unsupported_region",
    "ineligible",
    "account_ineligible",
    "gemini_account_ineligible",
    "quota_exhausted",
    "quota_exhausted_paused",
    "quota_exhausted_cooldown",
    "account_quota_exhausted",
    "gemini_quota_exhausted",
    "rate_limited",
    "upstream_502",
    "proxy_502",
    "bridge_disconnected",
    "proxy_transport_failure",
    "proxy_or_edge_forbidden",
    "credential_refresh_failed",
    "refresh_rejected",
    "refresh_empty",
    "worker_upgrade_required",
    "oauth_refresh_required",
    "oauth_unconfirmed",
    "authentication_failed_after_refresh",
    "gemini_auth_failed",
    "gemini_oauth_required",
    "permission_denied",
    "no_credential",
    "oauth_cleared",
];

/// `routing.dead_slot_reap`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DeadSlotReapConfig {
    pub enabled: bool,
    pub delay_sec: f64,
    pub scan_interval_sec: f64,
}

impl Default for DeadSlotReapConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            delay_sec: DEFAULT_DELAY_SEC,
            scan_interval_sec: DEFAULT_SCAN_SEC,
        }
    }
}

pub(crate) fn as_bool(v: Option<&Value>, fallback: bool) -> bool {
    match v {
        None | Some(Value::Null) => fallback,
        Some(Value::Bool(b)) => *b,
        Some(other) => match js::to_string(Some(other)).trim().to_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => true,
            "false" | "0" | "no" | "off" => false,
            _ => fallback,
        },
    }
}

fn clamp_seconds(v: Option<&Value>, min: f64, max: f64, fallback: f64) -> f64 {
    let n = js::to_number(v);
    if !n.is_finite() || n <= 0.0 {
        return fallback;
    }
    let clamped = n.max(min).min(max);
    if clamped >= 1.0 {
        js::round(clamped)
    } else {
        clamped
    }
}

/// `normalizeDeadSlotReapConfig`.
pub fn normalize_dead_slot_reap_config(raw: Option<&Value>) -> DeadSlotReapConfig {
    let src = raw.filter(|v| v.is_object());
    DeadSlotReapConfig {
        enabled: as_bool(js::get(src, "enabled"), true),
        delay_sec: clamp_seconds(
            js::get(src, "delay_sec"),
            0.01,
            30.0 * 86_400.0,
            DEFAULT_DELAY_SEC,
        ),
        scan_interval_sec: clamp_seconds(
            js::get(src, "scan_interval_sec"),
            0.01,
            3600.0,
            DEFAULT_SCAN_SEC,
        ),
    }
}

/// `normalizeDeathReason` for `anthropic` / `openai` / `gemini`.
pub fn normalize_death_reason(provider: &str, reason: &str) -> String {
    let raw = reason.trim().to_lowercase();
    if raw.is_empty() || EXCLUDED_NON_TERMINAL.contains(&raw.as_str()) {
        return String::new();
    }
    match provider {
        "anthropic" => match raw.as_str() {
            "oauth_revoked" | "token_revoked" => "oauth_revoked".into(),
            "oauth_invalid_grant"
            | "invalid_grant"
            | "invalid_refresh_token"
            | "refresh_token_missing" => "oauth_invalid_grant".into(),
            "organization_disabled" | "account_deactivated" | "workspace_deactivated" => {
                "organization_disabled".into()
            }
            _ => raw,
        },
        "openai" => match raw.as_str() {
            "oauth_revoked" | "token_revoked" => "oauth_revoked".into(),
            "organization_disabled" | "account_deactivated" | "workspace_deactivated" => {
                "organization_disabled".into()
            }
            _ => raw,
        },
        "gemini" => match raw.as_str() {
            "account_suspended" | "gemini_account_suspended" => "account_suspended".into(),
            "account_tos_disabled" | "tos_violation" => "account_tos_disabled".into(),
            _ => raw,
        },
        _ => raw,
    }
}

pub fn is_terminal_account_death_reason(provider: &str, reason: &str) -> bool {
    let n = normalize_death_reason(provider, reason);
    match provider {
        "anthropic" => [
            "oauth_revoked",
            "oauth_invalid_grant",
            "organization_disabled",
            "oauth_no_refresh",
        ]
        .contains(&n.as_str()),
        "openai" => ["oauth_revoked", "organization_disabled"].contains(&n.as_str()),
        "gemini" => [
            "reauth_required",
            "account_suspended",
            "account_tos_disabled",
            "permanent_ban",
        ]
        .contains(&n.as_str()),
        _ => false,
    }
}

#[test]
fn gemini_terminal_reasons_are_provider_specific() {
    for reason in [
        " GEMINI_ACCOUNT_SUSPENDED ",
        "tos_violation",
        "permanent_ban",
    ] {
        assert_eq!(death_lifecycle_status_of("gemini", reason), Some("banned"));
        assert_eq!(death_lifecycle_status_of("openai", reason), None);
    }
    assert_eq!(death_lifecycle_status_of("gemini", "quota_exhausted"), None);
    assert_eq!(
        normalize_death_reason("gemini", "tos_violation"),
        "account_tos_disabled"
    );
}

/// `deathLifecycleStatusOf`: `banned` | `revoked` for terminal reasons.
pub fn death_lifecycle_status_of(provider: &str, reason: &str) -> Option<&'static str> {
    if !is_terminal_account_death_reason(provider, reason) {
        return None;
    }
    let n = normalize_death_reason(provider, reason);
    Some(if BANNED_REASONS.contains(&n.as_str()) {
        "banned"
    } else {
        "revoked"
    })
}

fn to_iso_or_null(v: Option<&Value>) -> Option<String> {
    match v {
        Some(Value::String(s)) if !s.trim().is_empty() => {
            js::date_parse(s.trim()).map(js::iso_from_ms)
        }
        Some(Value::Number(n)) => {
            let f = n.as_f64().unwrap_or(f64::NAN);
            (f.is_finite() && f > 0.0).then(|| js::iso_from_ms(f.floor() as i64))
        }
        _ => None,
    }
}

fn clean_str(v: Option<&Value>, max: usize) -> Option<String> {
    let v = v.filter(|v| !v.is_null())?;
    let s = js::to_string(Some(v)).trim().to_string();
    (!s.is_empty()).then(|| js::slice_utf16(&s, max))
}

fn clean_detail(v: Option<&Value>) -> Option<String> {
    let v = v.filter(|v| !v.is_null())?;
    let raw = match v {
        Value::String(s) => Value::String(s.clone()),
        Value::Object(_) | Value::Array(_) => or(&[
            v.get("message"),
            v.get("detail"),
            v.get("error"),
            v.get("description"),
            v.get("code"),
            Some(&json!("")),
        ])
        .cloned()
        .unwrap_or(json!("")),
        other => Value::String(js::to_string(Some(other))),
    };
    let s = js::str_or_empty(Some(&raw)).trim().to_string();
    (!s.is_empty()).then(|| js::slice_utf16(&s, 300))
}

/// `sanitizeAutoStop`.
pub fn sanitize_auto_stop(raw: Option<&Value>) -> Option<Value> {
    let Some(Value::Object(r)) = raw else {
        return None;
    };
    let state = match r.get("state") {
        Some(Value::String(s)) => s.trim().to_lowercase(),
        _ => String::new(),
    };
    if !["pending", "completed", "cancelled"].contains(&state.as_str()) {
        return None;
    }
    let reason = match r.get("reason") {
        Some(Value::String(s)) => s.trim().to_lowercase(),
        _ => String::new(),
    };
    if !REASON_CODE_RE.is_match(&reason) {
        return None;
    }
    let detected = to_iso_or_null(r.get("detected_at"))?;
    let due = to_iso_or_null(r.get("due_at"))?;
    let opt = |v: Option<String>| v.map(Value::String).unwrap_or(Value::Null);
    let attempts = match r.get("attempts") {
        Some(Value::Number(n))
            if n.as_i64()
                .is_some_and(|i| (0..=9_007_199_254_740_991).contains(&i)) =>
        {
            json!(n.as_i64())
        }
        _ => json!(0),
    };
    let mut out = Map::new();
    out.insert("state".into(), json!(state));
    out.insert("reason".into(), json!(reason));
    out.insert("detected_at".into(), json!(detected));
    out.insert("due_at".into(), json!(due));
    out.insert(
        "delay_sec".into(),
        js::num(clamp_seconds(
            r.get("delay_sec"),
            0.01,
            30.0 * 86_400.0,
            DEFAULT_DELAY_SEC,
        )),
    );
    out.insert("attempts".into(), attempts);
    out.insert(
        "last_attempt_at".into(),
        opt(to_iso_or_null(r.get("last_attempt_at"))),
    );
    out.insert("last_error".into(), opt(clean_detail(r.get("last_error"))));
    out.insert(
        "stopped_at".into(),
        opt(to_iso_or_null(r.get("stopped_at"))),
    );
    out.insert(
        "cancelled_at".into(),
        opt(to_iso_or_null(r.get("cancelled_at"))),
    );
    if let Some(d) = clean_detail(r.get("detail")) {
        out.insert("detail".into(), json!(d));
    }
    if let Some(u) = to_iso_or_null(r.get("unschedulable_at")) {
        out.insert("unschedulable_at".into(), json!(u));
    }
    if let Some(c) = clean_str(r.get("cancelled_by"), 64) {
        out.insert("cancelled_by".into(), json!(c));
    }
    if let Some(c) = clean_str(r.get("cancel_reason"), 64) {
        out.insert("cancel_reason".into(), json!(c));
    }
    Some(Value::Object(out))
}

/// `applyAutoStopPending(existing, { reason, detail, delaySec, unschedulableAt })` (never extends a pending one).
pub fn apply_auto_stop_pending(
    existing: Option<&Value>,
    reason: &str,
    detail: Option<&Value>,
    delay_sec: f64,
    unschedulable_at: Option<&Value>,
    now_ms: i64,
) -> Result<Value, String> {
    let existing = sanitize_auto_stop(existing);
    if let Some(e) = &existing
        && e.get("state") == Some(&json!("pending"))
    {
        return Ok(e.clone());
    }
    let clean_unsched = to_iso_or_null(unschedulable_at);
    if let Some(e) = &existing
        && e.get("state") == Some(&json!("cancelled"))
        && e.get("cancel_reason") == Some(&json!("operator_cancel"))
        && let Some(u) = &clean_unsched
        && e.get("unschedulable_at") == Some(&json!(u))
    {
        return Ok(e.clone());
    }
    let normalized = reason.trim().to_lowercase();
    if !REASON_CODE_RE.is_match(&normalized) {
        return Err(format!("invalid auto_stop reason: {reason}"));
    }
    let safe_delay = clamp_seconds(
        Some(&js::num(delay_sec)),
        0.01,
        30.0 * 86_400.0,
        DEFAULT_DELAY_SEC,
    );
    let detected_ms = now_ms;
    let due_ms = detected_ms + js::round(safe_delay * 1000.0) as i64;
    let mut out = Map::new();
    out.insert("state".into(), json!("pending"));
    out.insert("reason".into(), json!(normalized));
    if let Some(d) = clean_detail(detail) {
        out.insert("detail".into(), json!(d));
    }
    out.insert("detected_at".into(), json!(js::iso_from_ms(detected_ms)));
    out.insert("due_at".into(), json!(js::iso_from_ms(due_ms)));
    out.insert("delay_sec".into(), js::num(safe_delay));
    if let Some(u) = clean_unsched {
        out.insert("unschedulable_at".into(), json!(u));
    }
    out.insert("attempts".into(), json!(0));
    out.insert("last_attempt_at".into(), Value::Null);
    out.insert("last_error".into(), Value::Null);
    out.insert("stopped_at".into(), Value::Null);
    out.insert("cancelled_at".into(), Value::Null);
    Ok(Value::Object(out))
}

fn provider_of(vm: &Value) -> &'static str {
    if vm.get("platform") == Some(&json!("openai")) || vm.get("family") == Some(&json!("openai")) {
        "openai"
    } else {
        "anthropic"
    }
}

/// What `markVmRefreshError` decided.
#[derive(Debug, Clone, PartialEq)]
pub struct RefreshErrorMark {
    pub refresh_error: String,
    pub fatal: bool,
    pub normalized_reason: Option<String>,
    pub newly_armed: bool,
    pub lifecycle: Vec<TrackerCall>,
}

/// `markUnschedulable(project, id, reason, detail, { deadSlotReapConfig, actor })` (vm-registry.mjs:848) on the
/// parsed record → `(changed, lifecycle calls)`: the four-state migration, `applyUnschedulable` unless the same
/// reason without detail is already set, and for terminal account deaths the pending `auto_stop` plus
/// `onCredentialEnded` / `auto_close_scheduled`.
pub fn mark_unschedulable_record(
    vm: &mut Value,
    id_fallback: &str,
    reason: &str,
    detail: Option<Value>,
    reap: &DeadSlotReapConfig,
    actor: &str,
    now_ms: i64,
) -> (bool, Vec<TrackerCall>) {
    migrate_schedule_record(vm);
    let provider = provider_of(vm);
    let normalized = normalize_death_reason(provider, reason);
    let normalized = if normalized.is_empty() {
        reason.to_string()
    } else {
        normalized
    };
    let terminal = is_terminal_account_death_reason(provider, &normalized);
    let detail = detail.filter(|d| truthy(Some(d)));
    let same =
        js::get(vm.get("unschedulable"), "reason") == Some(&json!(reason)) && detail.is_none();
    let mut changed = false;
    if !same && apply_unschedulable(vm, reason, detail.clone(), now_ms).is_ok() {
        changed = true;
    }
    let detail_text = match &detail {
        None => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(d) => {
            let t = js::str_or_empty(or(&[d.get("message"), d.get("error"), d.get("reason")]));
            (!t.is_empty()).then_some(t)
        }
    };
    let mut calls = Vec::new();
    if terminal {
        let hard = HARD_DOWN.contains(&js::str_or_empty(vm.get("status")).to_lowercase().as_str());
        let mut armed = None;
        if reap.enabled && !hard {
            let existing = sanitize_auto_stop(vm.get("auto_stop"));
            let at = js::get(vm.get("unschedulable"), "at").cloned();
            let dv = detail_text.clone().map(Value::String);
            if let Ok(next) = apply_auto_stop_pending(
                vm.get("auto_stop"),
                &normalized,
                dv.as_ref(),
                reap.delay_sec,
                at.as_ref(),
                now_ms,
            ) {
                let unchanged = next.get("state") != Some(&json!("pending"))
                    || (existing.as_ref().and_then(|e| e.get("state")) == Some(&json!("pending"))
                        && existing.as_ref().and_then(|e| e.get("detected_at"))
                            == next.get("detected_at")
                        && existing.as_ref().and_then(|e| e.get("due_at")) == next.get("due_at"));
                if !unchanged {
                    obj(vm).insert("auto_stop".into(), next.clone());
                    armed = Some(next);
                    changed = true;
                }
            }
        }
        if changed {
            let slot_id = {
                let id = js::str_or_empty(vm.get("id"));
                if id.is_empty() {
                    id_fallback.to_string()
                } else {
                    id
                }
            };
            if let Some(status) = death_lifecycle_status_of(provider, &normalized) {
                calls.push(TrackerCall::CredentialEnded(CredentialEnded {
                    slot_id: slot_id.clone(),
                    provider: provider.into(),
                    status: status.into(),
                    reason: normalized.clone(),
                    end_detail: detail_text.clone(),
                    actor: actor.into(),
                }));
            }
            if let Some(stop) = armed {
                calls.push(TrackerCall::RecordEvent(LifecycleEvent {
                    slot_id: slot_id.clone(),
                    provider: provider.into(),
                    slot_code: vm.get("slot_code").filter(|v| truthy(Some(v))).cloned(),
                    email: None,
                    owner_user_id: vm.get("owner_user_id").filter(|v| truthy(Some(v))).cloned(),
                    event_type: "auto_close_scheduled".into(),
                    reason: Some(normalized.clone()),
                    detail: detail_text.clone(),
                    actor: actor.into(),
                    meta: json!({ "detected_at": stop.get("detected_at"), "due_at": stop.get("due_at"), "delay_sec": stop.get("delay_sec") }),
                    idempotency_key: format!(
                        "auto_close_scheduled:{slot_id}:{}:{normalized}",
                        js::str_or_empty(stop.get("detected_at"))
                    ),
                }));
            }
        }
    }
    (changed, calls)
}

/// `markVmRefreshError(vmPath, result, { deadSlotReapConfig })` on the parsed vm.json. Dead tickets leave the
/// pool even if 调度 was manually on: `unschedulable: oauth_revoked | oauth_invalid_grant`, running → paused,
/// and a pending `auto_stop` for terminal reasons.
pub fn mark_vm_refresh_error(
    vm: &mut Value,
    vm_id_fallback: &str,
    result: &Value,
    reap: &DeadSlotReapConfig,
    now_ms: i64,
) -> RefreshErrorMark {
    let mut claude = vm
        .get("claude")
        .filter(|c| c.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    crate::import::strip_credential_secrets(&mut claude);
    let code = refresh_error_code_of(result);
    if let Some(c) = claude.as_object_mut() {
        c.insert("refresh_error".into(), json!(code));
    }
    obj(vm).insert("claude".into(), claude);
    let fatal = classify_credential_refresh(result) == "fatal";
    let provider = provider_of(vm);
    let detail_raw = js::str_or_empty(or(&[
        js::get(result.get("error"), "message"),
        result.get("message"),
        result.get("error"),
        Some(&json!(code)),
    ]));
    let detail_msg = {
        let t = js::slice_utf16(detail_raw.trim(), 300);
        (!t.is_empty()).then_some(t)
    };
    let mut normalized_reason = None;
    let mut newly_armed = false;
    let mut armed: Option<Value> = None;
    if fatal {
        migrate_schedule_record(vm);
        let raw_reason = if code == "oauth_revoked" {
            "oauth_revoked"
        } else {
            "oauth_invalid_grant"
        };
        let n = normalize_death_reason(provider, raw_reason);
        let n = if n.is_empty() {
            raw_reason.to_string()
        } else {
            n
        };
        let mut detail = Map::new();
        detail.insert("refresh_error".into(), json!(code));
        if truthy(result.get("grant_rejected")) {
            detail.insert("grant_rejected".into(), Value::Bool(true));
        }
        let upstream_error = result
            .get("upstream_error")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(ue) = upstream_error {
            detail.insert("upstream_error".into(), json!(ue));
        }
        let cred_source = vm
            .pointer("/claude/source")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                result
                    .get("credential_source")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .map(str::to_owned);
        if let Some(src) = &cred_source {
            detail.insert("credential_source".into(), json!(src));
        }
        let is_external_export_source = cred_source.as_deref().is_some_and(|s| {
            matches!(
                s.to_ascii_lowercase().as_str(),
                "sub2api-account-export" | "afo-second-link"
            )
        });
        let external_dual_refresh_suspected = truthy(result.get("grant_rejected"))
            && (is_external_export_source
                || matches!(
                    upstream_error,
                    Some("invalid_grant" | "invalid_refresh_token")
                ));
        if external_dual_refresh_suspected {
            detail.insert("external_dual_refresh_suspected".into(), Value::Bool(true));
            tracing::warn!(
                vm_id = %vm_id_fallback,
                credential_source = cred_source.as_deref().unwrap_or("unknown"),
                upstream_error = upstream_error.unwrap_or("unknown"),
                "OAuth grant rejected on refresh; external dual-write refresh collision suspected"
            );
        }
        if let Some(m) = &detail_msg {
            detail.insert("message".into(), json!(m));
        }
        let _ = apply_unschedulable(vm, raw_reason, Some(Value::Object(detail)), now_ms);
        if js::str_or_empty(vm.get("status")).to_lowercase() == "running" {
            obj(vm).insert("status".into(), json!("paused"));
        }
        let hard_down =
            HARD_DOWN.contains(&js::str_or_empty(vm.get("status")).to_lowercase().as_str());
        if reap.enabled && !hard_down && is_terminal_account_death_reason(provider, &n) {
            let existing = sanitize_auto_stop(vm.get("auto_stop"));
            let unsched_at = js::get(vm.get("unschedulable"), "at").cloned();
            let detail_v = detail_msg.clone().map(Value::String);
            if let Ok(next) = apply_auto_stop_pending(
                vm.get("auto_stop"),
                &n,
                detail_v.as_ref(),
                reap.delay_sec,
                unsched_at.as_ref(),
                now_ms,
            ) {
                let unchanged = next.get("state") != Some(&json!("pending"))
                    || (existing.as_ref().and_then(|e| e.get("state")) == Some(&json!("pending"))
                        && existing.as_ref().and_then(|e| e.get("detected_at"))
                            == next.get("detected_at")
                        && existing.as_ref().and_then(|e| e.get("due_at")) == next.get("due_at"));
                if !unchanged {
                    obj(vm).insert("auto_stop".into(), next.clone());
                    newly_armed = true;
                    armed = Some(next);
                }
            }
        }
        normalized_reason = Some(n);
    }
    obj(vm).insert("updated_at".into(), json!(js::iso_from_ms(now_ms)));
    let mut lifecycle = Vec::new();
    if fatal {
        let slot_id = {
            let id = js::str_or_empty(vm.get("id"));
            if id.is_empty() {
                vm_id_fallback.to_string()
            } else {
                id
            }
        };
        if !slot_id.is_empty() {
            let reason = normalized_reason.clone().unwrap_or_default();
            let status = death_lifecycle_status_of(provider, &reason).unwrap_or("revoked");
            lifecycle.push(TrackerCall::CredentialEnded(CredentialEnded {
                slot_id: slot_id.clone(),
                provider: provider.into(),
                status: status.into(),
                reason: if reason.is_empty() {
                    code.clone()
                } else {
                    reason.clone()
                },
                end_detail: detail_msg.clone(),
                actor: "system".into(),
            }));
            if let (true, Some(stop)) = (newly_armed, &armed) {
                lifecycle.push(TrackerCall::RecordEvent(LifecycleEvent {
                    slot_id: slot_id.clone(),
                    provider: provider.into(),
                    slot_code: vm.get("slot_code").filter(|v| truthy(Some(v))).cloned(),
                    email: or(&[js::get(vm.get("claude"), "email"), vm.get("email")])
                        .filter(|v| truthy(Some(v)))
                        .cloned(),
                    owner_user_id: vm.get("owner_user_id").filter(|v| truthy(Some(v))).cloned(),
                    event_type: "auto_close_scheduled".into(),
                    reason: Some(reason.clone()),
                    detail: detail_msg.clone(),
                    actor: "system".into(),
                    meta: json!({
                        "detected_at": stop.get("detected_at"),
                        "due_at": stop.get("due_at"),
                        "delay_sec": stop.get("delay_sec"),
                    }),
                    idempotency_key: format!(
                        "auto_close_scheduled:{slot_id}:{}:{reason}",
                        js::str_or_empty(stop.get("detected_at"))
                    ),
                }));
            }
        }
    }
    RefreshErrorMark {
        refresh_error: code,
        fatal,
        normalized_reason,
        newly_armed,
        lifecycle,
    }
}

/// `clearUpgradeRequired`: drop exactly `worker_upgrade_required` once the worker has the journal.
pub fn clear_upgrade_required(vm: &mut Value, now_ms: i64) -> bool {
    if js::get(vm.get("claude"), "refresh_error") != Some(&json!("worker_upgrade_required")) {
        return false;
    }
    let mut claude = vm.get("claude").cloned().unwrap_or_else(|| json!({}));
    crate::import::strip_credential_secrets(&mut claude);
    if let Some(c) = claude.as_object_mut() {
        c.insert("refresh_error".into(), Value::Null);
    }
    let m = obj(vm);
    m.insert("claude".into(), claude);
    m.insert("updated_at".into(), json!(js::iso_from_ms(now_ms)));
    true
}
