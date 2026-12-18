//! Account-state reconciliation shared by the panel (refresh / enable) and the periodic account
//! inspection: `reconcileGeminiAccountCheck` (routes.mjs:2153-2425), the panel's
//! `cancelPendingGeminiAutoStop` (:3771-3836), and the auto-stop helpers they use from
//! vm/dead-slot-reaper.mjs (`normalizeDeadSlotReapConfig` :191, `applyAutoStopPending` :321).

use crate::collab::{AutoStopReaper, SchedulerView, SlotSync};
use crate::inventory::normalize_owner_id;
use crate::jsv::{self, date_parse, iso, to_js_string, trim, truthy};
use crate::prefs::{
    DEFAULT_REAP_DELAY_SEC, SlotPrefs, build_auto_stop_cancelled, clamp_seconds, clean_detail,
    normalize_google_upstream_reason, safe_google_appeal_url, safe_google_validation_url,
    sanitize_auto_stop, to_iso_or_null,
};
use crate::view::{confirmed_check_ban_reason, gemini_email_of};
use regex::Regex;
use serde_json::{Map, Value};
use std::sync::LazyLock;

static REASON_CODE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9._-]{0,63}$").expect("reason regex"));

/// `canonicalSlotId(id, 'gemini')`.
pub fn gemini_slot_id(env_id: &str) -> String {
    let s = trim(env_id);
    if s.is_empty() {
        String::new()
    } else if s.starts_with("gemini:") {
        s.to_owned()
    } else {
        format!("gemini:{s}")
    }
}

fn as_bool(v: Option<&Value>, fallback: bool) -> bool {
    match v {
        None | Some(Value::Null) => fallback,
        Some(Value::Bool(b)) => *b,
        Some(x) => match trim(&to_js_string(x)).to_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => true,
            "false" | "0" | "no" | "off" => false,
            _ => fallback,
        },
    }
}

/// `normalizeDeadSlotReapConfig(raw)` -> (enabled, delay_sec).
pub fn reap_config(raw: Option<&Value>) -> (bool, f64) {
    let src = jsv::object(raw);
    let get = |k: &str| src.and_then(|m| m.get(k));
    (
        as_bool(get("enabled"), true),
        clamp_seconds(
            get("delay_sec"),
            0.01,
            30.0 * 86_400.0,
            DEFAULT_REAP_DELAY_SEC,
        ),
    )
}

/// `applyAutoStopPending(existing, { reason, detail, delaySec, unschedulableAt, now })`;
/// `None` where Node throws (invalid reason).
pub fn apply_auto_stop_pending(
    existing: Option<&Value>,
    reason: &str,
    detail: Option<&Value>,
    delay_sec: f64,
    unschedulable_at: Option<&Value>,
    now_ms: i64,
) -> Option<Value> {
    let existing = sanitize_auto_stop(existing);
    let state = existing
        .as_ref()
        .and_then(|e| e.get("state"))
        .and_then(Value::as_str);
    if state == Some("pending") {
        return existing;
    }
    let clean_unsched = to_iso_or_null(unschedulable_at);
    if state == Some("cancelled")
        && existing
            .as_ref()
            .and_then(|e| e.get("cancel_reason"))
            .and_then(Value::as_str)
            == Some("operator_cancel")
        && clean_unsched.is_some()
        && existing
            .as_ref()
            .and_then(|e| e.get("unschedulable_at"))
            .and_then(Value::as_str)
            == clean_unsched.as_deref()
    {
        return existing;
    }
    let normalized = trim(reason).to_lowercase();
    if !REASON_CODE.is_match(&normalized) {
        return None;
    }
    let safe_delay = clamp_seconds(
        Some(&jsv::number(delay_sec)),
        0.01,
        30.0 * 86_400.0,
        DEFAULT_REAP_DELAY_SEC,
    );
    let detected = iso(now_ms as f64).unwrap_or_default();
    let detected_ms = date_parse(&detected).unwrap_or(now_ms as f64);
    let due = iso(detected_ms + vm2_catalog::gemini_policy::js::math_round(safe_delay * 1000.0))
        .unwrap_or_default();
    let mut m = Map::new();
    m.insert("state".into(), Value::from("pending"));
    m.insert("reason".into(), Value::from(normalized));
    if let Some(d) = clean_detail(detail) {
        m.insert("detail".into(), Value::from(d));
    }
    m.insert("detected_at".into(), Value::from(detected));
    m.insert("due_at".into(), Value::from(due));
    m.insert("delay_sec".into(), jsv::number(safe_delay));
    if let Some(u) = clean_unsched {
        m.insert("unschedulable_at".into(), Value::from(u));
    }
    m.insert("attempts".into(), Value::from(0));
    for k in [
        "last_attempt_at",
        "last_error",
        "stopped_at",
        "cancelled_at",
    ] {
        m.insert(k.into(), Value::Null);
    }
    Some(Value::Object(m))
}

/// What a reconciliation / cancel needs from the panel's world.
pub struct ReconcileCtx<'a> {
    pub prefs: &'a SlotPrefs,
    pub scheduler: &'a dyn SchedulerView,
    pub slot_sync: &'a dyn SlotSync,
    pub reaper: Option<&'a dyn AutoStopReaper>,
    /// `getRoutingConfig()` (the whole routing view).
    pub routing: Value,
    pub now_ms: i64,
}

fn obj(entries: Vec<(&str, Value)>) -> Value {
    let mut m = Map::new();
    for (k, v) in entries {
        m.insert(k.to_owned(), v);
    }
    Value::Object(m)
}

fn opt(s: Option<String>) -> Value {
    s.map_or(Value::Null, Value::from)
}

fn event(f: &str, mut args: Value) -> Value {
    if let Value::Object(m) = &mut args {
        m.insert("fn".into(), Value::from(f));
    }
    args
}

/// The panel's `cancelPendingGeminiAutoStop(envId, { actor, reason, email, ownerUserId, clear })`
/// -> `{ cancelled, auto_stop }`. `owner` = `Some(..)` when the caller passed `ownerUserId`.
pub fn cancel_pending_auto_stop(
    ctx: &ReconcileCtx<'_>,
    env_id: &str,
    actor: &str,
    reason: &str,
    email: Option<&str>,
    owner: Option<String>,
    clear: bool,
) -> (bool, Value) {
    let pref = ctx.prefs.get(env_id);
    let Some(existing) = sanitize_auto_stop(pref.get("auto_stop")) else {
        return (false, Value::Null);
    };
    let owner = normalize_owner_id(owner.as_deref());
    let slot_code = pref
        .get("slot_code")
        .filter(|v| truthy(v))
        .cloned()
        .unwrap_or(Value::Null);
    if let Some(reaper) = ctx.reaper {
        let out = reaper.cancel_gemini_auto_stop(&obj(vec![
            ("envId", Value::from(env_id)),
            ("actor", Value::from(actor)),
            ("reason", Value::from(reason)),
            ("email", email.map_or(Value::Null, Value::from)),
            ("ownerUserId", opt(owner)),
            ("slotCode", slot_code),
            ("clear", Value::Bool(clear)),
        ]));
        return (
            out.get("cancelled").is_some_and(truthy),
            out.get("auto_stop").cloned().unwrap_or(Value::Null),
        );
    }
    if existing.get("state").and_then(Value::as_str) != Some("pending") {
        if clear {
            ctx.prefs.clear_auto_stop(env_id);
        }
        return (false, if clear { Value::Null } else { existing });
    }
    let Some(cancelled) = build_auto_stop_cancelled(Some(&existing), actor, reason, ctx.now_ms)
    else {
        return (false, Value::Null);
    };
    if clear {
        ctx.prefs.clear_auto_stop(env_id);
    } else {
        ctx.prefs.set_auto_stop(env_id, cancelled.clone());
    }
    let slot_id = gemini_slot_id(env_id);
    let c = |k: &str| cancelled.get(k).cloned().unwrap_or(Value::Null);
    ctx.slot_sync.lifecycle_event(event(
        "recordEvent",
        obj(vec![
            ("slotId", Value::from(slot_id.clone())),
            ("provider", Value::from("gemini")),
            ("slotCode", slot_code),
            ("email", email.map_or(Value::Null, Value::from)),
            ("ownerUserId", opt(owner)),
            ("eventType", Value::from("auto_close_cancelled")),
            ("reason", c("cancel_reason")),
            ("detail", c("reason")),
            ("actor", c("cancelled_by")),
            (
                "meta",
                obj(vec![
                    ("death_reason", c("reason")),
                    ("detected_at", c("detected_at")),
                    ("previous_due_at", c("due_at")),
                ]),
            ),
            (
                "idempotencyKey",
                Value::from(format!(
                    "auto_close_cancelled:{slot_id}:{}:{}",
                    to_js_string(&c("detected_at")),
                    to_js_string(&c("cancelled_at"))
                )),
            ),
            ("createdAt", c("cancelled_at")),
        ]),
    ));
    (true, if clear { Value::Null } else { cancelled })
}

const AUTO_RECOVERABLE: &[&str] = &[
    "reauth_required",
    "verification_required",
    "location_unsupported",
    "ineligible",
    "quota_exhausted_paused",
];

fn or<'v>(a: Option<&'v Value>, b: Option<&'v Value>) -> Option<&'v Value> {
    match a {
        Some(x) if truthy(x) => Some(x),
        _ => b,
    }
}

/// `reconcileGeminiAccountCheck(envId, refreshed, {...})` -> `changed`.
pub fn reconcile_account_check(
    ctx: &ReconcileCtx<'_>,
    env_id: &str,
    refreshed: &Value,
    owner_user_id: Option<&str>,
    manual: bool,
) -> bool {
    if env_id.is_empty() || !matches!(refreshed, Value::Object(_) | Value::Array(_)) {
        return false;
    }
    // Post-login onboarding owns gating until all steps complete: never unlock a gated
    // environment or arm auto-stop / revoke its preserved OAuth credential here.
    if crate::onboarding::gate(refreshed).is_some() {
        return false;
    }
    let account = refreshed
        .get("account")
        .filter(|a| matches!(a, Value::Object(_) | Value::Array(_)));
    let af = |k: &str| account.and_then(|a| a.get(k));
    let auth_state = refreshed.get("auth_state");
    let auth_state_str = auth_state.and_then(Value::as_str);
    let eligibility = af("eligibility").filter(|v| truthy(v)).map(to_js_string);
    let prev_unsched = ctx
        .prefs
        .resolved(env_id)
        .get("unschedulable")
        .cloned()
        .filter(|v| !v.is_null());
    let mut changed = false;
    let email = gemini_email_of(refreshed);
    let slot_id = gemini_slot_id(env_id);
    let pref_snapshot = ctx.prefs.get(env_id);
    let slot_code = pref_snapshot
        .get("slot_code")
        .filter(|v| truthy(v))
        .cloned()
        .or_else(|| {
            ctx.slot_sync
                .slot_identity(env_id)
                .and_then(|i| i.get("slot_code").filter(|v| truthy(v)).cloned())
        })
        .unwrap_or(Value::Null);
    let owner = normalize_owner_id(owner_user_id);
    let email_v = email.clone().map_or(Value::Null, Value::from);
    let owner_v = opt(owner.clone());

    let arm_auto_stop = |reason: &str, detail: &Value| {
        if let Some(reaper) = ctx.reaper {
            reaper.schedule_gemini_auto_stop(&obj(vec![
                ("envId", Value::from(env_id)),
                ("reason", Value::from(reason)),
                ("detail", detail.clone()),
                ("authState", auth_state.cloned().unwrap_or(Value::Null)),
                ("actor", Value::from("system")),
                ("email", email_v.clone()),
                ("ownerUserId", owner_v.clone()),
                ("slotCode", slot_code.clone()),
            ]));
            return;
        }
        let auth_lower = match auth_state {
            Some(x) if truthy(x) => to_js_string(x).to_lowercase(),
            _ => String::new(),
        };
        if auth_lower == "disabled" {
            return;
        }
        let (enabled, delay) = reap_config(ctx.routing.get("dead_slot_reap"));
        if !enabled {
            return;
        }
        let pref_now = ctx.prefs.get(env_id);
        let existing = sanitize_auto_stop(pref_now.get("auto_stop"));
        let unsched_at = pref_now
            .get("unschedulable")
            .and_then(|u| u.get("at"))
            .filter(|v| truthy(v));
        let Some(next) = apply_auto_stop_pending(
            existing.as_ref(),
            reason,
            Some(detail),
            delay,
            unsched_at,
            ctx.now_ms,
        ) else {
            return;
        };
        let ex = |k: &str| existing.as_ref().and_then(|e| e.get(k));
        let unchanged = next.get("state").and_then(Value::as_str) != Some("pending")
            || (ex("state").and_then(Value::as_str) == Some("pending")
                && ex("detected_at") == next.get("detected_at")
                && ex("due_at") == next.get("due_at"));
        if unchanged {
            return;
        }
        ctx.prefs.set_auto_stop(env_id, next.clone());
        let n = |k: &str| next.get(k).cloned().unwrap_or(Value::Null);
        ctx.slot_sync.lifecycle_event(event(
            "recordEvent",
            obj(vec![
                ("slotId", Value::from(slot_id.clone())),
                ("provider", Value::from("gemini")),
                ("slotCode", slot_code.clone()),
                ("email", email_v.clone()),
                ("ownerUserId", owner_v.clone()),
                ("eventType", Value::from("auto_close_scheduled")),
                ("reason", Value::from(reason)),
                ("detail", detail.clone()),
                ("actor", Value::from("system")),
                (
                    "meta",
                    obj(vec![
                        ("detected_at", n("detected_at")),
                        ("due_at", n("due_at")),
                        ("delay_sec", n("delay_sec")),
                    ]),
                ),
                (
                    "idempotencyKey",
                    Value::from(format!(
                        "auto_close_scheduled:{slot_id}:{}:{reason}",
                        to_js_string(&n("detected_at"))
                    )),
                ),
            ]),
        ));
    };

    let cancel_pending = |reason: &str, actor: &str| {
        let existing = sanitize_auto_stop(ctx.prefs.get(env_id).get("auto_stop"));
        let Some(existing) =
            existing.filter(|e| e.get("state").and_then(Value::as_str) == Some("pending"))
        else {
            return;
        };
        if let Some(reaper) = ctx.reaper {
            reaper.cancel_gemini_auto_stop(&obj(vec![
                ("envId", Value::from(env_id)),
                ("actor", Value::from(actor)),
                ("reason", Value::from(reason)),
                ("email", email_v.clone()),
                ("ownerUserId", owner_v.clone()),
                ("slotCode", slot_code.clone()),
                ("clear", Value::Bool(true)),
            ]));
            return;
        }
        ctx.prefs.clear_auto_stop(env_id);
        let e = |k: &str| existing.get(k).cloned().unwrap_or(Value::Null);
        ctx.slot_sync.lifecycle_event(event(
            "recordEvent",
            obj(vec![
                ("slotId", Value::from(slot_id.clone())),
                ("provider", Value::from("gemini")),
                ("slotCode", slot_code.clone()),
                ("email", email_v.clone()),
                ("ownerUserId", owner_v.clone()),
                ("eventType", Value::from("auto_close_cancelled")),
                ("reason", Value::from(reason)),
                ("detail", e("reason")),
                ("actor", Value::from(actor)),
                (
                    "meta",
                    obj(vec![
                        ("death_reason", e("reason")),
                        ("detected_at", e("detected_at")),
                        ("previous_due_at", e("due_at")),
                    ]),
                ),
                (
                    "idempotencyKey",
                    Value::from(format!(
                        "auto_close_cancelled:{slot_id}:{}:{reason}",
                        to_js_string(&e("detected_at"))
                    )),
                ),
            ]),
        ));
    };

    if let Some(email) = &email {
        ctx.slot_sync.lifecycle_event(event(
            "syncSlotMetadata",
            obj(vec![
                ("rawId", Value::from(env_id)),
                ("provider", Value::from("gemini")),
                ("email", Value::from(email.as_str())),
            ]),
        ));
    }

    let account_state = af("state").and_then(Value::as_str);
    if auth_state_str == Some("reauth_required") || account_state == Some("reauth_required") {
        let detail = or(or(af("error_message"), af("error_code")), None)
            .filter(|v| truthy(v))
            .cloned()
            .unwrap_or_else(|| Value::from("Google OAuth 凭证已失效，需重新授权"));
        let mut extra = Map::new();
        extra.insert(
            "error_code".into(),
            or(
                af("error_code"),
                Some(&Value::from("gemini_oauth_required")),
            )
            .cloned()
            .unwrap_or(Value::Null),
        );
        extra.insert(
            "upstream_status".into(),
            jsv::coalesce(af("http_status"), None)
                .cloned()
                .unwrap_or(Value::from(401)),
        );
        ctx.prefs
            .mark_unschedulable(env_id, "reauth_required", &detail_str(&detail), &extra);
        changed = true;
        ctx.slot_sync.lifecycle_event(event(
            "onCredentialEnded",
            obj(vec![
                ("slotId", Value::from(slot_id.clone())),
                ("provider", Value::from("gemini")),
                ("status", Value::from("revoked")),
                ("reason", Value::from("reauth_required")),
                ("endDetail", detail.clone()),
                ("actor", Value::from("system")),
            ]),
        ));
        arm_auto_stop("reauth_required", &detail);
    } else if let Some(elig) = eligibility
        .as_deref()
        .filter(|e| matches!(*e, "verification_required" | "ineligible"))
    {
        let confirmed = if elig == "ineligible" {
            confirmed_check_ban_reason(account)
        } else {
            None
        };
        let http_status = jsv::safe_int(af("http_status"));
        if let Some(ban) = confirmed {
            let detail = or(or(af("error_message"), af("error_code")), None)
                .filter(|v| truthy(v))
                .cloned()
                .unwrap_or_else(|| Value::from(ban));
            let appeal = safe_google_appeal_url(or(af("appeal_url"), af("validation_url")));
            let upstream =
                normalize_google_upstream_reason(or(af("upstream_reason"), af("reason")))
                    .unwrap_or_else(|| {
                        if ban == "account_tos_disabled" {
                            "TOS_VIOLATION"
                        } else {
                            "ACCOUNT_SUSPENDED"
                        }
                        .to_owned()
                    });
            let mut extra = Map::new();
            extra.insert(
                "error_code".into(),
                or(af("error_code"), Some(&Value::from(ban)))
                    .cloned()
                    .unwrap_or(Value::Null),
            );
            extra.insert("upstream_reason".into(), Value::from(upstream));
            if let Some(a) = appeal {
                extra.insert("appeal_url".into(), Value::from(a));
            }
            if let Some(s) = http_status {
                extra.insert("upstream_status".into(), Value::from(s));
            }
            ctx.prefs
                .mark_unschedulable(env_id, ban, &detail_str(&detail), &extra);
            changed = true;
            if let Some(a) = account {
                ctx.scheduler.sync_account_quota_state(env_id, a);
            }
            ctx.slot_sync.lifecycle_event(event(
                "onCredentialEnded",
                obj(vec![
                    ("slotId", Value::from(slot_id.clone())),
                    ("provider", Value::from("gemini")),
                    ("status", Value::from("banned")),
                    ("reason", Value::from(ban)),
                    ("endDetail", detail.clone()),
                    ("actor", Value::from("system")),
                ]),
            ));
            arm_auto_stop(ban, &detail);
        } else {
            let validation = safe_google_validation_url(af("validation_url"));
            let upstream =
                normalize_google_upstream_reason(or(af("upstream_reason"), af("reason"))).or_else(
                    || (elig == "verification_required").then(|| "VALIDATION_REQUIRED".to_owned()),
                );
            let mut extra = Map::new();
            if let Some(c) = af("error_code").filter(|v| truthy(v)) {
                extra.insert("error_code".into(), c.clone());
            }
            if let Some(u) = upstream {
                extra.insert("upstream_reason".into(), Value::from(u));
            }
            if let Some(v) = validation {
                extra.insert("validation_url".into(), Value::from(v));
            }
            if let Some(s) = http_status {
                extra.insert("upstream_status".into(), Value::from(s));
            }
            let msg = or(af("error_message"), None)
                .filter(|v| truthy(v))
                .map(to_js_string)
                .unwrap_or_default();
            ctx.prefs.mark_unschedulable(env_id, elig, &msg, &extra);
            changed = true;
            if let Some(a) = account {
                ctx.scheduler.sync_account_quota_state(env_id, a);
            }
            ctx.slot_sync.lifecycle_event(event(
                "onCredentialStateChange",
                obj(vec![
                    ("slotId", Value::from(slot_id.clone())),
                    ("provider", Value::from("gemini")),
                    ("isHealthy", Value::Bool(false)),
                    ("state", Value::from(elig)),
                ]),
            ));
        }
    } else if auth_state_str == Some("authorized")
        && matches!(account_state, Some("ok" | "partial"))
    {
        let cancel_reason = if manual {
            "manual_refresh_recovered"
        } else {
            "refresh_recovered"
        };
        let cancel_actor = if manual { "operator" } else { "system" };
        let prev_reason = prev_unsched
            .as_ref()
            .and_then(|u| u.get("reason"))
            .and_then(Value::as_str);
        let can_clear = prev_unsched.is_some()
            && (manual || prev_reason.is_some_and(|r| AUTO_RECOVERABLE.contains(&r)));
        let blocked = prev_unsched.is_some() && !can_clear;
        if can_clear {
            cancel_pending(cancel_reason, cancel_actor);
            ctx.prefs.clear_unschedulable(env_id);
            changed = true;
        } else if prev_unsched.is_none() {
            cancel_pending(cancel_reason, cancel_actor);
        }
        if !blocked {
            let resolved = ctx.prefs.resolved(env_id);
            let is_sched = resolved.get("schedulable") != Some(&Value::Bool(false))
                && !resolved.get("unschedulable").is_some_and(truthy);
            if is_sched
                && let Some(a) = account
                && let Some(rep) = ctx.scheduler.sync_account_quota_state(env_id, a)
                && (jsv::num_or0(rep.get("clearedModels")) > 0.0
                    || jsv::num_or0(rep.get("clearedGroups")) > 0.0)
            {
                changed = true;
            }
            ctx.slot_sync.lifecycle_event(event(
                "onCredentialStateChange",
                obj(vec![
                    ("slotId", Value::from(slot_id.clone())),
                    ("provider", Value::from("gemini")),
                    ("isHealthy", Value::Bool(is_sched)),
                    (
                        "state",
                        Value::from(if is_sched { "authorized" } else { "disabled" }),
                    ),
                ]),
            ));
        }
    }
    if changed {
        ctx.scheduler.invalidate_catalog_cache();
    }
    changed
}

/// `markUnschedulable(id, reason, detail)`: a non-string detail becomes ''.
fn detail_str(v: &Value) -> String {
    v.as_str().map(str::to_owned).unwrap_or_default()
}
