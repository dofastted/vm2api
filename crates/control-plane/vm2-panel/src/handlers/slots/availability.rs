//! One availability verdict per slot and its projection onto the panel's schedule states:
//! `src/lib/pool/availability.mjs` (`evaluateAccount`, `credStatusFromAvailability`,
//! `isLeftoverQuotaScheduleOff`), `pool/schedule-eligibility.mjs` (revoke / live-grant helpers),
//! `pool/schedule-state.mjs` (`stateOfReason`, `resolveSlotState`, `projectTwoStateStatus`).

use super::js::{
    Obj, at, num, number, number_or0, or, path, present, string, string_or_empty, trim, truthy,
};
use super::quota::{
    GATE_DRAINING, GATE_GATED, Gate, WINDOW_5H_MS, WINDOW_7D_MS, effective_rate_window, gate_zone,
    header_hard_blocked, header_window_or_empty, no_reset_reject_until_ms, parse_reset_ms,
    quota_gate_of,
};
use regex::Regex;
use serde_json::{Value, json};
use std::sync::LazyLock;

fn re(p: &str) -> Regex {
    Regex::new(p).expect("static regex")
}

static GRANT_REVOKED: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)access token has been revoked|token has been revoked|token_revoked|invalidated oauth token|oauth_revoked",
    )
});
static INVALID_GRANT: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)oauth_invalid_grant|invalid_grant"));
static AUTH_COOLDOWN: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)authentication_failed_after_refresh|permission_denied"));
static FATAL_CREDENTIAL_COOLDOWN: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)oauth_invalid_grant|invalid_grant|refresh_token_missing|organization_disabled|oauth_revoked|token has been revoked|token_revoked|invalidated oauth token",
    )
});
static TRANSIENT_REFRESH_FAIL: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)worker_output_invalid|refresh_rejected|refresh_denied"));
pub static CREDENTIAL_REFRESH_FAIL: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)oauth_invalid_grant|invalid_grant|refresh_token_missing|refresh_token_invalid|refresh token not found|oauth_revoked|oauth_no_refresh|oauth_cleared|credential_refresh_failed|worker_output_invalid|refresh_rejected|refresh_denied|token_revoked|invalidated oauth token",
    )
});
static EXPIRED_REFRESH_FAIL: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)^(?:refresh_failed|oauth_refresh_failed|refresh_outcome_unknown|invalid_refresh_token|credential_required)$",
    )
});
static REVOKE_COOL: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)oauth_revoked|token has been revoked"));
static QUOTA_WINDOW_REASON: LazyLock<Regex> = LazyLock::new(|| re(r"^quota_\d+[mhd]"));
static RATE_LIMITED_TEXT: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)rate limited|please try again later|too many requests"));

/// `expiresAtToMs` of oauth-credentials.mjs:316 (`Number(x) || 0`, seconds → ms).
pub fn expires_at_to_ms_num(v: Option<&Value>) -> f64 {
    let n = number_or0(v);
    if n == 0.0 {
        return 0.0;
    }
    if n < 10_000_000_000.0 { n * 1000.0 } else { n }
}

// ----------------------------------------------------------------- schedule-eligibility.mjs

const TEST_PROBE_SOURCES: [&str; 4] = [
    "test-chat",
    "kin-console-test",
    "health-probe",
    "kin-health-probe",
];

fn is_test_probe_source(probe: Option<&Value>) -> bool {
    let s = trim(&string_or_empty(at(probe, "source"))).to_lowercase();
    TEST_PROBE_SOURCES.contains(&s.as_str())
}

pub fn is_auth_cooldown_reason(reason: Option<&Value>) -> bool {
    AUTH_COOLDOWN.is_match(&string_or_empty(reason))
}

/// `currentAccessOutlivesGrantError(vm, extras, now)`; `ex` keys as in Node.
fn current_access_outlives_grant_error(vm: &Value, ex: &Value, now: f64) -> bool {
    let reason = string(Some(
        super::js::coalesce(&[
            ex.get("schedule_disabled_reason"),
            vm.get("schedule_disabled_reason"),
        ])
        .unwrap_or(&json!("")),
    ));
    let reason = if reason == "null" || reason == "undefined" {
        String::new()
    } else {
        reason
    };
    if GRANT_REVOKED.is_match(&reason) || INVALID_GRANT.is_match(&reason) {
        return false;
    }
    let exp = expires_at_to_ms_num(super::js::coalesce(&[
        ex.get("expiresAt"),
        ex.get("expires_at"),
        vm.get("expires_at"),
        path(Some(vm), &["claude", "expires_at"]),
    ]));
    if exp == 0.0 || exp <= now {
        return false;
    }
    truthy(ex.get("has_token"))
        || truthy(ex.get("has_access"))
        || truthy(vm.get("has_token"))
        || truthy(vm.get("has_access"))
        || truthy(path(Some(vm), &["claude", "has_access"]))
}

/// `isLiveDiskGrant(vm, extras)`.
pub fn is_live_disk_grant(vm: &Value, ex: &Value) -> bool {
    let refresh_error = super::js::coalesce(&[
        ex.get("refresh_error"),
        vm.get("refresh_error"),
        path(Some(vm), &["claude", "refresh_error"]),
    ]);
    let reason = super::js::coalesce(&[
        ex.get("schedule_disabled_reason"),
        vm.get("schedule_disabled_reason"),
    ]);
    let blob = format!(
        "{} {}",
        string_or_empty(refresh_error),
        string_or_empty(reason)
    );
    if GRANT_REVOKED.is_match(&blob) || INVALID_GRANT.is_match(&blob) {
        return false;
    }
    truthy(ex.get("has_token"))
        || truthy(ex.get("has_refresh"))
        || truthy(vm.get("has_token"))
        || truthy(vm.get("has_access"))
        || truthy(vm.get("has_refresh"))
        || truthy(path(Some(vm), &["claude", "has_access"]))
        || truthy(path(Some(vm), &["claude", "has_refresh"]))
}

/// `isLeftoverGrantRevokeRuntime(state, vm, extras)`.
pub fn is_leftover_grant_revoke_runtime(state: Option<&Value>, vm: &Value, ex: &Value) -> bool {
    if !truthy(state) || !is_live_disk_grant(vm, ex) {
        return false;
    }
    let reason = string_or_empty(at(state, "cooldown_reason"));
    GRANT_REVOKED.is_match(&reason) || FATAL_CREDENTIAL_COOLDOWN.is_match(&reason)
}

/// `probeOlderThanRefresh(extras, quota)`.
fn probe_older_than_refresh(ex: &Value, quota: &Value) -> bool {
    let probe_at = super::js::date_parse(&string_or_empty(or(&[
        path(Some(ex), &["last_probe", "at"]),
        path(Some(ex), &["fable", "probed_at"]),
        path(Some(quota), &["last_probe", "at"]),
        path(Some(quota), &["fable", "probed_at"]),
    ])));
    let refreshed = super::js::date_parse(&string_or_empty(or(&[
        ex.get("refreshed_at"),
        ex.get("oauth_refreshed_at"),
    ])));
    matches!((probe_at, refreshed), (Some(p), Some(r)) if p < r)
}

/// `isGrantRevoked(extras, quota)`.
fn is_grant_revoked(ex: &Value, quota: &Value, now: f64) -> bool {
    let vm = ex.get("vm").cloned().unwrap_or_else(|| json!({}));
    let live_disk = is_live_disk_grant(&vm, ex);
    let stale = probe_older_than_refresh(ex, quota);
    let test_probe =
        is_test_probe_source(ex.get("last_probe")) || is_test_probe_source(quota.get("last_probe"));
    let mut bits: Vec<Option<&Value>> = vec![ex.get("schedule_disabled_reason")];
    if !current_access_outlives_grant_error(&vm, ex, now) {
        bits.push(ex.get("refresh_error"));
    }
    if !live_disk {
        bits.push(path(Some(ex), &["runtime", "cooldown_reason"]));
        bits.push(ex.get("cooldown_reason"));
    }
    if !stale {
        if !test_probe {
            bits.push(path(Some(ex), &["last_probe", "error"]));
            bits.push(path(Some(ex), &["last_probe", "message"]));
            bits.push(path(Some(quota), &["last_probe", "error"]));
        }
        bits.push(path(Some(quota), &["fable", "error"]));
        bits.push(path(Some(ex), &["fable", "error"]));
        bits.push(path(Some(ex), &["worker_credential", "last_error"]));
        bits.push(path(Some(ex), &["runtime", "worker_status", "last_error"]));
        bits.push(path(Some(ex), &["runtime", "worker_status", "error"]));
    }
    GRANT_REVOKED.is_match(&join_bits(&bits))
}

/// `bits.filter(Boolean).join(' ')`.
fn join_bits(bits: &[Option<&Value>]) -> String {
    bits.iter()
        .filter(|b| truthy(**b))
        .map(|b| string(*b))
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------------------- availability.mjs

fn usage_error_text(probe: Option<&Value>) -> String {
    let raw = or(&[
        at(probe, "usage_error"),
        at(probe, "error"),
        at(probe, "message"),
    ]);
    let cands: Vec<Option<&Value>> = match raw {
        Some(Value::Object(_)) => vec![at(raw, "message"), at(raw, "type"), at(raw, "code")],
        other => vec![other],
    };
    cands
        .into_iter()
        .find_map(|v| match v {
            Some(Value::String(s)) if !trim(s).is_empty() => Some(s.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

/// `isOfficialUsageRateLimited(probe)`.
fn is_official_usage_rate_limited(probe: Option<&Value>) -> bool {
    let Some(Value::Object(_)) = probe else {
        return false;
    };
    if at(probe, "rate_limited") == Some(&Value::Bool(true)) {
        return true;
    }
    let status = number_or0(or(&[at(probe, "usage_status"), at(probe, "status")]));
    if status == 429.0 {
        return true;
    }
    RATE_LIMITED_TEXT.is_match(&usage_error_text(probe))
}

fn live_access_ttl_ms(vm: &Value, worker: Option<&Value>, expires_at: Option<&Value>) -> f64 {
    for v in [
        expires_at,
        at(worker, "expires_at"),
        path(Some(vm), &["claude", "expires_at"]),
        path(Some(vm), &["codex", "expires_at"]),
        vm.get("expires_at"),
    ] {
        let ms = expires_at_to_ms_num(v);
        if ms != 0.0 {
            return ms;
        }
    }
    0.0
}

fn current_refresh_error<'a>(vm: &'a Value, refresh_error: Option<&'a Value>) -> Option<&'a Value> {
    let v = or(&[
        refresh_error,
        path(Some(vm), &["claude", "refresh_error"]),
        path(Some(vm), &["codex", "refresh_error"]),
        vm.get("refresh_error"),
    ]);
    if truthy(v) { v } else { None }
}

fn is_access_expired_everywhere(
    vm: &Value,
    expires_at: Option<&Value>,
    worker: Option<&Value>,
    now: f64,
) -> bool {
    let known: Vec<f64> = [
        expires_at,
        at(worker, "expires_at"),
        path(Some(vm), &["claude", "expires_at"]),
        path(Some(vm), &["codex", "expires_at"]),
        vm.get("expires_at"),
    ]
    .iter()
    .map(|v| expires_at_to_ms_num(*v))
    .filter(|ms| ms.is_finite() && *ms > 0.0)
    .collect();
    if known.is_empty() {
        return false;
    }
    known.iter().cloned().fold(f64::MIN, f64::max) <= now
}

fn is_live_refreshed_access(
    vm: &Value,
    expires_at: Option<&Value>,
    worker: Option<&Value>,
    now: f64,
) -> bool {
    let exp = live_access_ttl_ms(vm, worker, expires_at);
    if exp == 0.0 || exp <= now {
        return false;
    }
    if at(worker, "needs_refresh") == Some(&Value::Bool(true)) {
        return false;
    }
    truthy(at(worker, "has_access"))
        || truthy(path(Some(vm), &["claude", "has_access"]))
        || truthy(path(Some(vm), &["codex", "has_access"]))
        || truthy(vm.get("has_token"))
}

const USAGE_PROBE_SOURCES: [&str; 3] = ["vm-oauth-usage", "official-cc-usage", "messages-headers"];

fn is_usage_refresh_success(probe: Option<&Value>) -> bool {
    if at(probe, "ok") != Some(&Value::Bool(true)) {
        return false;
    }
    USAGE_PROBE_SOURCES.contains(&string_or_empty(at(probe, "source")).as_str())
}

/// Inputs of `evaluateAccount` (only those `enrichVm` passes).
pub struct EvalInput<'a> {
    pub vm: &'a Value,
    pub account: &'a Value,
    pub has_token: bool,
    pub has_refresh: bool,
    pub schedulable: bool,
    pub schedule_disabled_reason: Option<&'a Value>,
    pub last_probe: Option<&'a Value>,
    pub probe_source: Option<&'a Value>,
    pub worker_last_error: Option<&'a Value>,
    pub refresh_error: Option<&'a Value>,
    pub expires_at: Option<&'a Value>,
    pub refreshed_at: Option<&'a Value>,
    pub worker_credential: Option<&'a Value>,
    pub quota: &'a Value,
    pub policy: &'a Value,
    pub hard_block: Option<(String, f64)>,
    pub cooldown_until: Option<&'a Value>,
    pub cooldown_reason: Option<&'a Value>,
    pub now: f64,
}

/// `isCredentialRefreshFailed({ vm, now })` (availability.mjs:86 with only the record): the
/// slot diagnosis's credential check (slot-recovery.mjs `credentialCheck`).
pub fn credential_refresh_failed_for_vm(vm: &Value, now: f64) -> bool {
    is_credential_refresh_failed(vm, None, None, None, None, None, None, None, now)
}

#[allow(clippy::too_many_arguments)]
fn is_credential_refresh_failed(
    vm: &Value,
    sdr: Option<&Value>,
    worker_last_error: Option<&Value>,
    refresh_error: Option<&Value>,
    probe: Option<&Value>,
    expires_at: Option<&Value>,
    refreshed_at: Option<&Value>,
    worker: Option<&Value>,
    now: f64,
) -> bool {
    if is_official_usage_rate_limited(probe) {
        return false;
    }
    let recorded = current_refresh_error(vm, refresh_error);
    if let Some(r) = recorded {
        if EXPIRED_REFRESH_FAIL.is_match(trim(&string(Some(r))))
            && is_access_expired_everywhere(vm, expires_at, worker, now)
        {
            return true;
        }
    }
    let transient = TRANSIENT_REFRESH_FAIL.is_match(&string_or_empty(recorded));
    let sdr_eff = super::js::coalesce(&[sdr, vm.get("schedule_disabled_reason")]).cloned();
    let has_token_ex = truthy(vm.get("has_token"))
        || truthy(vm.get("has_access"))
        || truthy(path(Some(vm), &["claude", "has_access"]))
        || truthy(path(Some(vm), &["codex", "has_access"]))
        || truthy(at(worker, "has_access"));
    let exp_ex = or(&[
        expires_at,
        vm.get("expires_at"),
        path(Some(vm), &["claude", "expires_at"]),
        path(Some(vm), &["codex", "expires_at"]),
        at(worker, "expires_at"),
    ])
    .cloned();
    let mut ex = Obj::new();
    ex.opt("schedule_disabled_reason", sdr_eff);
    ex.set("has_token", has_token_ex);
    ex.opt("expiresAt", exp_ex);
    let access_outlives = current_access_outlives_grant_error(vm, &ex.build(), now);
    let access_live = is_live_refreshed_access(vm, expires_at, worker, now)
        && (!(recorded.is_some() && !transient) || access_outlives);
    let mut ex2 = Obj::new();
    ex2.opt("last_probe", probe.cloned());
    ex2.opt(
        "refreshed_at",
        or(&[
            refreshed_at,
            path(Some(vm), &["claude", "refreshed_at"]),
            path(Some(vm), &["codex", "refreshed_at"]),
            vm.get("refreshed_at"),
        ])
        .filter(|v| truthy(Some(v)))
        .cloned(),
    );
    let mut q2 = Obj::new();
    q2.opt("last_probe", probe.cloned());
    let stale = probe_older_than_refresh(&ex2.build(), &q2.build());
    let mut bits: Vec<Option<&Value>> = vec![sdr, vm.get("schedule_disabled_reason")];
    if !(access_live && (transient || access_outlives)) {
        bits.push(recorded);
    }
    if !access_live {
        bits.push(worker_last_error);
    }
    if !stale && !(access_live && is_usage_refresh_success(probe)) {
        bits.push(at(probe, "error"));
        bits.push(at(probe, "message"));
    }
    CREDENTIAL_REFRESH_FAIL.is_match(&join_bits(&bits))
}

fn util_ratio(u: Option<&Value>) -> f64 {
    if !present(u) {
        return 0.0;
    }
    let n = number(u);
    if !n.is_finite() {
        return 0.0;
    }
    if n > 1.5 { n / 100.0 } else { n }
}

// Mirrors the Node helper's argument list (evaluateAccount result fields).
#[allow(clippy::too_many_arguments)]
fn finish(
    base: &Obj,
    key: &str,
    text: &str,
    accept: bool,
    usable: bool,
    reason: Value,
    window: Value,
    until: Value,
) -> Value {
    let mut o = Obj(base.0.clone());
    o.set("key", key)
        .set("text", text)
        .set("accept", accept)
        .set("usable", usable)
        .set("reason", reason)
        .set("window", window)
        .set("until", until);
    o.build()
}

/// `quotaWindows(quota, account)` → the window inputs and `last_used_at`.
fn quota_windows(quota: &Value, account: &Value, now: f64) -> Value {
    let u = account.get("unified");
    let w5 = header_window_or_empty(u, "5h", now);
    let w7 = header_window_or_empty(u, "7d", now);
    if present(quota.get("utilization_5h"))
        || truthy(quota.get("status_5h"))
        || truthy(quota.get("status_7d"))
        || truthy(quota.get("reset_5h"))
        || truthy(quota.get("reset_7d"))
    {
        let mut m = super::js::clone_obj(Some(quota));
        m.insert(
            "utilization_5h".into(),
            super::js::coalesce_null(&[quota.get("utilization_5h"), w5.get("utilization")]),
        );
        m.insert(
            "utilization_7d".into(),
            super::js::coalesce_null(&[quota.get("utilization_7d"), w7.get("utilization")]),
        );
        m.insert(
            "status_5h".into(),
            or(&[quota.get("status_5h"), w5.get("status")])
                .cloned()
                .unwrap_or(Value::Null),
        );
        m.insert(
            "status_7d".into(),
            or(&[quota.get("status_7d"), w7.get("status")])
                .cloned()
                .unwrap_or(Value::Null),
        );
        m.insert(
            "reset_5h".into(),
            super::js::or_null(&[quota.get("reset_5h"), w5.get("reset")]),
        );
        m.insert(
            "reset_7d".into(),
            super::js::or_null(&[quota.get("reset_7d"), w7.get("reset")]),
        );
        m.insert(
            "last_used_at".into(),
            super::js::or_null(&[quota.get("last_used_at"), account.get("last_used_at")]),
        );
        return Value::Object(m);
    }
    json!({
        "utilization_5h": w5["utilization"],
        "utilization_7d": w7["utilization"],
        "status_5h": w5["status"],
        "status_7d": w7["status"],
        "weekly_split": or(&[quota.get("weekly_split"), account.get("weekly_split"), at(u, "weekly_split")]).cloned(),
        "reset_5h": w5["reset"],
        "reset_7d": w7["reset"],
        "last_used_at": super::js::or_null(&[account.get("last_used_at"), quota.get("last_used_at")]),
    })
}

fn reset_until_ms(reset: Option<&Value>, now: f64) -> Value {
    let ms = parse_reset_ms(reset);
    if ms.is_finite() && ms > now {
        num(ms)
    } else {
        Value::Null
    }
}

/// `evaluateAccount({...})` (availability.mjs:277).
pub fn evaluate_account(i: &EvalInput) -> Value {
    let now = i.now;
    let vm = i.vm;
    let account = i.account;
    let quota = i.quota;
    let claude = vm
        .get("claude")
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let token = i.has_token;
    let refresh = i.has_refresh;
    let disabled_reason = super::js::coalesce(&[
        i.schedule_disabled_reason,
        vm.get("schedule_disabled_reason"),
    ]);
    let disabled_reason = if present(disabled_reason) {
        disabled_reason
    } else {
        None
    };
    let leftover_off = is_leftover_quota_schedule_off(vm, disabled_reason);
    let in_pool = leftover_off || i.schedulable;
    let probe = or(&[
        i.last_probe,
        quota.get("last_probe"),
        account.get("last_probe"),
        path(Some(account), &["unified", "last_probe"]),
    ]);
    let probe = if truthy(probe) { probe } else { None };
    let source = super::js::or_null(&[
        at(probe, "source"),
        i.probe_source,
        quota.get("probe_source"),
        path(Some(account), &["unified", "source"]),
    ]);
    let probed_at = super::js::or_null(&[at(probe, "at"), at(probe, "probed_at")]);
    let mut base = Obj::new();
    base.set("source", source)
        .set("probed_at", probed_at)
        .set("in_pool", in_pool);
    let pol_limit5 = number(
        super::js::coalesce(&[i.policy.get("limit_5h"), i.policy.get("safety_ratio")])
            .or(Some(&json!(0.85))),
    );
    let pol_limit7 = number(
        super::js::coalesce(&[
            i.policy.get("limit_7d"),
            i.policy.get("weekly_safety_ratio"),
        ])
        .or(Some(&json!(0.8))),
    );
    let block5 = i.policy.get("block_on_5h") != Some(&Value::Bool(false));
    let block7 = i.policy.get("block_on_7d") != Some(&Value::Bool(false));
    let gate: Gate = quota_gate_of(Some(i.policy));
    let null = Value::Null;

    if !token && !refresh {
        return finish(
            &base,
            "none",
            "无凭证",
            false,
            false,
            json!("no_credential"),
            null.clone(),
            null,
        );
    }
    let disk_refresh_error = current_refresh_error(vm, i.refresh_error);
    let cool_reason = or(&[
        i.cooldown_reason,
        account.get("cooldown_reason"),
        claude.get("temp_unschedulable_reason"),
    ]);
    let cool_reason_v = if truthy(cool_reason) {
        cool_reason.cloned().unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let mut wc = Obj::new();
    wc.set(
        "last_error",
        i.worker_last_error.cloned().unwrap_or(Value::Null),
    );
    wc.spread(i.worker_credential);
    let mut rx = Obj::new();
    rx.set("vm", vm.clone())
        .set("has_token", token)
        .set("has_refresh", refresh)
        .set("last_probe", probe.cloned().unwrap_or(Value::Null))
        .set(
            "refreshed_at",
            i.refreshed_at.cloned().unwrap_or(Value::Null),
        )
        .set(
            "schedule_disabled_reason",
            disabled_reason.cloned().unwrap_or(Value::Null),
        )
        .set("cooldown_reason", cool_reason_v.clone())
        .set(
            "refresh_error",
            disk_refresh_error.cloned().unwrap_or(Value::Null),
        )
        .set("runtime", json!({ "cooldown_reason": cool_reason_v }))
        .set("worker_credential", wc.build());
    let mut qx = Obj::new();
    qx.set("last_probe", probe.cloned().unwrap_or(Value::Null));
    if is_grant_revoked(&rx.build(), &qx.build(), now) {
        return finish(
            &base,
            "bad",
            "revoke",
            false,
            false,
            json!("oauth_revoked"),
            null.clone(),
            null,
        );
    }
    if is_credential_refresh_failed(
        vm,
        disabled_reason,
        i.worker_last_error,
        i.refresh_error,
        probe,
        i.expires_at,
        i.refreshed_at,
        i.worker_credential,
        now,
    ) {
        return finish(
            &base,
            "bad",
            "无效凭证",
            false,
            false,
            json!("credential_refresh_failed"),
            null.clone(),
            null,
        );
    }
    if !in_pool {
        let mut b = Obj(base.0.clone());
        b.set("in_pool", false);
        let reason = if truthy(disabled_reason) {
            disabled_reason.cloned().unwrap_or(Value::Null)
        } else {
            json!("disabled")
        };
        return finish(
            &b,
            "off",
            "调度关",
            false,
            false,
            reason,
            null.clone(),
            null,
        );
    }
    if let Some((reason, until)) = &i.hard_block {
        if *until > now {
            let overloaded = reason == "overloaded";
            return finish(
                &base,
                if overloaded { "cool" } else { "quota" },
                if overloaded {
                    "过载冷却"
                } else {
                    "限流中"
                },
                false,
                true,
                json!(reason),
                null.clone(),
                num(*until),
            );
        }
    }
    let unified = account
        .get("unified")
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| json!({}));
    for (key, text) in [("5h", "5h 限制"), ("7d", "7d 限制")] {
        if header_hard_blocked(Some(&unified), key, now)
            || header_hard_blocked(Some(quota), key, now)
        {
            let rk = format!("reset_{key}");
            let mut q = super::js::clone_obj(Some(quota));
            let reset = or(&[
                quota.get(&rk),
                path(Some(&unified), &["headers", key, "reset"]),
            ])
            .cloned();
            q.insert(rk.clone(), reset.unwrap_or(Value::Null));
            let until = reset_until_ms(q.get(&rk), now);
            let until = if truthy(Some(&until)) {
                until
            } else {
                match no_reset_reject_until_ms(Some(&unified), key) {
                    Some(v) if v != 0.0 => num(v),
                    _ => Value::Null,
                }
            };
            return finish(
                &base,
                "quota",
                text,
                false,
                true,
                json!(format!("quota_{key}_header")),
                json!(key),
                until,
            );
        }
    }
    let q = quota_windows(quota, account, now);
    let last_used = or(&[
        account.get("last_used_at"),
        quota.get("last_used_at"),
        q.get("last_used_at"),
    ]);
    let last_used = if truthy(last_used) { last_used } else { None };
    let w5 = effective_rate_window(
        &json!({ "utilization": q["utilization_5h"], "status": q["status_5h"], "reset": q["reset_5h"] }),
        now,
        last_used,
        Some("headers"),
        WINDOW_5H_MS,
    );
    let w7 = effective_rate_window(
        &json!({ "utilization": q["utilization_7d"], "status": q["status_7d"], "reset": q["reset_7d"] }),
        now,
        last_used,
        Some("headers"),
        WINDOW_7D_MS,
    );
    let u5 = util_ratio(w5.get("utilization"));
    let u7 = util_ratio(w7.get("utilization"));
    if u5 >= 1.0 {
        return finish(
            &base,
            "quota",
            "5h 限制",
            false,
            true,
            json!("quota_5h_header"),
            json!("5h"),
            reset_until_ms(w5.get("reset"), now),
        );
    }
    if u7 >= 1.0 {
        return finish(
            &base,
            "quota",
            "7d 限制",
            false,
            true,
            json!("quota_7d_header"),
            json!("7d"),
            reset_until_ms(w7.get("reset"), now),
        );
    }
    let z5 = gate_zone(u5, pol_limit5, gate);
    let z7 = gate_zone(u7, pol_limit7, gate);
    if block5 && z5 == GATE_GATED {
        return finish(
            &base,
            "quota",
            "5h 限制",
            false,
            true,
            json!("quota_5h_safety"),
            json!("5h"),
            reset_until_ms(w5.get("reset"), now),
        );
    }
    if block7 && z7 == GATE_GATED {
        return finish(
            &base,
            "quota",
            "7d 限制",
            false,
            true,
            json!("quota_7d_safety"),
            json!("7d"),
            reset_until_ms(w7.get("reset"), now),
        );
    }
    let split = q.get("weekly_split");
    if truthy(at(split, "enabled"))
        && at(split, "mode").and_then(Value::as_str) == Some("fable_only")
    {
        return finish(
            &base,
            "quota",
            "普通限制",
            true,
            true,
            json!("weekly_split_regular"),
            null.clone(),
            null,
        );
    }
    let temp_until = number_or0(
        or(&[
            claude.get("temp_unschedulable_until"),
            vm.get("temp_unschedulable_until"),
        ])
        .filter(|v| truthy(Some(v)))
        .or(Some(&json!(0))),
    );
    let cool_until = number_or0(
        or(&[
            i.cooldown_until,
            account.get("cooldown_until"),
            vm.get("cooldown_until"),
        ])
        .filter(|v| truthy(Some(v)))
        .or(Some(&json!(0))),
    )
    .max(if temp_until > now { temp_until } else { 0.0 });
    if cool_until > now {
        let reason = or(&[
            i.cooldown_reason,
            account.get("cooldown_reason"),
            claude.get("temp_unschedulable_reason"),
            vm.get("temp_unschedulable_reason"),
        ]);
        let reason = if truthy(reason) { reason } else { None };
        let rtext = string_or_empty(reason);
        let mut lx = Obj::new();
        lx.set(
            "refresh_error",
            disk_refresh_error.cloned().unwrap_or(Value::Null),
        )
        .set(
            "schedule_disabled_reason",
            disabled_reason.cloned().unwrap_or(Value::Null),
        )
        .set("has_token", token)
        .set("has_refresh", refresh);
        let leftover_revoke_cool =
            REVOKE_COOL.is_match(&rtext) && is_live_disk_grant(vm, &lx.build());
        if !leftover_revoke_cool {
            if REVOKE_COOL.is_match(&rtext) {
                return finish(
                    &base,
                    "bad",
                    "revoke",
                    false,
                    false,
                    json!("oauth_revoked"),
                    null.clone(),
                    null,
                );
            }
            let auth = is_auth_cooldown_reason(reason);
            return finish(
                &base,
                "cool",
                if auth { "鉴权冷却" } else { "冷却中" },
                false,
                true,
                json!(if auth { "auth_cooldown" } else { "cooldown" }),
                null.clone(),
                num(cool_until),
            );
        }
    }
    let drain = if z5 == GATE_DRAINING {
        Some("5h")
    } else if z7 == GATE_DRAINING {
        Some("7d")
    } else {
        None
    };
    if let Some(w) = drain {
        return finish(
            &base,
            "drain",
            &format!("{w} 临近闸线"),
            true,
            true,
            json!(format!("gate_{w}_draining")),
            json!(w),
            null,
        );
    }
    finish(
        &base,
        "ok",
        "可用",
        true,
        true,
        null.clone(),
        null.clone(),
        null,
    )
}

pub fn is_quota_window_reason(reason: Option<&Value>) -> bool {
    QUOTA_WINDOW_REASON.is_match(&string_or_empty(reason))
}

/// `isLeftoverQuotaScheduleOff(vm, scheduleDisabledReason)`.
pub fn is_leftover_quota_schedule_off(vm: &Value, sdr: Option<&Value>) -> bool {
    if vm.get("schedule_manual") == Some(&Value::Bool(true)) {
        return false;
    }
    if vm.get("schedulable") != Some(&Value::Bool(false)) {
        return false;
    }
    is_quota_window_reason(super::js::coalesce(&[
        sdr,
        vm.get("schedule_disabled_reason"),
    ]))
}

/// `credStatusFromAvailability(av)`.
pub fn cred_status_from_availability(av: &Value) -> Value {
    let key = av
        .get("key")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("none");
    let tone = match key {
        "ok" => "ok",
        "quota" | "warn" => "warn",
        "cool" | "caution" | "drain" | "rest" => "caution",
        "off" => "off",
        "none" => "none",
        _ => "bad",
    };
    let text = if truthy(av.get("text")) {
        av["text"].clone()
    } else {
        json!(match key {
            "ok" => "可用",
            "none" => "无凭证",
            "off" => "调度关",
            "quota" => "5h 限制",
            "warn" => "5h 警告",
            "cool" =>
                if av.get("reason").and_then(Value::as_str) == Some("auth_cooldown") {
                    "鉴权冷却"
                } else {
                    "冷却中"
                },
            "rest" => "休息时段",
            _ =>
                if av.get("reason").and_then(Value::as_str) == Some("oauth_revoked") {
                    "revoke"
                } else {
                    "无效凭证"
                },
        })
    };
    json!({
        "key": key,
        "text": text,
        "tone": tone,
        "reason": super::js::or_null(&[av.get("reason")]),
        "usable": truthy(av.get("usable")),
        "accept": av.get("accept") == Some(&Value::Bool(true)),
        "in_pool": truthy(av.get("in_pool")),
    })
}

// ---------------------------------------------------------------------------- schedule-state.mjs

const UNSCHEDULABLE: &[(&str, &str)] = &[
    ("no_credential", "无凭证"),
    ("account_missing", "账号不存在"),
    ("account_disabled", "账号已禁用"),
    ("oauth_revoked", "凭证吊销"),
    ("oauth_invalid_grant", "凭证失效"),
    ("oauth_no_refresh", "无刷新令牌"),
    ("oauth_cleared", "凭证已清空"),
    ("oauth_expired", "凭证过期"),
    ("credential_refresh_failed", "刷新失败"),
    ("credential_blocked", "凭证不可用"),
    ("organization_disabled", "组织禁用"),
    ("upstream_billing_required", "禁第三方"),
    ("license_crag_host_over_quota", "CRAG 超额"),
    ("account_verification", "需账号验证"),
    ("proxy_required", "未绑代理"),
    ("proxy_desynced", "代理失配"),
    ("runtime_start_failed", "启动失败"),
    ("maintenance_failed", "自动维护失败"),
    ("circuit_escalated", "熔断升级"),
    ("legacy_unknown", "待确认"),
    ("vm_stopped", "已关机"),
    ("vm_dead", "进程已退出"),
    ("vm_error", "槽位错误"),
    ("vm_disabled", "已禁用"),
    ("quarantined", "已隔离"),
];

static RESTRICTED_SLOT: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    vec![
        (re(r"^quota_5h"), "5h 限制"),
        (re(r"^quota_7d"), "7d 限制"),
        (re(r"^quota_(\d+[mhd])"), "<window>"),
        (
            re(r"^(account_quota_exhausted|rate_limited|rate_limited_unknown|rpm_limited)$"),
            "限流中",
        ),
        (re(r"^[a-z]+_rate_limited$"), "限流中"),
        (
            re(r"^(weekly_split_|fable_split|regular_split|fable_quota)"),
            "周额度切分",
        ),
        (
            re(
                r"^(auth_cooldown|authentication_failed_after_refresh|permission_denied|oauth_refresh_required)$",
            ),
            "鉴权冷却",
        ),
        (re(r"^circuit_(open|probe)$"), "熔断中"),
        (re(r"^(overloaded|provider_overloaded)$"), "过载冷却"),
        (
            re(
                r"^(proxy_cooldown|proxy_transport_failure|proxy_or_edge_forbidden|egress_down|proxy_probe_failed|worker_proxy_missing)$",
            ),
            "代理异常",
        ),
        (re(r"^node_offline$"), "节点离线"),
        (re(r"^kernel_faulted$"), "内核故障"),
        // Scheduler saturation split: each `!has_free_slot()` conjunct reports its own
        // code; name them here so the panel says why instead of a generic restriction.
        (re(r"^kernel_busy$"), "内核会话槽已满"),
        (re(r"^rpm_full$"), "每分钟请求数已满"),
        (re(r"^license_crag_host_over_quota$"), "宿主订阅满额"),
        (re(r"^worker_unhealthy$"), "槽服务异常"),
        (re(r"^maintenance$"), "维护中"),
        (re(r"^rest_period$"), "休息时段"),
        (re(r"^openai_degraded$"), "模型降级"),
        (re(r"^concurrency_full$"), "同时请求数已满"),
        (re(r"^(cooldown|account_cooldown|restricted)$"), "冷却中"),
    ]
});

static RESTRICTED_NEW_SESSION: LazyLock<Vec<(Regex, &'static str, bool)>> = LazyLock::new(|| {
    vec![
        (re(r"^gate_(5h|7d)_draining$"), "临近闸线", true),
        (re(r"^seats_full$"), "席位满", false),
        (re(r"^sessions_full$"), "对话窗口满", false),
        (re(r"^daily_session_limit$"), "今日新会话上限", false),
        (re(r"^hourly_session_limit$"), "近 1 小时新会话上限", false),
    ]
});

static STATELESS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"^(distill_blocked|policy_blocked|crag_policy_blocked|crag_opaque_429|refusal_guard|hard_regex.*|jev.*|decision_model.*)$",
        r"^(sensitive_population|sensitive_capture)$",
        r"^(content_filter_refusal|content_policy_refusal|usage_policy_refusal|third_party_client|invalid_request|invalid_request_schema|thinking_incompatible|entitlement_required|http_\d+)$",
        r"_repairable$",
        r"^(concurrency_limit|concurrency_disabled|rpm_limit|slot_busy|quota_band_inflight|refresh_pending)$",
        r"^(model_cooldown|fable_cooldown|fable_concurrency|fable_timeout|fable_plan_denied|fable_credits_required|fable_rate_limited|fable_requires_max|model_not_allowed|platform_mismatch|codex_vm)$",
        r"^(quota_guard_request_too_large|no_eligible_accounts|pool_overload_cooldown|pool_rate_limited|rate_limited_request|vm_unschedulable|runtime_missing)$",
        r"^(wrap_connection_error|worker_transport_failure|worker_timeout|worker_process_exit|upstream_network_error|stream_interrupted|empty_response|incomplete_assistant|downstream_committed_or_incomplete|provider_timeout|client_cancelled|oauth_unconfirmed)$",
        r"^(pre_reset_generation|pre_reset_started_at|pre_reset_probed_at|missing_reset_timing)$",
        r"^(license_invalid|crag_prompt_replace_empty_unsupported|principal_identity_drift)$",
        r"^sticky$",
    ]
    .iter()
    .map(|p| re(p))
    .collect()
});

/// `stateOfReason(reason)` → `(state, scope, soft, text)`.
pub fn state_of_reason(
    reason: Option<&Value>,
) -> Option<(&'static str, Option<&'static str>, bool, String)> {
    let code = trim(&string_or_empty(reason)).to_owned();
    if code.is_empty() {
        return None;
    }
    if let Some((_, t)) = UNSCHEDULABLE.iter().find(|(k, _)| *k == code) {
        return Some(("unschedulable", Some("slot"), false, (*t).to_owned()));
    }
    match code.as_str() {
        "maintenance" => return Some(("restricted", Some("slot"), false, "维护中".into())),
        "proxy_cooldown" => return Some(("restricted", Some("slot"), false, "代理异常".into())),
        _ => {}
    }
    for (r, t) in RESTRICTED_SLOT.iter() {
        if let Some(c) = r.captures(&code) {
            let text = if *t == "<window>" {
                format!("{} 限制", c.get(1).map(|m| m.as_str()).unwrap_or(""))
            } else {
                (*t).to_owned()
            };
            return Some(("restricted", Some("slot"), false, text));
        }
    }
    for (r, t, soft) in RESTRICTED_NEW_SESSION.iter() {
        if r.is_match(&code) {
            return Some(("restricted", Some("new_session"), *soft, (*t).to_owned()));
        }
    }
    if STATELESS.iter().any(|r| r.is_match(&code)) {
        return Some(("on", None, false, String::new()));
    }
    None
}

pub fn is_unschedulable_reason(reason: Option<&Value>) -> bool {
    state_of_reason(reason).is_some_and(|s| s.0 == "unschedulable")
}

fn text_of(reason: Option<&Value>) -> Value {
    match state_of_reason(reason) {
        Some((_, _, _, t)) if !t.is_empty() => json!(t),
        Some(_) => json!(""),
        None => Value::Null,
    }
}

static RESTRICT_QUOTA: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"^(quota_|gate_|weekly_split|fable_split|regular_split|fable_quota|account_quota_exhausted)",
    )
});

/// `mapRestrictReasonCode(raw, scope)`.
pub fn map_restrict_reason_code(raw: Option<&Value>, scope: Option<&str>) -> Option<String> {
    let code = trim(&string_or_empty(raw)).to_lowercase();
    if code.is_empty() {
        return (scope == Some("new_session")).then(|| "new_sessions_blocked".to_owned());
    }
    if matches!(
        code.as_str(),
        "seats_full"
            | "concurrency_full"
            | "sessions_full"
            | "rpm_full"
            | "kernel_busy"
            | "rate_limited_429"
            | "upstream_overloaded"
            | "quota_gate_reached"
            | "new_sessions_blocked"
            | "active_hours_rest"
            | "openai_degraded"
    ) {
        return Some(code);
    }
    if code == "rest_period" || code.contains("active_hours") {
        return Some("active_hours_rest".into());
    }
    if code == "daily_session_limit" || scope == Some("new_session") {
        if code.starts_with("quota_") || code.starts_with("gate_") {
            return Some("quota_gate_reached".into());
        }
        return Some("new_sessions_blocked".into());
    }
    if RESTRICT_QUOTA.is_match(&code) {
        return Some("quota_gate_reached".into());
    }
    if code.contains("overloaded") || code.contains("529") {
        return Some("upstream_overloaded".into());
    }
    Some("rate_limited_429".into())
}

static UNAV_DISABLED: LazyLock<Regex> = LazyLock::new(|| {
    re(r"^(disabled|schedulable_false|account_disabled|vm_disabled|schedule_off)$")
});
static UNAV_BAN: LazyLock<Regex> = LazyLock::new(|| {
    re(r"permanent_ban|account_suspended|organization_disabled|account_tos_disabled|tos_disabled")
});
static UNAV_AUTH: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"^(no_credential|account_missing|oauth_|credential_|auth_|reauth_required|account_verification)",
    )
});
static UNAV_OFFLINE: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"^(vm_stopped|vm_dead|vm_error|node_offline|worker_unhealthy|runtime_start_failed|env_not_ready)",
    )
});

/// `mapUnavailableReasonCode(raw, scheduleState)`.
pub fn map_unavailable_reason_code(raw: Option<&Value>, schedule_state: Option<&str>) -> String {
    if schedule_state == Some("off") {
        return "disabled".into();
    }
    let code = trim(&string_or_empty(raw)).to_lowercase();
    if code.is_empty() {
        return "disabled".into();
    }
    if matches!(
        code.as_str(),
        "disabled"
            | "permanent_ban"
            | "auth_dead"
            | "offline"
            | "proxy_not_ready"
            | "license_invalid"
            | "hard_fault_cooldown"
            | "ban_suspected"
    ) {
        return code;
    }
    if code == "node_cooldown:ban_suspected" || code.contains("ban_suspected") {
        return "ban_suspected".into();
    }
    if UNAV_DISABLED.is_match(&code) {
        return "disabled".into();
    }
    if UNAV_BAN.is_match(&code) {
        return "permanent_ban".into();
    }
    if UNAV_AUTH.is_match(&code) {
        return "auth_dead".into();
    }
    if UNAV_OFFLINE.is_match(&code) {
        return "offline".into();
    }
    if code.starts_with("proxy_") {
        return "proxy_not_ready".into();
    }
    if code.contains("license") {
        return "license_invalid".into();
    }
    "hard_fault_cooldown".into()
}

/// Inputs of `resolveSlotState` (`resolveScheduleState`).
pub struct SlotStateIn<'a> {
    pub vm: &'a Value,
    pub availability: &'a Value,
    pub restriction_reason: Option<&'a Value>,
    pub kernel_faulted: bool,
    pub restriction_until: Option<&'a Value>,
    pub circuit: Option<&'a Value>,
    pub seats: Option<(f64, f64)>,
    pub sessions: Option<(f64, f64)>,
    pub daily_sessions: Option<&'a Value>,
    pub now: f64,
}

fn hard_down_reason(status: Option<&Value>) -> Option<&'static str> {
    match string_or_empty(status).to_lowercase().as_str() {
        "stopped" => Some("vm_stopped"),
        "dead" => Some("vm_dead"),
        "error" => Some("vm_error"),
        "disabled" => Some("vm_disabled"),
        _ => None,
    }
}

/// `resolveSlotState({...})` (schedule-state.mjs:510).
pub fn resolve_slot_state(i: &SlotStateIn) -> Value {
    let vm = i.vm;
    let ureason = path(Some(vm), &["unschedulable", "reason"]);
    let ureason_v = if truthy(ureason) {
        ureason.cloned().unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let udetail = path(Some(vm), &["unschedulable", "detail"]);
    let base = || {
        let mut o = Obj::new();
        o.set("availability_state", "available")
            .set("restricted", false)
            .set("restrict_reasons", json!([]))
            .set("unavailable_reasons", json!([]))
            .set("restriction_reason", Value::Null)
            .set("restriction_text", Value::Null)
            .set("restriction_until", Value::Null)
            .set("restriction_scope", Value::Null)
            .set("restriction_soft", false)
            .set("unschedulable_reason", ureason_v.clone())
            .set("unschedulable_text", text_of(Some(&ureason_v)))
            .set(
                "unschedulable_detail",
                if truthy(udetail) {
                    udetail.cloned().unwrap_or(Value::Null)
                } else {
                    Value::Null
                },
            );
        o
    };
    let off = || {
        let mut o = base();
        o.set("availability_state", "unavailable")
            .set("restricted", false)
            .set("restrict_reasons", json!([]))
            .set("unavailable_reasons", json!(["disabled"]))
            .set("schedule_state", "off");
        o.build()
    };
    let unschedulable = |reason: &Value| {
        let mut o = base();
        o.set("availability_state", "unavailable")
            .set("restricted", false)
            .set("restrict_reasons", json!([]))
            .set(
                "unavailable_reasons",
                json!([map_unavailable_reason_code(
                    Some(reason),
                    Some("unschedulable")
                )]),
            )
            .set("schedule_state", "unschedulable")
            .set("unschedulable_reason", reason.clone())
            .set("unschedulable_text", text_of(Some(reason)));
        o.build()
    };
    if truthy(ureason) {
        return unschedulable(&ureason_v);
    }
    if vm.get("schedule_off") == Some(&Value::Bool(true))
        || (vm.get("schedulable") == Some(&Value::Bool(false))
            && vm.get("schedule_manual") == Some(&Value::Bool(true)))
    {
        return off();
    }
    if vm.get("schedulable") == Some(&Value::Bool(false)) && !truthy(vm.get("schedule_hold")) {
        let legacy = state_of_reason(vm.get("schedule_disabled_reason"));
        if legacy.as_ref().is_some_and(|l| l.0 == "unschedulable") {
            return unschedulable(vm.get("schedule_disabled_reason").unwrap_or(&Value::Null));
        }
        if legacy.as_ref().is_none_or(|l| l.0 != "restricted") {
            return off();
        }
    }
    let av = i.availability;
    let av_key = av.get("key").and_then(Value::as_str);
    if matches!(av_key, Some("none" | "bad")) {
        let reason = if truthy(av.get("reason")) {
            av["reason"].clone()
        } else if av_key == Some("none") {
            json!("no_credential")
        } else {
            json!("credential_refresh_failed")
        };
        let r = if is_unschedulable_reason(Some(&reason)) {
            reason
        } else {
            json!("credential_refresh_failed")
        };
        return unschedulable(&r);
    }
    if let Some(down) = hard_down_reason(vm.get("status")) {
        return unschedulable(&json!(down));
    }
    let restricted = |reason: &Value, until: Option<&Value>, scope: &str, soft: bool| {
        let mapped = map_restrict_reason_code(Some(reason), Some(scope));
        let mut o = base();
        let u = number(until);
        o.set("availability_state", "available")
            .set("restricted", true)
            .set(
                "restrict_reasons",
                json!(mapped.into_iter().collect::<Vec<_>>()),
            )
            .set("unavailable_reasons", json!([]))
            .set("schedule_state", "restricted")
            .set("restriction_reason", reason.clone())
            .set("restriction_text", text_of(Some(reason)))
            .set(
                "restriction_until",
                if u > 0.0 { num(u) } else { Value::Null },
            )
            .set("restriction_scope", scope)
            .set("restriction_soft", soft);
        o.build()
    };
    let hold_reason = path(Some(vm), &["schedule_hold", "reason"]);
    if truthy(hold_reason) {
        let stale = stale_proxy_hold_text(vm);
        let mut held = restricted(hold_reason.unwrap_or(&Value::Null), None, "slot", false);
        if let Some(t) = stale {
            held["restriction_text"] = json!(t);
        }
        return held;
    }
    let until = {
        let a = number_or0(i.restriction_until);
        if a != 0.0 {
            a
        } else {
            number_or0(av.get("until"))
        }
    };
    let live = until > i.now;
    if !live && av_key == Some("rest") {
        let r = if truthy(av.get("reason")) {
            av["reason"].clone()
        } else {
            json!("rest_period")
        };
        return restricted(&r, av.get("until"), "slot", false);
    }
    if live || matches!(av_key, Some("quota" | "cool" | "rest")) {
        let r = or(&[i.restriction_reason, av.get("reason")]);
        let r = if truthy(r) {
            r.cloned().unwrap_or(Value::Null)
        } else {
            json!("cooldown")
        };
        let u = if live {
            Some(num(until))
        } else {
            av.get("until").cloned()
        };
        return restricted(&r, u.as_ref(), "slot", false);
    }
    if at(i.circuit, "state").and_then(Value::as_str) == Some("open") {
        return restricted(
            &json!("circuit_open"),
            at(i.circuit, "open_until"),
            "slot",
            false,
        );
    }
    if av_key == Some("drain") {
        let r = if truthy(av.get("reason")) {
            av["reason"].clone()
        } else {
            json!("gate_5h_draining")
        };
        return restricted(&r, None, "new_session", true);
    }
    if i.kernel_faulted {
        return restricted(&json!("kernel_faulted"), None, "slot", false);
    }
    if let Some((used, max)) = i.seats {
        if max > 0.0 && used >= max {
            return restricted(&json!("seats_full"), None, "new_session", false);
        }
    }
    if let Some((active, max)) = i.sessions {
        if max > 0.0 && active >= max {
            return restricted(&json!("sessions_full"), None, "new_session", false);
        }
    }
    let ds = i.daily_sessions;
    let daily_limit = number_or0(at(ds, "limit"));
    let blocked = at(ds, "blocked") == Some(&Value::Bool(true))
        || (daily_limit > 0.0
            && number_or0(at(ds, "used")) + number_or0(at(ds, "pending")) >= daily_limit);
    if blocked {
        let reset = if truthy(at(ds, "reset_at_ms")) {
            at(ds, "reset_at_ms").cloned()
        } else {
            None
        };
        return restricted(
            &json!("daily_session_limit"),
            reset.as_ref(),
            "new_session",
            false,
        );
    }
    if at(ds, "hourly_blocked") == Some(&Value::Bool(true)) {
        let release = at(ds, "hourly_release_at_ms").filter(|v| truthy(Some(v)));
        return restricted(
            &json!("hourly_session_limit"),
            release,
            "new_session",
            false,
        );
    }
    let mut o = base();
    o.set("schedule_state", "on");
    o.build()
}

fn stale_proxy_hold_text(vm: &Value) -> Option<&'static str> {
    if path(Some(vm), &["schedule_hold", "reason"]).and_then(Value::as_str)
        != Some("proxy_cooldown")
    {
        return None;
    }
    let tag = trim(&string_or_empty(path(
        Some(vm),
        &["schedule_hold", "detail", "tag"],
    )))
    .to_owned();
    let bound = trim(&string_or_empty(path(Some(vm), &["proxy", "id"]))).to_owned();
    if tag.is_empty() || bound.is_empty() || tag == bound {
        return None;
    }
    Some("历史代理遗留")
}

/// `projectTwoStateStatus({ triad, liveNode })`.
pub fn project_two_state_status(triad: &Value, live: Option<&Value>) -> Value {
    let ss = triad.get("schedule_state").and_then(Value::as_str);
    let local_unavailable = matches!(ss, Some("off" | "unschedulable"));
    let local_restricted = !local_unavailable && ss == Some("restricted");
    let rust_state = match at(live, "availability_state").and_then(Value::as_str) {
        Some(s @ ("available" | "unavailable")) => Some(s),
        _ => None,
    };
    let unavailable = local_unavailable || rust_state == Some("unavailable");
    if unavailable {
        let mut reasons: Vec<String> = Vec::new();
        fn add(reasons: &mut Vec<String>, r: String) {
            if !reasons.contains(&r) {
                reasons.push(r);
            }
        }
        if let Some(Value::Array(a)) = at(live, "unavailable_reasons") {
            for r in a {
                if truthy(Some(r)) {
                    add(&mut reasons, string(Some(r)));
                }
            }
        }
        if local_unavailable || reasons.is_empty() {
            let raw = or(&[
                triad.get("unschedulable_reason"),
                at(live, "unschedulable_reason"),
            ]);
            add(&mut reasons, map_unavailable_reason_code(raw, ss));
        }
        let rust_only = !local_unavailable && rust_state == Some("unavailable");
        let deterministic = reasons.iter().any(|r| {
            matches!(
                r.as_str(),
                "permanent_ban" | "auth_dead" | "license_invalid"
            )
        });
        if rust_only && !deterministic {
            let mut transient: Vec<String> = Vec::new();
            for r in &reasons {
                let m = if r == "disabled" {
                    "offline".to_owned()
                } else {
                    r.clone()
                };
                if !transient.contains(&m) {
                    transient.push(m);
                }
            }
            if transient.is_empty() {
                transient.push("hard_fault_cooldown".into());
            }
            return json!({
                "availability_state": "unavailable",
                "restricted": false,
                "restrict_reasons": [],
                "unavailable_reasons": transient,
                "schedule_state": "on",
                "unavailable_transient": true,
                "unavailable_text": super::js::or_null(&[triad.get("restriction_text")]),
            });
        }
        return json!({
            "availability_state": "unavailable",
            "restricted": false,
            "restrict_reasons": [],
            "unavailable_reasons": reasons,
            "schedule_state": if ss == Some("off") { "off" } else { "unschedulable" },
        });
    }
    let mut r: Vec<String> = Vec::new();
    for s in crate::p10::pools::attribute_saturation(at(live, "restrict_reasons"), live) {
        if !s.is_empty() && !r.contains(&s) {
            r.push(s);
        }
    }
    if local_restricted {
        if let Some(m) = map_restrict_reason_code(
            triad.get("restriction_reason"),
            triad.get("restriction_scope").and_then(Value::as_str),
        ) {
            if !r.contains(&m) {
                r.push(m);
            }
        }
    }
    let restricted =
        at(live, "restricted") == Some(&Value::Bool(true)) || local_restricted || !r.is_empty();
    json!({
        "availability_state": "available",
        "restricted": restricted,
        "restrict_reasons": r,
        "unavailable_reasons": [],
        "schedule_state": "on",
    })
}

/// Live reason code → display text for the merged two-state view. Split-aware
/// (post-saturation-split) codes included; unknown codes pass through as-is.
pub fn restriction_text_for(code: &str) -> String {
    match state_of_reason(Some(&Value::String(code.to_owned()))) {
        Some((_, _, _, t)) if !t.is_empty() => t,
        _ => code.to_owned(),
    }
}

#[cfg(test)]
mod session_gate_state_tests {
    use super::*;

    fn state_for(daily_sessions: &Value) -> Value {
        let vm = json!({ "id": "vm-1", "status": "running" });
        let availability = json!({ "key": "ok" });
        resolve_slot_state(&SlotStateIn {
            vm: &vm,
            availability: &availability,
            restriction_reason: None,
            kernel_faulted: false,
            restriction_until: None,
            circuit: None,
            seats: None,
            sessions: None,
            daily_sessions: Some(daily_sessions),
            now: 1_000.0,
        })
    }

    #[test]
    fn hourly_block_reports_its_own_reason_and_release_time() {
        let st = state_for(&json!({
            "limit": 50, "used": 3, "pending": 0, "blocked": false,
            "hourly_blocked": true, "hourly_release_at_ms": 600_000,
        }));
        assert_eq!(st["restriction_reason"], json!("hourly_session_limit"));
        assert_eq!(st["restriction_text"], json!("近 1 小时新会话上限"));
        assert_eq!(st["restriction_scope"], json!("new_session"));
        assert_eq!(st["restriction_until"], json!(600_000));
    }

    #[test]
    fn daily_block_wins_over_hourly() {
        let st = state_for(&json!({
            "limit": 3, "used": 3, "pending": 0, "blocked": true, "reset_at_ms": 86_400_000,
            "hourly_blocked": true, "hourly_release_at_ms": 600_000,
        }));
        assert_eq!(st["restriction_reason"], json!("daily_session_limit"));
    }
}
