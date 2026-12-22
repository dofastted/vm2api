//! Which slots the JEV layers cover (jev-intercept.mjs:488-746): scope lists, the `platform:plan`
//! key of an account (with the Claude tier inference of pool/claude-tier.mjs and
//! oauth/crs-usage-probe.mjs `isInventedFableWindow`), the panel inventory and the in-scope test the
//! gate runs. Accounts are JS objects ([`Value`]) exactly as Node passes them around.

use std::cmp::Ordering;

use vm2_jscompat::json::{Object, Value, to_js_string};
use vm2_jscompat::regexp::Re;
use vm2_jscompat::string::{JsString, eq_str, slice_head, to_lower, trim, w};

use super::config::{JevConfig, SCOPE_LIST_MAX};
use crate::js::{is_true, number};

pub const PLAN_TYPE_NONE: &str = "none";

/// `GPT_PLAN_BUCKETS` (id, label, ids).
const GPT_PLAN_BUCKETS: [(&str, &str, &[&str]); 9] = [
    ("free", "Free", &["free", "free_workspace", "guest"]),
    ("go", "Go", &["go"]),
    ("plus", "Plus", &["plus"]),
    ("pro", "Pro", &["pro", "prolite"]),
    (
        "business",
        "Business",
        &[
            "team",
            "self_serve_business_prolite",
            "self_serve_business_usage_based",
        ],
    ),
    (
        "enterprise",
        "Enterprise",
        &[
            "business",
            "ent26",
            "enterprise_cbp_automation",
            "enterprise_cbp_usage_based",
            "enterprise",
            "hc",
        ],
    ),
    ("edu", "Edu", &["edu", "education"]),
    ("edu_plus", "Edu Plus", &["edu_plus"]),
    ("edu_pro", "Edu Pro", &["edu_pro"]),
];

/// `SCOPE_PLAN_RANK`.
const SCOPE_PLAN_RANK: [&str; 12] = [
    "all",
    "max",
    "pro",
    "plus",
    "go",
    "business",
    "enterprise",
    "free",
    "edu",
    "edu_plus",
    "edu_pro",
    "none",
];

fn get<'a>(v: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    v?.get(key)
}

/// `a != null` on a property read.
fn present(v: Option<&Value>) -> bool {
    v.is_some_and(|x| !x.is_nullish())
}

fn truthy(v: Option<&Value>) -> bool {
    v.is_some_and(Value::truthy)
}

/// `a || b`.
fn or<'a>(a: Option<&'a Value>, b: Option<&'a Value>) -> Option<&'a Value> {
    if truthy(a) { a } else { b }
}

/// `a ?? b`.
fn nullish<'a>(a: Option<&'a Value>, b: Option<&'a Value>) -> Option<&'a Value> {
    if present(a) { a } else { b }
}

fn is_str(v: Option<&Value>, lit: &str) -> bool {
    v.and_then(Value::as_str).is_some_and(|s| eq_str(s, lit))
}

/// `String(value ?? '').trim().toLowerCase()`.
pub fn scope_text(value: Option<&Value>) -> JsString {
    match value {
        None | Some(Value::Null) => Vec::new(),
        Some(v) => to_lower(trim(&to_js_string(v))),
    }
}

/// `scopeList(raw)`: trimmed, lowercased (≤ 160 units), deduped, at most 200.
pub fn scope_list(raw: Option<&Value>) -> Vec<JsString> {
    let Some(Value::Array(items)) = raw else {
        return Vec::new();
    };
    let mut out: Vec<JsString> = Vec::new();
    for item in items {
        let text = slice_head(&scope_text(Some(item)), 160).to_vec();
        if text.is_empty() || out.contains(&text) {
            continue;
        }
        out.push(text);
        if out.len() >= SCOPE_LIST_MAX {
            break;
        }
    }
    out
}

static SCOPE_PAIR: Re = Re::new("^(claude|gpt|google):[a-z0-9_-]{1,64}$", "");

/// `isScopePair(value)`.
pub fn is_scope_pair(value: &[u16]) -> bool {
    SCOPE_PAIR.test(value)
}

/// `scopePairs(raw)`.
pub fn scope_pairs(raw: Option<&Value>) -> Vec<JsString> {
    scope_list(raw)
        .into_iter()
        .filter(|s| is_scope_pair(s))
        .collect()
}

static NOT_PLAN_CHAR: Re = Re::new("[^a-z0-9_-]", "g");

/// `gptPlanBucket(raw)`.
fn gpt_plan_bucket(raw: Option<&Value>) -> JsString {
    let plan = scope_text(raw);
    gpt_plan_bucket_text(&plan)
}

fn gpt_plan_bucket_text(plan: &[u16]) -> JsString {
    if plan.is_empty() || eq_str(plan, PLAN_TYPE_NONE) {
        return w(PLAN_TYPE_NONE);
    }
    if let Some(b) = GPT_PLAN_BUCKETS
        .iter()
        .find(|b| eq_str(plan, b.0) || b.2.iter().any(|id| eq_str(plan, id)))
    {
        return w(b.0);
    }
    let cleaned = NOT_PLAN_CHAR.replace(plan, &[]);
    let cleaned = slice_head(&cleaned, 64).to_vec();
    if cleaned.is_empty() {
        w(PLAN_TYPE_NONE)
    } else {
        cleaned
    }
}

/// `pairsFromLegacyPlans(planTypes)`.
pub fn pairs_from_legacy_plans(plan_types: &[JsString]) -> Vec<JsString> {
    let mut out: Vec<Value> = Vec::new();
    for plan in plan_types {
        if eq_str(plan, "max") {
            out.push(Value::str("claude:max"));
        } else if eq_str(plan, PLAN_TYPE_NONE) {
            out.push(Value::str("claude:none"));
            out.push(Value::str("gpt:none"));
        } else {
            let mut k = w("gpt:");
            k.extend(gpt_plan_bucket_text(&to_lower(trim(plan))));
            out.push(Value::String(k));
        }
    }
    scope_pairs(Some(&Value::Array(out)))
}

/// `GOOGLE_PLAN_LABELS`.
const GOOGLE_PLAN_LABELS: [(&str, &str); 5] = [
    ("ultra", "Ultra"),
    ("pro", "Pro"),
    ("starter", "Starter"),
    ("free", "Free"),
    ("api_key", "API Key"),
];

/// `googlePlanBucket(rawPlan, planId, authMethod)`.
fn google_plan_bucket(
    raw: Option<&Value>,
    plan_id: Option<&Value>,
    auth_method: Option<&Value>,
) -> JsString {
    let method = scope_text(auth_method);
    let raw = scope_text(raw);
    let pid = scope_text(plan_id);
    let has = |needle: &str| vm2_jscompat::string::contains(&raw, &w(needle));
    let id_is = |ids: &[&str]| ids.iter().any(|id| eq_str(&pid, id) || eq_str(&raw, id));
    if eq_str(&method, "api_key") || has("api_key") || has("api key") {
        return w("api_key");
    }
    if has("ultra") || id_is(&["g1-ultra-tier", "g1-ultra-lite-tier"]) {
        return w("ultra");
    }
    if has("pro") || id_is(&["g1-pro-tier"]) {
        return w("pro");
    }
    if has("starter") || id_is(&["standard-tier"]) {
        return w("starter");
    }
    if has("free") || id_is(&["free-tier", "legacy-tier"]) {
        return w("free");
    }
    let fallback = if raw.is_empty() { pid } else { raw };
    let cleaned = NOT_PLAN_CHAR.replace(&fallback, &[]);
    let cleaned = slice_head(&cleaned, 64).to_vec();
    if cleaned.is_empty() {
        w(PLAN_TYPE_NONE)
    } else {
        cleaned
    }
}

/// Platform of an account: `"claude"`, `"google"`, `"gpt"`, or `"api"` for a third-party endpoint
/// that speaks for none of the three. `api` has no scope pair, so only a named account selects it.
pub fn scope_platform_of(account: Option<&Value>) -> &'static str {
    let platform = scope_text(get(account, "platform"));
    let family = scope_text(get(account, "family"));
    let tier = scope_text(get(account, "account_tier"));
    let is_google = |v: &[u16]| {
        ["google", "gemini", "antigravity"]
            .iter()
            .any(|p| eq_str(v, p))
    };
    if is_true(get(account, "gemini"))
        || eq_str(&tier, "gemini")
        || is_google(&platform)
        || is_google(&family)
    {
        "google"
    } else if is_true(get(account, "codex_kernel"))
        || eq_str(&tier, "codex")
        || ["openai", "gpt", "codex"]
            .iter()
            .any(|p| eq_str(&platform, p))
        || eq_str(&family, "codex")
    {
        "gpt"
    } else if ["api", "api_custom"].iter().any(|p| eq_str(&platform, p)) {
        "api"
    } else {
        "claude"
    }
}

static CLAUDE_MAX_RATE: Re = Re::new("(?:^|_)claude_max(?:_|$)", "");

/// `claudeSubscriptionPlan(account)`.
fn claude_subscription_plan(account: Option<&Value>) -> Option<&'static str> {
    let tier = scope_text(get(account, "account_tier"));
    if is_str(get(account, "account_tier_source"), "profile") {
        if eq_str(&tier, "max") {
            return Some("max");
        }
        if eq_str(&tier, "pro") {
            return Some("pro");
        }
    }
    let mut plan = scope_text(get(account, "subscription_type"));
    if (plan.is_empty() || eq_str(&plan, "free") || eq_str(&plan, "pro"))
        && CLAUDE_MAX_RATE.test(&scope_text(get(account, "rate_limit_tier")))
    {
        plan = w("max");
    }
    if eq_str(&plan, "max") {
        Some("max")
    } else if eq_str(&plan, "pro") {
        Some("pro")
    } else {
        None
    }
}

/// crs-usage-probe.mjs `normOiUtil(u)`.
fn norm_oi_util(u: Option<&Value>) -> Option<f64> {
    match u {
        None | Some(Value::Null) => return None,
        Some(Value::String(s)) if s.is_empty() => return None,
        _ => {}
    }
    let n = number(u);
    if !n.is_finite() {
        return None;
    }
    Some(if n > 1.5 { n / 100.0 } else { n })
}

/// crs-usage-probe.mjs `isInventedFableWindow(fb, quota)`.
fn is_invented_fable_window(fb: Option<&Value>, quota: &QuotaView) -> bool {
    let status = get(fb, "status");
    let st = if truthy(status) { number(status) } else { 0.0 };
    if truthy(get(fb, "ok")) {
        return false;
    }
    if st != 429.0 && !truthy(get(fb, "limited")) {
        return false;
    }
    let oi = norm_oi_util(nullish(
        quota.utilization_7d_oi,
        get(quota.oi_7d, "utilization"),
    ));
    let reset = or(quota.reset_7d_oi, get(quota.oi_7d, "reset"));
    if oi.is_none() && !truthy(reset) {
        return true;
    }
    oi.is_some_and(|o| o >= 1.0) && !truthy(reset)
}

/// claude-tier.mjs `quotaView(vm, quota)`.
struct QuotaView<'a> {
    utilization_7d_oi: Option<&'a Value>,
    reset_7d_oi: Option<&'a Value>,
    status_7d_oi: Option<&'a Value>,
    oi_7d: Option<&'a Value>,
    usage_has_fable: Option<&'a Value>,
}

fn quota_view<'a>(vm: Option<&'a Value>, quota: Option<&'a Value>) -> QuotaView<'a> {
    QuotaView {
        utilization_7d_oi: nullish(
            get(quota, "utilization_7d_oi"),
            get(vm, "utilization_7d_oi"),
        ),
        reset_7d_oi: or(get(quota, "reset_7d_oi"), get(vm, "reset_7d_oi")),
        status_7d_oi: or(get(quota, "status_7d_oi"), get(vm, "status_7d_oi")),
        oi_7d: or(get(quota, "7d_oi"), get(vm, "7d_oi")),
        usage_has_fable: nullish(get(quota, "usage_has_fable"), get(vm, "usage_has_fable")),
    }
}

/// claude-tier.mjs `hasClaudeFableUsage(vm, quota)`.
fn has_claude_fable_usage(vm: Option<&Value>, quota: Option<&Value>) -> bool {
    let q = quota_view(vm, quota);
    if present(q.usage_has_fable) {
        return is_true(q.usage_has_fable);
    }
    let fb = or(get(quota, "fable"), get(vm, "fable"));
    let oi = if truthy(q.oi_7d) { q.oi_7d } else { None };
    let has_oi = present(q.utilization_7d_oi)
        || truthy(q.reset_7d_oi)
        || truthy(q.status_7d_oi)
        || present(get(oi, "utilization"))
        || truthy(get(oi, "reset"))
        || truthy(get(oi, "resets_at"))
        || truthy(get(oi, "status"));
    if !has_oi {
        return false;
    }
    !is_invented_fable_window(if truthy(fb) { fb } else { None }, &q)
}

/// claude-tier.mjs `isProRateLimitTier(tier)`.
fn is_pro_rate_limit_tier(tier: Option<&Value>) -> bool {
    let text = match tier {
        Some(v) if v.truthy() => to_lower(trim(&to_js_string(v))),
        _ => Vec::new(),
    };
    eq_str(&text, "default_claude_ai")
}

fn tier_is(v: Option<&Value>, lit: &str) -> bool {
    is_str(v, lit)
}

/// claude-tier.mjs `inferClaudeTier(vm, quota).key` where `vm` carries an explicit `has_token`.
fn infer_claude_tier(vm: Option<&Value>, has_token: bool, quota: Option<&Value>) -> &'static str {
    let has_token = has_token || truthy(get(vm, "has_access"));
    if !has_token {
        return "none";
    }
    let profile_of = |r: Option<&Value>| {
        is_str(get(r, "account_tier_source"), "profile")
            && (tier_is(get(r, "account_tier"), "pro") || tier_is(get(r, "account_tier"), "max"))
    };
    let profile = if profile_of(vm) {
        vm
    } else if profile_of(quota) {
        quota
    } else {
        None
    };
    if tier_is(get(profile, "account_tier"), "pro") {
        return "pro";
    }
    if tier_is(get(profile, "account_tier"), "max") {
        return "max";
    }
    let q = quota_view(vm, quota);
    if matches!(q.usage_has_fable, Some(Value::Bool(false))) {
        return "pro";
    }
    if is_pro_rate_limit_tier(or(
        get(vm, "rate_limit_tier"),
        get(quota, "rate_limit_tier"),
    )) {
        return "pro";
    }
    let stored_src = or(
        or(get(vm, "account_tier"), get(quota, "account_tier")),
        None,
    );
    let stored = match stored_src {
        Some(v) if v.truthy() => to_lower(&to_js_string(v)),
        _ => Vec::new(),
    };
    if has_claude_fable_usage(vm, quota) || eq_str(&stored, "max") {
        return "max";
    }
    "pro"
}

/// `scopePlanOf(account)`.
pub fn scope_plan_of(account: Option<&Value>) -> JsString {
    match scope_platform_of(account) {
        "google" => {
            let nested = get(account, "account");
            return google_plan_bucket(
                nullish(
                    nullish(get(account, "plan_type"), get(account, "plan")),
                    get(nested, "plan"),
                ),
                nullish(get(account, "plan_id"), get(nested, "plan_id")),
                get(account, "auth_method"),
            );
        }
        "gpt" => return gpt_plan_bucket(get(account, "plan_type")),
        "api" => return w(PLAN_TYPE_NONE),
        _ => {}
    }
    if let Some(plan) = claude_subscription_plan(account) {
        return w(plan);
    }
    let has_usage = present(get(account, "usage_has_fable"))
        || present(get(account, "utilization_7d_oi"))
        || truthy(get(account, "reset_7d_oi"))
        || truthy(get(account, "status_7d_oi"))
        || truthy(get(account, "7d_oi"))
        || truthy(get(account, "fable"));
    let has_token = truthy(get(account, "has_token"));
    let has_access = truthy(get(account, "has_access"));
    if has_usage || has_token || has_access {
        // inferClaudeTier({ ...account, has_token: !!(has_token || has_access || hasUsage) }, account)
        let tier = infer_claude_tier(account, has_token || has_access || has_usage, account);
        if tier == "max" || tier == "pro" {
            return w(tier);
        }
    }
    let stored = scope_text(or(get(account, "account_tier"), get(account, "tier")));
    if eq_str(&stored, "max") || eq_str(&stored, "pro") {
        return stored;
    }
    w(PLAN_TYPE_NONE)
}

/// `scopeKeyOf(account)`: `platform:plan`.
pub fn scope_key_of(account: Option<&Value>) -> JsString {
    let mut key = w(scope_platform_of(account));
    key.push(b':' as u16);
    key.extend(scope_plan_of(account));
    key
}

/// `scopeKeyLabel(key)`.
pub fn scope_key_label(key: Option<&Value>) -> JsString {
    let text = scope_text(key);
    let split = text.iter().position(|&c| c == b':' as u16);
    let (platform, plan) = match split {
        None => (text.as_slice(), &[][..]),
        Some(i) => (&text[..i], &text[i + 1..]),
    };
    let platform_label = if eq_str(platform, "gpt") {
        "GPT"
    } else if eq_str(platform, "google") {
        "Google"
    } else {
        "Claude"
    };
    if eq_str(plan, "all") {
        return w(&format!("{platform_label} · 全部"));
    }
    if plan.is_empty() || eq_str(plan, PLAN_TYPE_NONE) {
        return w(&format!("{platform_label} · 未标注"));
    }
    if eq_str(platform, "claude") {
        if eq_str(plan, "max") {
            return w("Claude · Max");
        }
        if eq_str(plan, "pro") {
            return w("Claude · Pro");
        }
        let mut out = w("Claude · ");
        out.extend_from_slice(plan);
        return out;
    }
    if eq_str(platform, "google") {
        let mut out = w("Google · ");
        match GOOGLE_PLAN_LABELS.iter().find(|(id, _)| eq_str(plan, id)) {
            Some((_, label)) => out.extend(w(label)),
            None => out.extend_from_slice(plan),
        }
        return out;
    }
    let mut out = w("GPT · ");
    match GPT_PLAN_BUCKETS.iter().find(|b| eq_str(plan, b.0)) {
        Some(b) => out.extend(w(b.1)),
        None => out.extend_from_slice(plan),
    }
    out
}

/// ICU root collation weight of the characters a scope plan can hold (`[a-z0-9_-]`): `_` < `-` <
/// digits < letters. Other units (unreachable here) sort after, by code unit.
fn collation_weight(c: u16) -> u32 {
    match c {
        0x5F => 0,
        0x2D => 1,
        0x30..=0x39 => 2 + u32::from(c - 0x30),
        0x61..=0x7A => 12 + u32::from(c - 0x61),
        _ => 100 + u32::from(c),
    }
}

/// `a.localeCompare(b)` for scope plans.
fn locale_compare(a: &[u16], b: &[u16]) -> Ordering {
    a.iter()
        .map(|&c| collation_weight(c))
        .cmp(b.iter().map(|&c| collation_weight(c)))
}

/// `left.split(':')` → `[platform, plan]` (plan = second piece or undefined).
fn split2(key: &[u16]) -> (&[u16], Option<&[u16]>) {
    let mut parts = key.split(|&c| c == b':' as u16);
    let platform = parts.next().unwrap_or(&[]);
    (platform, parts.next())
}

/// `compareScopeKeys(left, right)`.
fn compare_scope_keys(left: &[u16], right: &[u16]) -> Ordering {
    let (lp, lplan) = split2(left);
    let (rp, rplan) = split2(right);
    let platform_rank = |p: &[u16]| {
        if eq_str(p, "gpt") {
            2
        } else {
            i32::from(eq_str(p, "google"))
        }
    };
    let platform = platform_rank(lp) - platform_rank(rp);
    if platform != 0 {
        return platform.cmp(&0);
    }
    let rank = |p: Option<&[u16]>| {
        p.and_then(|p| SCOPE_PLAN_RANK.iter().position(|r| eq_str(p, r)))
            .map_or(99, |i| i as i32)
    };
    let d = rank(lplan) - rank(rplan);
    if d != 0 {
        return d.cmp(&0);
    }
    // `lplan.localeCompare(rplan)` (a missing plan is the string "undefined").
    let undefined = w("undefined");
    locale_compare(lplan.unwrap_or(&undefined), rplan.unwrap_or(&undefined))
}

fn obj_or_empty(v: Option<&Value>) -> Object {
    match v {
        Some(Value::Object(o)) => o.clone(),
        _ => Object::new(),
    }
}

/// `{ ...a, ...b }` over object-like values (arrays/strings only contribute index keys, which
/// nothing here reads; they are skipped).
fn spread(a: Option<&Value>, b: Option<&Value>) -> Object {
    let mut out = obj_or_empty(a);
    if let Some(Value::Object(o)) = b {
        for (k, v) in o.iter() {
            out.set_units(k.clone(), v.clone());
        }
    }
    out
}

/// oauth-credentials.mjs `hasAccessPresence(claude || {})`.
fn has_access_presence(claude: Option<&Value>) -> bool {
    let c = if truthy(claude) { claude } else { None };
    [
        "has_access",
        "has_api_key",
        "access_token",
        "accessToken",
        "api_key",
        "apiKey",
    ]
    .iter()
    .any(|k| truthy(get(c, k)))
}

fn or_null(v: Option<&Value>) -> Value {
    match v {
        Some(x) if x.truthy() => x.clone(),
        _ => Value::Null,
    }
}

fn nullish_or_null(v: Option<&Value>) -> Value {
    match v {
        Some(x) if !x.is_nullish() => x.clone(),
        _ => Value::Null,
    }
}

/// `scopeAccountFromVm(vm, quota)`: the account view the scope is matched against. `vm = None` is
/// JS `undefined` (the `{}` default); a non-object `vm` (null, string, number) gives `None`.
pub fn scope_account_from_vm(vm: Option<&Value>, quota: Option<&Value>) -> Option<Value> {
    let empty = Value::Object(Object::new());
    let vm_v = match vm {
        None => &empty,
        Some(v @ (Value::Object(_) | Value::Array(_))) => v,
        _ => return None,
    };
    let vm = Some(vm_v);
    let platform = scope_platform_of(vm);
    let vq = get(vm, "quota");
    let attached = if vq.is_some_and(|q| q.truthy() && q.is_object_like()) {
        or(get(vq, "unified"), vq)
    } else {
        None
    };
    let passed = if quota.is_some_and(|q| q.truthy() && q.is_object_like()) {
        or(get(quota, "unified"), quota)
    } else {
        None
    };
    let q_obj = Value::Object(spread(attached, passed));
    let q = Some(&q_obj);
    let claude = get(vm, "claude");
    let is_profile = |r: Option<&Value>| {
        is_str(get(r, "account_tier_source"), "profile") && {
            let t = scope_text(get(r, "account_tier"));
            eq_str(&t, "pro") || eq_str(&t, "max")
        }
    };
    let profile = [claude, q, vm].into_iter().find(|r| is_profile(*r));
    let tier_from = match profile {
        Some(p) => p,
        None => {
            if truthy(get(claude, "account_tier")) {
                claude
            } else if truthy(get(q, "account_tier")) {
                q
            } else {
                vm
            }
        }
    };
    let stored_tier = scope_text(get(tier_from, "account_tier"));
    let claude_access = has_access_presence(claude);
    let has_token = truthy(get(vm, "has_token")) || truthy(get(vm, "has_access")) || claude_access;
    let has_access = truthy(get(vm, "has_access"))
        || truthy(get(claude, "has_access"))
        || truthy(get(vm, "has_token"))
        || claude_access;
    let account_tier = if eq_str(&stored_tier, "codex") || stored_tier.is_empty() {
        Value::Null
    } else {
        Value::String(stored_tier)
    };
    let account_tier_source = or_null(get(tier_from, "account_tier_source"));
    let subscription_type = or_null(or(
        get(claude, "subscription_type"),
        get(vm, "subscription_type"),
    ));
    let rate_limit_tier = or_null(or(
        or(get(claude, "rate_limit_tier"), get(vm, "rate_limit_tier")),
        get(q, "rate_limit_tier"),
    ));
    let usage_has_fable = nullish_or_null(nullish(
        get(q, "usage_has_fable"),
        get(vm, "usage_has_fable"),
    ));
    let utilization = nullish_or_null(nullish(
        get(q, "utilization_7d_oi"),
        get(vm, "utilization_7d_oi"),
    ));
    let reset = or_null(or(get(q, "reset_7d_oi"), get(vm, "reset_7d_oi")));
    let status = or_null(or(get(q, "status_7d_oi"), get(vm, "status_7d_oi")));
    let oi = or_null(or(get(q, "7d_oi"), get(vm, "7d_oi")));
    let fable = or_null(or(get(q, "fable"), get(vm, "fable")));

    let mut view = Object::new();
    view.set("has_token", Value::Bool(has_token));
    view.set("has_access", Value::Bool(has_access));
    view.set("account_tier", account_tier);
    view.set("account_tier_source", account_tier_source.clone());
    view.set("subscription_type", subscription_type.clone());
    view.set("rate_limit_tier", rate_limit_tier.clone());
    view.set("usage_has_fable", usage_has_fable.clone());
    view.set("utilization_7d_oi", utilization.clone());
    view.set("reset_7d_oi", reset.clone());
    view.set("status_7d_oi", status.clone());
    view.set("7d_oi", oi.clone());
    view.set("fable", fable.clone());
    let tier = if platform == "claude" {
        let mut v = view.clone();
        v.set("platform", Value::str("claude"));
        Some(scope_plan_of(Some(&Value::Object(v))))
    } else {
        None
    };
    let email = or_null(or(
        or(get(vm, "email"), get(get(vm, "codex"), "email")),
        or(get(claude, "email"), get(get(vm, "gemini"), "email")),
    ));
    let mut out = Object::new();
    out.set("id", or_null(get(vm, "id")));
    out.set("account_id", or_null(get(vm, "account_id")));
    out.set("email", email);
    out.set("name", or_null(get(vm, "name")));
    out.set("platform", Value::str(platform));
    out.set(
        "plan_type",
        if platform == "gpt" {
            or_null(or(get(vm, "plan_type"), get(get(vm, "codex"), "plan_type")))
        } else if platform == "google" {
            Value::String(google_plan_bucket(
                nullish(get(vm, "plan_type"), get(vm, "plan")),
                get(vm, "plan_id"),
                get(vm, "auth_method"),
            ))
        } else {
            Value::Null
        },
    );
    out.set(
        "account_tier",
        match tier {
            Some(t) if eq_str(&t, "max") || eq_str(&t, "pro") => Value::String(t),
            _ => Value::Null,
        },
    );
    out.set("account_tier_source", account_tier_source);
    out.set("subscription_type", subscription_type);
    out.set("rate_limit_tier", rate_limit_tier);
    out.set("has_token", Value::Bool(has_token));
    out.set("usage_has_fable", usage_has_fable);
    out.set("utilization_7d_oi", utilization);
    out.set("reset_7d_oi", reset);
    out.set("status_7d_oi", status);
    out.set("7d_oi", oi);
    out.set("fable", fable);
    Some(Value::Object(out))
}

/// `scopeAccountFromGeminiEnv(env)`: a Gemini environment as the same account view.
pub fn scope_account_from_gemini_env(env: &Value) -> Option<Value> {
    let env = Some(env);
    if !truthy(get(env, "id")) {
        return None;
    }
    let account = get(env, "account");
    let email = or(
        or(get(env, "email"), get(account, "email")),
        or(
            get(account, "principal_email"),
            get(
                get(get(env, "computer_profile"), "account"),
                "principal_email",
            ),
        ),
    );
    let plan_id = nullish(get(env, "plan_id"), get(account, "plan_id"));
    let plan = nullish(
        nullish(get(env, "plan"), get(env, "plan_type")),
        get(account, "plan"),
    );
    let mut out = Object::new();
    out.set(
        "id",
        Value::String(to_js_string(get(env, "id").unwrap_or(&Value::Null))),
    );
    out.set("account_id", or_null(get(env, "account_id")));
    out.set("email", or_null(email));
    out.set(
        "name",
        or_null(or(get(env, "display_name"), get(env, "name"))),
    );
    out.set("platform", Value::str("google"));
    out.set(
        "plan_type",
        Value::String(google_plan_bucket(plan, plan_id, get(env, "auth_method"))),
    );
    out.set("account_tier", Value::Null);
    out.set(
        "schedulable",
        Value::Bool(
            !matches!(get(env, "schedulable"), Some(Value::Bool(false)))
                && !matches!(get(env, "enabled"), Some(Value::Bool(false))),
        ),
    );
    Some(Value::Object(out))
}

/// `buildScopeInventory(vms, selectedKeys, geminiEnvs)`.
pub fn build_scope_inventory(
    vms: &[Value],
    selected_keys: &[Value],
    gemini_envs: &[Value],
) -> Value {
    let mut counts: Vec<(JsString, usize)> = Vec::new();
    let mut accounts: Vec<Value> = Vec::new();
    let mut seen: Vec<JsString> = Vec::new();
    let mut google_count = 0;
    let vm_accounts = vms.iter().filter_map(|vm| {
        let account = scope_account_from_vm(Some(vm), None)?;
        let schedulable = !matches!(vm.get("schedulable"), Some(Value::Bool(false)));
        Some((account, schedulable))
    });
    let gemini_accounts = gemini_envs.iter().filter_map(|env| {
        let account = scope_account_from_gemini_env(env)?;
        let schedulable = is_true(account.get("schedulable"));
        Some((account, schedulable))
    });
    for (account, schedulable) in vm_accounts.chain(gemini_accounts) {
        let a = Some(&account);
        if !truthy(get(a, "id")) {
            continue;
        }
        let id = to_js_string(get(a, "id").unwrap_or(&Value::Null));
        if seen.contains(&id) {
            continue;
        }
        seen.push(id.clone());
        if scope_platform_of(a) == "google" {
            google_count += 1;
        }
        let key = scope_key_of(a);
        match counts.iter_mut().find(|(k, _)| *k == key) {
            Some((_, n)) => *n += 1,
            None => counts.push((key.clone(), 1)),
        }
        let mut row = Object::new();
        row.set("id", Value::String(id));
        for k in [
            "account_id",
            "email",
            "name",
            "platform",
            "plan_type",
            "account_tier",
        ] {
            row.set(k, get(a, k).cloned().unwrap_or(Value::Null));
        }
        row.set("scope_key", Value::String(key));
        row.set("schedulable", Value::Bool(schedulable));
        accounts.push(Value::Object(row));
    }
    if google_count > 0
        || selected_keys
            .iter()
            .any(|k| eq_str(&scope_text(Some(k)), "google:all"))
    {
        counts.push((w("google:all"), google_count));
    }
    let mut ids: Vec<JsString> = counts.iter().map(|(k, _)| k.clone()).collect();
    for key in selected_keys {
        let text = scope_text(Some(key));
        if is_scope_pair(&text) && !ids.contains(&text) {
            ids.push(text);
        }
    }
    ids.sort_by(|a, b| compare_scope_keys(a, b));
    let options: Vec<Value> = ids
        .into_iter()
        .map(|id| {
            let count = counts.iter().find(|(k, _)| *k == id).map_or(0, |(_, n)| *n);
            let label = scope_key_label(Some(&Value::String(id.clone())));
            let mut o = Object::new();
            o.set("id", Value::String(id));
            o.set("label", Value::String(label));
            o.set("count", Value::Number(count as f64));
            Value::Object(o)
        })
        .collect();
    let mut out = Object::new();
    out.set("account_platform_plan_options", Value::Array(options));
    out.set("accounts_total", Value::Number(accounts.len() as f64));
    out.set("accounts", Value::Array(accounts));
    Value::Object(out)
}

/// `jevScopeConfigured(jev)`.
pub fn jev_scope_configured(jev: Option<&JevConfig>) -> bool {
    jev.is_some_and(|j| !j.account_platform_plans.is_empty() || !j.account_ids.is_empty())
}

/// Whether any account of `platform` (`claude`, `gpt`, `google`, `api`) can be in scope.
pub fn jev_scope_waits(jev: Option<&JevConfig>, platform: &str) -> bool {
    let Some(j) = jev else {
        return matches!(platform, "claude" | "google");
    };
    if !jev_scope_configured(jev) {
        return match platform {
            "claude" => true,
            "gpt" => j.openai_platform_enabled,
            "google" => j.google_platform_enabled,
            _ => false,
        };
    }
    if !j.account_ids.is_empty() {
        return true;
    }
    let prefix = w(&format!("{platform}:"));
    j.account_platform_plans
        .iter()
        .any(|k| vm2_jscompat::string::starts_with(k, &prefix))
}

/// The one account-scope decision: the gate, the upstream write-back and the panel all use it.
/// AFO defaults to Anthropic and Google accounts;
/// a configured scope is a strict union of `platform:plan`, `platform:all` and named accounts.
/// No account context matches nothing.
pub fn jev_account_in_scope(jev: Option<&JevConfig>, account: Option<&Value>) -> bool {
    let Some(account) = account.filter(|a| a.truthy()) else {
        return false;
    };
    let a = Some(account);
    let platform = scope_platform_of(a);
    let Some(j) = jev.filter(|_| jev_scope_configured(jev)) else {
        return jev_scope_waits(jev, platform);
    };
    let named = ["id", "account_id", "email", "name"].map(|k| scope_text(get(a, k)));
    if j.account_ids
        .iter()
        .any(|want| !want.is_empty() && named.contains(want))
    {
        return true;
    }
    let all = w(&format!("{platform}:all"));
    j.account_platform_plans.contains(&all) || j.account_platform_plans.contains(&scope_key_of(a))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::jev::builtins::JevBuiltins;
    use crate::jev::config::normalize_jev_config;

    fn js(v: serde_json::Value) -> Value {
        vm2_jscompat::json::parse(&v.to_string()).unwrap()
    }

    fn cfg(raw: serde_json::Value) -> JevConfig {
        let b = JevBuiltins::fallback_graceful();
        JevConfig::from_normalized(&normalize_jev_config(&b, Some(&js(raw))))
    }

    fn hits(c: &JevConfig, account: serde_json::Value) -> bool {
        jev_account_in_scope(Some(c), Some(&js(account)))
    }

    #[test]
    fn empty_scope_defaults_to_anthropic_and_google_and_respects_switches() {
        let claude = json!({"id": "vm-1", "platform": "anthropic"});
        let gpt = json!({"id": "vm-2", "platform": "openai", "plan_type": "plus"});
        let google = json!({"id": "gem-1", "platform": "google"});
        let api = json!({"id": "ep-1", "platform": "api"});
        let c = cfg(json!({"enabled": true}));
        assert!(hits(&c, claude.clone()));
        assert!(hits(&c, google.clone()));
        assert!(jev_account_in_scope(None, Some(&js(google.clone()))));
        for other in [&gpt, &api] {
            assert!(!hits(&c, other.clone()), "{other}");
        }
        assert!(!jev_account_in_scope(Some(&c), None));

        let c = cfg(json!({"google_platform_enabled": false}));
        assert!(!hits(&c, google.clone()) && hits(&c, claude.clone()));
        assert!(!hits(&c, gpt.clone()) && !hits(&c, api.clone()));
        let c = cfg(json!({"openai_platform_enabled": true}));
        assert!(hits(&c, gpt) && hits(&c, google) && !hits(&c, api));
    }

    #[test]
    fn configured_scope_is_a_strict_union_of_plans_and_named_accounts() {
        let max = json!({"id": "vm-1", "platform": "claude", "subscription_type": "max"});
        let pro = json!({"id": "vm-2", "platform": "claude", "subscription_type": "pro"});
        let gpt = json!({"id": "vm-3", "platform": "gpt", "plan_type": "team"});
        let google = json!({"id": "gem-1", "platform": "google", "plan_type": "ultra"});

        // The platform switches do not widen a configured scope.
        let c = cfg(json!({
            "account_platform_plans": ["claude:max"],
            "openai_platform_enabled": true,
            "google_platform_enabled": true,
        }));
        assert!(hits(&c, max.clone()));
        for other in [&pro, &gpt, &google] {
            assert!(!hits(&c, other.clone()), "{other}");
        }

        // `google:all` survives normalization.
        let c = cfg(json!({"account_platform_plans": ["Google:All"]}));
        assert_eq!(c.account_platform_plans, vec![w("google:all")]);
        assert!(hits(&c, google.clone()) && !hits(&c, max.clone()) && !hits(&c, gpt.clone()));
        let c = cfg(json!({"account_platform_plans": ["google:ultra"]}));
        assert!(hits(&c, google.clone()));
        assert!(!hits(
            &c,
            json!({"id": "gem-2", "platform": "google", "plan_type": "free"})
        ));

        let account = json!({
            "id": "VM-9", "account_id": "Acct-9", "email": "Nine@Example.com",
            "name": "Slot Nine", "platform": "gpt", "plan_type": "plus",
        });
        for want in ["vm-9", "ACCT-9", "nine@example.com", "slot nine"] {
            let c = cfg(json!({"account_ids": [want]}));
            assert!(hits(&c, account.clone()), "{want}");
            assert!(
                !hits(&c, max.clone()) && !hits(&c, google.clone()),
                "{want}"
            );
        }
        let c = cfg(json!({"account_ids": ["vm-9"], "account_platform_plans": ["claude:all"]}));
        assert!(hits(&c, account) && hits(&c, max) && hits(&c, pro) && !hits(&c, gpt));
    }

    #[test]
    fn inventory_counts_gemini_environments() {
        let vms = [js(
            json!({"id": "vm-1", "platform": "openai", "plan_type": "plus"}),
        )];
        let envs = [
            js(json!({"id": "gem-1", "account": {"email": "g@example.com", "plan": "ultra"}})),
            js(json!({"id": "gem-2", "auth_method": "api_key", "enabled": false})),
        ];
        let inv = build_scope_inventory(&vms, &[Value::str("google:free")], &envs);
        let options: Vec<(String, f64)> = inv
            .get_array("account_platform_plan_options")
            .unwrap()
            .iter()
            .map(|o| {
                let id = String::from_utf16_lossy(&to_js_string(o.get("id").unwrap()));
                (id, number(o.get("count")))
            })
            .collect();
        assert_eq!(
            options,
            [
                ("google:all", 2.0),
                ("google:free", 0.0),
                ("google:api_key", 1.0),
                ("google:ultra", 1.0),
                ("gpt:plus", 1.0),
            ]
            .map(|(id, n)| (id.to_owned(), n))
        );
        assert_eq!(number(inv.get("accounts_total")), 3.0);
        assert_eq!(
            scope_key_label(Some(&Value::str("google:all"))),
            w("Google · 全部")
        );
    }
}
