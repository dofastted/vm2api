//! Projections of host data the panel shows (routes.mjs:689-1200): `text`, `items`,
//! `accountView`, `lastInferenceView`, `cragLicenseView`, `geminiUsageView`, the billing-row
//! merge, `runView`, `probeView`, `geminiEmailOf`, `confirmedGeminiCheckBanReason`.

use crate::error::PanelError;
use crate::jsv::{
    self, date_parse, finite, num_or0, number, object, safe_int, slice16, trim, truthy,
};
use crate::prefs::{
    normalize_google_upstream_reason, safe_google_appeal_url, safe_google_validation_url,
};
use regex::Regex;
use serde_json::{Map, Value};
use std::sync::LazyLock;
use vm2_catalog::gemini_policy::js::JS_SPACE_CLASS;

fn re(p: &str) -> Regex {
    Regex::new(p).expect("static regex")
}

/// Case-insensitive ASCII literal as explicit classes (JS `/i` without `u` folds ASCII only).
fn ci(word: &str) -> String {
    word.chars()
        .map(|c| {
            if c.is_ascii_alphabetic() {
                format!("[{}{}]", c.to_ascii_lowercase(), c.to_ascii_uppercase())
            } else {
                regex::escape(&c.to_string())
            }
        })
        .collect()
}

static PROXY_AUTH: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r#"(?:{}5{}?|{}{}?)://[^{sp}/?#<>"`]*@[^{sp}<>"`]*"#,
        ci("socks"),
        ci("h"),
        ci("http"),
        ci("s"),
        sp = JS_SPACE_CLASS
    ))
});
static UPSTREAM_SECRET: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r"(?:{}[{sp}]+[^{sp}]+|{}29\.[A-Za-z0-9._-]+|{}[0-9A-Za-z_-]{{20,}}|1//[A-Za-z0-9._-]{{20,}})",
        ci("bearer"),
        ci("ya"),
        ci("aiza"),
        sp = JS_SPACE_CLASS
    ))
});
static CONTROL_RUN: LazyLock<Regex> = LazyLock::new(|| re(r"[\x00-\x1f\x7f]+"));
static SPACE_RUN: LazyLock<Regex> = LazyLock::new(|| re(&format!("[{}]+", JS_SPACE_CLASS)));
static MODEL: LazyLock<Regex> = LazyLock::new(|| re(r"^[a-z0-9][a-z0-9._-]{0,99}$"));
static CODE: LazyLock<Regex> = LazyLock::new(|| re(r"^[a-z0-9][a-z0-9._-]{0,63}$"));
static PLAN_ID: LazyLock<Regex> = LazyLock::new(|| re(r"^[a-z0-9][a-z0-9._-]{0,63}$"));
static USAGE_SOURCE: LazyLock<Regex> = LazyLock::new(|| re(r"^[a-z0-9][a-z0-9_-]{0,47}$"));
static INFERENCE_TIMESTAMP: LazyLock<Regex> = LazyLock::new(|| {
    re(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d{1,6})?(?:Z|[+-]\d{2}:\d{2})$")
});
static TOS_DISABLED_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        "{}|{}|违反服务条款|因违反服务条款已停用",
        ci("terms of service"),
        ci("service has been disabled in this account")
    ))
});
static ACCOUNT_SUSPENDED_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r"(?-u:\b){acc}[{sp}]+(?:{hb}[{sp}]+|{is}[{sp}]+)?(?:{s}|{d}|{b})(?-u:\b)",
        acc = ci("account"),
        hb = ci("has been"),
        is = ci("is"),
        s = ci("suspended"),
        d = ci("disabled"),
        b = ci("banned"),
        sp = JS_SPACE_CLASS
    ))
});
static ORG_DISABLED_TEXT: LazyLock<Regex> =
    LazyLock::new(|| re(&ci("organization has been disabled")));
static SUSPEND: LazyLock<Regex> = LazyLock::new(|| re(&ci("suspend")));

/// `redactProxyAuth(value)`.
pub fn redact_proxy_auth(s: &str) -> String {
    PROXY_AUTH
        .replace_all(s, "[redacted proxy URL]")
        .into_owned()
}

/// `text(value, size = 128)`.
pub fn text(v: Option<&Value>, size: usize) -> Option<String> {
    match v {
        Some(Value::String(s)) if !s.is_empty() => Some(slice16(
            &crate::onboarding::redact(&redact_proxy_auth(s)),
            size,
        )),
        _ => None,
    }
}

pub fn text_v(v: Option<&Value>, size: usize) -> Value {
    text(v, size).map_or(Value::Null, Value::from)
}

/// `items(value, size, project)`: `slice(0, size).map(project).filter(Boolean)`.
pub fn items<F>(v: Option<&Value>, size: usize, mut project: F) -> Vec<Value>
where
    F: FnMut(&Value) -> Option<Value>,
{
    match v {
        Some(Value::Array(list)) => list
            .iter()
            .take(size)
            .filter_map(&mut project)
            .filter(truthy)
            .collect(),
        _ => Vec::new(),
    }
}

/// `modelName(model)`.
pub fn model_name(v: Option<&Value>) -> Option<String> {
    let s = v?.as_str()?;
    MODEL.is_match(s).then(|| s.to_owned())
}

/// `sanitizeUpstreamDetail(value, maxLen = 300)`.
pub fn sanitize_upstream_detail(v: Option<&Value>, max: usize) -> Option<String> {
    let s = v?.as_str()?;
    let r = redact_proxy_auth(s);
    let r = UPSTREAM_SECRET.replace_all(&r, "[redacted]");
    let r = CONTROL_RUN.replace_all(&r, " ");
    let r = SPACE_RUN.replace_all(&r, " ");
    let t = trim(&r);
    (!t.is_empty()).then(|| slice16(t, max))
}

fn is_fraction(v: Option<&Value>) -> bool {
    finite(v).is_some_and(|x| (0.0..=1.0).contains(&x))
}

/// `normalizeResetAt(value)`.
fn normalize_reset_at(v: Option<&Value>) -> Value {
    let Some(cleaned) = text(v, 128) else {
        return Value::Null;
    };
    match date_parse(&cleaned) {
        Some(ms) if ms <= 0.0 => Value::Null,
        _ => Value::from(cleaned),
    }
}

fn put(m: &mut Map<String, Value>, k: &str, v: impl Into<Value>) {
    m.insert(k.to_owned(), v.into());
}

fn code_of(v: Option<&Value>) -> Option<String> {
    let s = v?.as_str()?;
    CODE.is_match(s).then(|| s.to_owned())
}

fn str_in(v: Option<&Value>, set: &[&str]) -> Option<String> {
    let s = v?.as_str()?;
    set.contains(&s).then(|| s.to_owned())
}

pub const ACCOUNT_STATES: &[&str] = &["ok", "partial", "error", "reauth_required"];
pub const ACCOUNT_ELIGIBILITIES: &[&str] = &[
    "verification_required",
    "location_unsupported",
    "client_unsupported",
    "ineligible",
];
const PROVIDERS: &[&str] = &["google", "anthropic", "openai"];
const QUOTA_GROUPS: &[&str] = &["gemini", "gemini-argon-wtu", "3p"];

/// `appeal_url || validation_url` with JS `||`.
fn or_value<'a>(a: Option<&'a Value>, b: Option<&'a Value>) -> Option<&'a Value> {
    match a {
        Some(x) if truthy(x) => Some(x),
        _ => b,
    }
}

fn quota_window(w: &Value, period_key_fallback: bool) -> Option<Value> {
    let period = if period_key_fallback {
        or_value(w.get("window"), w.get("period"))
    } else {
        w.get("period")
    };
    let id = model_name(w.get("id"))?;
    let period = str_in(period, &["5h", "weekly"])?;
    let rf = w.get("remaining_fraction");
    if !(rf == Some(&Value::Null) || is_fraction(rf)) {
        return None;
    }
    let mut m = Map::new();
    put(&mut m, "id", id);
    put(&mut m, "period", period);
    m.insert(
        "remaining_fraction".into(),
        rf.cloned().unwrap_or(Value::Null),
    );
    m.insert("reset_at".into(), normalize_reset_at(w.get("reset_at")));
    Some(Value::Object(m))
}

/// `accountView(account)`.
pub fn account_view(account: Option<&Value>) -> Option<Value> {
    let a = account?;
    let state = str_in(a.get("state"), ACCOUNT_STATES)?;
    let current = state == "ok" || state == "partial";
    let eligibility = str_in(a.get("eligibility"), ACCOUNT_ELIGIBILITIES);
    let upstream_reason = normalize_google_upstream_reason(a.get("upstream_reason"));
    let validation_url = safe_google_validation_url(a.get("validation_url"));
    let appeal_url = safe_google_appeal_url(or_value(a.get("appeal_url"), a.get("validation_url")));
    let model_catalog = items(a.get("model_catalog"), 128, |e| {
        let id = model_name(e.get("id"))?;
        let provider = str_in(e.get("provider"), PROVIDERS)?;
        let group = str_in(e.get("quota_group"), QUOTA_GROUPS)?;
        let mut m = Map::new();
        put(&mut m, "id", id);
        put(&mut m, "provider", provider);
        put(&mut m, "quota_group", group);
        Some(Value::Object(m))
    });
    let error_code = code_of(a.get("error_code"));
    let error_message = text(a.get("error_message"), 240);
    let http_status = safe_int(a.get("http_status")).filter(|s| (0..=599).contains(s));
    let mut m = Map::new();
    put(&mut m, "state", state);
    m.insert("checked_at".into(), text_v(a.get("checked_at"), 128));
    m.insert(
        "data_at".into(),
        match text(a.get("data_at"), 128) {
            Some(t) => Value::from(t),
            None if current => text_v(a.get("checked_at"), 128),
            None => Value::Null,
        },
    );
    m.insert("email".into(), text_v(a.get("email"), 254));
    if let Some(t) = text(a.get("principal_email"), 254) {
        put(&mut m, "principal_email", t);
    }
    if let Some(t) = text(a.get("oauth_client_id"), 256) {
        put(&mut m, "oauth_client_id", t);
    }
    if let Some(Value::Bool(b)) = a.get("tos_accepted") {
        put(&mut m, "tos_accepted", *b);
    }
    if let Some(Value::Bool(b)) = a.get("is_gcp_tos") {
        put(&mut m, "is_gcp_tos", *b);
    }
    if a.get("has_firebase_id_token") == Some(&Value::Bool(true)) {
        put(&mut m, "has_firebase_id_token", true);
    }
    m.insert("project_id".into(), text_v(a.get("project_id"), 128));
    m.insert("region".into(), text_v(a.get("region"), 128));
    m.insert("plan".into(), text_v(a.get("plan"), 128));
    if let Some(p) = a
        .get("plan_id")
        .and_then(Value::as_str)
        .filter(|p| PLAN_ID.is_match(p))
    {
        put(&mut m, "plan_id", p);
    }
    m.insert("expires_at".into(), text_v(a.get("expires_at"), 128));
    if let Some(e) = eligibility {
        put(&mut m, "eligibility", e);
    }
    if let Some(r) = upstream_reason {
        put(&mut m, "upstream_reason", r);
    }
    if let Some(u) = validation_url {
        put(&mut m, "validation_url", u);
    }
    if let Some(u) = appeal_url {
        put(&mut m, "appeal_url", u);
    }
    if let Some(c) = error_code {
        put(&mut m, "error_code", c);
    }
    if let Some(e) = error_message {
        put(&mut m, "error_message", e);
    }
    if let Some(s) = http_status {
        put(&mut m, "http_status", s);
    }
    if !model_catalog.is_empty() {
        put(&mut m, "model_catalog", Value::Array(model_catalog));
    }
    let quotas = items(a.get("quotas"), 128, |q| {
        let model = model_name(q.get("model"))?;
        if !is_fraction(q.get("remaining_fraction")) {
            return None;
        }
        let mut o = Map::new();
        put(&mut o, "model", model);
        o.insert("remaining_fraction".into(), q["remaining_fraction"].clone());
        o.insert("reset_at".into(), normalize_reset_at(q.get("reset_at")));
        Some(Value::Object(o))
    });
    put(&mut m, "quotas", Value::Array(quotas));
    put(
        &mut m,
        "quota_groups",
        Value::Array(quota_groups(a.get("quota_groups"))),
    );
    let usage_groups = items(a.get("usage_groups"), 12, |g| {
        let name = text(g.get("name"), 128)?;
        let mut o = Map::new();
        put(&mut o, "name", name);
        if let Some(desc) = text(g.get("description"), 512) {
            put(&mut o, "description", desc);
        }
        let buckets = items(g.get("buckets"), 8, |b| quota_window(b, true));
        put(&mut o, "buckets", Value::Array(buckets));
        Some(Value::Object(o))
    });
    if !usage_groups.is_empty() {
        put(&mut m, "usage_groups", Value::Array(usage_groups));
    }
    if let Some(s) = a
        .get("usage_source")
        .and_then(Value::as_str)
        .filter(|s| USAGE_SOURCE.is_match(s))
    {
        put(&mut m, "usage_source", s);
    }
    if let Some(t) = text(a.get("usage_probed_at"), 128) {
        put(&mut m, "usage_probed_at", t);
    }
    if let Some(e) = object(a.get("usage_probe_error")) {
        let code = code_of(e.get("code"));
        let msg = text(e.get("message"), 240);
        let at = text(e.get("at"), 128);
        if code.is_some() || msg.is_some() || at.is_some() {
            let mut o = Map::new();
            if let Some(c) = code {
                put(&mut o, "code", c);
            }
            if let Some(x) = msg {
                put(&mut o, "message", x);
            }
            if let Some(x) = at {
                put(&mut o, "at", x);
            }
            put(&mut m, "usage_probe_error", Value::Object(o));
        }
    }
    let credits = items(a.get("credits"), 16, |c| {
        let ty = text(c.get("type"), 128)?;
        let amount = text(c.get("amount"), 128)?;
        let mut o = Map::new();
        put(&mut o, "type", ty);
        put(&mut o, "amount", amount);
        Some(Value::Object(o))
    });
    put(&mut m, "credits", Value::Array(credits));
    Some(Value::Object(m))
}

fn quota_groups(raw: Option<&Value>) -> Vec<Value> {
    let grouped = items(raw, 12, |g| {
        let name = text(g.get("name"), 128)?;
        let windows = items(g.get("windows"), 4, |w| quota_window(w, false));
        if windows.is_empty() {
            return None;
        }
        let mut o = Map::new();
        put(&mut o, "name", name);
        put(&mut o, "windows", Value::Array(windows));
        Some(Value::Object(o))
    });
    let Some(Value::Array(list)) = raw else {
        return grouped;
    };
    if !grouped.is_empty() {
        return grouped;
    }
    let mut by_group: Vec<(String, Vec<Value>)> = Vec::new();
    for bucket in list.iter().take(48) {
        let Some(w) = quota_window(bucket, true) else {
            continue;
        };
        let g_name = text(or_value(bucket.get("group"), bucket.get("name")), 128)
            .unwrap_or_else(|| "Gemini Models".to_owned());
        let idx = match by_group.iter().position(|(n, _)| *n == g_name) {
            Some(i) => i,
            None => {
                if by_group.len() >= 12 {
                    continue;
                }
                by_group.push((g_name, Vec::new()));
                by_group.len() - 1
            }
        };
        if by_group[idx].1.len() < 4 {
            by_group[idx].1.push(w);
        }
    }
    by_group
        .into_iter()
        .map(|(name, windows)| {
            let mut o = Map::new();
            put(&mut o, "name", name);
            put(&mut o, "windows", Value::Array(windows));
            Value::Object(o)
        })
        .collect()
}

/// `inferenceTimestamp(value)`.
fn inference_timestamp(v: Option<&Value>) -> Option<String> {
    let s = v?.as_str()?;
    (INFERENCE_TIMESTAMP.is_match(s) && date_parse(s).is_some()).then(|| s.to_owned())
}

/// `RUN_ERRORS` codes + the two inference-only ones.
fn is_inference_error_code(code: &str) -> bool {
    matches!(
        code,
        "gemini_inference_bad_input" | "gemini_native_bridge_timeout"
    ) || is_run_error(code)
}

/// `Object.hasOwn(RUN_ERRORS, code)`.
pub fn is_run_error(code: &str) -> bool {
    crate::view::run_error(code).is_some()
}

/// `RUN_ERRORS[code]` = (status, message).
pub fn run_error(code: &str) -> Option<(u16, &'static str)> {
    RUN_ERRORS
        .iter()
        .find(|(c, _, _)| *c == code)
        .map(|(_, s, m)| (*s, *m))
}

/// `lastInferenceView(value)`.
pub fn last_inference_view(v: Option<&Value>) -> Option<Value> {
    let v = v?;
    let state = str_in(
        v.get("state"),
        &["running", "completed", "failed", "cancelled"],
    )?;
    let model = model_name(v.get("model"))?;
    let started = inference_timestamp(v.get("started_at"))?;
    let finished = if state == "running" {
        None
    } else {
        Some(inference_timestamp(v.get("finished_at"))?)
    };
    let failed = state == "failed";
    let error_code = if failed || state == "cancelled" {
        v.get("error_code")
            .and_then(Value::as_str)
            .filter(|c| is_inference_error_code(c))
            .map(str::to_owned)
    } else {
        None
    };
    let mut m = Map::new();
    put(&mut m, "state", state);
    put(&mut m, "model", model);
    put(&mut m, "started_at", started);
    m.insert(
        "finished_at".into(),
        finished.map_or(Value::Null, Value::from),
    );
    m.insert(
        "error_code".into(),
        error_code.map_or(Value::Null, Value::from),
    );
    if failed {
        if let Some(d) = sanitize_upstream_detail(v.get("error_detail"), 300) {
            put(&mut m, "error_detail", d);
        }
        if let Some(r) = normalize_google_upstream_reason(v.get("upstream_reason")) {
            put(&mut m, "upstream_reason", r);
        }
        if let Some(u) = safe_google_validation_url(v.get("validation_url")) {
            put(&mut m, "validation_url", u);
        }
        if let Some(u) =
            safe_google_appeal_url(or_value(v.get("appeal_url"), v.get("validation_url")))
        {
            put(&mut m, "appeal_url", u);
        }
    }
    Some(Value::Object(m))
}

/// `cragLicenseView(value)`.
pub fn crag_license_view(v: Option<&Value>) -> Value {
    let Some(o) = object(v) else {
        return Value::Null;
    };
    let mut m = Map::new();
    put(
        &mut m,
        "product",
        text(o.get("product"), 32).unwrap_or_else(|| "craggemini".into()),
    );
    put(
        &mut m,
        "status",
        text(o.get("status"), 32).unwrap_or_else(|| "unlicensed".into()),
    );
    put(&mut m, "valid", o.get("valid") == Some(&Value::Bool(true)));
    if let Some(Value::Bool(b)) = o.get("seat_required") {
        put(&mut m, "seat_required", *b);
    }
    for (k, size) in [("binding", 32), ("kind", 32), ("scope", 32)] {
        if let Some(t) = text(o.get(k), size) {
            put(&mut m, k, t);
        }
    }
    if let Some(s) = safe_int(o.get("seat")).filter(|s| *s > 0) {
        put(&mut m, "seat", s);
    }
    for (k, size) in [("license_id", 128), ("payload_key_id", 64)] {
        if let Some(t) = text(o.get(k), size) {
            put(&mut m, k, t);
        }
    }
    if let Some(Value::Bool(b)) = o.get("sync_pending") {
        put(&mut m, "sync_pending", *b);
    }
    for k in ["issued_at", "not_before", "expires_at"] {
        if let Some(x) = safe_int(o.get(k)) {
            put(&mut m, k, x);
        }
    }
    for (k, size) in [("code", 64), ("message", 256)] {
        if let Some(t) = text(o.get(k), size) {
            put(&mut m, k, t);
        }
    }
    Value::Object(m)
}

fn nz(v: Option<&Value>) -> Option<&Value> {
    v.filter(|x| !x.is_null())
}

/// `Number(a ?? b ?? 0)`.
fn num_chain(a: Option<&Value>, b: Option<&Value>) -> f64 {
    match nz(a).or(nz(b)) {
        Some(x) => jsv::to_number(Some(x)),
        None => 0.0,
    }
}

/// `geminiUsageView(cost)`.
pub fn gemini_usage_view(cost: Option<&Value>) -> Value {
    let Some(c) = cost.filter(|c| truthy(c)) else {
        return Value::Null;
    };
    let today = c.get("today").filter(|t| matches!(t, Value::Object(_)));
    let tf = |k: &str| today.and_then(|t| t.get(k));
    let t_in = num_chain(c.get("today_input_tokens"), tf("input_tokens"));
    let t_out = num_chain(c.get("today_output_tokens"), tf("output_tokens"));
    let t_read = num_chain(c.get("today_cache_read_tokens"), tf("cache_read_tokens"));
    let t_write = num_chain(
        c.get("today_cache_creation_tokens"),
        tf("cache_creation_tokens"),
    );
    let prompt = t_in + t_read + t_write;
    let total = num_or0(c.get("input_tokens"))
        + num_or0(c.get("output_tokens"))
        + num_or0(c.get("cache_read_tokens"))
        + num_or0(c.get("cache_creation_tokens"));
    let mut m = Map::new();
    m.insert("requests".into(), number(num_or0(c.get("requests"))));
    m.insert(
        "today_cost".into(),
        number(num_chain(c.get("today_cost"), tf("total_cost"))),
    );
    m.insert(
        "today_requests".into(),
        number(num_chain(c.get("today_requests"), tf("requests"))),
    );
    m.insert(
        "today_tokens".into(),
        number(t_in + t_out + t_read + t_write),
    );
    m.insert("today_input_tokens".into(), number(t_in));
    m.insert("today_output_tokens".into(), number(t_out));
    m.insert("today_cache_read_tokens".into(), number(t_read));
    m.insert("today_cache_creation_tokens".into(), number(t_write));
    m.insert(
        "cache_hit_rate".into(),
        if prompt > 0.0 {
            number((t_read / prompt).min(1.0))
        } else {
            Value::Null
        },
    );
    for k in [
        "window_5h_cost",
        "window_5h_requests",
        "window_5h_tokens",
        "window_7d_cost",
        "window_7d_requests",
        "window_7d_success",
        "window_7d_errors",
        "window_7d_tokens",
        "total_cost",
    ] {
        m.insert(k.into(), number(num_or0(c.get(k))));
    }
    m.insert("total_tokens".into(), number(total));
    m.insert(
        "health_24h".into(),
        match c.get("health_24h") {
            Some(v @ Value::Array(_)) => v.clone(),
            _ => Value::Null,
        },
    );
    Value::Object(m)
}

const PERIOD_KEYS: [&str; 14] = [
    "requests",
    "success",
    "errors",
    "input_tokens",
    "output_tokens",
    "cache_read_tokens",
    "cache_creation_tokens",
    "prompt_tokens",
    "input_cost",
    "output_cost",
    "cache_read_cost",
    "cache_creation_cost",
    "total_cost",
    "unpriced",
];

/// `mergeGeminiPeriod(a, b)`.
fn merge_period(a: Option<&Value>, b: Option<&Value>) -> Value {
    let a = a.filter(|v| truthy(v));
    let b = b.filter(|v| truthy(v));
    match (a, b) {
        (None, None) => Value::Null,
        (None, Some(b)) => shallow_copy(b),
        (Some(a), None) => shallow_copy(a),
        (Some(a), Some(b)) => {
            let mut m = Map::new();
            for k in PERIOD_KEYS {
                m.insert(k.into(), number(num_or0(a.get(k)) + num_or0(b.get(k))));
            }
            Value::Object(m)
        }
    }
}

/// `{ ...v }`.
fn shallow_copy(v: &Value) -> Value {
    let mut m = Map::new();
    crate::panel::spread_into(&mut m, v);
    Value::Object(m)
}

fn pair_num(p: Option<&Value>, i: usize) -> f64 {
    num_or0(p.and_then(|p| p.get(i)))
}

/// `mergeHealth24h(a, b)`.
fn merge_health(a: Option<&Value>, b: Option<&Value>) -> Value {
    let pairs = |list: &Vec<Value>| -> Value {
        Value::Array(
            list.iter()
                .map(|p| {
                    Value::Array(vec![
                        number(pair_num(Some(p), 0)),
                        number(pair_num(Some(p), 1)),
                    ])
                })
                .collect(),
        )
    };
    match (a.and_then(Value::as_array), b.and_then(Value::as_array)) {
        (None, Some(b)) => pairs(b),
        (None, None) => Value::Null,
        (Some(a), None) => pairs(a),
        (Some(a), Some(b)) => {
            let len = a.len().max(b.len());
            Value::Array(
                (0..len)
                    .map(|i| {
                        Value::Array(vec![
                            number(pair_num(a.get(i), 0) + pair_num(b.get(i), 0)),
                            number(pair_num(a.get(i), 1) + pair_num(b.get(i), 1)),
                        ])
                    })
                    .collect(),
            )
        }
    }
}

/// `mergeGeminiBillingRows(prev, next, envId)`.
pub fn merge_billing_rows(prev: Option<&Value>, next: &Value, env_id: &str) -> Value {
    let Some(prev) = prev.filter(|p| truthy(p)) else {
        return next.clone();
    };
    let mut m = Map::new();
    crate::panel::spread_into(&mut m, prev);
    let today = merge_period(prev.get("today"), next.get("today"));
    let w5 = merge_period(prev.get("window_5h"), next.get("window_5h"));
    let w7 = merge_period(prev.get("window_7d"), next.get("window_7d"));
    let sum = |k: &str| number(num_or0(prev.get(k)) + num_or0(next.get(k)));
    let account = if prev.get("account_id").and_then(Value::as_str) == Some(env_id) {
        prev.get("account_id").cloned().unwrap_or(Value::Null)
    } else {
        match next.get("account_id") {
            Some(x) if truthy(x) => x.clone(),
            _ => prev.get("account_id").cloned().unwrap_or(Value::Null),
        }
    };
    m.insert("account_id".into(), account);
    m.insert("vm_id".into(), Value::from(format!("gemini:{env_id}")));
    for k in PERIOD_KEYS {
        m.insert(k.into(), sum(k));
    }
    m.insert("today".into(), today);
    m.insert("window_5h".into(), w5);
    m.insert("window_7d".into(), w7);
    let tsum = |k: &str, tk: &str| {
        let f = |row: &Value| {
            num_chain(
                row.get(k),
                row.get("today")
                    .filter(|t| !t.is_null())
                    .and_then(|t| t.get(tk)),
            )
        };
        number(f(prev) + f(next))
    };
    m.insert("today_cost".into(), tsum("today_cost", "total_cost"));
    m.insert("today_requests".into(), tsum("today_requests", "requests"));
    m.insert(
        "today_input_tokens".into(),
        tsum("today_input_tokens", "input_tokens"),
    );
    m.insert(
        "today_output_tokens".into(),
        tsum("today_output_tokens", "output_tokens"),
    );
    m.insert(
        "today_cache_read_tokens".into(),
        tsum("today_cache_read_tokens", "cache_read_tokens"),
    );
    m.insert(
        "today_cache_creation_tokens".into(),
        tsum("today_cache_creation_tokens", "cache_creation_tokens"),
    );
    for k in [
        "window_5h_cost",
        "window_5h_requests",
        "window_5h_tokens",
        "window_7d_cost",
        "window_7d_requests",
        "window_7d_success",
        "window_7d_errors",
        "window_7d_tokens",
    ] {
        m.insert(k.into(), sum(k));
    }
    m.insert(
        "health_24h".into(),
        merge_health(prev.get("health_24h"), next.get("health_24h")),
    );
    Value::Object(m)
}

/// Ordered `Map` stand-in (`new Map()` in Node): key, row.
pub type Rows = Vec<(String, Value)>;

/// `indexGeminiBillingAccountsAsync` over an already-fetched `billingStats` result:
/// (per-environment rows, lifetime rows by account id).
pub fn index_billing(billing: Option<&Value>, env_ids: &[String]) -> (Rows, Rows) {
    let mut by_env: Rows = Vec::new();
    let mut lifetime: Rows = Vec::new();
    let Some(b) = billing else {
        return (by_env, lifetime);
    };
    // Position of each key in the ordered rows: one lookup per billing row instead of a scan.
    let mut at: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    if let Some(list) = b.get("lifetime_accounts").and_then(Value::as_array) {
        for row in list {
            if let Some(id) = row.get("account_id").filter(|v| !v.is_null()) {
                let key = jsv::to_js_string(id);
                match at.get(&key) {
                    Some(&i) => lifetime[i].1 = row.clone(),
                    None => {
                        at.insert(key.clone(), lifetime.len());
                        lifetime.push((key, row.clone()));
                    }
                }
            }
        }
    }
    at.clear();
    let known: std::collections::HashSet<&str> = env_ids
        .iter()
        .map(|x| trim(x))
        .filter(|x| !x.is_empty())
        .collect();
    if let Some(list) = b.get("accounts").and_then(Value::as_array) {
        for row in list {
            let vm_id = row
                .get("vm_id")
                .and_then(Value::as_str)
                .map(trim)
                .unwrap_or("");
            if vm_id.is_empty() {
                continue;
            }
            let env_id = if let Some(rest) = vm_id.strip_prefix("gemini:") {
                trim(rest).to_owned()
            } else if known.contains(vm_id) {
                vm_id.to_owned()
            } else {
                String::new()
            };
            if env_id.is_empty() {
                continue;
            }
            match at.get(&env_id) {
                Some(&i) => {
                    let slot = &mut by_env[i];
                    slot.1 = merge_billing_rows(Some(&slot.1), row, &env_id);
                }
                None => {
                    let merged = merge_billing_rows(None, row, &env_id);
                    at.insert(env_id.clone(), by_env.len());
                    by_env.push((env_id, merged));
                }
            }
        }
    }
    (by_env, lifetime)
}

/// `geminiEmailOf(env)`.
pub fn gemini_email_of(env: &Value) -> Option<String> {
    let candidates = [
        env.get("email"),
        env.get("account").and_then(|a| a.get("email")),
        env.get("account").and_then(|a| a.get("principal_email")),
        env.get("computer_profile")
            .and_then(|p| p.get("account"))
            .and_then(|a| a.get("principal_email")),
    ];
    candidates
        .into_iter()
        .filter_map(|c| c.and_then(Value::as_str))
        .map(trim)
        .find(|s| !s.is_empty())
        .map(str::to_owned)
}

/// `isGeminiEnvCredentialHealthy(env)`.
pub fn is_env_credential_healthy(env: &Value) -> bool {
    if env.get("auth_state").and_then(Value::as_str) != Some("authorized") {
        return false;
    }
    match env.get("account").and_then(|a| a.get("state")) {
        None | Some(Value::Null) => true,
        Some(s) => !truthy(s) || matches!(s.as_str(), Some("ok" | "partial")),
    }
}

fn js_string_or_empty(v: Option<&Value>) -> String {
    match v {
        Some(x) if truthy(x) => jsv::to_js_string(x),
        _ => String::new(),
    }
}

/// `isConfirmedPermanentBan403({ code, upstreamReason, message }, code)` (error-policy.mjs:386).
pub fn is_confirmed_permanent_ban_403(code: &str, upstream_reason: &str, message: &str) -> bool {
    if code == "gemini_account_suspended" {
        return true;
    }
    let reason = trim(upstream_reason).to_uppercase();
    if reason == "ACCOUNT_SUSPENDED" {
        return true;
    }
    // Terms the client cannot present ("Terms of service ..." in the text) are not a ban.
    if reason == "GOOGLE_TOS_NOT_SUPPORTED_BY_CLIENT" {
        return false;
    }
    let texts = TOS_DISABLED_TEXT.is_match(message)
        || ACCOUNT_SUSPENDED_TEXT.is_match(message)
        || ORG_DISABLED_TEXT.is_match(message);
    if code == "gemini_account_ineligible" {
        return reason == "TOS_VIOLATION" || texts;
    }
    if code == "gemini_account_verification_required" || code == "gemini_location_unsupported" {
        return false;
    }
    reason == "TOS_VIOLATION" || texts
}

/// `confirmedGeminiCheckBanReason(account)`.
pub fn confirmed_check_ban_reason(account: Option<&Value>) -> Option<&'static str> {
    let a = account?;
    if !matches!(a, Value::Object(_) | Value::Array(_)) {
        return None;
    }
    let err_code = trim(&js_string_or_empty(a.get("error_code"))).to_lowercase();
    let upstream = trim(&js_string_or_empty(or_value(
        a.get("upstream_reason"),
        a.get("reason"),
    )))
    .to_uppercase();
    let err_msg = trim(&js_string_or_empty(a.get("error_message"))).to_owned();
    if err_code == "gemini_account_suspended"
        || err_code == "account_suspended"
        || upstream == "ACCOUNT_SUSPENDED"
    {
        return Some("account_suspended");
    }
    if err_code == "account_tos_disabled"
        || err_code == "tos_violation"
        || upstream == "TOS_VIOLATION"
    {
        return Some("account_tos_disabled");
    }
    let code = if !err_code.is_empty() {
        err_code.clone()
    } else if a.get("eligibility").and_then(Value::as_str) == Some("ineligible") {
        "gemini_account_ineligible".to_owned()
    } else {
        String::new()
    };
    if is_confirmed_permanent_ban_403(&code, &upstream, &err_msg) {
        let hay = format!("{err_code} {upstream} {err_msg}");
        return Some(if SUSPEND.is_match(&hay) {
            "account_suspended"
        } else {
            "account_tos_disabled"
        });
    }
    None
}

/// `probeView(result)`.
pub fn probe_view(result: &Value) -> Result<Value, PanelError> {
    let Some(ok) = result.get("ok").and_then(Value::as_bool) else {
        return Err(PanelError::protocol());
    };
    let mut m = Map::new();
    put(&mut m, "ok", ok);
    m.insert(
        "latency_ms".into(),
        match finite(result.get("latency_ms")) {
            Some(x) if x >= 0.0 => result["latency_ms"].clone(),
            _ => Value::Null,
        },
    );
    if !ok {
        put(&mut m, "code", "gemini_proxy_probe_failed");
    }
    Ok(Value::Object(m))
}

/// `runView(result)`.
pub fn run_view(result: &Value) -> Result<Value, PanelError> {
    let state = str_in(result.get("state"), &["running", "completed", "failed"]);
    let (Some(state), Some(text)) = (state, result.get("text").and_then(Value::as_str)) else {
        return Err(PanelError::protocol());
    };
    let mut view = Map::new();
    put(&mut view, "state", state.clone());
    put(
        &mut view,
        "text",
        slice16(&redact_proxy_auth(text), 16 * 1024),
    );
    let mut usage = Map::new();
    for k in ["input_tokens", "output_tokens", "total_tokens"] {
        if let Some(n) = safe_int(result.get("usage").and_then(|u| u.get(k))).filter(|n| *n >= 0) {
            put(&mut usage, k, n);
        }
    }
    if !usage.is_empty() {
        put(&mut view, "usage", Value::Object(usage));
    }
    if state == "failed" {
        let err = result.get("error");
        let ef = |k: &str| err.and_then(|e| e.get(k));
        let code = ef("code")
            .and_then(Value::as_str)
            .filter(|c| is_run_error(c))
            .unwrap_or("gemini_inference_failed")
            .to_owned();
        let upstream = normalize_google_upstream_reason(ef("upstream_reason"));
        let detail = sanitize_upstream_detail(ef("message"), 300).filter(|d| *d != code);
        let validation = safe_google_validation_url(ef("validation_url"));
        let appeal = safe_google_appeal_url(or_value(ef("appeal_url"), ef("validation_url")));
        let message = if code == "gemini_account_ineligible"
            && upstream.as_deref() == Some("TOS_VIOLATION")
        {
            "Google 因违反服务条款已停用该账号的 Antigravity 服务（403 TOS_VIOLATION），请通过申诉链接提交复核或更换其他健康账号"
        } else {
            run_error(&code).map_or("", |(_, m)| m)
        };
        let mut e = Map::new();
        put(&mut e, "code", code);
        put(&mut e, "message", message);
        if let Some(d) = detail {
            put(&mut e, "detail", d);
        }
        if let Some(r) = upstream {
            put(&mut e, "upstream_reason", r);
        }
        if let Some(u) = validation {
            put(&mut e, "validation_url", u);
        }
        if let Some(u) = appeal {
            put(&mut e, "appeal_url", u);
        }
        put(&mut view, "error", Value::Object(e));
    }
    Ok(Value::Object(view))
}

pub use crate::run_errors::RUN_ERRORS;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_terms_rejection_is_not_a_ban() {
        let msg = "Terms of service are not supported by this client";
        assert!(!is_confirmed_permanent_ban_403(
            "gemini_client_unsupported",
            "GOOGLE_TOS_NOT_SUPPORTED_BY_CLIENT",
            msg
        ));
        assert!(is_confirmed_permanent_ban_403(
            "gemini_client_unsupported",
            "TOS_VIOLATION",
            msg
        ));
    }
}
