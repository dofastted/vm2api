//! Pure (0 IO) Gemini quota admission and panel summary (`summarizeGeminiQuota`),
//! ported from `legacy/node/src/lib/gemini/quota-admission.mjs`.

use std::collections::HashSet;

use serde_json::{Map, Value};

use super::catalog::{
    ResolveOpts, Resolved, classify_antigravity_model, index_account_model_catalog,
    index_candidates,
};
use super::js;
use super::jsre::LazyJsRegex;
use super::model_ids::{
    effort_from_thinking_budget, is_antigravity_claude_base, is_disabled_effort_token,
    normalize_gemini_effort_token, quota_group_for_model, strip_antigravity_prefix,
};
use super::policy::canonicalize_antigravity_claude_slug;
use crate::js_re;

const DEFAULT_STALE_AFTER_MS: i64 = 3_600_000;
const LONG_HORIZON_WINDOW_MS: i64 = 6 * 60 * 60 * 1000;

static MODELS_PREFIX_RE: LazyJsRegex = js_re!(r"^models\/", "i");
static PAREN_EFFORT_RE: LazyJsRegex = js_re!(r"\(([^()]+)\)$", "");
static EFFORT_SUFFIX_RE: LazyJsRegex = js_re!(
    r"-(minimal|low|medium|high|xhigh|extra-high|extra_high|max|ultra)$",
    "i"
);
static DIGITS_RE: LazyJsRegex = js_re!(r"^\d+$", "");
static DEDICATED_QUOTA_RE: LazyJsRegex = js_re!(
    r"(?:^|[^a-z0-9])(?:3p|third[ _-]party|anthropic|openai|claude|gpt|argon)(?:[^a-z0-9]|$)",
    "i"
);
static GROUP_WINDOW_ID_RE: LazyJsRegex = js_re!(r"^(gemini-argon-wtu|gemini|3p)-(5h|weekly)$", "");
static UNPROBEABLE_PLAN_ID_RE: LazyJsRegex = js_re!(
    r"(?:^|[-_])(?:ws|workspace|teams?|business|enterprise)(?:[-_]|$)",
    "i"
);
static UNPROBEABLE_PLAN_NAME_RE: LazyJsRegex = js_re!(
    r"(?:^|[^a-z0-9])(?:workspace|teams?|business|enterprise)(?:[^a-z0-9]|$)",
    "i"
);

/// True for IDE autocomplete models (`tab_*`) that are not chat/inference models and must not
/// stand in for shared Gemini 5h/weekly quotas or mask unprobeable Business/Workspace plans.
pub fn is_aux_tab_quota_model(model: &str) -> bool {
    let trimmed = js::trim(model);
    trimmed
        .as_bytes()
        .get(..4)
        .is_some_and(|b| b.eq_ignore_ascii_case(b"tab_"))
}

/// True when a Gemini OAuth account belongs to a plan without proactive quota buckets
/// (e.g. Workspace / Business / Teams plans such as `ws-gemini-teams-premium-tier`, or an
/// account whose `agy /usage` probe succeeded with only empty `usage_groups[].buckets: []`)
/// and currently carries no probeable chat quota windows.
///
/// Quota availability for these accounts is reactive-only: determined by actual upstream
/// responses (such as HTTP 429) rather than proactive bucket probing.
pub fn is_gemini_quota_unprobeable(account: Option<&Value>) -> bool {
    let Some(obj) = account.and_then(Value::as_object) else {
        return false;
    };
    let has_group_windows = iter_quota_group_windows(obj.get("quota_groups"))
        .into_iter()
        .any(|w| {
            normalize_window_period(&w).is_some()
                && is_valid_fraction(w.remaining_fraction.as_ref()).is_some()
        });
    if has_group_windows {
        return false;
    }
    let has_chat_model_quotas = obj
        .get("quotas")
        .and_then(Value::as_array)
        .is_some_and(|list| {
            list.iter().any(|q| {
                let Some(model) = q.get("model").and_then(Value::as_str) else {
                    return false;
                };
                !is_aux_tab_quota_model(model)
                    && is_valid_fraction(q.get("remaining_fraction")).is_some()
            })
        });
    if has_chat_model_quotas {
        return false;
    }
    if let Some(plan_id) = obj.get("plan_id").and_then(Value::as_str).map(js::trim)
        && !plan_id.is_empty()
        && UNPROBEABLE_PLAN_ID_RE.test(plan_id)
    {
        return true;
    }
    if let Some(plan) = obj.get("plan").and_then(Value::as_str).map(js::trim)
        && !plan.is_empty()
        && UNPROBEABLE_PLAN_NAME_RE.test(plan)
    {
        return true;
    }
    if obj.get("usage_source").and_then(Value::as_str) == Some("agy_usage")
        && let Some(usage_groups) = obj.get("usage_groups").and_then(Value::as_array)
        && !usage_groups.is_empty()
        && usage_groups.iter().all(|g| {
            g.get("buckets")
                .and_then(Value::as_array)
                .is_some_and(Vec::is_empty)
        })
    {
        return true;
    }
    false
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AntigravityModelSpec {
    pub raw: String,
    pub cleaned: String,
    pub base: String,
    pub implied_effort: String,
    pub had_decorations: bool,
}

fn strip_ci_suffix<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    let cut = s.len().checked_sub(suffix.len())?;
    if s.is_char_boundary(cut) && s[cut..].eq_ignore_ascii_case(suffix) {
        Some(&s[..cut])
    } else {
        None
    }
}

fn normalize_tier_token(raw: &str) -> String {
    let s = js::trim(raw).to_lowercase();
    let s = s.strip_prefix("thinking_level_").unwrap_or(&s);
    if s.is_empty() || is_disabled_effort_token(s) || s == "auto" || s == "adaptive" {
        return String::new();
    }
    let named = normalize_gemini_effort_token(s);
    if !named.is_empty() {
        return named.to_owned();
    }
    if DIGITS_RE.test(s) {
        let mapped = effort_from_thinking_budget(s.parse().unwrap_or(f64::NAN));
        if mapped != "none" {
            return mapped.to_owned();
        }
    }
    String::new()
}

/// `parseAntigravityModelSpec(rawId)` (`model-catalog.mjs:362`).
pub fn parse_antigravity_model_spec(raw_id: &str) -> AntigravityModelSpec {
    let raw = js::trim(raw_id).to_owned();
    if raw.is_empty() {
        return AntigravityModelSpec {
            raw: String::new(),
            cleaned: String::new(),
            base: String::new(),
            implied_effort: String::new(),
            had_decorations: false,
        };
    }
    let mut had_decorations = false;
    let mut work = raw.clone();
    if work.contains('/')
        && let Some(tail) = work.split('/').rfind(|p| !p.is_empty())
        && tail != work
    {
        work = tail.to_owned();
        had_decorations = true;
    }
    if let Some(cut) = strip_ci_suffix(&work, "[1m]") {
        work = cut.to_owned();
        had_decorations = true;
    }
    work = canonicalize_antigravity_claude_slug(&work);
    let mut paren_effort = String::new();
    if let Some(pm) = PAREN_EFFORT_RE.exec(&work) {
        paren_effort = normalize_tier_token(pm.group(1).unwrap_or(""));
        work.truncate(pm.start);
        had_decorations = true;
    }
    if work.len() > "-latest".len()
        && let Some(cut) = strip_ci_suffix(&work, "-latest")
    {
        work = cut.to_owned();
        had_decorations = true;
    }
    if work.len() > "-thinking".len()
        && let Some(cut) = strip_ci_suffix(&work, "-thinking")
    {
        work = cut.to_owned();
        had_decorations = true;
    }
    let cleaned = work;
    let mut base = cleaned.clone();
    let mut suffix_effort = String::new();
    if let Some(sm) = EFFORT_SUFFIX_RE.exec(&cleaned)
        && sm.start > 0
    {
        base = cleaned[..sm.start].to_owned();
        suffix_effort = normalize_tier_token(sm.group(1).unwrap_or(""));
        if base.len() > "-thinking".len()
            && let Some(cut) = strip_ci_suffix(&base, "-thinking")
        {
            base = cut.to_owned();
            had_decorations = true;
        }
    }
    if is_antigravity_claude_base(&base)
        && base.len() > "-thinking".len()
        && let Some(cut) = strip_ci_suffix(&base, "-thinking")
    {
        base = cut.to_owned();
        had_decorations = true;
    }
    AntigravityModelSpec {
        raw,
        cleaned,
        base,
        implied_effort: if !paren_effort.is_empty() {
            paren_effort
        } else {
            suffix_effort
        },
        had_decorations,
    }
}

fn model_spec(id: &str) -> AntigravityModelSpec {
    let without_models = MODELS_PREFIX_RE.replace_first(id, "");
    let stripped = strip_antigravity_prefix(&without_models).to_lowercase();
    let mut spec = parse_antigravity_model_spec(&stripped);
    if spec.base == "gemini-4-helium" {
        spec.base = "gemini-helium".to_owned();
    }
    spec
}

fn parse_reset_ms(reset_at: Option<&Value>) -> Option<i64> {
    let s = reset_at.and_then(Value::as_str)?;
    if js::trim(s).is_empty() {
        return None;
    }
    let ms = vm2_core::jscompat_local::time::date_parse(s)?;
    // Protobuf zero timestamps (e.g. `1970-01-01T00:00:00Z`) mean "window not started / no reset".
    (ms.is_finite() && ms > 0.0).then_some(ms as i64)
}

fn is_valid_fraction(value: Option<&Value>) -> Option<f64> {
    let f = value.and_then(Value::as_f64)?;
    (f.is_finite() && (0.0..=1.0).contains(&f)).then_some(f)
}

fn truthy_value(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && f.is_finite()),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

#[derive(Clone, Debug)]
struct QuotaWindow {
    has_model: bool,
    id: Option<String>,
    group_name: String,
    period: Option<String>,
    remaining_fraction: Option<Value>,
    reset_at: Option<Value>,
}

fn truthy_str(v: Option<&Value>) -> Option<String> {
    v.filter(|x| truthy_value(x)).map(js::to_js_string)
}

fn iter_quota_group_windows(quota_groups: Option<&Value>) -> Vec<QuotaWindow> {
    let mut out = Vec::new();
    let Some(groups) = quota_groups.and_then(Value::as_array) else {
        return out;
    };
    for group in groups {
        let Some(obj) = group.as_object() else {
            continue;
        };
        if let Some(windows) = obj.get("windows").and_then(Value::as_array) {
            let group_name = obj
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            for win in windows {
                let Some(w) = win.as_object() else {
                    continue;
                };
                out.push(QuotaWindow {
                    has_model: w.contains_key("model"),
                    id: w.get("id").and_then(Value::as_str).map(str::to_owned),
                    group_name: group_name.clone(),
                    period: truthy_str(w.get("period")).or_else(|| truthy_str(w.get("window"))),
                    remaining_fraction: w.get("remaining_fraction").cloned(),
                    reset_at: w.get("reset_at").cloned(),
                });
            }
            continue;
        }
        if let Some(id) = obj
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let group_name = obj
                .get("group")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            out.push(QuotaWindow {
                has_model: obj.contains_key("model"),
                id: Some(id.to_owned()),
                group_name,
                period: truthy_str(obj.get("period")).or_else(|| truthy_str(obj.get("window"))),
                remaining_fraction: obj.get("remaining_fraction").cloned(),
                reset_at: obj.get("reset_at").cloned(),
            });
        }
    }
    out
}

fn normalize_window_period(window: &QuotaWindow) -> Option<&'static str> {
    if let Some(raw) = window.period.as_deref() {
        let lower = js::trim(raw).to_lowercase();
        if lower == "5h" {
            return Some("5h");
        }
        if lower == "weekly" {
            return Some("weekly");
        }
    }
    let id = window.id.as_deref().unwrap_or("").to_lowercase();
    if id.ends_with("-5h") {
        Some("5h")
    } else if id.ends_with("-weekly") {
        Some("weekly")
    } else {
        None
    }
}

fn is_shared_gemini_window(id: Option<&str>, group_name: &str, period: &str) -> bool {
    let id_str = id.unwrap_or("");
    if id_str == format!("gemini-{period}") {
        return true;
    }
    !DEDICATED_QUOTA_RE.test(group_name) && !DEDICATED_QUOTA_RE.test(id_str)
}

#[derive(Clone, Debug)]
struct GroupWindowEntry {
    id: Option<String>,
    group_name: String,
    period: &'static str,
    remaining_fraction: f64,
    remaining_value: Value,
    reset_at: Option<Value>,
    reset_ms: Option<i64>,
}

#[derive(Clone, Debug)]
struct GroupWindowsSummary {
    current: Vec<GroupWindowEntry>,
    five_hour: Option<Value>,
    weekly: Option<Value>,
}

fn summarize_group_windows(account: Option<&Value>, now_ms: i64) -> GroupWindowsSummary {
    let all = iter_quota_group_windows(account.and_then(|a| a.get("quota_groups")));
    let mut current = Vec::new();
    for win in all {
        let Some(period) = normalize_window_period(&win) else {
            continue;
        };
        let Some(frac) = is_valid_fraction(win.remaining_fraction.as_ref()) else {
            continue;
        };
        let reset_ms = parse_reset_ms(win.reset_at.as_ref());
        if reset_ms.is_some_and(|ms| ms <= now_ms) {
            continue;
        }
        let reset_at = if reset_ms.is_some() {
            win.reset_at.clone()
        } else {
            None
        };
        current.push(GroupWindowEntry {
            id: win.id,
            group_name: win.group_name,
            period,
            remaining_fraction: frac,
            remaining_value: win.remaining_fraction.unwrap_or(Value::Null),
            reset_at,
            reset_ms,
        });
    }
    let pick_shared = |period: &str| -> Option<Value> {
        let entries: Vec<&GroupWindowEntry> = current
            .iter()
            .filter(|e| {
                e.period == period
                    && is_shared_gemini_window(e.id.as_deref(), &e.group_name, period)
            })
            .collect();
        if entries.is_empty() {
            return None;
        }
        let target_id = format!("gemini-{period}");
        if let Some(preferred) = entries
            .iter()
            .find(|e| e.id.as_deref() == Some(target_id.as_str()))
        {
            return Some(window_json(preferred));
        }
        let mut tightest: Option<&GroupWindowEntry> = None;
        for entry in entries {
            let replace = match tightest {
                None => true,
                Some(t) => {
                    entry.remaining_fraction < t.remaining_fraction
                        || (entry.remaining_fraction == t.remaining_fraction
                            && t.reset_at.is_none()
                            && entry.reset_at.is_some())
                }
            };
            if replace {
                tightest = Some(entry);
            }
        }
        tightest.map(window_json)
    };
    let five_hour = pick_shared("5h");
    let weekly = pick_shared("weekly");
    GroupWindowsSummary {
        current,
        five_hour,
        weekly,
    }
}

fn window_json(entry: &GroupWindowEntry) -> Value {
    let mut m = Map::new();
    m.insert("remaining_fraction".into(), entry.remaining_value.clone());
    m.insert(
        "reset_at".into(),
        entry.reset_at.clone().unwrap_or(Value::Null),
    );
    Value::Object(m)
}

/// Parse each account's model names once. A summary checks every public model against
/// the same quotas, including both its upstream and public names and their effort tiers.
struct AccountQuotas<'a> {
    models: Vec<(AntigravityModelSpec, &'a Value)>,
    groups: Vec<QuotaWindow>,
}

impl<'a> AccountQuotas<'a> {
    fn new(account: Option<&'a Value>) -> Self {
        let models = account
            .and_then(|a| a.get("quotas"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|row| {
                let name = row.get("model")?.as_str()?;
                (!js::trim(name).is_empty()).then(|| (model_spec(name), row))
            })
            .collect();
        let groups = iter_quota_group_windows(account.and_then(|a| a.get("quota_groups")));
        Self { models, groups }
    }
}

fn applicable_quota_windows(quotas: &AccountQuotas<'_>, resolved: &Resolved) -> Vec<QuotaWindow> {
    let group = if !resolved.quota_group.is_empty() {
        resolved.quota_group.as_str()
    } else {
        let model_id = if !resolved.upstream_model.is_empty() {
            resolved.upstream_model.as_str()
        } else {
            resolved.public_id.as_str()
        };
        let provider = (!resolved.provider.is_empty()).then_some(resolved.provider.as_str());
        quota_group_for_model(model_id, provider)
    };
    let mut applicable_groups: Vec<&str> = vec![group];
    // The common Gemini bucket also covers Argon; its dedicated bucket is an additional limit.
    if group == "gemini-argon-wtu" {
        applicable_groups.push("gemini");
    }
    let mut windows = Vec::new();
    if !quotas.models.is_empty() {
        let targets = [&resolved.upstream_model, &resolved.public_id].map(|id| {
            if id.is_empty() {
                return None;
            }
            let mut model = model_spec(id);
            if model.implied_effort.is_empty() {
                model.implied_effort.clone_from(&resolved.resolved_effort);
            }
            Some(model)
        });
        for (quota, row) in &quotas.models {
            if targets.iter().flatten().any(|model| {
                quota.base == model.base
                    && (quota.implied_effort.is_empty()
                        || quota.implied_effort == model.implied_effort)
            }) {
                windows.push(QuotaWindow {
                    has_model: true,
                    id: None,
                    group_name: String::new(),
                    period: None,
                    remaining_fraction: row.get("remaining_fraction").cloned(),
                    reset_at: row.get("reset_at").cloned(),
                });
            }
        }
    }
    for win in &quotas.groups {
        if let Some(id) = win.id.as_deref()
            && let Some(m) = GROUP_WINDOW_ID_RE.exec(id)
            && let Some(g) = m.group(1)
            && applicable_groups.contains(&g)
        {
            windows.push(win.clone());
        }
    }
    windows
}

fn evaluate_windows(windows: &[QuotaWindow], now_ms: i64) -> (bool, Option<i64>) {
    let exhausted: Vec<&QuotaWindow> = windows
        .iter()
        .filter(|w| {
            // Missing/null/strings/invalid fractions are unknown, not evidence of exhaustion.
            if w.remaining_fraction.as_ref().and_then(Value::as_f64) != Some(0.0) {
                return false;
            }
            parse_reset_ms(w.reset_at.as_ref()).is_none_or(|reset| reset > now_ms)
        })
        .collect();
    if exhausted.is_empty() {
        return (false, None);
    }
    let resets: Vec<Option<i64>> = exhausted
        .iter()
        .map(|w| parse_reset_ms(w.reset_at.as_ref()))
        .collect();
    // Every exhausted window must recover before this account can serve the model.
    let reset_at = if resets.iter().all(Option::is_some) {
        resets.into_iter().flatten().max()
    } else {
        None
    };
    (true, reset_at)
}

fn superseded_model_quotas_dropped(
    windows: Vec<QuotaWindow>,
    is_agy_usage: bool,
    now_ms: i64,
) -> Vec<QuotaWindow> {
    if !is_agy_usage || !windows.iter().any(|w| !w.has_model) {
        return windows;
    }
    windows
        .into_iter()
        .filter(|w| {
            if !w.has_model {
                return true;
            }
            parse_reset_ms(w.reset_at.as_ref()).is_none_or(|reset| reset > now_ms)
        })
        .collect()
}

/// Shared Gemini 5h / weekly quota windows (`geminiSharedWindowQuotas`).
pub fn gemini_shared_window_quotas(account: Option<&Value>, now_ms: i64) -> Value {
    let Some(account_obj) = account.filter(|a| a.is_object()) else {
        return serde_json::json!({ "five_hour": null, "weekly": null });
    };
    let raw_groups = account_obj
        .get("quota_groups")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let group_summary = summarize_group_windows(Some(account_obj), now_ms);
    if group_summary.five_hour.is_some() && group_summary.weekly.is_some() {
        return serde_json::json!({
            "five_hour": group_summary.five_hour,
            "weekly": group_summary.weekly,
        });
    }
    let has_shared_group_windows =
        iter_quota_group_windows(Some(account_obj).and_then(|a| a.get("quota_groups")))
            .into_iter()
            .any(|w| {
                normalize_window_period(&w)
                    .is_some_and(|p| is_shared_gemini_window(w.id.as_deref(), &w.group_name, p))
            });
    let catalog_index = index_account_model_catalog(Some(account_obj));
    let quotas = account_obj
        .get("quotas")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut shared_quotas: Vec<(f64, Value, Option<Value>, Option<i64>)> = Vec::new();
    for q in quotas {
        let Some(frac) = is_valid_fraction(q.get("remaining_fraction")) else {
            continue;
        };
        let reset_ms = parse_reset_ms(q.get("reset_at"));
        if reset_ms.is_some_and(|ms| ms <= now_ms) {
            continue;
        }
        let model = q.get("model").and_then(Value::as_str).unwrap_or("");
        if is_aux_tab_quota_model(model) {
            continue;
        }
        let keep = if raw_groups.is_empty() {
            true
        } else if !has_shared_group_windows {
            false
        } else if let Some((_, _, qg)) = catalog_index.iter().find(|(id, _, _)| id == model) {
            qg == "gemini"
        } else {
            model.len() >= 7
                && model[..7].eq_ignore_ascii_case("gemini-")
                && !DEDICATED_QUOTA_RE.test(model)
        };
        if keep {
            let reset_at = if reset_ms.is_some() {
                q.get("reset_at").cloned()
            } else {
                None
            };
            shared_quotas.push((
                frac,
                q.get("remaining_fraction").cloned().unwrap_or(Value::Null),
                reset_at,
                reset_ms,
            ));
        }
    }
    let pick_tightest = |entries: &[&(f64, Value, Option<Value>, Option<i64>)]| -> Option<Value> {
        let mut tightest: Option<&(f64, Value, Option<Value>, Option<i64>)> = None;
        for entry in entries {
            let replace = match tightest {
                None => true,
                Some(t) => entry.0 < t.0 || (entry.0 == t.0 && t.2.is_none() && entry.2.is_some()),
            };
            if replace {
                tightest = Some(entry);
            }
        }
        tightest.map(|t| {
            serde_json::json!({
                "remaining_fraction": t.1,
                "reset_at": t.2.clone().unwrap_or(Value::Null),
            })
        })
    };
    let all_refs: Vec<_> = shared_quotas.iter().collect();
    let long_refs: Vec<_> = shared_quotas
        .iter()
        .filter(|e| e.3.is_some_and(|ms| ms - now_ms > LONG_HORIZON_WINDOW_MS))
        .collect();
    serde_json::json!({
        "five_hour": group_summary.five_hour.or_else(|| pick_tightest(&all_refs)),
        "weekly": group_summary.weekly.or_else(|| pick_tightest(&long_refs)),
    })
}

struct ModelQuotaState {
    model: String,
    exhausted: bool,
    reset_at: Option<i64>,
    known: bool,
}

/// Account-wide panel view of Gemini model quota admission (`summarizeGeminiQuota`,
/// `quota-admission.mjs:279-377`).
pub fn summarize_gemini_quota(
    account: Option<&Value>,
    enabled_models: &[String],
    now_ms: i64,
    stale_after_ms: Option<i64>,
) -> Value {
    let catalog_index = index_account_model_catalog(account);
    let mut models: Vec<String> = Vec::new();
    for m in enabled_models {
        if !models.contains(m) {
            models.push(m.clone());
        }
    }
    let account_models: Vec<String> = account
        .and_then(|a| a.get("models"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let candidate_pool: Vec<String> = if account_models.is_empty() {
        models.clone()
    } else {
        let mut pool = Vec::new();
        for m in account_models.into_iter().chain(models.iter().cloned()) {
            if !pool.contains(&m) {
                pool.push(m);
            }
        }
        pool
    };
    let is_agy_usage = account
        .and_then(|a| a.get("usage_source"))
        .and_then(Value::as_str)
        == Some("agy_usage");
    let raw_timestamp = ["usage_probed_at", "data_at", "checked_at"]
        .into_iter()
        .find_map(|k| account.and_then(|a| a.get(k)).filter(|v| truthy_value(v)));
    let at = raw_timestamp
        .and_then(Value::as_str)
        .and_then(vm2_core::jscompat_local::time::date_parse)
        .filter(|ms| ms.is_finite())
        .map(|ms| ms as i64);
    let stale_after = stale_after_ms
        .filter(|&v| v > 0)
        .unwrap_or(DEFAULT_STALE_AFTER_MS);
    let account_state = account.and_then(|a| a.get("state")).and_then(Value::as_str);
    let unprobeable = is_gemini_quota_unprobeable(account);
    let snapshot_state = if unprobeable {
        if matches!(account_state, Some("error" | "reauth_required")) {
            "stale"
        } else {
            "fresh"
        }
    } else {
        match at {
            None => "unknown",
            Some(t) if t > now_ms => "unknown",
            Some(t)
                if now_ms - t > stale_after
                    || matches!(account_state, Some("error" | "reauth_required")) =>
            {
                "stale"
            }
            Some(_) => "fresh",
        }
    };

    let mut states: Vec<ModelQuotaState> = Vec::new();
    let mut seen_public_ids: HashSet<String> = HashSet::new();
    let resolve_opts = ResolveOpts::default();
    let candidates = index_candidates(&candidate_pool, &catalog_index);
    let quotas = AccountQuotas::new(account);
    for raw in &models {
        let hint = catalog_index
            .iter()
            .find(|(k, _, _)| k == raw)
            .map(|(_, p, q)| (Some(*p), Some(q.as_str())))
            .unwrap_or((None, None));
        let classified = classify_antigravity_model(raw, hint.0, hint.1);
        if seen_public_ids.contains(&classified.public_id) {
            continue;
        }
        let Some(resolved) = candidates.resolve(&classified.public_id, &resolve_opts) else {
            continue;
        };
        if seen_public_ids.contains(&resolved.public_id) {
            continue;
        }
        seen_public_ids.insert(classified.public_id.clone());
        seen_public_ids.insert(resolved.public_id.clone());
        let windows = applicable_quota_windows(&quotas, &resolved);
        let (exhausted, reset_at) = evaluate_windows(&windows, now_ms);
        let windows = superseded_model_quotas_dropped(windows, is_agy_usage, now_ms);
        let known = !windows.is_empty()
            && windows.iter().all(|w| {
                is_valid_fraction(w.remaining_fraction.as_ref()).is_some()
                    && parse_reset_ms(w.reset_at.as_ref()).is_none_or(|reset| reset > now_ms)
            });
        states.push(ModelQuotaState {
            model: resolved.public_id,
            exhausted,
            reset_at,
            known,
        });
    }

    let exhausted: Vec<&ModelQuotaState> = states.iter().filter(|s| s.exhausted).collect();
    let known_available: Vec<&ModelQuotaState> =
        states.iter().filter(|s| !s.exhausted && s.known).collect();
    let unknown: Vec<&ModelQuotaState> =
        states.iter().filter(|s| !s.exhausted && !s.known).collect();
    let resets: Vec<i64> = exhausted
        .iter()
        .filter_map(|s| s.reset_at)
        .filter(|&t| t > now_ms)
        .collect();
    let group_summary = is_agy_usage.then(|| summarize_group_windows(account, now_ms));
    let agy_windows = group_summary
        .as_ref()
        .map(|g| g.current.as_slice())
        .unwrap_or_default();
    let agy_exhausted: Vec<&GroupWindowEntry> = agy_windows
        .iter()
        .filter(|w| w.remaining_fraction == 0.0)
        .collect();
    let agy_available: Vec<&GroupWindowEntry> = agy_windows
        .iter()
        .filter(|w| w.remaining_fraction > 0.0)
        .collect();
    let agy_resets: Vec<i64> = agy_exhausted
        .iter()
        .filter_map(|w| w.reset_ms)
        .filter(|&t| t > now_ms)
        .collect();

    let state = if unprobeable && exhausted.is_empty() && agy_exhausted.is_empty() {
        "unprobeable"
    } else if !states.is_empty() {
        if exhausted.len() == states.len() {
            "exhausted"
        } else if !exhausted.is_empty() {
            "partial"
        } else if snapshot_state != "fresh" || known_available.is_empty() {
            "unknown"
        } else {
            "available"
        }
    } else if is_agy_usage && !agy_windows.is_empty() {
        if agy_exhausted.len() == agy_windows.len() {
            "exhausted"
        } else if !agy_exhausted.is_empty() {
            "partial"
        } else if snapshot_state == "fresh" && !agy_available.is_empty() {
            "available"
        } else {
            "unknown"
        }
    } else {
        "unknown"
    };

    let effective_resets = if !resets.is_empty() {
        &resets
    } else {
        &agy_resets
    };
    let window_readout = group_summary.as_ref().and_then(|g| {
        if !is_agy_usage || (g.five_hour.is_none() && g.weekly.is_none()) {
            return None;
        }
        let mut w = Map::new();
        if let Some(fh) = &g.five_hour {
            w.insert("five_hour".into(), fh.clone());
        }
        if let Some(wk) = &g.weekly {
            w.insert("weekly".into(), wk.clone());
        }
        Some(Value::Object(w))
    });

    let mut out = Map::new();
    out.insert("state".into(), Value::from(state));
    if unprobeable {
        out.insert("probe_supported".into(), Value::Bool(false));
    }
    out.insert("model_count".into(), Value::from(states.len()));
    if !known_available.is_empty() {
        out.insert("available_count".into(), Value::from(known_available.len()));
    }
    out.insert(
        "exhausted_models".into(),
        Value::Array(
            exhausted
                .iter()
                .map(|s| Value::from(s.model.as_str()))
                .collect(),
        ),
    );
    let reported_unknown_count = if state == "unprobeable" {
        0
    } else {
        unknown.len()
    };
    out.insert("unknown_count".into(), Value::from(reported_unknown_count));
    if state != "unprobeable" && !unknown.is_empty() {
        out.insert(
            "unknown_models".into(),
            Value::Array(
                unknown
                    .iter()
                    .map(|s| Value::from(s.model.as_str()))
                    .collect(),
            ),
        );
    }
    if let Some(w) = window_readout {
        out.insert("windows".into(), w);
    }
    out.insert(
        "reset_at".into(),
        effective_resets
            .iter()
            .copied()
            .min()
            .and_then(|ms| vm2_jscompat::time::iso_millis(ms as f64))
            .map(Value::from)
            .unwrap_or(Value::Null),
    );
    out.insert(
        "checked_at".into(),
        at.and_then(|ms| vm2_jscompat::time::iso_millis(ms as f64))
            .map(Value::from)
            .unwrap_or(Value::Null),
    );
    out.insert("snapshot_state".into(), Value::from(snapshot_state));
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW_MS: i64 = 1_765_000_000_000; // 2025-12-06T04:26:40.000Z

    fn sixteen_variant_models() -> Vec<String> {
        vec![
            "gemini-4-neon-low".into(),
            "gemini-4-neon-medium".into(),
            "gemini-4-neon-high".into(),
            "gemini-4-hydrogen-low".into(),
            "gemini-4-hydrogen-medium".into(),
            "gemini-4-hydrogen-xhigh".into(),
            "gemini-4-argon-low".into(),
            "gemini-4-argon-high".into(),
            "gemini-3.8-flash-minimal".into(),
            "gemini-3.8-flash-high".into(),
            "gemini-3.1-pro-low".into(),
            "gemini-3.1-pro-high".into(),
            "anti-claude-sonnet-4-6-low".into(),
            "anti-claude-sonnet-4-6-high".into(),
            "anti-claude-opus-4-6-thinking".into(),
            "ag-gpt-oss-120b-medium".into(),
        ]
    }

    fn oauth_account_models() -> Value {
        json!([
            "gemini-4-neon-low",
            "gemini-4-neon-medium",
            "gemini-4-neon-high",
            "gemini-4-hydrogen-low",
            "gemini-4-hydrogen-medium",
            "gemini-4-hydrogen-xhigh",
            "gemini-4-argon-low",
            "gemini-4-argon-high",
            "gemini-3.8-flash-minimal",
            "gemini-3.8-flash-high",
            "gemini-3.1-pro-low",
            "gemini-3.1-pro-high",
            "claude-sonnet-4-6-low",
            "claude-sonnet-4-6-high",
            "claude-opus-4-6-thinking",
            "ag-gpt-oss-120b-medium"
        ])
    }

    fn iso(ms: i64) -> String {
        vm2_jscompat::time::iso_millis(ms as f64).unwrap()
    }

    #[test]
    fn summarize_folds_16_variants_to_8_models_and_reports_available_partial_exhausted_unknown() {
        let enabled = sixteen_variant_models();
        let fresh_at = iso(NOW_MS - 60_000);
        let expired_at = iso(NOW_MS - 120_000);
        let reset_5h = iso(NOW_MS + 3_600_000);
        let reset_weekly = iso(NOW_MS + 86_400_000);

        // 1. Fresh agy_usage OAuth account: 16 variants -> 8 collapsed models, expired per-model
        // leftover dropped because fresh group windows apply.
        let avail_account = json!({
            "state": "ok",
            "usage_source": "agy_usage",
            "usage_probed_at": fresh_at,
            "models": oauth_account_models(),
            "quotas": [
                { "model": "gemini-4-neon", "remaining_fraction": 0, "reset_at": expired_at }
            ],
            "quota_groups": [
                {
                    "name": "Gemini",
                    "windows": [
                        { "id": "gemini-5h", "period": "5h", "remaining_fraction": 0.85, "reset_at": reset_5h },
                        { "id": "gemini-weekly", "period": "weekly", "remaining_fraction": 0.92, "reset_at": reset_weekly }
                    ]
                },
                {
                    "name": "Argon",
                    "windows": [
                        { "id": "gemini-argon-wtu-5h", "period": "5h", "remaining_fraction": 0.6, "reset_at": reset_5h }
                    ]
                },
                {
                    "name": "3P",
                    "windows": [
                        { "id": "3p-5h", "period": "5h", "remaining_fraction": 0.5, "reset_at": reset_5h }
                    ]
                }
            ]
        });
        let avail = summarize_gemini_quota(Some(&avail_account), &enabled, NOW_MS, None);
        assert_eq!(avail["state"], json!("available"));
        assert_eq!(avail["model_count"], json!(8));
        assert_eq!(avail["available_count"], json!(8));
        assert_eq!(avail["unknown_count"], json!(0));
        assert_eq!(avail["exhausted_models"], json!([]));
        assert!(avail.get("unknown_models").is_none());
        assert_eq!(avail["reset_at"], Value::Null);
        assert_eq!(avail["snapshot_state"], json!("fresh"));
        assert_eq!(
            avail["windows"]["five_hour"],
            json!({ "remaining_fraction": 0.85, "reset_at": reset_5h })
        );
        assert_eq!(
            avail["windows"]["weekly"],
            json!({ "remaining_fraction": 0.92, "reset_at": reset_weekly })
        );

        // 2. Partial: 3p-5h exhausted (3 models), Gemini 5 models still available.
        let mut partial_account = avail_account.clone();
        partial_account["quota_groups"][2]["windows"][0]["remaining_fraction"] = json!(0);
        let partial = summarize_gemini_quota(Some(&partial_account), &enabled, NOW_MS, None);
        assert_eq!(partial["state"], json!("partial"));
        assert_eq!(partial["model_count"], json!(8));
        assert_eq!(partial["available_count"], json!(5));
        assert_eq!(partial["unknown_count"], json!(0));
        assert_eq!(
            partial["exhausted_models"],
            json!([
                "anti-claude-sonnet-4-6",
                "anti-claude-opus-4-6",
                "ag-gpt-oss-120b-medium"
            ])
        );
        assert_eq!(partial["reset_at"], json!(reset_5h));

        // 3. Exhausted: all applicable buckets at 0 (every model exhausted).
        let mut exhausted_account = partial_account.clone();
        exhausted_account["quota_groups"][0]["windows"][0]["remaining_fraction"] = json!(0);
        let exhausted = summarize_gemini_quota(Some(&exhausted_account), &enabled, NOW_MS, None);
        assert_eq!(exhausted["state"], json!("exhausted"));
        assert_eq!(exhausted["model_count"], json!(8));
        assert!(exhausted.get("available_count").is_none());
        assert_eq!(exhausted["exhausted_models"].as_array().unwrap().len(), 8);
        assert_eq!(exhausted["unknown_count"], json!(0));
        assert_eq!(exhausted["reset_at"], json!(reset_5h));

        // 4. Unknown: stale snapshot (> 1h) with no exhausted windows, or missing timestamp/windows.
        let mut stale_account = avail_account.clone();
        stale_account["usage_probed_at"] = json!(iso(NOW_MS - 3_700_000));
        let stale = summarize_gemini_quota(Some(&stale_account), &enabled, NOW_MS, None);
        assert_eq!(stale["state"], json!("unknown"));
        assert_eq!(stale["model_count"], json!(8));
        assert_eq!(stale["snapshot_state"], json!("stale"));

        let empty_account = json!({
            "state": "ok",
            "models": oauth_account_models(),
            "quotas": [
                { "model": "gemini-4-neon", "remaining_fraction": null, "reset_at": "1970-01-01T00:00:00Z" }
            ]
        });
        let unknown = summarize_gemini_quota(Some(&empty_account), &enabled, NOW_MS, None);
        assert_eq!(unknown["state"], json!("unknown"));
        assert_eq!(unknown["model_count"], json!(8));
        assert_eq!(unknown["unknown_count"], json!(8));
        assert_eq!(unknown["snapshot_state"], json!("unknown"));
        assert_eq!(unknown["reset_at"], Value::Null);
    }

    #[test]
    fn workspace_business_team_plan_is_unprobeable_reactive_and_ignores_tab_models() {
        let enabled = sixteen_variant_models();
        let old_probed_at = iso(NOW_MS - 10_000_000); // > 2h old; must stay fresh for unprobeable plans
        let ws_account = json!({
            "state": "ok",
            "plan": "Gemini Teams Premium",
            "plan_id": "ws-gemini-teams-premium-tier",
            "usage_source": "agy_usage",
            "usage_probed_at": old_probed_at,
            "models": oauth_account_models(),
            "quotas": [
                { "model": "tab_flash_lite_preview", "remaining_fraction": 1, "reset_at": null },
                { "model": "tab_jump_flash_lite_preview", "remaining_fraction": 1, "reset_at": null }
            ],
            "quota_groups": [],
            "usage_groups": [
                {
                    "name": "Gemini Models",
                    "description": "Your Gemini usage draws from your quota, with optional pay-as-you-go overages managed by your administrator.",
                    "buckets": []
                },
                {
                    "name": "Third-Party Models",
                    "description": "Not included in base quota. Usage is billed pay-as-you-go.",
                    "buckets": []
                }
            ]
        });

        assert!(is_gemini_quota_unprobeable(Some(&ws_account)));
        let summary = summarize_gemini_quota(Some(&ws_account), &enabled, NOW_MS, None);
        assert_eq!(summary["state"], json!("unprobeable"));
        assert_eq!(summary["probe_supported"], json!(false));
        assert_eq!(summary["snapshot_state"], json!("fresh"));
        assert_eq!(summary["unknown_count"], json!(0));
        assert!(summary.get("unknown_models").is_none());
        assert_eq!(summary["exhausted_models"], json!([]));

        // Shared windows must NOT treat tab_flash_lite_preview as shared 5h chat quota.
        let shared = gemini_shared_window_quotas(Some(&ws_account), NOW_MS);
        assert_eq!(shared, json!({ "five_hour": null, "weekly": null }));

        // Pre-probe ws-* plan (before agy /usage runs) is already recognized as unprobeable.
        let ws_pre_probe = json!({
            "state": "ok",
            "plan_id": "ws-gemini-teams-premium-tier",
            "quotas": [{ "model": "tab_flash_lite_preview", "remaining_fraction": 1 }],
            "quota_groups": []
        });
        assert!(is_gemini_quota_unprobeable(Some(&ws_pre_probe)));

        // Unknown plan whose agy /usage returned only empty usage_groups buckets is also unprobeable.
        let paygo_empty_buckets = json!({
            "state": "ok",
            "plan_id": "custom-paygo-tier",
            "plan": "Custom PAYG",
            "usage_source": "agy_usage",
            "quota_groups": [],
            "usage_groups": [{ "name": "Gemini Models", "buckets": [] }]
        });
        assert!(is_gemini_quota_unprobeable(Some(&paygo_empty_buckets)));

        // Reauth-required ws-* account must still report stale snapshot (never mask auth failure).
        let mut ws_revoked = ws_account.clone();
        ws_revoked["state"] = json!("reauth_required");
        let revoked_summary = summarize_gemini_quota(Some(&ws_revoked), &enabled, NOW_MS, None);
        assert_eq!(revoked_summary["snapshot_state"], json!("stale"));

        // Consumer plans without buckets yet are NOT unprobeable.
        for tier in [
            "g1-pro-tier",
            "g1-ultra-tier",
            "g1-ultra-lite-tier",
            "free-tier",
        ] {
            let consumer = json!({
                "state": "ok",
                "plan_id": tier,
                "plan": "Google AI Pro",
                "quota_groups": [],
                "quotas": []
            });
            assert!(!is_gemini_quota_unprobeable(Some(&consumer)), "{tier}");
        }

        // If a Workspace plan ever starts returning real quota_groups windows, switch back to normal mode.
        let mut ws_with_windows = ws_account.clone();
        ws_with_windows["quota_groups"] = json!([{
            "name": "Gemini",
            "windows": [{ "id": "gemini-5h", "period": "5h", "remaining_fraction": 0.8, "reset_at": iso(NOW_MS + 3_600_000) }]
        }]);
        assert!(!is_gemini_quota_unprobeable(Some(&ws_with_windows)));
    }

    #[test]
    fn v2_p3_aux_tab_quota_model_multibyte_does_not_panic() {
        assert!(!is_aux_tab_quota_model("中文模型"));
        assert!(!is_aux_tab_quota_model("😀模型"));
        assert!(is_aux_tab_quota_model("TAB_flash"));

        let account = json!({
            "state": "ok",
            "plan_id": "ws-gemini-teams-premium-tier",
            "quota_groups": [],
            "quotas": [
                { "model": "中文模型", "remaining_fraction": 0.5, "reset_at": null }
            ]
        });
        assert!(!is_gemini_quota_unprobeable(Some(&account)));
    }
}
