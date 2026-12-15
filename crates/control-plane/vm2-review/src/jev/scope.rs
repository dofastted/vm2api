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
const SCOPE_PLAN_RANK: [&str; 11] = [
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

static SCOPE_PAIR: Re = Re::new("^(claude|gpt):[a-z0-9_-]{1,64}$", "");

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

/// `scopePlatformOf(account)`: `"claude"` or `"gpt"`.
pub fn scope_platform_of(account: Option<&Value>) -> &'static str {
    let platform = scope_text(get(account, "platform"));
    let family = scope_text(get(account, "family"));
    let tier = scope_text(get(account, "account_tier"));
    if is_true(get(account, "codex_kernel"))
        || eq_str(&tier, "codex")
        || ["openai", "gpt", "codex"]
            .iter()
            .any(|p| eq_str(&platform, p))
        || eq_str(&family, "codex")
    {
        "gpt"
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
    if scope_platform_of(account) == "gpt" {
        return gpt_plan_bucket(get(account, "plan_type"));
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
    } else {
        "Claude"
    };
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
    let gpt = |p: &[u16]| i32::from(eq_str(p, "gpt"));
    let platform = gpt(lp) - gpt(rp);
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
        get(claude, "email"),
    ));
    let mut out = Object::new();
    out.set("id", or_null(get(vm, "id")));
    out.set("email", email);
    out.set("name", or_null(get(vm, "name")));
    out.set("platform", Value::str(platform));
    out.set(
        "plan_type",
        if platform == "gpt" {
            or_null(or(get(vm, "plan_type"), get(get(vm, "codex"), "plan_type")))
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

/// `buildScopeInventory(vms, selectedKeys)`.
pub fn build_scope_inventory(vms: &[Value], selected_keys: &[Value]) -> Value {
    let mut counts: Vec<(JsString, usize)> = Vec::new();
    let mut accounts: Vec<Value> = Vec::new();
    for vm in vms {
        let Some(account) = scope_account_from_vm(Some(vm), None) else {
            continue;
        };
        let a = Some(&account);
        if !truthy(get(a, "id")) {
            continue;
        }
        let key = scope_key_of(a);
        match counts.iter_mut().find(|(k, _)| *k == key) {
            Some((_, n)) => *n += 1,
            None => counts.push((key.clone(), 1)),
        }
        let mut row = Object::new();
        row.set(
            "id",
            Value::String(to_js_string(get(a, "id").unwrap_or(&Value::Null))),
        );
        for k in ["email", "name", "platform", "plan_type", "account_tier"] {
            row.set(k, get(a, k).cloned().unwrap_or(Value::Null));
        }
        row.set("scope_key", Value::String(key));
        row.set(
            "schedulable",
            Value::Bool(!matches!(vm.get("schedulable"), Some(Value::Bool(false)))),
        );
        accounts.push(Value::Object(row));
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

/// `jevScopeWaits(jev, platform)`.
pub fn jev_scope_waits(jev: Option<&JevConfig>, platform: &str) -> bool {
    let Some(j) = jev.filter(|j| jev_scope_configured(Some(j))) else {
        return false;
    };
    if !j.account_ids.is_empty() {
        return true;
    }
    let prefix = if platform == "gpt" || platform == "openai" {
        w("gpt:")
    } else {
        w("claude:")
    };
    j.account_platform_plans
        .iter()
        .any(|k| vm2_jscompat::string::starts_with(k, &prefix))
}

/// `jevAccountInScope(jev, account)`.
pub fn jev_account_in_scope(jev: Option<&JevConfig>, account: Option<&Value>) -> bool {
    if !jev_scope_configured(jev) {
        return true;
    }
    let Some(j) = jev else { return true };
    let Some(account) = account.filter(|a| a.truthy()) else {
        return false;
    };
    let a = Some(account);
    let id = scope_text(get(a, "id"));
    let email = scope_text(get(a, "email"));
    let name = scope_text(get(a, "name"));
    for want in &j.account_ids {
        if !want.is_empty() && (*want == id || *want == email || *want == name) {
            return true;
        }
    }
    if j.account_platform_plans.is_empty() {
        return false;
    }
    let key = scope_key_of(a);
    j.account_platform_plans.contains(&key)
}
