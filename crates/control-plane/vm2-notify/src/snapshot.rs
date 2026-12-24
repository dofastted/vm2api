//! notify/snapshot.mjs: provider / plan labels, three-platform account classification, period
//! stats reduction, server snapshot, operational signals and expiry items.

use crate::js::*;
use regex::Regex;
use serde_json::{Map, Value, json};
use std::sync::LazyLock;

pub const PLATFORMS: [&str; 3] = ["anthropic", "openai", "google"];

/// pool/availability.mjs `CREDENTIAL_REFRESH_FAIL`.
pub static CREDENTIAL_REFRESH_FAIL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)oauth_invalid_grant|invalid_grant|refresh_token_missing|refresh_token_invalid|refresh token not found|oauth_revoked|oauth_no_refresh|oauth_cleared|credential_refresh_failed|worker_output_invalid|refresh_rejected|refresh_denied|token_revoked|invalidated oauth token").expect("static regex")
});
pub static REVOKE_WORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)吊销|revoke").expect("static regex"));
static PERMANENT_BAN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)permanent_ban|account_suspended|account_tos_disabled|tos_disabled|permanently_banned",
    )
    .expect("static regex")
});

fn label_of(v: &Value, key: &str) -> String {
    str_trim(v.get(key)).to_lowercase()
}

/// vm-kind.mjs `normalizeVmKind(vm)` → `(platform, family)`.
pub fn normalize_vm_kind(v: &Value) -> (&'static str, &'static str) {
    let codex = |s: &str| {
        matches!(
            s,
            "openai" | "codex" | "codex_vm" | "openai_oauth" | "gpt" | "chatgpt"
        )
    };
    let claude = |s: &str| matches!(s, "anthropic" | "claude" | "claude_vm");
    let platform = label_of(v, "platform");
    let family = label_of(v, "family");
    let mut kind = label_of(v, "kind");
    if kind.is_empty() {
        kind = label_of(v, "credential_kind");
    }
    if kind.is_empty() {
        kind = label_of(v, "node_type");
    }
    const CODEX: (&str, &str) = ("openai", "codex");
    const CLAUDE: (&str, &str) = ("anthropic", "claude");
    if codex(&platform) || codex(&family) || codex(&kind) {
        return CODEX;
    }
    if claude(&platform) || claude(&family) || claude(&kind) {
        return CLAUDE;
    }
    if v.get("codex_kernel") == Some(&Value::Bool(true))
        || (v.get("codex").is_some_and(Value::is_object) && !truthy(v.get("claude")))
    {
        return CODEX;
    }
    if label_of(v, "inference_engine") == "codex" {
        return CODEX;
    }
    if str_trim(prop(v.get("runtime"), "codex_kernel")) == "1" {
        return CODEX;
    }
    CLAUDE
}

/// `normalizeProviderKey(raw)`.
pub fn normalize_provider_key(raw: Js<'_>) -> &'static str {
    let s = str_trim(raw).to_lowercase();
    if s.is_empty() {
        return "anthropic";
    }
    if matches!(
        s.as_str(),
        "openai" | "codex" | "codex_vm" | "openai_oauth" | "gpt" | "chatgpt"
    ) || s.contains("openai")
        || s.contains("codex")
    {
        return "openai";
    }
    if matches!(
        s.as_str(),
        "google" | "gemini" | "gemini_env" | "agy" | "antigravity"
    ) || s.contains("google")
        || s.contains("gemini")
    {
        return "google";
    }
    "anthropic"
}

pub fn platform_display_label(p: &str) -> &'static str {
    match p {
        "openai" => "OpenAI",
        "google" => "Google",
        _ => "Anthropic",
    }
}

/// `formatPlatformDisplayLabel(raw)`.
pub fn format_platform_display_label(raw: Js<'_>) -> &'static str {
    platform_display_label(normalize_provider_key(raw))
}

static RE_MAX20: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)max.*20x|20x.*max").unwrap());
static RE_MAX5: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)max.*5x|5x.*max").unwrap());
static RE_MAX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\bmax\b|claude_max").unwrap());
static RE_ULTRA: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)ai_ultra|\bultra\b").unwrap());
static RE_PRO: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)ai_pro|\bpro\b|claude_pro").unwrap());
static RE_PLUS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\bplus\b").unwrap());
static RE_TEAM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\bteam\b").unwrap());
static RE_ENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)enterprise").unwrap());
static RE_BUS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)business").unwrap());
static RE_FREE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\bfree\b").unwrap());
static RE_GO: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\bgo\b").unwrap());

/// `normalizePlanToken(raw)`. JS `\b` is ASCII-only; Rust's `\b` is Unicode — the inputs are ASCII
/// plan ids in practice (`regex` `(?-u:\b)` is used where it matters).
fn normalize_plan_token(raw: Js<'_>) -> Option<String> {
    let s = str_trim(raw);
    if s.is_empty() {
        return None;
    }
    let low = s.to_lowercase();
    if matches!(
        low.as_str(),
        "unknown" | "null" | "none" | "default" | "n/a"
    ) {
        return None;
    }
    let hit = |re: &Regex| re.is_match(&low);
    if hit(&RE_MAX20) {
        return Some("Max 20x".into());
    }
    if hit(&RE_MAX5) {
        return Some("Max 5x".into());
    }
    if hit(&RE_MAX) {
        return Some("Max".into());
    }
    if hit(&RE_ULTRA) {
        return Some("Ultra".into());
    }
    if hit(&RE_PRO) {
        return Some("Pro".into());
    }
    if hit(&RE_PLUS) {
        return Some("Plus".into());
    }
    if hit(&RE_TEAM) {
        return Some("Team".into());
    }
    if hit(&RE_ENT) {
        return Some("Enterprise".into());
    }
    if hit(&RE_BUS) {
        return Some("Business".into());
    }
    if hit(&RE_FREE) {
        return Some("Free".into());
    }
    if hit(&RE_GO) {
        return Some("Go".into());
    }
    if vm2_core::jscompat_local::utf16_len(&s) <= 24 {
        let mut c = s.chars();
        let first = c.next().unwrap_or_default();
        if first.is_ascii_lowercase() {
            return Some(format!("{}{}", first.to_ascii_uppercase(), c.as_str()));
        }
        return Some(s);
    }
    None
}

/// `resolveAccountPlanLabel(v)`.
pub fn resolve_account_plan_label(v: &Value) -> Option<String> {
    if !v.is_object() {
        return None;
    }
    let p = |path: &str| v.pointer(path);
    let cands = [
        p("/plan"),
        p("/verified_subscription/subscription_type"),
        p("/subscription_type"),
        p("/verified_subscription/rate_limit_tier"),
        p("/rate_limit_tier"),
        p("/plan_type"),
        p("/chatgpt_plan_type"),
        p("/codex/plan_type"),
        p("/codex/chatgpt_plan_type"),
        p("/codex_usage/plan_type"),
        p("/plan_id"),
        p("/account/plan"),
        p("/account/plan_id"),
        p("/account_tier"),
        p("/tier"),
    ];
    cands.into_iter().find_map(normalize_plan_token)
}

/// `formatCompactAccountLabel(a)`.
pub fn format_compact_account_label(a: &Value) -> String {
    let email = str_trim(a.get("email"));
    let plan = resolve_account_plan_label(a);
    if !email.is_empty() {
        return match plan {
            Some(p) => format!("{email} ({p})"),
            None => email,
        };
    }
    let plat_raw = if truthy(a.get("platform")) {
        a.get("platform").cloned()
    } else {
        Some(Value::String(normalize_vm_kind(a).0.into()))
    };
    let plat = format_platform_display_label(plat_raw.as_ref());
    match plan {
        Some(p) => format!("{plat} ({p})"),
        None => plat.into(),
    }
}

/// `summarizePoolOverviewText(pool)`.
pub fn summarize_pool_overview_text(pool: &Value) -> String {
    let accounts = arr(pool.get("accounts"));
    let total_raw = num_or(pool.get("count"), accounts.len() as f64);
    let total = if total_raw.is_nan() { 0.0 } else { total_raw };
    if total == 0.0 {
        return String::new();
    }
    let available = match nn(pool.get("available")) {
        Some(v) => to_number(Some(v)),
        None => accounts
            .iter()
            .filter(|a| {
                a.get("state").and_then(Value::as_str) == Some("valid")
                    || a.get("usable") == Some(&Value::Bool(true))
            })
            .count() as f64,
    };
    let limited = num0(pool.get("limited"));
    let suffix = if limited > 0.0 {
        format!(" · 受限 {}", number_to_string(limited))
    } else {
        String::new()
    };
    format!(
        "{}/{} 可用{suffix}",
        number_to_string(available),
        number_to_string(total)
    )
}

/// `resolveAccountIssueAt(v)`.
pub fn resolve_account_issue_at(v: &Value) -> Option<String> {
    if !v.is_object() {
        return None;
    }
    let p = |path: &str| v.pointer(path);
    let cands = [
        p("/issue_at"),
        p("/revoked_at"),
        p("/invalid_at"),
        p("/refresh_error_at"),
        p("/unschedulable_at"),
        p("/unschedulable/at"),
        p("/restriction/at"),
        p("/availability/probed_at"),
        p("/availability/since"),
        p("/last_probe/at"),
        p("/worker_credential/observed_at"),
        p("/updated_at"),
        p("/last_checked_at"),
        p("/refreshed_at"),
    ];
    for c in cands {
        if !truthy(c) {
            continue;
        }
        if let Some(Value::Number(n)) = c {
            let x = n.as_f64().unwrap_or(f64::NAN);
            if x.is_finite() && x > 0.0 {
                return Some(iso(x));
            }
        }
        let ms = date_parse(&to_js_string(c));
        if ms.is_finite() {
            return Some(iso(ms));
        }
    }
    None
}

/// `dayStartIsoInTz(now, tz)`: midnight of `now`'s day in `tz`, as an ISO instant.
pub fn day_start_iso_in_tz(now: f64, tz: &str) -> String {
    let day = ymd(tz, now);
    let utc_guess = date_parse(&format!("{day}T00:00:00Z"));
    let (y, mo, d, h, mi, s) = zoned(tz, utc_guess);
    let rendered = days_ms(y, mo, d) + ((h % 24) * 3600 + mi * 60 + s) as f64 * 1000.0;
    let offset = rendered - utc_guess;
    iso(utc_guess - offset)
}

fn days_ms(y: i64, m: i64, d: i64) -> f64 {
    // Date.UTC(y, m-1, d)
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2.rem_euclid(400);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    ((era * 146_097 + doe - 719_468) * 86_400_000) as f64
}

pub fn date_utc(y: i64, m0: i64, d: i64, h: i64, mi: i64, s: i64, ms: i64) -> f64 {
    // Date.UTC with month overflow normalisation (month is 0-based).
    let y = y + m0.div_euclid(12);
    let m = m0.rem_euclid(12) + 1;
    days_ms(y, m, 1) + ((d - 1) * 86_400_000 + h * 3_600_000 + mi * 60_000 + s * 1000 + ms) as f64
}

/// One slot's three-platform classification (`classifyVmForPlatform`).
#[derive(Clone, Debug, Default)]
pub struct VmClass {
    pub platform: &'static str,
    pub plan: Option<String>,
    pub has_token: bool,
    pub is_valid: bool,
    pub is_limited: bool,
    pub is_invalid: bool,
    pub is_revoked: bool,
    pub is_recoverable: bool,
    pub is_auto_cooldown: bool,
    pub is_reauth_recoverable: bool,
    pub fallback_today_revoked: bool,
    pub issue_at: Option<String>,
    /// What is wrong, as shown to the operator (`None` = derive it from the flags).
    pub label: Option<String>,
    /// Switched off, paused or empty: counted apart from failures.
    pub is_off: bool,
    /// Not serving although the credential is not known to be bad.
    pub is_fault: bool,
}

fn platform_of(v: &Value) -> &'static str {
    if truthy(v.get("platform")) {
        normalize_provider_key(v.get("platform"))
    } else {
        normalize_vm_kind(v).0
    }
}

fn plan_of(v: &Value, platform: &str) -> Option<String> {
    let mut m = v.as_object().cloned().unwrap_or_default();
    m.insert("platform".into(), json!(platform));
    resolve_account_plan_label(&Value::Object(m))
}

fn blob_of(parts: &[Js<'_>]) -> String {
    parts
        .iter()
        .filter(|p| truthy(**p))
        .map(|p| to_js_string(*p))
        .collect::<Vec<_>>()
        .join(" ")
}

fn str_list_has(v: Js<'_>, needle: &str) -> bool {
    arr(v).iter().any(|x| x.as_str() == Some(needle))
}

fn len_of(v: Js<'_>) -> f64 {
    match v {
        Some(Value::Array(a)) => a.len() as f64,
        Some(Value::String(s)) => vm2_core::jscompat_local::utf16_len(s) as f64,
        _ => 0.0,
    }
}

pub fn classify_vm_for_platform(v: &Value, day_start_ms: f64) -> VmClass {
    if let Some(h) = crate::health::slot_health(v) {
        use crate::health::SlotState::*;
        let platform = platform_of(v);
        let started = date_parse(h.since.as_deref().unwrap_or(""));
        return VmClass {
            platform,
            plan: plan_of(v, platform),
            has_token: truthy(v.get("has_token")),
            is_valid: h.state == Valid,
            is_limited: h.state == Limited,
            is_invalid: h.revoked() || h.state == Invalid,
            is_revoked: h.revoked(),
            is_recoverable: matches!(h.state, Limited | Invalid | Fault),
            is_auto_cooldown: h.state == Limited,
            is_reauth_recoverable: h.state == Invalid,
            fallback_today_revoked: h.revoked() && started >= day_start_ms,
            is_off: h.state == Off,
            is_fault: h.state == Fault,
            issue_at: h.since,
            label: h.label,
        };
    }
    let empty = json!({});
    let av = v
        .get("availability")
        .filter(|x| truthy(Some(x)))
        .unwrap_or(&empty);
    let cred = v
        .get("cred_status")
        .filter(|x| truthy(Some(x)))
        .unwrap_or(&empty);
    let has_token = truthy(v.get("has_token"));
    let av_usable = nn(av.get("usable"));
    let key = if has_token {
        if truthy(av.get("key")) {
            to_js_string(av.get("key"))
        } else if truthy(cred.get("key")) {
            to_js_string(cred.get("key"))
        } else if v.get("usable") == Some(&Value::Bool(false)) {
            "bad".into()
        } else {
            "ok".into()
        }
    } else {
        "none".into()
    };
    let or3 = |a: Js<'_>, b: Js<'_>, c: Js<'_>| -> String {
        if truthy(a) {
            to_js_string(a)
        } else if truthy(b) {
            to_js_string(b)
        } else {
            to_js_string_or_empty(c)
        }
    };
    let reason = or3(av.get("reason"), cred.get("reason"), v.get("reason"));
    let status_text = or3(av.get("text"), cred.get("text"), v.get("status"));
    let r = Value::String(reason.clone());
    let st = Value::String(status_text);
    let blob = blob_of(&[
        Some(&r),
        Some(&st),
        v.get("schedule_disabled_reason"),
        prop(v.get("worker_credential"), "last_error"),
    ]);
    let two_avail = v.get("availability_state").and_then(Value::as_str) == Some("available");
    let two_restricted = two_avail
        && (v.get("restricted") == Some(&Value::Bool(true))
            || len_of(v.get("restrict_reasons")) > 0.0);
    let is_limited = has_token
        && (two_restricted
            || matches!(key.as_str(), "quota" | "cool" | "warn" | "caution" | "rest")
            || (av_usable.is_none() && v.get("limited") == Some(&Value::Bool(true))));
    let explicit_bad = v.get("revoked") == Some(&Value::Bool(true))
        || v.get("invalid") == Some(&Value::Bool(true))
        || (av_usable.is_none() && v.get("usable") == Some(&Value::Bool(false)));
    let is_valid = has_token
        && !explicit_bad
        && ((two_avail && !is_limited)
            || key == "ok"
            || key == "drain"
            || (av_usable == Some(&Value::Bool(true)) && !is_limited));
    let is_perm = PERMANENT_BAN_RE.is_match(&blob)
        || str_list_has(v.get("unavailable_reasons"), "permanent_ban");
    let is_revoked = truthy(v.get("revoked"))
        || (has_token
            && !is_valid
            && !is_limited
            && (CREDENTIAL_REFRESH_FAIL.is_match(&blob) || REVOKE_WORD.is_match(&blob)));
    let is_invalid = truthy(v.get("invalid")) || (!is_valid && !is_limited);
    let is_recoverable =
        is_limited || (has_token && is_invalid && !is_perm && !is_revoked && key != "off");
    let issue_at = if is_revoked || is_invalid {
        resolve_account_issue_at(v)
    } else {
        None
    };
    let probed = issue_at
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| Some(to_js_string_or_empty(av.get("probed_at"))).filter(|s| !s.is_empty()))
        .or_else(|| {
            Some(to_js_string_or_empty(prop(v.get("last_probe"), "at"))).filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| to_js_string_or_empty(v.get("refreshed_at")));
    let probed_ms = date_parse(&probed);
    let fallback_today_revoked = truthy(v.get("today_revoked"))
        || (is_revoked && probed_ms.is_finite() && probed_ms >= day_start_ms);
    let platform = platform_of(v);
    VmClass {
        platform,
        plan: plan_of(v, platform),
        has_token,
        is_valid,
        is_limited,
        is_invalid,
        is_revoked,
        is_recoverable,
        is_auto_cooldown: is_limited,
        is_reauth_recoverable: is_recoverable && !is_limited,
        fallback_today_revoked,
        issue_at,
        ..Default::default()
    }
}

/// The host list supplies identity. Eligibility comes from the same live node as the panel.
pub fn classify_gemini_env(env: &Value, live: &Value) -> VmClass {
    let health = &live["health_verdict"]["gemini"];
    // Retired API key environments are off on purpose, never an account to recover.
    let retired = env["auth_method"] == "api_key";
    let reauth = !retired && health["status"] == "reauth_required";
    let available = !retired
        && health.is_object()
        && live["schedulable"] == true
        && live["availability_state"] == "available";
    let auth = env
        .get("auth_state")
        .or_else(|| env.pointer("/account/auth_state"));
    let off = retired
        || !reauth
            && (auth.and_then(Value::as_str) == Some("disabled")
                || str_list_has(live.get("unavailable_reasons"), "disabled"));
    // A missing snapshot or initialization must never produce a credential failure alert.
    let limited = !reauth
        && !off
        && (!available
            || (live["restricted"] == true
                && !crate::health::only_busy(live.get("restrict_reasons"))));
    let auto = limited && health["next_probe_at_ms"].is_number();
    VmClass {
        platform: "google",
        has_token: !matches!(auth.and_then(Value::as_str), Some("none" | "unauthorized")),
        is_valid: available && !limited && !reauth && !off,
        is_limited: limited,
        is_invalid: reauth,
        is_recoverable: auto || reauth,
        is_auto_cooldown: auto,
        is_reauth_recoverable: reauth,
        is_off: off,
        issue_at: reauth
            .then(|| crate::health::credential_since(&live["health_verdict"]))
            .flatten(),
        label: reauth
            .then(|| crate::health::gemini_reauth_label(&live["health_verdict"]).to_owned()),
        ..Default::default()
    }
}

#[test]
fn gemini_notifications_follow_live_admission_over_host_metadata() {
    let env = json!({"auth_state":"authorized", "healthy":true});
    let pending = classify_gemini_env(&env, &Value::Null);
    assert!(!pending.is_valid && !pending.is_invalid && !pending.is_auto_cooldown);
    let mut node = json!({
        "schedulable":false, "availability_state":"unavailable",
        "health_verdict":{"gemini":{"status":"reauth_required"}}
    });
    let class = classify_gemini_env(&env, &node);
    assert!(class.is_invalid && class.is_reauth_recoverable);
    assert!(!class.is_valid);
    node["health_verdict"]["gemini"]["status"] = json!("restricted");
    node["health_verdict"]["gemini"]["next_probe_at_ms"] = json!(1_800_000_000_000_i64);
    let restricted = classify_gemini_env(&env, &node);
    assert!(restricted.is_limited && restricted.is_auto_cooldown);
    node["health_verdict"]["gemini"]["status"] = json!("available");
    node["availability_state"] = json!("available");
    node["schedulable"] = json!(true);
    assert!(classify_gemini_env(&json!({"healthy":false, "quota_exhausted":true}), &node).is_valid);
    // A retired API key environment is off, never an account to recover.
    node["health_verdict"]["gemini"]["status"] = json!("reauth_required");
    let retired = classify_gemini_env(&json!({"auth_method":"api_key"}), &node);
    assert!(retired.is_off);
    assert!(!retired.is_valid && !retired.is_limited && !retired.is_invalid);
}

fn empty_platform_counts() -> Map<String, Value> {
    let mut m = Map::new();
    for k in [
        "total",
        "with_token",
        "valid",
        "limited",
        "invalid",
        "today_revoked",
        "recoverable",
        "no_token",
        "auto_cooldown",
        "reauth_recoverable",
        "fault",
        "inactive",
        "enabled",
        // Two-state totals the notify panel prefers: restricted accounts are still available.
        "available",
        "restricted",
        "unavailable",
    ] {
        m.insert(k.into(), json!(0));
    }
    m
}

fn bump(m: &mut Map<String, Value>, k: &str) {
    let v = m.get(k).and_then(Value::as_f64).unwrap_or(0.0) + 1.0;
    m.insert(k.into(), num(v));
}

fn add_class(bucket: &mut Map<String, Value>, c: &VmClass) {
    bump(bucket, "total");
    if c.has_token {
        bump(bucket, "with_token");
    } else {
        bump(bucket, "no_token");
    }
    if c.has_token && !c.is_off {
        bump(bucket, "enabled");
    }
    if c.is_off {
        bump(bucket, "inactive");
    } else if c.is_valid {
        bump(bucket, "valid");
        bump(bucket, "available");
    } else if c.is_limited {
        bump(bucket, "limited");
        bump(bucket, "available");
        bump(bucket, "restricted");
    } else {
        bump(bucket, if c.is_fault { "fault" } else { "invalid" });
        bump(bucket, "unavailable");
    }
    if c.is_recoverable {
        bump(bucket, "recoverable");
    }
    if c.is_auto_cooldown {
        bump(bucket, "auto_cooldown");
    }
    if c.is_reauth_recoverable {
        bump(bucket, "reauth_recoverable");
    }
    if c.fallback_today_revoked {
        bump(bucket, "today_revoked");
    }
}

/// A host environment paired with the current scheduler snapshot.
#[derive(Clone, Debug)]
pub struct GeminiEnv {
    pub env: Value,
    pub live_node: Value,
}

/// `classifyPlatformAccounts({ vms, geminiEnvs, geminiScheduler, todayRevokedByPlatform, now, timeZone })`.
pub fn classify_platform_accounts(
    vms: &[Value],
    envs: &[GeminiEnv],
    today_revoked: Option<&Value>,
    now: f64,
    tz: &str,
) -> Value {
    let day_start = date_parse(&day_start_iso_in_tz(now, tz));
    let mut out: Vec<(&str, Map<String, Value>)> = PLATFORMS
        .iter()
        .map(|p| (*p, empty_platform_counts()))
        .collect();
    for vm in vms {
        let c = classify_vm_for_platform(vm, day_start);
        let b = out
            .iter_mut()
            .find(|(p, _)| *p == c.platform)
            .expect("platform");
        add_class(&mut b.1, &c);
    }
    for e in envs {
        let c = classify_gemini_env(&e.env, &e.live_node);
        add_class(&mut out[2].1, &c);
    }
    if let Some(Value::Object(tr)) = today_revoked {
        for (p, bucket) in out.iter_mut() {
            if let Some(v) = nn(tr.get(*p)) {
                let n = to_number(Some(v));
                // The table also covers deleted slots, but gets a row only when a credential is
                // replaced or removed: an account that died today and is still bound is not in it.
                let live = num0(bucket.get("today_revoked"));
                bucket.insert("today_revoked".into(), num(if n > live { n } else { live }));
            }
        }
    }
    let mut m = Map::new();
    for (p, b) in out {
        m.insert(p.into(), Value::Object(b));
    }
    Value::Object(m)
}

/// `reduceTodayRevokedRows(rows)` (`{ provider, revoked_cnt }`).
pub fn reduce_today_revoked_rows(rows: &[Value]) -> Value {
    let mut out = json!({ "anthropic": 0, "openai": 0, "google": 0 });
    for r in rows {
        let k = normalize_provider_key(r.get("provider"));
        let cur = out[k].as_f64().unwrap_or(0.0);
        out[k] = num(cur + num0(r.get("revoked_cnt")));
    }
    out
}

/// `makeEmptyPeriodStats(sinceIso, label)`.
pub fn empty_period_stats(since: &str, label: &str) -> Value {
    let z = json!({ "anthropic": 0, "openai": 0, "google": 0 });
    json!({
        "label": label,
        "since": since,
        "cost_total": 0,
        "cost_by_platform": z,
        "requests_total": 0,
        "requests_by_platform": z,
        "errors_total": 0,
        "errors_by_platform": z,
        "sla_errors_total": 0,
        "sla_errors_by_platform": z,
        "fault_errors_by_platform": z,
        "pool_errors_by_platform": z,
        "top_error_by_platform": {},
        "sla_pct": null,
        "status_429": 0,
        "status_529": 0,
        "status_5xx": 0,
        "anthropic_400": { "upstream_total": 0, "risk_audit": 0, "downstream_total": 0 },
    })
}

/// `reducePeriodStats({ sinceIso, label, usageRows, raRow })`.
pub fn reduce_period_stats(
    since: &str,
    label: &str,
    usage_rows: &[Value],
    ra_row: Option<&Value>,
) -> Value {
    let mut cost = [0.0f64; 3];
    let mut reqs = [0.0f64; 3];
    let mut errs = [0.0f64; 3];
    let mut sla = [0.0f64; 3];
    let mut fault = [0.0f64; 3];
    let mut pool = [0.0f64; 3];
    let mut top = Map::new();
    let (mut req_t, mut cost_t, mut err_t, mut sla_t) = (0.0, 0.0, 0.0, 0.0);
    let (mut s429, mut s529, mut s5xx) = (0.0, 0.0, 0.0);
    let (mut audit, mut down) = (0.0, 0.0);
    for row in usage_rows {
        let p = normalize_provider_key(row.get("provider"));
        let i = PLATFORMS.iter().position(|x| *x == p).unwrap_or(0);
        let r = num0(row.get("requests"));
        let c = num0(row.get("total_cost"));
        let e = num0(row.get("errors"));
        let s = num0(row.get("sla_errors"));
        req_t += r;
        reqs[i] += r;
        cost_t += c;
        cost[i] += c;
        err_t += e;
        errs[i] += e;
        sla_t += s;
        sla[i] += s;
        fault[i] += num0(row.get("fault_errors"));
        pool[i] += num0(row.get("pool_errors"));
        if truthy(row.get("top_error")) {
            top.insert(p.into(), row["top_error"].clone());
        }
        s429 += num0(row.get("status_429"));
        s529 += num0(row.get("status_529"));
        s5xx += num0(row.get("status_5xx"));
        if p == "anthropic" {
            audit += num0(row.get("audit_400"));
            down += num0(row.get("downstream_400"));
        }
    }
    let by = |a: &[f64; 3], fix: bool| {
        let f = |x: f64| if fix { num(fixed_num(x, 4)) } else { num(x) };
        json!({ "anthropic": f(a[0]), "openai": f(a[1]), "google": f(a[2]) })
    };
    let sla_pct = if req_t > 0.0 {
        num(fixed_num((req_t - sla_t) / req_t * 100.0, 2))
    } else {
        Value::Null
    };
    let ra = num0(prop(ra_row, "cnt"));
    json!({
        "label": label,
        "since": since,
        "cost_total": num(fixed_num(cost_t, 4)),
        "cost_by_platform": by(&cost, true),
        "requests_total": num(req_t),
        "requests_by_platform": by(&reqs, false),
        "errors_total": num(err_t),
        "errors_by_platform": by(&errs, false),
        "sla_errors_total": num(sla_t),
        "sla_errors_by_platform": by(&sla, false),
        "fault_errors_by_platform": by(&fault, false),
        "pool_errors_by_platform": by(&pool, false),
        "top_error_by_platform": top,
        "sla_pct": sla_pct,
        "status_429": num(s429),
        "status_529": num(s529),
        "status_5xx": num(s5xx),
        "anthropic_400": {
            "upstream_total": num(ra.max(audit)),
            "risk_audit": num(audit),
            "downstream_total": num(down),
        },
    })
}

fn disk_rows(list: Js<'_>) -> Vec<Value> {
    arr(list)
        .iter()
        .filter(|d| truthy(Some(d)) && nn(d.get("pct")).is_some())
        .map(|d| {
            let opt = |k: &str| match nn(d.get(k)) {
                Some(x) => num(to_number(Some(x))),
                None => Value::Null,
            };
            let mount = if truthy(d.get("mount")) {
                to_js_string(d.get("mount"))
            } else {
                "/".into()
            };
            json!({ "mount": mount, "total": opt("total"), "used": opt("used"), "pct": num(to_number(d.get("pct"))) })
        })
        .collect()
}

fn js_max(vals: impl Iterator<Item = f64>, init: f64) -> f64 {
    let mut m = init;
    for v in vals {
        if v.is_nan() || m.is_nan() {
            m = f64::NAN;
        } else if v > m {
            m = v;
        }
    }
    m
}

/// `collectServerSnapshot({ hostStatsFn, localDiskFn, localDisksFn, clusterManager })`. Inputs are
/// what the functions return (`None` = no function / threw).
pub fn collect_server_snapshot(
    local_host: Option<&Value>,
    local_disk: Option<&Value>,
    local_disks: Option<&Value>,
    cluster_nodes: Option<&[Value]>,
) -> Value {
    let mut nodes = Vec::new();
    let raw_disks = match local_host.and_then(|h| h.get("disks")) {
        Some(Value::Array(a)) if !a.is_empty() => Some(Value::Array(a.clone())),
        _ => local_disks.cloned(),
    };
    let fallback = match local_disk {
        Some(d) if nn(d.get("disk_pct")).is_some() => Some(to_number(d.get("disk_pct"))),
        Some(d) if nn(d.get("pct")).is_some() => Some(to_number(d.get("pct"))),
        _ => None,
    };
    let mut disks = disk_rows(raw_disks.as_ref());
    if disks.is_empty() {
        if let Some(fp) = fallback {
            let opt = |k: &str| match local_disk.and_then(|d| nn(d.get(k))) {
                Some(x) => num(to_number(Some(x))),
                None => Value::Null,
            };
            disks.push(json!({ "mount": "/", "total": opt("disk_total"), "used": opt("disk_used"), "pct": num(fp) }));
        }
    }
    let max_disk = if disks.is_empty() {
        fallback.unwrap_or(0.0)
    } else {
        js_max(
            disks.iter().map(|d| d["pct"].as_f64().unwrap_or(f64::NAN)),
            f64::NEG_INFINITY,
        )
    };
    if let Some(h) = local_host.filter(|h| truthy(Some(h))) {
        let mut n = Map::new();
        n.insert("id".into(), json!("local"));
        n.insert("name".into(), json!("local"));
        n.insert("local".into(), json!(true));
        n.insert("online".into(), json!(true));
        n.insert("stale".into(), json!(false));
        n.insert("cpu_pct".into(), num(num_or(h.get("cpu_pct"), 0.0)));
        n.insert("mem_pct".into(), num(num_or(h.get("mem_pct"), 0.0)));
        n.insert("disk_pct".into(), num(max_disk));
        if !disks.is_empty() {
            n.insert("disks".into(), Value::Array(disks));
        }
        nodes.push(Value::Object(n));
    }
    for node in cluster_nodes.unwrap_or(&[]) {
        if !truthy(Some(node)) || truthy(node.get("local")) {
            continue;
        }
        let empty = json!({});
        let h = node
            .pointer("/health/host")
            .filter(|x| truthy(Some(x)))
            .unwrap_or(&empty);
        let disks = disk_rows(h.get("disks"));
        let base = num_or(h.get("disk_pct"), 0.0);
        let disk_pct = if disks.is_empty() {
            base
        } else {
            js_max(
                disks.iter().map(|d| d["pct"].as_f64().unwrap_or(f64::NAN)),
                base,
            )
        };
        let id = if truthy(node.get("id")) {
            to_js_string(node.get("id"))
        } else if truthy(node.get("name")) {
            to_js_string(node.get("name"))
        } else {
            "node".into()
        };
        let name = if truthy(node.get("name")) {
            to_js_string(node.get("name"))
        } else if truthy(node.get("id")) {
            to_js_string(node.get("id"))
        } else {
            "node".into()
        };
        let mut n = Map::new();
        n.insert("id".into(), json!(id));
        n.insert("name".into(), json!(name));
        n.insert("local".into(), json!(false));
        n.insert(
            "online".into(),
            json!(
                node.get("online") != Some(&Value::Bool(false))
                    && node.get("status").and_then(Value::as_str) != Some("offline")
            ),
        );
        n.insert(
            "stale".into(),
            json!(truthy(node.get("stale")) || truthy(node.pointer("/health/stale"))),
        );
        n.insert("cpu_pct".into(), num(num_or(h.get("cpu_pct"), 0.0)));
        n.insert("mem_pct".into(), num(num_or(h.get("mem_pct"), 0.0)));
        n.insert("disk_pct".into(), num(disk_pct));
        if !disks.is_empty() {
            n.insert("disks".into(), Value::Array(disks));
        }
        nodes.push(Value::Object(n));
    }
    let offline = nodes
        .iter()
        .filter(|n| n.get("online") == Some(&Value::Bool(false)))
        .count();
    json!({ "count": nodes.len(), "offline_count": offline, "nodes": nodes })
}

// ------------------------------------------------------------------------------- expiry

pub const EXPIRY_DAY_MS: f64 = 86_400_000.0;
const EXPIRY_URGENT_DAYS: f64 = 3.0;
const EXPIRY_STALE_GRACE_DAYS: f64 = 1.0;
static DATE_ONLY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\d{4})-(\d{2})-(\d{2})$").expect("static regex"));

fn zone_offset_ms(ms: f64, tz: &str) -> f64 {
    let (y, mo, d, h, mi, s) = zoned(tz, ms);
    date_utc(y, mo - 1, d, h, mi, s, 0) - (ms - ms.rem_euclid(1000.0))
}

fn end_of_calendar_day_ms(y: i64, m: i64, d: i64, tz: &str) -> Option<f64> {
    let wall = date_utc(y, m - 1, d, 23, 59, 59, 999);
    let (cy, cm, ..) = utc_parts(wall);
    if cy != y || cm != m {
        return None;
    }
    let first = wall - zone_offset_ms(wall, tz);
    Some(wall - zone_offset_ms(first, tz))
}

fn utc_parts(ms: f64) -> (i64, i64, i64) {
    let (y, mo, d, ..) = zoned("UTC", ms);
    (y, mo, d)
}

/// `parseExpiryTimestampMs(value, tz)`.
pub fn parse_expiry_timestamp_ms(v: Js<'_>, tz: &str) -> Option<f64> {
    match v {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => {
            let x = n.as_f64()?;
            if !x.is_finite() || x <= 0.0 {
                return None;
            }
            Some(if x < 1e12 {
                (x * 1000.0).trunc()
            } else {
                x.trunc()
            })
        }
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                return None;
            }
            if let Some(c) = DATE_ONLY.captures(t) {
                let p = |i: usize| c[i].parse::<i64>().unwrap_or(0);
                return end_of_calendar_day_ms(p(1), p(2), p(3), tz);
            }
            let ms = date_parse(t);
            ms.is_finite().then_some(ms)
        }
        _ => None,
    }
}

pub struct ExpiryWindow {
    pub remaining_ms: f64,
    pub is_expired: bool,
    pub is_stale: bool,
    pub remaining_days: f64,
    pub timing_text: String,
}

/// `describeExpiryWindow(expiresAtMs, now, tz, warnDays)`.
pub fn describe_expiry_window(exp: f64, now: f64, tz: &str, warn_days: f64) -> ExpiryWindow {
    let remaining = exp - now;
    let expired = remaining <= 0.0;
    let rdays = if expired {
        0.0
    } else {
        (remaining / EXPIRY_DAY_MS).ceil().max(1.0)
    };
    let overdue = if expired {
        (-remaining / EXPIRY_DAY_MS).floor().max(0.0)
    } else {
        0.0
    };
    let date = ymd(tz, exp);
    let timing = if expired {
        if overdue > 0.0 {
            format!("已过期 {} 天（到期日 {date}）", number_to_string(overdue))
        } else {
            format!("已到期（到期日 {date}）")
        }
    } else {
        format!(
            "剩余 {} 天（到期日 {date}，预警阈值 {} 天）",
            number_to_string(rdays),
            number_to_string(warn_days)
        )
    };
    ExpiryWindow {
        remaining_ms: remaining,
        is_expired: expired,
        is_stale: expired && -remaining > EXPIRY_STALE_GRACE_DAYS * EXPIRY_DAY_MS,
        remaining_days: rdays,
        timing_text: timing,
    }
}

/// `collectExpirySnapshot(...)`. `api_keys` / `crag_licenses` are the listed rows (`None` = the
/// source is absent or skipped by the event switch).
pub fn collect_expiry_snapshot(
    vm_list: &[Value],
    envs: &[GeminiEnv],
    api_keys: Option<&[Value]>,
    crag_licenses: Option<&[Value]>,
    day_start_ms: f64,
    tz: &str,
    events: &Value,
) -> Value {
    let mut subs: Vec<Value> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let want_subs = events.get("subscription_expiring") != Some(&Value::Bool(false));
    if want_subs {
        for vm in vm_list {
            if !truthy(Some(vm))
                || vm.get("enabled") == Some(&Value::Bool(false))
                || to_js_string_or_empty(vm.get("status")).to_lowercase() == "deleted"
            {
                continue;
            }
            let raw = nn(vm.get("subscription_expires_at"))
                .or_else(|| nn(vm.pointer("/claude/subscription_expires_at")))
                .or_else(|| nn(vm.pointer("/codex/subscription_expires_at")));
            let Some(exp) = parse_expiry_timestamp_ms(raw, tz) else {
                continue;
            };
            let c = classify_vm_for_platform(vm, day_start_ms);
            let email = first_str(&[
                vm.get("email"),
                vm.pointer("/claude/email"),
                vm.pointer("/codex/email"),
            ]);
            let id = first_truthy_str(&[vm.get("id"), vm.get("name")])
                .or_else(|| email.clone())
                .unwrap_or_else(|| subs.len().to_string());
            let dk = format!("{}:{id}", c.platform);
            if !seen.insert(dk) {
                continue;
            }
            let label = format_compact_account_label(&json!({
                "email": email, "platform": c.platform, "plan": c.plan, "name": vm.get("name"), "id": vm.get("id"),
            }));
            let label = if label.is_empty() {
                first_truthy_str(&[vm.get("name"), vm.get("id")]).unwrap_or_else(|| id.clone())
            } else {
                label
            };
            subs.push(json!({
                "id": id,
                "label": label,
                "platform": c.platform,
                "expires_at": match raw { Some(Value::String(s)) => s.clone(), _ => iso(exp) },
                "expires_at_ms": num(exp),
            }));
        }
        for e in envs {
            let env = &e.env;
            if !truthy(Some(env))
                || to_js_string_or_empty(env.get("auth_state")).to_lowercase() == "disabled"
            {
                continue;
            }
            // `geminiSlotPrefs` manual expiry: resolved by the caller into `subscription_expires_at`.
            let raw = nn(env.get("subscription_expires_at"));
            let Some(exp) = parse_expiry_timestamp_ms(raw, tz) else {
                continue;
            };
            let id = first_truthy_str(&[
                env.get("id"),
                env.get("email"),
                env.pointer("/account/email"),
            ])
            .unwrap_or_else(|| subs.len().to_string());
            let dk = format!("google:{id}");
            if !seen.insert(dk) {
                continue;
            }
            let email = first_str(&[env.get("email"), env.pointer("/account/email")]);
            let mut with_p = env.as_object().cloned().unwrap_or_default();
            with_p.insert("platform".into(), json!("google"));
            let plan = resolve_account_plan_label(&Value::Object(with_p));
            let label = format_compact_account_label(
                &json!({ "email": email, "platform": "google", "plan": plan }),
            );
            subs.push(json!({
                "id": id,
                "label": if label.is_empty() { id.clone() } else { label },
                "platform": "google",
                "expires_at": match raw { Some(Value::String(s)) => s.clone(), _ => iso(exp) },
                "expires_at_ms": num(exp),
            }));
        }
    }
    let mut keys = Vec::new();
    for k in api_keys.unwrap_or(&[]) {
        if !truthy(Some(k)) {
            continue;
        }
        let status = if truthy(k.get("status")) {
            to_js_string(k.get("status"))
        } else {
            "active".into()
        };
        if status.to_lowercase() != "active" {
            continue;
        }
        let Some(exp) = parse_expiry_timestamp_ms(k.get("expires_at"), tz) else {
            continue;
        };
        let id = first_truthy_str(&[k.get("id"), k.get("key_prefix"), k.get("name")])
            .unwrap_or_else(|| keys.len().to_string());
        keys.push(json!({
            "id": id,
            "name": first_truthy_str(&[k.get("name"), k.get("key_prefix")]).unwrap_or_else(|| id.clone()),
            "key_prefix": if truthy(k.get("key_prefix")) { json!(to_js_string(k.get("key_prefix"))) } else { Value::Null },
            "created_at_ms": parse_expiry_timestamp_ms(k.get("created_at"), tz).map(num),
            "expires_at": match k.get("expires_at") { Some(Value::String(s)) => s.clone(), _ => iso(exp) },
            "expires_at_ms": num(exp),
        }));
    }
    let mut groups: Vec<(String, Map<String, Value>)> = Vec::new();
    for item in crag_licenses.unwrap_or(&[]) {
        if !truthy(Some(item)) {
            continue;
        }
        let status = to_js_string_or_empty(item.get("status")).to_lowercase();
        if !status.is_empty() && status != "valid" && status != "expired" {
            continue;
        }
        let raw = nn(item.get("expires_at_ms")).or_else(|| item.get("expires_at"));
        let Some(exp) = parse_expiry_timestamp_ms(raw, tz) else {
            continue;
        };
        let host_id = if item.get("scope").and_then(Value::as_str) == Some("host") {
            str_trim(item.get("host_id"))
        } else {
            String::new()
        };
        let license_id = if !host_id.is_empty() {
            Some(format!("host:{}", utf16_slice(&host_id, 16)))
        } else {
            Some(str_trim(item.get("license_id"))).filter(|s| !s.is_empty())
        };
        let vm_or_id = first_truthy_str(&[item.get("vm_id"), item.get("id")]).unwrap_or_default();
        let gk = if !host_id.is_empty() {
            format!("host:{host_id}")
        } else {
            license_id
                .clone()
                .unwrap_or_else(|| format!("exp:{}:{vm_or_id}", number_to_string(exp)))
        };
        let pos = match groups.iter().position(|(k, _)| *k == gk) {
            Some(p) => p,
            None => {
                let mut g = Map::new();
                g.insert(
                    "id".into(),
                    json!(
                        license_id
                            .clone()
                            .or_else(|| first_truthy_str(&[item.get("vm_id"), item.get("id")]))
                            .unwrap_or_else(|| gk.clone())
                    ),
                );
                g.insert("license_id".into(), json!(license_id));
                let label = if !host_id.is_empty() {
                    format!("主机订阅 {}", utf16_slice(&host_id, 8))
                } else {
                    license_id.clone().unwrap_or_else(|| {
                        first_truthy_str(&[item.get("vm_name"), item.get("vm_id"), item.get("id")])
                            .unwrap_or_else(|| "CRAG".into())
                    })
                };
                g.insert("label".into(), json!(label));
                g.insert("vm_ids".into(), json!([]));
                g.insert(
                    "status".into(),
                    json!(if status.is_empty() {
                        "valid".to_owned()
                    } else {
                        status.clone()
                    }),
                );
                g.insert(
                    "valid".into(),
                    json!(item.get("valid") != Some(&Value::Bool(false)) && status != "expired"),
                );
                g.insert(
                    "term".into(),
                    if truthy(item.get("term")) {
                        json!(to_js_string(item.get("term")))
                    } else {
                        Value::Null
                    },
                );
                g.insert("expires_at".into(), json!(iso(exp)));
                g.insert("expires_at_ms".into(), num(exp));
                groups.push((gk.clone(), g));
                groups.len() - 1
            }
        };
        let g = &mut groups[pos].1;
        let mut ids: Vec<Value> = arr(g.get("vm_ids")).to_vec();
        if truthy(item.get("vm_id")) {
            let s = to_js_string(item.get("vm_id"));
            if !ids.iter().any(|x| x.as_str() == Some(&s)) {
                ids.push(json!(s));
            }
        }
        for vid in arr(item.get("vm_ids")) {
            let s = str_trim(Some(vid));
            if !s.is_empty() && !ids.iter().any(|x| x.as_str() == Some(&s)) {
                ids.push(json!(s));
            }
        }
        g.insert("vm_ids".into(), Value::Array(ids));
    }
    let licenses: Vec<Value> = groups
        .into_iter()
        .map(|(_, mut g)| {
            let n = arr(g.get("vm_ids")).len();
            g.insert("slot_count".into(), json!(n));
            Value::Object(g)
        })
        .collect();
    json!({ "subscriptions": subs, "api_keys": keys, "crag_licenses": licenses })
}

fn utf16_slice(s: &str, n: usize) -> String {
    vm2_core::jscompat_local::utf16_prefix(s, n).to_owned()
}

/// `String(a || b || '').trim() || null`.
fn first_str(cands: &[Js<'_>]) -> Option<String> {
    let s = cands
        .iter()
        .find(|c| truthy(**c))
        .map(|c| to_js_string(*c))
        .unwrap_or_default();
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_owned())
}

/// `String(a || b || ...)` when one is truthy.
fn first_truthy_str(cands: &[Js<'_>]) -> Option<String> {
    cands.iter().find(|c| truthy(**c)).map(|c| to_js_string(*c))
}

// ---------------------------------------------------------------------- operational signals

fn cooldown_floor(cfg: &Value) -> f64 {
    let c = cfg.get("cooldown_sec");
    let v = if truthy(c) { to_number(c) } else { 1800.0 };
    if v.is_nan() { f64::NAN } else { v.max(300.0) }
}

/// `detectOperationalSignals(snapshot, cfg, now)`.
/// `pool_open`: platforms whose pool alert was sent and is not over yet.
pub fn detect_operational_signals(
    snap: &Value,
    cfg: &Value,
    now: f64,
    pool_open: &[&'static str],
) -> Vec<Value> {
    let mut out = Vec::new();
    let empty = json!({});
    let ev = cfg
        .get("events")
        .filter(|e| truthy(Some(e)))
        .unwrap_or(&empty);
    let th = cfg
        .get("thresholds")
        .filter(|e| truthy(Some(e)))
        .unwrap_or(&empty);
    let min_available = num_or(cfg.get("min_available"), 1.0);
    let platforms = snap
        .get("platforms")
        .filter(|e| truthy(Some(e)))
        .unwrap_or(&empty);
    let on = |k: &str| ev.get(k) != Some(&Value::Bool(false));
    let tz_cfg = if truthy(cfg.get("timezone")) {
        to_js_string(cfg.get("timezone"))
    } else {
        "Asia/Shanghai".into()
    };
    let mut pool_alert: Vec<&str> = pool_open.to_vec();
    for p in PLATFORMS {
        let Some(info) = platforms.get(p).filter(|i| truthy(Some(i))) else {
            continue;
        };
        let g = |k: &str| to_number(info.get(k));
        // Accounts an operator switched off do not make a pool "empty".
        let enabled = if info.get("enabled").is_some() {
            g("enabled")
        } else {
            g("with_token")
        };
        if enabled <= 0.0 {
            continue;
        }
        // A pool with every account working is not low, however few accounts it has.
        let min_available = min_available.min(enabled);
        // `info.valid === 0` (strict: a string "0" is not 0).
        let valid_zero = info.get("valid").and_then(Value::as_f64) == Some(0.0);
        // One incident per pool: "low" is reported once, and once more (p0) when it empties.
        if on("pool_empty") && valid_zero {
            let issue: Vec<Value> = arr(snap.get("issue_accounts"))
                .iter()
                .filter(|a| a.get("platform").and_then(Value::as_str) == Some(p))
                .take(8)
                .cloned()
                .collect();
            pool_alert.push(p);
            out.push(json!({
                "fingerprint": format!("pool_low:{p}"),
                "event_type": "platform_pool_empty",
                "severity": "p0",
                "platform": p,
                "title": if g("limited") > 0.0 {
                    format!("{} 账号全部受限或不可用", platform_display_label(p))
                } else {
                    format!("{} 账号池无可用账号", platform_display_label(p))
                },
                "debounce_sec": 30,
                "cooldown_sec": num(cooldown_floor(cfg)),
                "issue_accounts": issue,
                "details": [format!(
                    "有效账号 0 / 受限 {} / 无效 {}{} / 可恢复 {}",
                    js_s(info.get("limited")),
                    js_s(info.get("invalid")),
                    if num0(info.get("fault")) > 0.0 { format!(" / 故障 {}", js_s(info.get("fault"))) } else { String::new() },
                    js_s(info.get("recoverable")),
                )],
            }));
        } else if on("pool_low") && g("valid") < min_available {
            pool_alert.push(p);
            out.push(json!({
                "fingerprint": format!("pool_low:{p}"),
                "event_type": "platform_pool_low",
                "severity": "p1",
                "platform": p,
                "title": format!("{} 有效账号低于阈值", platform_display_label(p)),
                "debounce_sec": num(num_or(cfg.pointer("/anti_noise/debounce_sec"), 120.0)),
                "cooldown_sec": num(cooldown_floor(cfg)),
                "details": [format!("当前有效 {}（阈值 {}），受限 {}，可恢复 {}", js_s(info.get("valid")), number_to_string(min_available), js_s(info.get("limited")), js_s(info.get("recoverable")))],
            }));
        }
    }
    let a400_th = num_or(th.get("anthropic_400_threshold"), 20.0).max(1.0);
    let a400_win = num_or(th.get("anthropic_400_window_min"), 10.0).max(1.0);
    let a400 = snap
        .get("anthropic_400_recent")
        .filter(|v| truthy(Some(v)))
        .unwrap_or(&empty);
    let up = num0(a400.get("upstream_total"));
    if on("anthropic_400_burst") && up >= a400_th {
        let hour: String = iso(now).chars().take(13).collect();
        out.push(json!({
            "fingerprint": format!("anthropic_400:{hour}"),
            "event_type": "anthropic_400_burst",
            "severity": if up >= a400_th * 2.0 { "p0" } else { "p1" },
            "platform": "anthropic",
            "title": "Anthropic 上游 400 突增",
            "value": num(up),
            "debounce_sec": 60,
            "cooldown_sec": 1800,
            "metrics": {
                "window_min": num(a400_win),
                "upstream_total": num(up),
                "risk_audit": num(num0(a400.get("risk_audit"))),
                "threshold": num(a400_th),
                "valid_accounts": nn(platforms.pointer("/anthropic/valid")).cloned().unwrap_or(json!(0)),
                "rpm": nn(snap.pointer("/rpm/by_platform/anthropic")).cloned().unwrap_or(json!(0)),
            },
        }));
    }
    // #3846: per-account confirmed Codex upstream overload bursts (strict opt-in, one card per incident).
    if ev.get("account_upstream_error_burst") == Some(&Value::Bool(true)) {
        for row in arr(snap.get("account_overload_bursts")) {
            let id = to_js_string_or_empty(row.get("account_id"));
            if !ACCOUNT_HASH_RE.is_match(&id) {
                continue;
            }
            let short = &id[..8];
            let label = if truthy(row.get("slot_label")) {
                to_js_string(row.get("slot_label"))
            } else {
                format!("账号 #{short}")
            };
            let th_or = |k: &str| match nn(th.get(k)) {
                Some(v) => to_js_string(Some(v)),
                None => "5".into(),
            };
            out.push(json!({
                "fingerprint": format!("account_upstream_error_burst:openai:{id}"),
                "event_type": "account_upstream_error_burst",
                "platform": "openai",
                "severity": "p1",
                "title": format!("GPT 账号上游过载 · {label}"),
                "debounce_sec": 0,
                "repeat_on_cooldown": false,
                "supports_recovery": false,
                // Report the count in details, not as an escalation value: one card per incident.
                "details": [
                    format!(
                        "近 {} 分钟：{} 次上游过载，涉及 {} 个请求（阈值 {} 次）。",
                        th_or("account_error_window_min"),
                        to_js_string(row.get("attempts")),
                        to_js_string(row.get("requests")),
                        th_or("account_error_threshold"),
                    ),
                    format!(
                        "账号 #{short} · 涉及 {} 个槽位 · 最近一次 {}",
                        to_js_string(row.get("slots")),
                        to_js_string(row.get("last_at")),
                    ),
                ],
            }));
        }
    }
    let err_rate = num_or(th.get("platform_error_rate_pct"), 15.0);
    let err_min = num_or(th.get("platform_error_min_req"), 30.0);
    if let Some(r5) = snap.get("recent_5m").filter(|v| truthy(Some(v))) {
        if on("platform_error_spike") {
            for p in PLATFORMS {
                let reqs = num0(r5.get("requests_by_platform").and_then(|m| m.get(p)));
                // Failures on our side or upstream, not requests the caller got wrong. When the
                // pool alert already says there are too few accounts, those failures are not news.
                let count = |k: &str| num0(prop(r5.get(k), p));
                let mut errs = count("fault_errors_by_platform");
                if pool_alert.contains(&p) {
                    errs -= count("pool_errors_by_platform");
                }
                if reqs < err_min {
                    continue;
                }
                let rate = errs / reqs * 100.0;
                if rate >= err_rate {
                    let mut details = vec![format!(
                        "近 5m 错误率 {}%（{}/{}，阈值 {}%）",
                        to_fixed(rate, 1),
                        number_to_string(errs),
                        number_to_string(reqs),
                        number_to_string(err_rate)
                    )];
                    let mostly_pool =
                        !pool_alert.contains(&p) && count("pool_errors_by_platform") * 2.0 >= errs;
                    let code = if mostly_pool {
                        Some("pool_exhausted")
                    } else {
                        prop(r5.get("top_error_by_platform"), p).and_then(Value::as_str)
                    };
                    if let Some(code) = code.filter(|c| !c.is_empty()) {
                        details.push(format!("主要原因：{}", error_label(code)));
                    }
                    out.push(json!({
                        "fingerprint": format!("err_spike:{p}"),
                        "event_type": "platform_error_spike",
                        "severity": if rate >= 40.0 { "p0" } else { "p1" },
                        "platform": p,
                        "title": format!("{} 错误率飙升", p.to_uppercase()),
                        "value": num(fixed_num(rate, 1)),
                        "debounce_sec": 120,
                        "cooldown_sec": 1200,
                        "details": details,
                    }));
                }
            }
        }
    }
    let cpu_th = num_or(th.get("cpu_pct"), 90.0);
    let mem_th = num_or(th.get("mem_pct"), 90.0);
    let disk_th = num_or(th.get("disk_pct"), 85.0);
    if on("server_resource_high") {
        for node in arr(snap.pointer("/servers/nodes")) {
            let name = to_js_string(node.get("name"));
            let id = to_js_string(node.get("id"));
            if node.get("online") == Some(&Value::Bool(false)) {
                out.push(json!({
                    "fingerprint": format!("node_down:{id}"),
                    "event_type": "node_or_vm_down",
                    "severity": "p0",
                    "platform": "system",
                    "title": format!("集群节点失联 · {name}"),
                    "value": 1,
                    "debounce_sec": 30,
                    "cooldown_sec": 1800,
                    "details": [format!("节点 {name} 当前处于离线状态")],
                }));
                continue;
            }
            let checks = [
                ("cpu", "CPU", num0(node.get("cpu_pct")), cpu_th),
                ("mem", "内存", num0(node.get("mem_pct")), mem_th),
                ("disk", "磁盘", num0(node.get("disk_pct")), disk_th),
            ];
            for (metric, label, val, t) in checks {
                if val >= t {
                    let disks = arr(node.get("disks"));
                    let disk_text = if !disks.is_empty() {
                        format!(
                            "DISK {}",
                            disks
                                .iter()
                                .map(|d| format!(
                                    "{} {}%",
                                    to_js_string(d.get("mount")),
                                    number_to_string(round(to_number(d.get("pct"))))
                                ))
                                .collect::<Vec<_>>()
                                .join(" · ")
                        )
                    } else {
                        format!(
                            "DISK {}%",
                            number_to_string(round(to_number(node.get("disk_pct"))))
                        )
                    };
                    out.push(json!({
                        "fingerprint": format!("host_{metric}:{id}"),
                        "event_type": "server_resource_high",
                        "severity": if val >= 95.0 { "p0" } else if metric == "disk" { "p1" } else { "p2" },
                        "platform": "system",
                        "title": format!("主机{label}高水位 · {name}"),
                        "value": num(fixed_num(val, 1)),
                        "debounce_sec": 180,
                        "cooldown_sec": 3600,
                        "details": [format!(
                            "{label} {}%（阈值 {}%）· CPU {}% · MEM {}% · {disk_text}",
                            to_fixed(val, 1),
                            number_to_string(t),
                            number_to_string(round(to_number(node.get("cpu_pct")))),
                            number_to_string(round(to_number(node.get("mem_pct")))),
                        )],
                    }));
                }
            }
        }
    }
    let tz = tz_cfg.as_str();
    let expiry = snap
        .get("expiry")
        .filter(|v| truthy(Some(v)))
        .unwrap_or(&empty);
    let sub_warn = num_or(th.get("subscription_expiry_warn_days"), 7.0).max(1.0);
    if on("subscription_expiring") {
        for item in arr(expiry.get("subscriptions")) {
            let raw =
                nn(prop(Some(item), "expires_at_ms")).or_else(|| prop(Some(item), "expires_at"));
            let Some(exp) = parse_expiry_timestamp_ms(raw, tz) else {
                continue;
            };
            let w = describe_expiry_window(exp, now, tz, sub_warn);
            if w.remaining_ms > sub_warn * EXPIRY_DAY_MS {
                continue;
            }
            let plat = if truthy(item.get("platform")) {
                to_js_string(item.get("platform"))
            } else {
                "system".into()
            };
            let label = first_truthy_str(&[item.get("label"), item.get("id")])
                .unwrap_or_else(|| "账号".into());
            let sev = if w.is_expired || w.remaining_ms <= EXPIRY_URGENT_DAYS * EXPIRY_DAY_MS {
                "p1"
            } else {
                "p2"
            };
            let fp_id = first_truthy_str(&[item.get("id")]).unwrap_or_else(|| label.clone());
            out.push(json!({
                "fingerprint": format!("subscription_expiring:{plat}:{fp_id}{}", stage(w.is_expired)),
                "event_type": "subscription_expiring",
                "severity": sev,
                "platform": plat,
                "title": if w.is_expired { format!("账号订阅已到期 · {label}") } else { format!("账号订阅即将到期 · {label}") },
                "value": num(if w.is_expired { 0.0 } else { w.remaining_days }),
                "debounce_sec": 0,
                "cooldown_sec": 86400,
                "repeat_on_cooldown": false,
                "stale_expired": w.is_stale,
                "supports_recovery": false,
                "details": [format!("{} · {label} · {}", format_platform_display_label(Some(&json!(plat))), w.timing_text)],
            }));
        }
    }
    let key_warn = num_or(th.get("api_key_expiry_warn_days"), 7.0).max(1.0);
    if on("api_key_expiring") {
        for item in arr(expiry.get("api_keys")) {
            let raw =
                nn(prop(Some(item), "expires_at_ms")).or_else(|| prop(Some(item), "expires_at"));
            let Some(exp) = parse_expiry_timestamp_ms(raw, tz) else {
                continue;
            };
            let w = describe_expiry_window(exp, now, tz, key_warn);
            if w.remaining_ms > key_warn * EXPIRY_DAY_MS {
                continue;
            }
            // A key made for less than the warning period was never going to last.
            let short_lived = item
                .get("created_at_ms")
                .and_then(Value::as_f64)
                .is_some_and(|c| exp - c <= key_warn * EXPIRY_DAY_MS);
            if short_lived {
                continue;
            }
            let name =
                first_truthy_str(&[item.get("name"), item.get("key_prefix"), item.get("id")])
                    .unwrap_or_else(|| "API Key".into());
            let prefix_part =
                if truthy(item.get("key_prefix")) && to_js_string(item.get("key_prefix")) != name {
                    format!(" ({}…)", to_js_string(item.get("key_prefix")))
                } else {
                    String::new()
                };
            let sev = if w.is_expired || w.remaining_ms <= EXPIRY_URGENT_DAYS * EXPIRY_DAY_MS {
                "p1"
            } else {
                "p2"
            };
            let fp_id = first_truthy_str(&[item.get("id")]).unwrap_or_else(|| name.clone());
            out.push(json!({
                "fingerprint": format!("api_key_expiring:{fp_id}{}", stage(w.is_expired)),
                "event_type": "api_key_expiring",
                "severity": sev,
                "platform": "system",
                "title": if w.is_expired { format!("API Key 已到期 · {name}") } else { format!("API Key 即将到期 · {name}") },
                "value": num(if w.is_expired { 0.0 } else { w.remaining_days }),
                "debounce_sec": 0,
                "cooldown_sec": 86400,
                "repeat_on_cooldown": false,
                "stale_expired": w.is_stale,
                "supports_recovery": false,
                "details": [format!("密钥 {name}{prefix_part} · {}", w.timing_text)],
            }));
        }
    }
    let crag_warn = num_or(th.get("crag_license_expiry_warn_days"), 14.0).max(1.0);
    if on("crag_license_expiring") {
        for item in arr(expiry.get("crag_licenses")) {
            let raw =
                nn(prop(Some(item), "expires_at_ms")).or_else(|| prop(Some(item), "expires_at"));
            let Some(exp) = parse_expiry_timestamp_ms(raw, tz) else {
                continue;
            };
            let w = describe_expiry_window(exp, now, tz, crag_warn);
            if w.remaining_ms > crag_warn * EXPIRY_DAY_MS {
                continue;
            }
            let label =
                first_truthy_str(&[item.get("label"), item.get("license_id"), item.get("id")])
                    .unwrap_or_else(|| "CRAG".into());
            let ids: Vec<String> = arr(item.get("vm_ids"))
                .iter()
                .map(|x| to_js_string(Some(x)))
                .collect();
            let scope = if !ids.is_empty() {
                format!(
                    " · 影响槽位 {} 个（{}{}）",
                    ids.len(),
                    ids.iter().take(4).cloned().collect::<Vec<_>>().join(", "),
                    if ids.len() > 4 { "…" } else { "" }
                )
            } else {
                String::new()
            };
            let sev = if w.is_expired {
                "p0"
            } else if w.remaining_ms <= EXPIRY_URGENT_DAYS * EXPIRY_DAY_MS {
                "p1"
            } else {
                "p2"
            };
            let fp_id = first_truthy_str(&[item.get("license_id"), item.get("id")])
                .unwrap_or_else(|| label.clone());
            out.push(json!({
                "fingerprint": format!("crag_license_expiring:{fp_id}"),
                "event_type": "crag_license_expiring",
                "severity": sev,
                "platform": "anthropic",
                "title": if w.is_expired { format!("CRAG 授权已到期 · {label}") } else { format!("CRAG 授权即将到期 · {label}") },
                "value": num(if w.is_expired { 0.0 } else { w.remaining_days }),
                "debounce_sec": 0,
                "cooldown_sec": 86400,
                "repeat_on_cooldown": false,
                "supports_recovery": true,
                "details": [format!("CRAG 授权 {label}{scope} · {}", w.timing_text)],
            }));
        }
    }
    out
}

/// "About to expire" and "expired" are two states, each reported once.
fn stage(expired: bool) -> &'static str {
    if expired { ":expired" } else { "" }
}

fn error_label(code: &str) -> &str {
    match code {
        "pool_exhausted" => "没有可用账号",
        "node_busy" => "账号正忙",
        "upstream_5xx" => "上游服务错误",
        "upstream_stream_error" => "上游回复中途断开",
        "upstream_timeout" => "上游超时",
        _ => code,
    }
}

/// `${x}` of a JS value (undefined → "undefined").
pub fn js_s(v: Js<'_>) -> String {
    to_js_string(v)
}

static ACCOUNT_HASH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-f0-9]{64}$").expect("static regex"));
static SLOT_ALIAS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[\p{L}\p{N} _.-]{1,48}$").expect("static regex"));

/// errors.mjs `safeSlotAlias(value)`: a short display-safe slot label or `None`.
pub fn safe_slot_alias(v: Js<'_>) -> Option<String> {
    let label = match v {
        Some(Value::String(s)) => s.trim(),
        _ => return None,
    };
    if label.is_empty() || !SLOT_ALIAS_RE.is_match(label) {
        return None;
    }
    let lv = json!(label);
    let cut = vm2_core::errors::sanitize_error_summary(Some(&lv), Some(&json!(48)))?;
    (cut == label).then(|| label.to_owned())
}

/// snapshot.mjs `queryAccountOverloadBursts` SQL (PG; `$1` since ISO, `$2` until ISO, `$3` threshold).
/// Only confirmed Codex overloads carry this scope; the window is by completion time (a long
/// stream may have started before it). Node writes a hashed `account_id`; Rust tags the attempt and
/// keeps the raw id for diagnostics, so group by `overload_account` first, never the raw id.
pub const ACCOUNT_OVERLOAD_BURSTS_SQL: &str = "SELECT COALESCE(error_details_json::json->>'overload_account', account_id) AS account_id, \
     MIN(error_details_json::json->>'slot_label') AS label, MIN(vm_id) AS slot_id, \
     COUNT(DISTINCT vm_id)::bigint AS slots, COUNT(*)::bigint AS attempts, \
     COUNT(DISTINCT request_id)::bigint AS requests, MAX(completed_at) AS last_at \
     FROM request_attempts \
     WHERE error_scope = 'codex_upstream_overload' AND completed_at > $1 AND completed_at <= $2 \
     GROUP BY 1 HAVING COUNT(*) >= $3 \
     ORDER BY COUNT(*) DESC, 1";

/// `queryAccountOverloadBursts` row mapping: `{ ...row, slot_label: safeSlotAlias(label) ||
/// safeSlotAlias(slot_id) }` without `label` / `slot_id`.
pub fn reduce_account_overload_rows(rows: &[Value]) -> Vec<Value> {
    rows.iter()
        .map(|r| {
            let mut m = r.as_object().cloned().unwrap_or_default();
            let label = m.remove("label");
            let slot = m.remove("slot_id");
            let alias = safe_slot_alias(label.as_ref()).or_else(|| safe_slot_alias(slot.as_ref()));
            m.insert(
                "slot_label".into(),
                alias.map_or(Value::Null, Value::String),
            );
            Value::Object(m)
        })
        .collect()
}
