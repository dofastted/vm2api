//! Plan tier and schedule level of a Claude slot / Gemini environment.
//!
//! - `resolveClaudePlanTier` (scheduler-runtime.mjs:731) over `resolveAnthropicSessionTier`
//!   (pool/daily-session-gate.mjs:175) and `resolveSlotTier` (pool/slot-model-gate.mjs:115).
//! - `resolveCredentialScheduleLevel` (pool/credential-weight.mjs:88): [`crate::credential_weight`].
//! - `resolveGeminiNodeScheduleLevel` (:1029) and `resolveGeminiAutoResetAtMs` (:1004) with
//!   `buildGeminiModelGroupQuotas` (:886).

use crate::js::{Js, coalesce, is_nullish, or, path, prop, to_js_string, to_number, truthy};
use serde_json::{Map, Value, json};
use std::sync::LazyLock;
use vm2_core::jscompat_local::string::js_trim;
use vm2_core::jscompat_local::time::date_parse;
use vm2_sched_helpers::panel::slots::quota::infer_claude_tier;

fn lower_trim_or(v: Js<'_>) -> String {
    if truthy(v) {
        js_trim(&to_js_string(v)).to_lowercase()
    } else {
        String::new()
    }
}

fn re(src: &str) -> regex::Regex {
    regex::Regex::new(src).unwrap_or_else(|e| panic!("static regex {src}: {e}"))
}

static MAX20: LazyLock<regex::Regex> =
    LazyLock::new(|| re(r"(?i)(?:^|_)claude_max_20x(?:_|$)|(?:^|_)max_20x(?:_|$)|^20x$"));
static MAX5: LazyLock<regex::Regex> =
    LazyLock::new(|| re(r"(?i)(?:^|_)claude_max_5x(?:_|$)|(?:^|_)max_5x(?:_|$)|^5x$"));
static ENTERPRISE: LazyLock<regex::Regex> =
    LazyLock::new(|| re(r"(?i)(?:^|_)claude_enterprise(?:_|$)"));
static TEAM: LazyLock<regex::Regex> = LazyLock::new(|| re(r"(?i)(?:^|_)claude_team(?:_|$)"));

/// `normalizeSubscriptionType(v)` (oauth/oauth-identity.mjs:26).
fn normalize_subscription_type(v: Js<'_>) -> Option<String> {
    let k = lower_trim_or(v);
    matches!(k.as_str(), "free" | "pro" | "max" | "team" | "enterprise").then_some(k)
}

/// `resolveAnthropicSessionTier(vm)` (pool/daily-session-gate.mjs:175).
pub fn resolve_anthropic_session_tier(vm: &Value) -> &'static str {
    if !vm.is_object() {
        return "default";
    }
    let v = Some(vm);
    let rlt = if truthy(or(
        path(v, &["claude", "rate_limit_tier"]),
        prop(v, "rate_limit_tier"),
    )) {
        js_trim(&to_js_string(or(
            path(v, &["claude", "rate_limit_tier"]),
            prop(v, "rate_limit_tier"),
        )))
        .to_owned()
    } else {
        String::new()
    };
    if !rlt.is_empty() {
        if MAX20.is_match(&rlt) {
            return "max_20x";
        }
        if MAX5.is_match(&rlt) {
            return "max_5x";
        }
        if ENTERPRISE.is_match(&rlt) {
            return "enterprise";
        }
        if TEAM.is_match(&rlt) {
            return "team";
        }
    }
    let raw_sub = or(
        path(v, &["claude", "subscription_type"]),
        prop(v, "subscription_type"),
    );
    let sub = normalize_subscription_type(raw_sub).unwrap_or_else(|| lower_trim_or(raw_sub));
    match sub.as_str() {
        "enterprise" => return "enterprise",
        "team" => return "team",
        "pro" => return "pro",
        "max" => return "max_5x",
        "free" => return "default",
        _ => {}
    }
    if rlt.to_lowercase() == "default_claude_ai" {
        return "pro";
    }
    match lower_trim_or(or(
        path(v, &["claude", "account_tier"]),
        prop(v, "account_tier"),
    ))
    .as_str()
    {
        "max" => "max_5x",
        "pro" => "pro",
        _ => "default",
    }
}

fn profile_tier(r: &Value) -> Option<&'static str> {
    if r.get("account_tier_source").and_then(Value::as_str) != Some("profile") {
        return None;
    }
    match r.get("account_tier").and_then(Value::as_str) {
        Some("pro") => Some("pro"),
        Some("max") => Some("max"),
        _ => None,
    }
}

/// `undefined` stays absent; a present value (null included) is copied.
fn put(m: &mut Map<String, Value>, k: &str, v: Js<'_>) {
    if let Some(x) = v {
        m.insert(k.into(), x.clone());
    }
}

/// `resolveSlotTier(vm, account)` (pool/slot-model-gate.mjs:115, with its `quotaView` :86).
pub fn resolve_slot_tier(vm: &Value, account: Option<&Value>) -> &'static str {
    let v = Some(vm);
    let vm_plan = if truthy(path(v, &["claude", "account_tier"])) {
        vm.get("claude").unwrap_or(vm)
    } else {
        vm
    };
    if let Some(t) = profile_tier(vm_plan) {
        return t;
    }
    let empty = Value::Object(Map::new());
    let unified = match prop(account, "unified") {
        Some(u @ Value::Object(_)) => u,
        _ => &empty,
    };
    let u = Some(unified);
    // quotaView(vm, account)
    let fable = or(
        or(prop(u, "fable"), path(v, &["claude", "fable"])),
        prop(v, "fable"),
    )
    .filter(|f| truthy(Some(f)))
    .cloned()
    .unwrap_or_else(|| json!({}));
    let mut q = Map::new();
    q.insert("fable".into(), fable);
    put(
        &mut q,
        "utilization_7d_oi",
        coalesce(&[
            prop(u, "utilization_7d_oi"),
            path(u, &["7d_oi", "utilization"]),
            prop(v, "utilization_7d_oi"),
        ]),
    );
    put(
        &mut q,
        "reset_7d_oi",
        or(
            or(prop(u, "reset_7d_oi"), path(u, &["7d_oi", "reset"])),
            prop(v, "reset_7d_oi"),
        ),
    );
    put(
        &mut q,
        "status_7d_oi",
        or(
            or(prop(u, "status_7d_oi"), path(u, &["7d_oi", "status"])),
            prop(v, "status_7d_oi"),
        ),
    );
    put(&mut q, "7d_oi", prop(u, "7d_oi"));
    put(
        &mut q,
        "account_tier",
        or(
            or(
                prop(u, "account_tier"),
                path(v, &["claude", "account_tier"]),
            ),
            prop(v, "account_tier"),
        ),
    );
    let tier_source = if truthy(prop(u, "account_tier")) {
        prop(u, "account_tier_source")
    } else if truthy(path(v, &["claude", "account_tier"])) {
        path(v, &["claude", "account_tier_source"])
    } else {
        prop(v, "account_tier_source")
    };
    put(&mut q, "account_tier_source", tier_source);
    let rlt = or(
        or(
            path(v, &["claude", "rate_limit_tier"]),
            prop(v, "rate_limit_tier"),
        ),
        prop(u, "rate_limit_tier"),
    );
    q.insert(
        "rate_limit_tier".into(),
        if truthy(rlt) {
            rlt.cloned().unwrap_or(Value::Null)
        } else {
            Value::Null
        },
    );
    let uhf = coalesce(&[prop(u, "usage_has_fable"), prop(v, "usage_has_fable")]);
    q.insert(
        "usage_has_fable".into(),
        if is_nullish(uhf) {
            Value::Null
        } else {
            uhf.cloned().unwrap_or(Value::Null)
        },
    );
    let quota = Value::Object(q);
    if let Some(t) = profile_tier(&quota) {
        return t;
    }
    if lower_trim_or(or(
        path(v, &["claude", "account_tier"]),
        prop(v, "account_tier"),
    )) == "pro"
        || lower_trim_or(prop(u, "account_tier")) == "pro"
    {
        return "pro";
    }
    let mut probe = Map::new();
    probe.insert("has_token".into(), Value::Bool(true));
    for k in [
        "account_tier",
        "rate_limit_tier",
        "fable",
        "utilization_7d_oi",
        "reset_7d_oi",
        "status_7d_oi",
        "usage_has_fable",
    ] {
        if let Some(x) = quota.get(k) {
            probe.insert(k.into(), x.clone());
        }
    }
    infer_claude_tier(&Value::Object(probe), &quota)
}

/// `resolveClaudePlanTier(vm, acct)` (scheduler-runtime.mjs:731).
pub fn resolve_claude_plan_tier(vm: &Value, acct: Option<&Value>) -> &'static str {
    let session = match acct {
        Some(a) => {
            let mut merged = match vm {
                Value::Object(m) => m.clone(),
                _ => Map::new(),
            };
            let v = Some(vm);
            let au = prop(Some(a), "unified");
            let account_tier = or(
                or(
                    or(
                        path(v, &["claude", "account_tier"]),
                        prop(v, "account_tier"),
                    ),
                    prop(au, "account_tier"),
                ),
                prop(Some(a), "account_tier"),
            );
            let rate_limit_tier = or(
                or(
                    path(v, &["claude", "rate_limit_tier"]),
                    prop(v, "rate_limit_tier"),
                ),
                prop(au, "rate_limit_tier"),
            );
            set_or_undefined(&mut merged, "account_tier", account_tier);
            set_or_undefined(&mut merged, "rate_limit_tier", rate_limit_tier);
            resolve_anthropic_session_tier(&Value::Object(merged))
        }
        None => resolve_anthropic_session_tier(vm),
    };
    if session != "default" {
        return session;
    }
    match resolve_slot_tier(vm, acct) {
        "max" => "max_5x",
        "pro" => "pro",
        _ => "default",
    }
}

/// `{ ...vm, key: expr }` where `expr` may be `undefined` (the key then exists with undefined,
/// which every reader here treats like absent).
fn set_or_undefined(m: &mut Map<String, Value>, k: &str, v: Js<'_>) {
    match v {
        Some(x) => {
            m.insert(k.into(), x.clone());
        }
        None => {
            m.remove(k);
        }
    }
}

/// The Claude branch of the `buildConfigSnapshot` / `#computeAutoTierSignature` loop (v2.0.203,
/// scheduler-runtime.mjs:3253-3268 / :4608-4623) → `(level, auto)`:
/// `resolveCredentialScheduleLevel({ vm, ...(manualLevel !== undefined ? { manualLevel } : {}),
/// resetAt: resolveVmWeeklyResetAt({ vm, unified: acct?.unified || vm?.unified || {},
/// liveReset7dMs, now }), now, resetPriority })` with
/// `manualLevel = vm?.policy?.priority ?? vm?.schedule_level_manual`.
/// `live_reset_7d_ms` = `liveResetByKey.get(node_key)` (the engine's live `quota_reset_7d_at_ms`).
pub fn claude_schedule_level_at(
    vm: &Value,
    acct: Option<&Value>,
    live_reset_7d_ms: Option<f64>,
    now: f64,
    reset_priority: bool,
) -> (f64, bool) {
    let v = Some(vm);
    let manual = coalesce(&[
        path(v, &["policy", "priority"]),
        prop(v, "schedule_level_manual"),
    ]);
    let empty = Value::Object(Map::new());
    let unified = or(
        prop(acct, "unified").filter(|u| truthy(Some(u))),
        prop(v, "unified").filter(|u| truthy(Some(u))),
    )
    .unwrap_or(&empty);
    let reset_at =
        crate::credential_weight::resolve_vm_weekly_reset_at(vm, unified, live_reset_7d_ms, now);
    crate::credential_weight::resolve_credential_schedule_level(
        vm,
        manual,
        Some(unified),
        Some(&reset_at),
        now,
        reset_priority,
    )
}

/// Legacy entry point (kept for drift.rs): `unified` is the caller's
/// `acct.unified || vm.unified || (vm.reset_7d ? { '7d': { resets_at } } : {})`; resolved like
/// v2.0.203 without a live reset (`resolveVmWeeklyResetAt` reads `unified['7d'].resets_at` and
/// `vm.reset_7d` itself, so the synthetic `7d` window gives the same answer).
pub fn claude_schedule_level(
    vm: &Value,
    unified: &Value,
    now: f64,
    reset_priority: bool,
) -> (f64, bool) {
    let v = Some(vm);
    let manual = coalesce(&[
        path(v, &["policy", "priority"]),
        prop(v, "schedule_level_manual"),
    ]);
    let reset_at = crate::credential_weight::resolve_vm_weekly_reset_at(vm, unified, None, now);
    crate::credential_weight::resolve_credential_schedule_level(
        vm,
        manual,
        Some(unified),
        Some(&reset_at),
        now,
        reset_priority,
    )
}

// ------------------------------------------------------------------------------------- Gemini

static GROUP_WINDOW_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| re(r"^(gemini-argon-wtu|gemini|3p)-(5h|weekly)$"));
static MODELS_PREFIX: LazyLock<regex::Regex> = LazyLock::new(|| re(r"(?i)^models/"));
static OPENAI_SLUG: LazyLock<regex::Regex> = LazyLock::new(|| re(r"^(gpt-|o[1-9]|chatgpt|codex-)"));

/// `stripAntigravityPrefix(model)` (gemini/model-catalog.mjs:421).
fn strip_antigravity_prefix(s: &str) -> String {
    let t = js_trim(s);
    if t.is_empty() {
        return String::new();
    }
    if t.to_lowercase().starts_with("ag-") {
        t[3..].to_owned()
    } else {
        t.to_owned()
    }
}

/// `quotaGroupForModel(rawId)` (gemini/model-catalog.mjs:472) without a provider hint.
fn quota_group_for_model(raw: &str) -> &'static str {
    let base = strip_antigravity_prefix(raw).to_lowercase();
    let lower = js_trim(&base).to_lowercase();
    let provider = if lower.starts_with("claude-") {
        "anthropic"
    } else if OPENAI_SLUG.is_match(&lower) {
        "openai"
    } else {
        "google"
    };
    if provider != "google" {
        return "3p";
    }
    if base.contains("argon") {
        "gemini-argon-wtu"
    } else {
        "gemini"
    }
}

#[derive(Clone, Debug)]
struct QuotaEntry {
    frac: f64,
    reset: Option<f64>,
    exhausted: bool,
}

/// Ordered map (insertion order, like a JS object with non-index keys).
#[derive(Default)]
struct Entries(Vec<(String, QuotaEntry)>);

impl Entries {
    fn get(&self, k: &str) -> Option<&QuotaEntry> {
        self.0.iter().find(|(key, _)| key == k).map(|(_, e)| e)
    }
    fn set(&mut self, k: &str, e: QuotaEntry) {
        if let Some(slot) = self.0.iter_mut().find(|(key, _)| key == k) {
            slot.1 = e;
        } else {
            self.0.push((k.to_owned(), e));
        }
    }
}

fn merge_entry(
    target: &mut Entries,
    key: &str,
    frac: f64,
    reset: Option<f64>,
    exhausted_flag: Option<bool>,
) {
    if key.is_empty() {
        return;
    }
    let is_exhausted = exhausted_flag.unwrap_or(frac == 0.0);
    let Some(prev) = target.get(key).cloned() else {
        target.set(
            key,
            QuotaEntry {
                frac,
                reset,
                exhausted: is_exhausted,
            },
        );
        return;
    };
    let next_exhausted = prev.exhausted || is_exhausted;
    let next_frac = prev.frac.min(frac);
    let mut next_reset = prev.reset;
    if next_exhausted {
        if is_exhausted && reset.is_some() {
            next_reset = match (prev.exhausted, prev.reset, reset) {
                (true, Some(p), Some(r)) => Some(p.max(r)),
                _ => reset,
            };
        } else if !prev.exhausted && is_exhausted {
            next_reset = reset;
        }
    } else if let Some(r) = reset {
        next_reset = Some(next_reset.map_or(r, |p| p.min(r)));
    }
    target.set(
        key,
        QuotaEntry {
            frac: next_frac,
            reset: next_reset,
            exhausted: next_exhausted,
        },
    );
}

/// `Date.parse(s)` for a non-empty string, else `Number(v)`; positive finite floored or `None`.
fn reset_of(raw: Js<'_>) -> Option<f64> {
    let parsed = match raw {
        Some(Value::String(s)) if !s.is_empty() => date_parse(s).unwrap_or(f64::NAN),
        other => to_number(other),
    };
    (parsed.is_finite() && parsed > 0.0).then(|| parsed.floor())
}

fn merge_window(
    target: &mut Entries,
    expired: &mut Vec<String>,
    key: &str,
    frac: Js<'_>,
    reset_raw: Js<'_>,
    now: f64,
) {
    if key.is_empty() {
        return;
    }
    let Some(f) = frac
        .and_then(Value::as_f64)
        .filter(|f| f.is_finite() && (0.0..=1.0).contains(f))
    else {
        return;
    };
    let reset = reset_of(reset_raw);
    if let Some(r) = reset {
        if r <= now {
            if !expired.iter().any(|k| k == key) {
                expired.push(key.to_owned());
            }
            return;
        }
    }
    merge_entry(target, key, f, reset, None);
}

fn model_key_of(raw: &str) -> String {
    let stripped = MODELS_PREFIX.replace(raw, "");
    js_trim(&strip_antigravity_prefix(&stripped)).to_lowercase()
}

fn is_aux_tab_quota_model(model: &str) -> bool {
    let trimmed = js_trim(model);
    trimmed.len() >= 4 && trimmed[..4].eq_ignore_ascii_case("tab_")
}

/// `buildGeminiModelGroupQuotas(account, now, { models })` (scheduler-runtime.mjs:954): per-group
/// and per-model quota telemetry entries (`remaining_fraction`, optional `reset_at_ms`, `exhausted`)
/// plus explicit recovery entries `{ remaining_fraction: 1, exhausted: false }` for expired windows.
pub fn build_gemini_model_group_quotas(
    account: Js<'_>,
    models: Js<'_>,
    now: f64,
) -> Map<String, Value> {
    let mut map = Map::new();
    let Some(Value::Object(_)) = account else {
        return map;
    };
    let mut expired: Vec<String> = Vec::new();
    let mut groups = Entries::default();
    if let Some(Value::Array(list)) = prop(account, "quota_groups") {
        for group in list {
            if !group.is_object() {
                continue;
            }
            let windows: Vec<&Value> = match group.get("windows") {
                Some(Value::Array(w)) => w.iter().collect(),
                _ => vec![group],
            };
            for win in windows {
                if !win.is_object() {
                    continue;
                }
                let id = to_js_string_or_empty(win.get("id"));
                let Some(c) = GROUP_WINDOW_RE.captures(&id) else {
                    continue;
                };
                let key = c.get(1).map(|m| m.as_str()).unwrap_or_default().to_owned();
                merge_window(
                    &mut groups,
                    &mut expired,
                    &key,
                    win.get("remaining_fraction"),
                    win.get("reset_at"),
                    now,
                );
            }
        }
    }
    if let Some(g) = groups.get("gemini").cloned() {
        merge_entry(
            &mut groups,
            "gemini-argon-wtu",
            g.frac,
            g.reset,
            Some(g.exhausted),
        );
    }
    let mut out = Entries::default();
    for (k, v) in &groups.0 {
        out.set(k, v.clone());
    }
    let mut per_model: Vec<String> = Vec::new();
    if let Some(Value::Array(list)) = prop(account, "quotas") {
        for q in list {
            let Some(model) = q.get("model").and_then(Value::as_str) else {
                continue;
            };
            if is_aux_tab_quota_model(model) {
                continue;
            }
            let key = model_key_of(model);
            if key.is_empty() {
                continue;
            }
            if !per_model.contains(&key) {
                per_model.push(key.clone());
            }
            merge_window(
                &mut out,
                &mut expired,
                &key,
                q.get("remaining_fraction"),
                q.get("reset_at"),
                now,
            );
        }
    }
    if let Some(Value::Array(list)) = models {
        for m in list {
            let raw = match m {
                Value::String(s) => s.clone(),
                other => to_js_string(coalesce(&[
                    prop(Some(other), "id"),
                    prop(Some(other), "name"),
                ]))
                .replace("undefined", ""),
            };
            let key = model_key_of(&raw);
            if !key.is_empty() && !per_model.contains(&key) {
                per_model.push(key);
            }
        }
    }
    for key in &per_model {
        let grp = quota_group_for_model(key);
        if let Some(g) = groups.get(grp).cloned() {
            merge_entry(&mut out, key, g.frac, g.reset, Some(g.exhausted));
        }
    }
    for (k, e) in out.0 {
        let mut entry = Map::new();
        entry.insert("remaining_fraction".into(), crate::js::n(e.frac));
        if let Some(r) = e.reset {
            entry.insert("reset_at_ms".into(), crate::js::n(r));
        }
        entry.insert("exhausted".into(), Value::Bool(e.exhausted));
        map.insert(k, Value::Object(entry));
    }
    for k in expired {
        if !map.contains_key(&k) {
            map.insert(k, json!({ "remaining_fraction": 1, "exhausted": false }));
        }
    }
    map
}

/// The reset times of `buildGeminiModelGroupQuotas(account, now, { models })` (:886): the only part
/// of the map the builder reads (`resolveGeminiAutoResetAtMs`).
fn gemini_quota_resets(account: Js<'_>, models: Js<'_>, now: f64) -> Vec<f64> {
    build_gemini_model_group_quotas(account, models, now)
        .values()
        .filter_map(|e| e.get("reset_at_ms").and_then(Value::as_f64))
        .collect()
}

static DEDICATED_QUOTA_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    re(
        r"(?i)(?:^|[^a-z0-9])(?:3p|third[ _-]party|anthropic|openai|claude|gpt|argon)(?:[^a-z0-9]|$)",
    )
});
static GEMINI_MODEL_RE: LazyLock<regex::Regex> = LazyLock::new(|| re(r"(?i)^gemini-"));

const LONG_HORIZON_WINDOW_MS: f64 = 6.0 * 60.0 * 60.0 * 1000.0;

fn parse_quota_reset_ms(raw: Js<'_>) -> Option<f64> {
    let s = raw.and_then(Value::as_str)?;
    if js_trim(s).is_empty() {
        return None;
    }
    date_parse(s).filter(|ms| ms.is_finite() && *ms > 0.0)
}

fn normalize_window_period(win: &Value) -> Option<&'static str> {
    let raw = lower_trim_or(or(win.get("period"), win.get("window")));
    match raw.as_str() {
        "5h" | "5hr" | "300m" => return Some("5h"),
        "weekly" | "week" | "7d" | "1w" | "168h" => return Some("weekly"),
        _ => {}
    }
    let id = lower_trim_or(win.get("id"));
    if id.ends_with("-5h") || id.ends_with("_5h") {
        Some("5h")
    } else if id.ends_with("-weekly")
        || id.ends_with("_weekly")
        || id.ends_with("-7d")
        || id.ends_with("_7d")
    {
        Some("weekly")
    } else {
        None
    }
}

fn is_shared_gemini_window(id: &str, group_name: &str, period: &str) -> bool {
    if id == format!("gemini-{period}") {
        return true;
    }
    !DEDICATED_QUOTA_RE.is_match(group_name) && !DEDICATED_QUOTA_RE.is_match(id)
}

/// `geminiSharedQuotaUtilPcts(account, now)` (scheduler-runtime.mjs:1999): shared Gemini 5h / 7d
/// utilization percentages (`0..=100`), never folding dedicated `3p-*` or Argon buckets.
pub fn gemini_shared_quota_util_pcts(account: Js<'_>, now: f64) -> (Option<f64>, Option<f64>) {
    let Some(Value::Object(_)) = account else {
        return (None, None);
    };
    struct WinItem {
        id: String,
        group_name: String,
        period: &'static str,
        frac: f64,
        has_reset: bool,
    }
    let raw_groups = match prop(account, "quota_groups") {
        Some(Value::Array(a)) => a.as_slice(),
        _ => &[],
    };
    let mut current: Vec<WinItem> = Vec::new();
    let mut has_shared_group_windows = false;
    for group in raw_groups {
        if !group.is_object() {
            continue;
        }
        let (group_name, windows): (String, Vec<&Value>) = match group.get("windows") {
            Some(Value::Array(ws)) => (
                group
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                ws.iter().collect(),
            ),
            _ if group
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty()) =>
            {
                (
                    group
                        .get("group")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    vec![group],
                )
            }
            _ => continue,
        };
        for win in windows {
            if !win.is_object() {
                continue;
            }
            let Some(period) = normalize_window_period(win) else {
                continue;
            };
            let id = win
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if is_shared_gemini_window(&id, &group_name, period) {
                has_shared_group_windows = true;
            }
            let Some(frac) = win
                .get("remaining_fraction")
                .and_then(Value::as_f64)
                .filter(|f| f.is_finite() && (0.0..=1.0).contains(f))
            else {
                continue;
            };
            let reset_ms = parse_quota_reset_ms(win.get("reset_at"));
            if reset_ms.is_some_and(|ms| ms <= now) {
                continue;
            }
            current.push(WinItem {
                id,
                group_name: group_name.clone(),
                period,
                frac,
                has_reset: reset_ms.is_some(),
            });
        }
    }
    let pick_shared = |period: &str| -> Option<f64> {
        let entries: Vec<&WinItem> = current
            .iter()
            .filter(|e| e.period == period && is_shared_gemini_window(&e.id, &e.group_name, period))
            .collect();
        if entries.is_empty() {
            return None;
        }
        let target_id = format!("gemini-{period}");
        if let Some(pref) = entries.iter().find(|e| e.id == target_id) {
            return Some(pref.frac);
        }
        let mut tightest: Option<&WinItem> = None;
        for entry in entries {
            let better = match tightest {
                None => true,
                Some(t) => {
                    entry.frac < t.frac || (entry.frac == t.frac && !t.has_reset && entry.has_reset)
                }
            };
            if better {
                tightest = Some(entry);
            }
        }
        tightest.map(|e| e.frac)
    };
    let mut five_h = pick_shared("5h");
    let mut weekly = pick_shared("weekly");
    if five_h.is_none() || weekly.is_none() {
        let mut catalog_group: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        if let Some(Value::Array(cat)) = prop(account, "model_catalog") {
            for item in cat {
                if let (Some(id), Some(grp)) = (
                    item.get("id").and_then(Value::as_str),
                    item.get("quota_group").and_then(Value::as_str),
                ) {
                    catalog_group.insert(id.to_owned(), grp.to_owned());
                }
            }
        }
        let mut shared_quotas: Vec<(f64, Option<f64>)> = Vec::new();
        if let Some(Value::Array(qs)) = prop(account, "quotas") {
            for q in qs {
                let Some(frac) = q
                    .get("remaining_fraction")
                    .and_then(Value::as_f64)
                    .filter(|f| f.is_finite() && (0.0..=1.0).contains(f))
                else {
                    continue;
                };
                let reset_ms = parse_quota_reset_ms(q.get("reset_at"));
                if reset_ms.is_some_and(|ms| ms <= now) {
                    continue;
                }
                let model = q.get("model").and_then(Value::as_str).unwrap_or_default();
                if is_aux_tab_quota_model(model) {
                    continue;
                }
                let keep = if raw_groups.is_empty() {
                    true
                } else if !has_shared_group_windows {
                    false
                } else if let Some(grp) = catalog_group.get(model) {
                    grp == "gemini"
                } else {
                    GEMINI_MODEL_RE.is_match(model) && !DEDICATED_QUOTA_RE.is_match(model)
                };
                if keep {
                    shared_quotas.push((frac, reset_ms));
                }
            }
        }
        let pick_tightest = |items: &[(f64, Option<f64>)]| -> Option<f64> {
            let mut best: Option<(f64, bool)> = None;
            for &(frac, reset_ms) in items {
                let has_r = reset_ms.is_some();
                let better = match best {
                    None => true,
                    Some((bf, br)) => frac < bf || (frac == bf && !br && has_r),
                };
                if better {
                    best = Some((frac, has_r));
                }
            }
            best.map(|(f, _)| f)
        };
        if five_h.is_none() {
            five_h = pick_tightest(&shared_quotas);
        }
        if weekly.is_none() {
            let long_horizon: Vec<(f64, Option<f64>)> = shared_quotas
                .into_iter()
                .filter(|(_, r)| r.is_some_and(|ms| ms - now > LONG_HORIZON_WINDOW_MS))
                .collect();
            weekly = pick_tightest(&long_horizon);
        }
    }
    let to_used_pct = |frac: Option<f64>| -> Option<f64> {
        let f = frac.filter(|x| x.is_finite() && (0.0..=1.0).contains(x))?;
        Some(vm2_core::jscompat_local::math_round((1.0 - f) * 100.0).clamp(0.0, 100.0))
    };
    let mut u5 = to_used_pct(five_h);
    let u7 = to_used_pct(weekly);
    if u5.is_none() && u7.is_none() {
        if let Some(frac) = path(account, &["quota", "remaining_fraction"]).and_then(Value::as_f64)
        {
            let reset_ms = parse_quota_reset_ms(path(account, &["quota", "reset_at"]));
            if reset_ms.is_none_or(|ms| ms > now) {
                u5 = to_used_pct(Some(frac));
            }
        }
    }
    (u5, u7)
}

fn to_js_string_or_empty(v: Js<'_>) -> String {
    if is_nullish(v) {
        String::new()
    } else {
        to_js_string(v)
    }
}

/// `resolveGeminiAutoResetAtMs(env, now)` (:1004).
///
/// Prefers weekly / long-horizon (> 6h) future resets so automatic weight allocation (`P1–P7`)
/// differentiates Gemini accounts by their weekly reset countdown instead of collapsing every
/// account with a 5h window onto P7. Falls back to the earliest future quota reset when only
/// single-window / short-horizon resets are present.
pub fn resolve_gemini_auto_reset_at_ms(env: Js<'_>, now: f64) -> Option<f64> {
    let Some(Value::Object(_)) = env else {
        return None;
    };
    let ms_of = |raw: Js<'_>| match raw {
        Some(Value::String(s)) if !s.is_empty() => date_parse(s).unwrap_or(f64::NAN),
        other => to_number(other),
    };
    let push_min = |slot: &mut Option<f64>, ms: f64| {
        if ms.is_finite() && ms > now {
            let f = ms.floor();
            *slot = Some(slot.map_or(f, |e: f64| e.min(f)));
        }
    };

    // 1. Explicit weekly reset field or weekly quota windows.
    // 2. Long-horizon (> 6h) resets inside `quota_groups` (when period/id omits "weekly") or `quotas`.
    let mut weekly_shared: Option<f64> = None;
    let mut weekly_any: Option<f64> = None;
    let mut long_shared: Option<f64> = None;
    let mut long_any: Option<f64> = None;
    push_min(&mut weekly_shared, ms_of(prop(env, "reset_7d")));
    let account = prop(env, "account");
    push_min(&mut weekly_shared, ms_of(prop(account, "reset_7d")));
    if let Some(Value::Array(groups)) = prop(account, "quota_groups") {
        for group in groups {
            if !group.is_object() {
                continue;
            }
            let (group_name, windows): (String, Vec<&Value>) = match group.get("windows") {
                Some(Value::Array(ws)) => (
                    group
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    ws.iter().collect(),
                ),
                _ if group
                    .get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty()) =>
                {
                    (
                        group
                            .get("group")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        vec![group],
                    )
                }
                _ => continue,
            };
            for win in windows {
                if !win.is_object() {
                    continue;
                }
                let period = normalize_window_period(win);
                let ms = ms_of(win.get("reset_at"));
                if !ms.is_finite() || ms <= now {
                    continue;
                }
                let id = win.get("id").and_then(Value::as_str).unwrap_or_default();
                if period == Some("weekly") {
                    if is_shared_gemini_window(id, &group_name, "weekly") {
                        push_min(&mut weekly_shared, ms);
                    } else {
                        push_min(&mut weekly_any, ms);
                    }
                } else if period != Some("5h") && ms - now > LONG_HORIZON_WINDOW_MS {
                    if !DEDICATED_QUOTA_RE.is_match(&group_name) && !DEDICATED_QUOTA_RE.is_match(id)
                    {
                        push_min(&mut long_shared, ms);
                    } else {
                        push_min(&mut long_any, ms);
                    }
                }
            }
        }
    }
    if let Some(ms) = weekly_shared.or(weekly_any) {
        return Some(ms);
    }

    // 2. Long-horizon (> 6h) per-model quota resets when structured `quota_groups` lacks weekly.
    if let Some(Value::Array(qs)) = prop(account, "quotas") {
        for q in qs {
            let model = q.get("model").and_then(Value::as_str).unwrap_or_default();
            if is_aux_tab_quota_model(model) {
                continue;
            }
            let ms = ms_of(q.get("reset_at"));
            if !ms.is_finite() || ms - now <= LONG_HORIZON_WINDOW_MS {
                continue;
            }
            if GEMINI_MODEL_RE.is_match(model) && !DEDICATED_QUOTA_RE.is_match(model) {
                push_min(&mut long_shared, ms);
            } else {
                push_min(&mut long_any, ms);
            }
        }
    }
    if let Some(ms) = long_shared.or(long_any) {
        return Some(ms);
    }

    // 3. Fallback: earliest future reset across all quota entries and legacy single-reset fields.
    let mut earliest: Option<f64> = None;
    let models = prop(env, "models").filter(|m| truthy(Some(m)));
    let empty = json!([]);
    for r in gemini_quota_resets(account, models.or(Some(&empty)), now) {
        push_min(&mut earliest, r);
    }
    push_min(
        &mut earliest,
        ms_of(path(env, &["account", "quota", "reset_at"])),
    );
    push_min(&mut earliest, ms_of(prop(env, "quota_reset_at")));
    push_min(&mut earliest, ms_of(prop(env, "reset_at")));
    earliest
}

/// `resolveGeminiNodeScheduleLevel({ env, pref, now, resetPriority })` (:1029) → `(level, auto)`.
pub fn gemini_schedule_level(
    env: Js<'_>,
    pref: Js<'_>,
    now: f64,
    reset_priority: bool,
) -> (f64, bool) {
    gemini_schedule_level_at(env, pref, None, now, reset_priority)
}

/// [`gemini_schedule_level`] with optional engine-live `quota_reset_7d_at_ms` fallback.
pub fn gemini_schedule_level_at(
    env: Js<'_>,
    pref: Js<'_>,
    live_reset_7d_ms: Option<f64>,
    now: f64,
    reset_priority: bool,
) -> (f64, bool) {
    let pref_mode = prop(pref, "schedule_level_mode").and_then(Value::as_str);
    let pref_manual = if pref_mode == Some("auto") {
        None
    } else {
        prop(pref, "schedule_level").filter(|v| !is_nullish(Some(*v)))
    };
    let manual = if let Some(lvl) = pref_manual {
        Some(lvl)
    } else if pref_mode == Some("auto") {
        None
    } else {
        let mode = prop(env, "schedule_level_mode");
        let level = prop(env, "schedule_level");
        if (mode.and_then(Value::as_str) == Some("manual") && !is_nullish(level))
            || (is_nullish(mode) && !is_nullish(level))
        {
            level
        } else {
            None
        }
    };
    let (level, mode) = vm2_sched_helpers::panel::slots::quota::resolve_credential_schedule_level(
        manual, None, false, now,
    );
    if mode == "manual" {
        return (level, false);
    }
    // automaticScheduleLevel(resetAt, now, { resetPriority })
    if !reset_priority {
        return (1.0, true);
    }
    let reset_at = resolve_gemini_auto_reset_at_ms(env, now)
        .or_else(|| live_reset_7d_ms.filter(|r| r.is_finite() && *r > now));
    match reset_at {
        Some(r) if r > now => {
            let full_days = ((r - now) / 86_400_000.0).floor();
            ((7.0 - full_days).clamp(1.0, 7.0), true)
        }
        _ => (1.0, true),
    }
}

#[cfg(test)]
mod tab_quota_exclusion_tests {
    use super::*;

    #[test]
    fn aux_tab_quotas_are_excluded_from_model_group_quotas_shared_pct_and_auto_reset() {
        let now = 1_800_000_000_000.0;
        let future_7d =
            vm2_core::jscompat_local::time::iso_millis(now + 4.0 * 86_400_000.0).unwrap();
        let ws_account = json!({
            "state": "ok",
            "plan": "Gemini Teams Premium",
            "plan_id": "ws-gemini-teams-premium-tier",
            "quota_groups": [],
            "quotas": [
                { "model": "tab_flash_lite_preview", "remaining_fraction": 0.0, "reset_at": future_7d },
                { "model": "tab_jump_flash_lite_preview", "remaining_fraction": 1.0, "reset_at": null }
            ]
        });
        let models = json!(["gemini-4-neon", "gemini-4-hydrogen"]);

        // Exhausted tab_* model must NEVER populate model_group_quotas (would falsely trigger QuotaGateReached).
        let mgq = build_gemini_model_group_quotas(Some(&ws_account), Some(&models), now);
        assert!(
            mgq.is_empty(),
            "expected empty model_group_quotas, got {mgq:?}"
        );

        // tab_* models must NOT synthesize shared 5h/7d utilization percentages.
        assert_eq!(
            gemini_shared_quota_util_pcts(Some(&ws_account), now),
            (None, None)
        );

        // tab_* models must NOT synthesize auto-tier reset timestamps.
        let env = json!({ "account": ws_account, "models": models });
        assert_eq!(resolve_gemini_auto_reset_at_ms(Some(&env), now), None);
    }
}
