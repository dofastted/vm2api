//! Gemini slot preferences (gemini/slot-prefs.mjs `createGeminiSlotPrefs`): operator toggles,
//! priority, weight, display name, slot code, telemetry override, the persisted unschedulable
//! fault, the auto-stop record and the manual subscription expiry, stored under the settings key
//! `gemini_slot_prefs` (+ `gemini_config` for the panel-wide telemetry default).
//!
//! Also the helpers it shares with the panel: `sanitizeAutoStop` / `summarizeAutoStop` /
//! `buildAutoStopCancelled` (vm/dead-slot-reaper.mjs) and `parseSubscriptionExpiresAt` /
//! `normalizeSubscriptionAccountKey` / `resolveEffectiveSubscriptionExpiry`
//! (vm/subscription-expiry.mjs).

use crate::jsv::{self, date_parse, iso, object, safe_int, slice16, to_js_string, trim};
use parking_lot::Mutex;
use regex::Regex;
use serde_json::{Map, Value};
use std::sync::{Arc, LazyLock};

pub const GEMINI_SLOT_PREFS_KEY: &str = "gemini_slot_prefs";
pub const GEMINI_CONFIG_KEY: &str = "gemini_config";
pub const DEFAULT_GEMINI_SCHEDULE_LEVEL: i64 = 5;
pub const DEFAULT_GEMINI_WEIGHT: i64 = 10;
pub const GEMINI_DEFAULT_PLATFORM: &str = "windows";
pub const GEMINI_FALLBACK_GEOS: [&str; 3] = ["New York", "Los Angeles", "Oregon"];
/// `DEFAULT_DEAD_SLOT_REAP_CONFIG.delay_sec`.
pub const DEFAULT_REAP_DELAY_SEC: f64 = 3600.0;

static REASON_CODE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9._-]{0,63}$").expect("reason regex"));
static SLOT_CODE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^g-\d{2,}$").expect("slot code regex"));
static SAFE_UPSTREAM_REASON: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Z][A-Z0-9_]{1,63}$").expect("upstream reason regex"));
static SAFE_FORMS_PATH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/[A-Za-z0-9_-]{6,64}$").expect("forms path regex"));
static DIGITS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d+$").expect("digits regex"));

/// `{ ok: false }` of a JS parse result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Invalid;

/// A JS `{ ok, value }` parse result.
pub type Parsed<T> = Result<Option<T>, Invalid>;

/// `normalizeGoogleUpstreamReason`.
pub fn normalize_google_upstream_reason(v: Option<&Value>) -> Option<String> {
    let token = trim(v?.as_str()?).to_uppercase();
    SAFE_UPSTREAM_REASON.is_match(&token).then_some(token)
}

fn whatwg(v: &str) -> Option<url::Url> {
    url::Url::parse(trim(v)).ok()
}

/// `url.username || url.password || url.hash` (empty strings are falsy in JS).
fn has_credentials_or_hash(u: &url::Url) -> bool {
    !u.username().is_empty()
        || u.password().is_some_and(|p| !p.is_empty())
        || u.fragment().is_some_and(|f| !f.is_empty())
}

fn origin_of(u: &url::Url) -> String {
    u.origin().ascii_serialization()
}

fn safe_url_secret_re() -> &'static Regex {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?i)bearer\s+\S+|(?:ya29\.|1//|4/0|AIza|eyJ[\w-]+\.)[^\s"'<>]*|postgres(?:ql)?://[^\s"'<>]+|[a-z][a-z0-9+.-]*://[^\s/"'<>]*@[^\s"'<>]*"#,
        )
        .expect("url secret regex")
    });
    &RE
}

fn percent_decode_once_strict(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let h1 = bytes[i + 1];
            let h2 = bytes[i + 2];
            let d1 = (h1 as char).to_digit(16)?;
            let d2 = (h2 as char).to_digit(16)?;
            let val = ((d1 << 4) | d2) as u8;
            if val <= 0x1F || val == 0x7F {
                return None;
            }
            out.push(val);
            i += 3;
        } else {
            out.push(b);
            i += 1;
        }
    }
    let decoded = String::from_utf8(out).ok()?;
    if decoded.chars().any(|c| c.is_control()) {
        return None;
    }
    Some(decoded)
}

fn has_url_secret_or_bad_encoding(value: &str) -> bool {
    let re = safe_url_secret_re();
    let mut cur = value.to_owned();
    for _ in 0..3 {
        if re.is_match(&cur) {
            return true;
        }
        let Some(nxt) = percent_decode_once_strict(&cur) else {
            return true;
        };
        if nxt == cur {
            break;
        }
        cur = nxt;
    }
    re.is_match(&cur)
}

fn has_unicode_escape(s: &str) -> bool {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\\u[0-9a-fA-F]{4}").expect("unicode escape regex"));
    RE.is_match(s)
}

fn has_explicit_authority_port_or_cred(raw_https_url: &str) -> bool {
    let Some(rest) = raw_https_url.strip_prefix("https://") else {
        return true;
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let auth = &rest[..end];
    auth.is_empty() || auth.contains('@') || auth.contains(':')
}

fn is_forbidden_action_query_key(lower_key: &str) -> bool {
    matches!(
        lower_key,
        "code"
            | "access_token"
            | "refresh_token"
            | "id_token"
            | "client_secret"
            | "password"
            | "token"
            | "oauth_token"
            | "redirect_uri"
            | "redirect"
            | "redirect_url"
            | "return_to"
            | "next"
            | "dest"
            | "destination"
            | "url"
            | "target"
            | "callback"
            | "post_logout_redirect_uri"
    )
}

fn is_google_continue_host(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    h == "google.com" || h.ends_with(".google.com") || h.ends_with(".google")
}

fn validate_action_path(path: &str, allow_empty: bool) -> bool {
    static PATH_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^/[A-Za-z0-9._~/-]+$").expect("path regex"));
    static CONTINUE_PATH_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^/[A-Za-z0-9._~/-]*$").expect("continue path regex"));
    if path.is_empty() {
        return allow_empty;
    }
    let matches_re = if allow_empty {
        CONTINUE_PATH_RE.is_match(path)
    } else {
        PATH_RE.is_match(path)
    };
    matches_re
        && !path.contains("//")
        && !path.contains('\\')
        && !path.split('/').any(|seg| seg == "..")
}

fn validate_google_action_query(query: &str, depth: u8) -> bool {
    static RAW_KEY_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[A-Za-z0-9._~+%-]+$").expect("raw key regex"));
    static RAW_VAL_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[A-Za-z0-9._~:/?@!$'()*+,;=%-]+$").expect("raw val regex"));
    static DECODED_KEY_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[A-Za-z][A-Za-z0-9_.-]{0,63}$").expect("decoded key regex"));
    if query.is_empty() {
        return true;
    }
    for segment in query.split('&') {
        let (raw_key, raw_val) = match segment.split_once('=') {
            Some((k, v)) => (k, v),
            None => {
                if segment.eq_ignore_ascii_case("authuser") {
                    continue;
                }
                return false;
            }
        };
        if raw_val.is_empty() {
            if raw_key.eq_ignore_ascii_case("authuser") {
                continue;
            }
            return false;
        }
        if raw_key.is_empty() || !RAW_KEY_RE.is_match(raw_key) || !RAW_VAL_RE.is_match(raw_val) {
            return false;
        }
        let mut decoded_key = raw_key.to_owned();
        for _ in 0..3 {
            let Some(nxt) = percent_decode_once_strict(&decoded_key) else {
                return false;
            };
            if nxt == decoded_key {
                break;
            }
            decoded_key = nxt;
        }
        if !DECODED_KEY_RE.is_match(&decoded_key) {
            return false;
        }
        let lower_key = decoded_key.to_ascii_lowercase();
        if is_forbidden_action_query_key(&lower_key) {
            return false;
        }
        if lower_key == "continue" || lower_key == "followup" {
            if depth >= 2 {
                return false;
            }
            let Some(target) = percent_decode_once_strict(raw_val) else {
                return false;
            };
            if target.is_empty()
                || target.contains('#')
                || target.chars().any(|c| c.is_whitespace() || c.is_control())
                || has_unicode_escape(&target)
                || !target.starts_with("https://")
                || has_explicit_authority_port_or_cred(&target)
            {
                return false;
            }
            let Some(sub) = whatwg(&target) else {
                return false;
            };
            if sub.scheme() != "https"
                || has_credentials_or_hash(&sub)
                || sub.port().is_some()
                || !sub.host_str().is_some_and(is_google_continue_host)
                || !validate_action_path(sub.path(), true)
                || has_url_secret_or_bad_encoding(&target)
            {
                return false;
            }
            if let Some(sub_q) = sub.query()
                && !validate_google_action_query(sub_q, depth + 1)
            {
                return false;
            }
        } else {
            let mut rounds = Vec::with_capacity(4);
            rounds.push(raw_val.to_owned());
            let mut cur = raw_val.to_owned();
            for _ in 0..3 {
                let Some(nxt) = percent_decode_once_strict(&cur) else {
                    return false;
                };
                rounds.push(nxt.clone());
                if nxt == cur {
                    break;
                }
                cur = nxt;
            }
            let sec_re = safe_url_secret_re();
            for item in &rounds {
                let lower = item.to_ascii_lowercase();
                if lower.contains("http://")
                    || lower.contains("https://")
                    || lower.contains("//")
                    || lower.contains("javascript:")
                    || lower.contains("data:")
                    || sec_re.is_match(item)
                {
                    return false;
                }
            }
        }
    }
    true
}

fn safe_action_url(s: &str) -> Option<url::Url> {
    let s = trim(s);
    if s.is_empty()
        || jsv::len16(s) > 2048
        || s.contains('#')
        || s.chars().any(|c| c.is_whitespace() || c.is_control())
        || has_unicode_escape(s)
        || !s.starts_with("https://")
        || has_explicit_authority_port_or_cred(s)
    {
        return None;
    }
    let u = whatwg(s)?;
    if u.scheme() != "https" || has_credentials_or_hash(&u) || u.port().is_some() {
        return None;
    }
    let origin = origin_of(&u);
    if !matches!(
        origin.as_str(),
        "https://accounts.google.com" | "https://support.google.com" | "https://forms.gle"
    ) {
        return None;
    }
    if u.path().to_ascii_lowercase().starts_with("/o/oauth2/")
        || !validate_action_path(u.path(), false)
        || has_url_secret_or_bad_encoding(s)
    {
        return None;
    }
    if let Some(q) = u.query()
        && !validate_google_action_query(q, 0)
    {
        return None;
    }
    Some(u)
}

/// `safeGoogleValidationUrl`.
pub fn safe_google_validation_url(v: Option<&Value>) -> Option<String> {
    let s = v?.as_str()?;
    if s.is_empty() || jsv::len16(s) > 2048 {
        return None;
    }
    let u = safe_action_url(s)?;
    if origin_of(&u) != "https://accounts.google.com" || has_credentials_or_hash(&u) {
        return None;
    }
    Some(u.to_string())
}

/// `safeGoogleAppealUrl`.
pub fn safe_google_appeal_url(v: Option<&Value>) -> Option<String> {
    let s = v?.as_str()?;
    if s.is_empty() || jsv::len16(s) > 2048 {
        return None;
    }
    let u = safe_action_url(s)?;
    if has_credentials_or_hash(&u) {
        return None;
    }
    let origin = origin_of(&u);
    if origin == "https://forms.gle"
        && SAFE_FORMS_PATH.is_match(u.path())
        && u.query().is_none_or(str::is_empty)
    {
        return Some(u.to_string());
    }
    if origin == "https://support.google.com" {
        return Some(u.to_string());
    }
    None
}

fn nullish_or_empty(v: Option<&Value>) -> bool {
    matches!(v, None | Some(Value::Null)) || v.and_then(Value::as_str) == Some("")
}

/// `parseGeminiSlotCode`.
pub fn parse_slot_code(v: Option<&Value>) -> Parsed<String> {
    if nullish_or_empty(v) {
        return Ok(None);
    }
    let Some(s) = v.and_then(Value::as_str) else {
        return Err(Invalid);
    };
    let t = trim(s).to_lowercase();
    if t.is_empty() {
        return Ok(None);
    }
    if !SLOT_CODE.is_match(&t) {
        return Err(Invalid);
    }
    Ok(Some(t))
}

/// Integer parse shared by slot seq / level / weight: digit strings or safe integers.
fn int_like(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::String(s) if DIGITS.is_match(trim(s)) => trim(s).parse::<f64>().ok(),
        Value::Number(n) => n.as_f64(),
        _ => None,
    }
}

fn safe(x: f64) -> bool {
    x.fract() == 0.0 && x.abs() <= 9_007_199_254_740_991.0
}

/// `parseGeminiSlotSeq`.
pub fn parse_slot_seq(v: Option<&Value>) -> Parsed<i64> {
    if nullish_or_empty(v) {
        return Ok(None);
    }
    match int_like(v) {
        Some(n) if safe(n) && n >= 1.0 => Ok(Some(n as i64)),
        _ => Err(Invalid),
    }
}

/// `parseGeminiTelemetryEnabled`.
pub fn parse_telemetry_enabled(v: Option<&Value>) -> Parsed<bool> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        _ => Err(Invalid),
    }
}

/// `parseGeminiScheduleLevel` (`undefined` is not accepted: it falls to the integer test).
pub fn parse_schedule_level(v: Option<&Value>) -> Parsed<i64> {
    match v {
        Some(Value::Null) => return Ok(None),
        Some(Value::String(s)) if s.is_empty() || s == "auto" => return Ok(None),
        _ => {}
    }
    match int_like(v) {
        Some(n) if safe(n) && (1.0..=10.0).contains(&n) => Ok(Some(n as i64)),
        _ => Err(Invalid),
    }
}

/// `parseGeminiWeight`.
pub fn parse_weight(v: Option<&Value>) -> Parsed<i64> {
    if nullish_or_empty(v) {
        return Ok(None);
    }
    match int_like(v) {
        Some(n) if safe(n) && (1.0..=100.0).contains(&n) => Ok(Some(n as i64)),
        _ => Err(Invalid),
    }
}

/// `parseGeminiDisplayName` (`undefined` is invalid).
pub fn parse_display_name(v: Option<&Value>) -> Parsed<String> {
    match v {
        Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let t = trim(s);
            if t.is_empty() {
                Ok(None)
            } else if jsv::len16(t) > 80 {
                Err(Invalid)
            } else {
                Ok(Some(t.to_owned()))
            }
        }
        _ => Err(Invalid),
    }
}

/// `sanitizeGeminiConfig`.
pub fn sanitize_config(raw: Option<&Value>) -> Value {
    let telemetry = raw
        .and_then(|r| r.get("telemetry_enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mut m = Map::new();
    m.insert("telemetry_enabled".into(), Value::Bool(telemetry));
    m.insert(
        "default_platform".into(),
        Value::from(GEMINI_DEFAULT_PLATFORM),
    );
    m.insert(
        "fallback_geos".into(),
        Value::Array(
            GEMINI_FALLBACK_GEOS
                .iter()
                .map(|g| Value::from(*g))
                .collect(),
        ),
    );
    Value::Object(m)
}

/// `resolveEffectiveTelemetryEnabled`.
pub fn resolve_effective_telemetry(env: Option<bool>, global: Option<&Value>) -> bool {
    if let Some(b) = env {
        return b;
    }
    global
        .and_then(|g| g.get("telemetry_enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

/// `isTransientUnschedulableReason`.
pub fn is_transient_reason(reason: &str) -> bool {
    matches!(
        trim(reason).to_lowercase().as_str(),
        "upstream_502" | "proxy_502" | "quota_exhausted_paused"
    )
}

/// `String(v || '')`.
fn string_or_empty(v: Option<&Value>) -> String {
    match v {
        Some(x) if jsv::truthy(x) => to_js_string(x),
        _ => String::new(),
    }
}

/// `transientMarkExpired(unsched)`.
fn transient_mark(unsched: Option<&Value>) -> bool {
    match unsched {
        Some(u) if jsv::truthy(u) => is_transient_reason(&string_or_empty(u.get("reason"))),
        _ => false,
    }
}

fn lower_trim_str(v: Option<&Value>) -> String {
    v.and_then(Value::as_str)
        .map(|s| trim(s).to_lowercase())
        .unwrap_or_default()
}

/// `sanitizeUnschedulable` (`now` = `new Date().toISOString()` for a missing `at`).
pub fn sanitize_unschedulable(raw: Option<&Value>, now_ms: i64) -> Option<Value> {
    let raw = object(raw)?;
    let reason = lower_trim_str(raw.get("reason"));
    if !REASON_CODE.is_match(&reason) || is_transient_reason(&reason) {
        return None;
    }
    let detail = raw
        .get("detail")
        .and_then(Value::as_str)
        .map(trim)
        .filter(|s| !s.is_empty())
        .map(|s| slice16(s, 240));
    let at = raw
        .get("at")
        .and_then(Value::as_str)
        .map(trim)
        .filter(|s| !s.is_empty())
        .map(|s| slice16(s, 64))
        .unwrap_or_else(|| iso(now_ms as f64).unwrap_or_default());
    let mut out = Map::new();
    out.insert("reason".into(), Value::from(reason));
    out.insert("at".into(), Value::from(at));
    if let Some(d) = detail {
        out.insert("detail".into(), Value::from(crate::onboarding::redact(&d)));
    }
    if let Some(s) = safe_int(raw.get("upstream_status"))
        && (100..=599).contains(&s)
    {
        out.insert("upstream_status".into(), Value::from(s));
    }
    if let Some(code) = raw.get("error_code").and_then(Value::as_str) {
        let c = trim(code).to_lowercase();
        if REASON_CODE.is_match(&c) {
            out.insert("error_code".into(), Value::from(c));
        }
    }
    if let Some(r) = normalize_google_upstream_reason(raw.get("upstream_reason")) {
        out.insert("upstream_reason".into(), Value::from(r));
    }
    if let Some(u) = safe_google_validation_url(raw.get("validation_url")) {
        out.insert("validation_url".into(), Value::from(u));
    }
    let appeal_src = match raw.get("appeal_url") {
        Some(v) if jsv::truthy(v) => Some(v),
        _ => raw.get("validation_url"),
    };
    if let Some(u) = safe_google_appeal_url(appeal_src) {
        out.insert("appeal_url".into(), Value::from(u));
    }
    if let Some(p) = raw.get("pause_until").and_then(Value::as_str)
        && date_parse(trim(p)).is_some()
    {
        out.insert("pause_until".into(), Value::from(slice16(trim(p), 64)));
    }
    Some(Value::Object(out))
}

// ---- dead-slot-reaper.mjs helpers -------------------------------------------------------------

/// `cleanStr(val, maxLen)`.
pub fn clean_str(v: Option<&Value>, max: usize) -> Option<String> {
    let v = v?;
    if v.is_null() {
        return None;
    }
    let s = to_js_string(v);
    let t = trim(&s);
    (!t.is_empty()).then(|| slice16(t, max))
}

/// `cleanDetail(val)`.
pub fn clean_detail(v: Option<&Value>) -> Option<String> {
    let v = v?;
    let raw = match v {
        Value::Null => return None,
        Value::String(s) => s.clone(),
        Value::Object(m) => {
            let pick = ["message", "detail", "error", "description", "code"]
                .iter()
                .find_map(|k| m.get(*k).filter(|x| jsv::truthy(x)));
            pick.map(to_js_string).unwrap_or_default()
        }
        Value::Array(_) => {
            // typeof [] === 'object': no message/detail/... props -> ''.
            String::new()
        }
        other => to_js_string(other),
    };
    let t = trim(&raw);
    (!t.is_empty()).then(|| slice16(t, 300))
}

/// `toIsoOrNull(val)`.
pub fn to_iso_or_null(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::String(s) if !trim(s).is_empty() => date_parse(trim(s)).and_then(iso),
        Value::Number(n) => {
            let x = n.as_f64()?;
            (x.is_finite() && x > 0.0).then(|| iso(x.floor())).flatten()
        }
        _ => None,
    }
}

/// `clampSeconds(value, min, max, fallback)`.
pub fn clamp_seconds(v: Option<&Value>, min: f64, max: f64, fallback: f64) -> f64 {
    let n = jsv::to_number(v);
    if !n.is_finite() || n <= 0.0 {
        return fallback;
    }
    let c = n.max(min).min(max);
    if c >= 1.0 {
        vm2_catalog::gemini_policy::js::math_round(c)
    } else {
        c
    }
}

/// `sanitizeAutoStop(raw)`.
pub fn sanitize_auto_stop(raw: Option<&Value>) -> Option<Value> {
    let raw = object(raw)?;
    let state = lower_trim_str(raw.get("state"));
    if !matches!(state.as_str(), "pending" | "completed" | "cancelled") {
        return None;
    }
    let reason = lower_trim_str(raw.get("reason"));
    if !REASON_CODE.is_match(&reason) {
        return None;
    }
    let detected = to_iso_or_null(raw.get("detected_at"))?;
    let due = to_iso_or_null(raw.get("due_at"))?;
    let opt = |s: Option<String>| s.map_or(Value::Null, Value::from);
    let mut out = Map::new();
    out.insert("state".into(), Value::from(state));
    out.insert("reason".into(), Value::from(reason));
    out.insert("detected_at".into(), Value::from(detected));
    out.insert("due_at".into(), Value::from(due));
    out.insert(
        "delay_sec".into(),
        jsv::number(clamp_seconds(
            raw.get("delay_sec"),
            0.01,
            30.0 * 86_400.0,
            DEFAULT_REAP_DELAY_SEC,
        )),
    );
    let attempts = safe_int(raw.get("attempts"))
        .filter(|a| *a >= 0)
        .unwrap_or(0);
    out.insert("attempts".into(), Value::from(attempts));
    out.insert(
        "last_attempt_at".into(),
        opt(to_iso_or_null(raw.get("last_attempt_at"))),
    );
    out.insert(
        "last_error".into(),
        opt(clean_detail(raw.get("last_error"))),
    );
    out.insert(
        "stopped_at".into(),
        opt(to_iso_or_null(raw.get("stopped_at"))),
    );
    out.insert(
        "cancelled_at".into(),
        opt(to_iso_or_null(raw.get("cancelled_at"))),
    );
    if let Some(d) = clean_detail(raw.get("detail")) {
        out.insert("detail".into(), Value::from(d));
    }
    if let Some(u) = to_iso_or_null(raw.get("unschedulable_at")) {
        out.insert("unschedulable_at".into(), Value::from(u));
    }
    if let Some(c) = clean_str(raw.get("cancelled_by"), 64) {
        out.insert("cancelled_by".into(), Value::from(c));
    }
    if let Some(c) = clean_str(raw.get("cancel_reason"), 64) {
        out.insert("cancel_reason".into(), Value::from(c));
    }
    Some(Value::Object(out))
}

/// `summarizeAutoStop(autoStop, nowMs)`.
pub fn summarize_auto_stop(auto_stop: Option<&Value>, now_ms: i64) -> Value {
    let Some(clean) = sanitize_auto_stop(auto_stop) else {
        return Value::Null;
    };
    let state = clean["state"].as_str().unwrap_or("").to_owned();
    let remaining = if state == "pending" {
        match clean["due_at"].as_str().and_then(date_parse) {
            Some(due) => Value::from(((due - now_ms as f64) / 1000.0).ceil().max(0.0) as i64),
            None => Value::from(0),
        }
    } else {
        Value::Null
    };
    let mut m = Map::new();
    m.insert("state".into(), Value::from(state));
    m.insert("reason".into(), clean["reason"].clone());
    m.insert("detected_at".into(), clean["detected_at"].clone());
    m.insert("due_at".into(), clean["due_at"].clone());
    m.insert("remaining_sec".into(), remaining);
    m.insert("stopped_at".into(), clean["stopped_at"].clone());
    m.insert("cancelled_at".into(), clean["cancelled_at"].clone());
    m.insert("attempts".into(), clean["attempts"].clone());
    m.insert("last_error".into(), clean["last_error"].clone());
    Value::Object(m)
}

/// `buildAutoStopCancelled(existing, { actor, reason, now })`.
pub fn build_auto_stop_cancelled(
    existing: Option<&Value>,
    actor: &str,
    reason: &str,
    now_ms: i64,
) -> Option<Value> {
    let mut m = match sanitize_auto_stop(existing)? {
        Value::Object(m) => m,
        _ => return None,
    };
    if m.get("state").and_then(Value::as_str) != Some("pending") {
        return None;
    }
    m.insert("state".into(), Value::from("cancelled"));
    m.insert(
        "cancelled_at".into(),
        Value::from(iso(now_ms as f64).unwrap_or_default()),
    );
    m.insert(
        "cancelled_by".into(),
        Value::from(clean_str(Some(&Value::from(actor)), 64).unwrap_or_else(|| "operator".into())),
    );
    m.insert(
        "cancel_reason".into(),
        Value::from(
            clean_str(Some(&Value::from(reason)), 64).unwrap_or_else(|| "operator_cancel".into()),
        ),
    );
    Some(Value::Object(m))
}

// ---- subscription-expiry.mjs -------------------------------------------------------------------

pub const EXPIRY_ERROR: &str = "订阅到期时间必须是 YYYY-MM-DD 或有效的 ISO 时间戳";
const MIN_EXPIRY_MS: f64 = 946_684_800_000.0;
const MAX_EXPIRY_MS: f64 = 4_133_980_799_999.0;

fn valid_calendar_date(y: &str, m: &str, d: &str) -> Option<String> {
    let (y, m, d): (i64, i64, i64) = (y.parse().ok()?, m.parse().ok()?, d.parse().ok()?);
    if !(2000..=2100).contains(&y) || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let s = format!("{y:04}-{m:02}-{d:02}");
    date_parse(&s)?;
    Some(s)
}

/// `parseSubscriptionExpiresAt(value)`: `Err(message)` for `{ ok: false, error }`.
pub fn parse_subscription_expires_at(v: Option<&Value>) -> Result<Option<String>, &'static str> {
    static CAL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(\d{4})-(\d{2})-(\d{2})$").expect("cal regex"));
    static PREFIX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(\d{4})-(\d{2})-(\d{2})[T ]").expect("prefix regex"));
    match v {
        Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let t = trim(s);
            if t.is_empty() {
                return Ok(None);
            }
            if let Some(c) = CAL.captures(t) {
                return valid_calendar_date(&c[1], &c[2], &c[3])
                    .map(Some)
                    .ok_or(EXPIRY_ERROR);
            }
            let Some(c) = PREFIX.captures(t) else {
                return Err(EXPIRY_ERROR);
            };
            valid_calendar_date(&c[1], &c[2], &c[3]).ok_or(EXPIRY_ERROR)?;
            match date_parse(t) {
                Some(ms) if (MIN_EXPIRY_MS..=MAX_EXPIRY_MS).contains(&ms) => {
                    Ok(Some(iso(ms).unwrap_or_default()))
                }
                _ => Err(EXPIRY_ERROR),
            }
        }
        Some(Value::Number(n)) => {
            let x = n.as_f64().unwrap_or(f64::NAN);
            if !x.is_finite() {
                return Err(EXPIRY_ERROR);
            }
            let ms = if x < 1e12 { x * 1000.0 } else { x };
            if !ms.is_finite() || !(MIN_EXPIRY_MS..=MAX_EXPIRY_MS).contains(&ms) {
                return Err(EXPIRY_ERROR);
            }
            Ok(Some(iso(ms).unwrap_or_default()))
        }
        _ => Err(EXPIRY_ERROR),
    }
}

/// `normalizeSubscriptionAccountKey(value)`.
pub fn normalize_subscription_account_key(v: Option<&Value>) -> Option<String> {
    let t = trim(v?.as_str()?);
    if t.is_empty() || jsv::len16(t) > 254 {
        return None;
    }
    Some(if t.contains('@') {
        t.to_lowercase()
    } else {
        t.to_owned()
    })
}

/// `resolveEffectiveSubscriptionExpiry({ manualAt, manualAccount, currentAccount, oauthAt: null })`.
pub fn resolve_effective_subscription_expiry(
    manual_at: Option<&Value>,
    manual_account: Option<&Value>,
    current_account: Option<&str>,
) -> (Option<String>, Option<&'static str>) {
    let clean = manual_at
        .and_then(Value::as_str)
        .map(trim)
        .filter(|s| !s.is_empty());
    let saved = normalize_subscription_account_key(manual_account);
    let live =
        current_account.and_then(|c| normalize_subscription_account_key(Some(&Value::from(c))));
    if let Some(m) = clean
        && (saved.is_none() || live == saved)
    {
        return (Some(m.to_owned()), Some("manual"));
    }
    (None, None)
}

// ---- the store -------------------------------------------------------------------------------

/// The settings table (`settingsRepo.get/set`); `None` in [`SlotPrefs::new`] = memory only.
pub trait SettingsKv: Send + Sync {
    fn get(&self, key: &str) -> Option<Value>;
    fn set(&self, key: &str, value: &Value);
}

/// An error a prefs update throws (`err.code`, `err.status = 400`, `err.message`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrefsError {
    pub code: &'static str,
    pub message: String,
}

impl PrefsError {
    fn new(code: &'static str, message: &str) -> Self {
        Self {
            code,
            message: message.to_owned(),
        }
    }
}

type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

pub struct SlotPrefs {
    settings: Option<Arc<dyn SettingsKv>>,
    memory: Mutex<Map<String, Value>>,
    memory_config: Mutex<Value>,
    now: Clock,
}

fn sanitize_entry(raw: Option<&Value>, now_ms: i64) -> Map<String, Value> {
    let mut out = Map::new();
    let Some(raw) = object(raw) else { return out };
    if raw.get("schedulable") == Some(&Value::Bool(false)) {
        out.insert("schedulable".into(), Value::Bool(false));
    }
    if let Ok(Some(l)) = parse_schedule_level(raw.get("schedule_level")) {
        out.insert("schedule_level".into(), Value::from(l));
    }
    if let Ok(Some(w)) = parse_weight(raw.get("weight")) {
        out.insert("weight".into(), Value::from(w));
    }
    if let Ok(Some(n)) = parse_display_name(raw.get("display_name")) {
        out.insert("display_name".into(), Value::from(n));
    }
    if let Ok(Some(c)) = parse_slot_code(raw.get("slot_code")) {
        out.insert("slot_code".into(), Value::from(c));
    }
    if let Ok(Some(s)) = parse_slot_seq(raw.get("slot_seq")) {
        out.insert("slot_seq".into(), Value::from(s));
    }
    if let Some(Value::Bool(b)) = raw.get("telemetry_enabled") {
        out.insert("telemetry_enabled".into(), Value::Bool(*b));
    }
    if let Some(u) = sanitize_unschedulable(raw.get("unschedulable"), now_ms) {
        out.insert("unschedulable".into(), u);
    }
    if let Some(a) = sanitize_auto_stop(raw.get("auto_stop")) {
        out.insert("auto_stop".into(), a);
    }
    if let Ok(Some(at)) = parse_subscription_expires_at(raw.get("subscription_expires_at")) {
        out.insert("subscription_expires_at".into(), Value::from(at));
        if let Some(acct) =
            normalize_subscription_account_key(raw.get("subscription_expires_account"))
        {
            out.insert("subscription_expires_account".into(), Value::from(acct));
        }
    }
    out
}

fn auto_stop_pending(entry: &Map<String, Value>) -> bool {
    entry
        .get("auto_stop")
        .and_then(|a| a.get("state"))
        .and_then(Value::as_str)
        == Some("pending")
}

fn or_null(m: &Map<String, Value>, k: &str) -> Value {
    m.get(k).cloned().unwrap_or(Value::Null)
}

impl SlotPrefs {
    pub fn new(settings: Option<Arc<dyn SettingsKv>>, now: Clock) -> Self {
        let mut cfg = Map::new();
        cfg.insert("telemetry_enabled".into(), Value::Bool(true));
        Self {
            settings,
            memory: Mutex::new(Map::new()),
            memory_config: Mutex::new(Value::Object(cfg)),
            now,
        }
    }

    pub fn in_memory(now: Clock) -> Self {
        Self::new(None, now)
    }

    fn now(&self) -> i64 {
        (self.now)()
    }

    /// `getConfig()`.
    pub fn get_config(&self) -> Value {
        if let Some(s) = &self.settings {
            match s.get(GEMINI_CONFIG_KEY) {
                Some(raw @ Value::Object(_)) => return sanitize_config(Some(&raw)),
                _ => return sanitize_config(Some(&self.memory_config.lock())),
            }
        }
        sanitize_config(Some(&self.memory_config.lock()))
    }

    /// `patchConfig({ telemetry_enabled })` with an already-validated boolean.
    pub fn patch_config(&self, telemetry_enabled: Option<bool>) -> Value {
        let current = self.get_config();
        let mut next = Map::new();
        let t = telemetry_enabled
            .unwrap_or_else(|| current["telemetry_enabled"].as_bool().unwrap_or(true));
        next.insert("telemetry_enabled".into(), Value::Bool(t));
        let next = Value::Object(next);
        *self.memory_config.lock() = next.clone();
        if let Some(s) = &self.settings {
            s.set(GEMINI_CONFIG_KEY, &next);
        }
        sanitize_config(Some(&next))
    }

    fn read_all(&self) -> Map<String, Value> {
        if let Some(s) = &self.settings {
            return match s.get(GEMINI_SLOT_PREFS_KEY) {
                Some(Value::Object(m)) => m,
                _ => Map::new(),
            };
        }
        self.memory.lock().clone()
    }

    fn write_all(&self, next: Map<String, Value>) {
        if let Some(s) = &self.settings {
            s.set(GEMINI_SLOT_PREFS_KEY, &Value::Object(next.clone()));
        }
        *self.memory.lock() = next;
    }

    fn prune_expired(&self, env_id: &str) -> Map<String, Value> {
        let mut store = self.read_all();
        let raw = store.get(env_id).cloned();
        let had_transient = raw
            .as_ref()
            .and_then(|r| object(Some(r)))
            .is_some_and(|r| transient_mark(r.get("unschedulable")));
        let mut entry = sanitize_entry(raw.as_ref(), self.now());
        if !had_transient {
            return entry;
        }
        entry.shift_remove("unschedulable");
        if entry.is_empty() {
            store.shift_remove(env_id);
        } else {
            store.insert(env_id.to_owned(), Value::Object(entry.clone()));
        }
        self.write_all(store);
        entry
    }

    /// `get(envId)`.
    pub fn get(&self, env_id: &str) -> Value {
        if env_id.is_empty() {
            return empty_raw();
        }
        format_raw(&self.prune_expired(env_id))
    }

    /// `resolved(envId)`.
    pub fn resolved(&self, env_id: &str) -> Value {
        format_resolved(&self.get(env_id), &self.get_config())
    }

    /// `snapshot()`: the prefs map and global config read once for a batch projection (the
    /// inventory poll), pruning transient marks the way per-id [`SlotPrefs::get`] does.
    pub fn snapshot(&self) -> PrefsSnapshot {
        // Read-only: transient marks are pruned on this copy only. Writing the whole map back
        // here would race a concurrent `patch` of another environment (read-modify-write of the
        // one settings key) and persist the stale copy over it. The per-id `get` and the write
        // paths still prune persistently.
        let mut store = self.read_all();
        let now = self.now();
        let ids: Vec<String> = store.keys().cloned().collect();
        for id in ids {
            let had_transient = store
                .get(&id)
                .and_then(|r| object(Some(r)))
                .is_some_and(|r| transient_mark(r.get("unschedulable")));
            if !had_transient {
                continue;
            }
            let mut entry = sanitize_entry(store.get(&id), now);
            entry.shift_remove("unschedulable");
            if entry.is_empty() {
                store.shift_remove(&id);
            } else {
                store.insert(id, Value::Object(entry));
            }
        }
        PrefsSnapshot {
            store,
            global: self.get_config(),
            now,
        }
    }

    /// `patch(envId, update)`: `update` keys present = `Object.hasOwn(update, key)`.
    pub fn patch(&self, env_id: &str, update: &Map<String, Value>) -> Result<Value, PrefsError> {
        if env_id.is_empty() {
            return Ok(self.resolved(env_id));
        }
        let now = self.now();
        let mut store = self.read_all();
        let mut cur = sanitize_entry(store.get(env_id), now);
        if let Some(v) = update.get("schedulable") {
            if v == &Value::Bool(false) {
                cur.insert("schedulable".into(), Value::Bool(false));
            } else {
                cur.shift_remove("schedulable");
                cur.shift_remove("unschedulable");
                if auto_stop_pending(&cur) {
                    cur.shift_remove("auto_stop");
                }
            }
        }
        if let Some(u) = update.get("unschedulable") {
            if u.is_null() {
                cur.shift_remove("unschedulable");
                if auto_stop_pending(&cur) {
                    cur.shift_remove("auto_stop");
                }
            } else if is_transient_reason(&string_or_empty(u.get("reason"))) {
                if transient_mark(cur.get("unschedulable")) {
                    cur.shift_remove("unschedulable");
                }
            } else {
                let mut merged = Map::new();
                merged.insert(
                    "at".into(),
                    Value::from(iso(now as f64).unwrap_or_default()),
                );
                if let Value::Object(m) = u {
                    for (k, v) in jsv::ordered_entries(m) {
                        merged.insert(k.clone(), v.clone());
                    }
                }
                match sanitize_unschedulable(Some(&Value::Object(merged)), now) {
                    Some(s) => {
                        cur.insert("unschedulable".into(), s);
                    }
                    None => {
                        cur.shift_remove("unschedulable");
                    }
                }
            }
        }
        if let Some(a) = update.get("auto_stop") {
            match (a.is_null(), sanitize_auto_stop(Some(a))) {
                (true, _) | (false, None) => {
                    cur.shift_remove("auto_stop");
                }
                (false, Some(s)) => {
                    cur.insert("auto_stop".into(), s);
                }
            }
        }
        if update.contains_key("schedule_level") {
            match parse_schedule_level(update.get("schedule_level")) {
                Err(Invalid) => {
                    return Err(PrefsError::new(
                        "gemini_invalid_schedule_level",
                        "调度优先级必须为 1–10 的整数或自动",
                    ));
                }
                Ok(Some(l)) => {
                    cur.insert("schedule_level".into(), Value::from(l));
                }
                Ok(None) => {
                    cur.shift_remove("schedule_level");
                }
            }
        }
        if update.contains_key("weight") {
            match parse_weight(update.get("weight")) {
                Err(Invalid) => {
                    return Err(PrefsError::new(
                        "gemini_invalid_weight",
                        "权重必须为 1–100 的整数或 null",
                    ));
                }
                Ok(Some(w)) => {
                    cur.insert("weight".into(), Value::from(w));
                }
                Ok(None) => {
                    cur.shift_remove("weight");
                }
            }
        }
        if update.contains_key("display_name") {
            match parse_display_name(update.get("display_name")) {
                Err(Invalid) => {
                    return Err(PrefsError::new(
                        "gemini_invalid_name",
                        "环境名称长度不能超过 80 个字符",
                    ));
                }
                Ok(Some(n)) => {
                    cur.insert("display_name".into(), Value::from(n));
                }
                Ok(None) => {
                    cur.shift_remove("display_name");
                }
            }
        }
        if update.contains_key("slot_code") {
            match parse_slot_code(update.get("slot_code")) {
                Ok(Some(c)) => {
                    cur.insert("slot_code".into(), Value::from(c));
                }
                _ => {
                    cur.shift_remove("slot_code");
                }
            }
        }
        if update.contains_key("slot_seq") {
            match parse_slot_seq(update.get("slot_seq")) {
                Ok(Some(s)) => {
                    cur.insert("slot_seq".into(), Value::from(s));
                }
                _ => {
                    cur.shift_remove("slot_seq");
                }
            }
        }
        if update.contains_key("telemetry_enabled") {
            match parse_telemetry_enabled(update.get("telemetry_enabled")) {
                Err(Invalid) => {
                    return Err(PrefsError::new(
                        "invalid_request",
                        "telemetry_enabled 必须为布尔值或 null",
                    ));
                }
                Ok(Some(b)) => {
                    cur.insert("telemetry_enabled".into(), Value::Bool(b));
                }
                Ok(None) => {
                    cur.shift_remove("telemetry_enabled");
                }
            }
        }
        if update.contains_key("subscription_expires_at") {
            match parse_subscription_expires_at(update.get("subscription_expires_at")) {
                Err(msg) => return Err(PrefsError::new("invalid_subscription_expires_at", msg)),
                Ok(Some(at)) => {
                    cur.insert("subscription_expires_at".into(), Value::from(at));
                    if update.contains_key("subscription_expires_account") {
                        match normalize_subscription_account_key(
                            update.get("subscription_expires_account"),
                        ) {
                            Some(a) => {
                                cur.insert("subscription_expires_account".into(), Value::from(a));
                            }
                            None => {
                                cur.shift_remove("subscription_expires_account");
                            }
                        }
                    }
                }
                Ok(None) => {
                    cur.shift_remove("subscription_expires_at");
                    cur.shift_remove("subscription_expires_account");
                }
            }
        }
        if cur.is_empty() {
            store.shift_remove(env_id);
        } else {
            store.insert(env_id.to_owned(), Value::Object(cur));
        }
        self.write_all(store);
        Ok(self.resolved(env_id))
    }

    /// `markUnschedulable(envId, reason, detail, extra)`.
    pub fn mark_unschedulable(
        &self,
        env_id: &str,
        reason: &str,
        detail: &str,
        extra: &Map<String, Value>,
    ) -> Value {
        if env_id.is_empty() {
            return self.resolved(env_id);
        }
        let normalized = trim(reason).to_lowercase();
        if normalized.is_empty() || is_transient_reason(&normalized) {
            return self.resolved(env_id);
        }
        let mut u = Map::new();
        u.insert("reason".into(), Value::from(normalized));
        u.insert("detail".into(), Value::from(detail));
        u.insert(
            "at".into(),
            Value::from(iso(self.now() as f64).unwrap_or_default()),
        );
        for (k, v) in jsv::ordered_entries(extra) {
            u.insert(k.clone(), v.clone());
        }
        let mut update = Map::new();
        update.insert("unschedulable".into(), Value::Object(u));
        self.patch(env_id, &update)
            .unwrap_or_else(|_| self.resolved(env_id))
    }

    /// `clearUnschedulable(envId)`.
    pub fn clear_unschedulable(&self, env_id: &str) -> Value {
        if env_id.is_empty() {
            return self.resolved(env_id);
        }
        let mut store = self.read_all();
        let mut cur = sanitize_entry(store.get(env_id), self.now());
        let had_pending = auto_stop_pending(&cur);
        if !cur.contains_key("unschedulable") && !had_pending {
            return self.resolved(env_id);
        }
        cur.shift_remove("unschedulable");
        if had_pending {
            cur.shift_remove("auto_stop");
        }
        if cur.is_empty() {
            store.shift_remove(env_id);
        } else {
            store.insert(env_id.to_owned(), Value::Object(cur));
        }
        self.write_all(store);
        self.resolved(env_id)
    }

    /// `setAutoStop(envId, autoStop)`.
    pub fn set_auto_stop(&self, env_id: &str, auto_stop: Value) -> Value {
        let mut update = Map::new();
        update.insert("auto_stop".into(), auto_stop);
        self.patch(env_id, &update)
            .unwrap_or_else(|_| self.resolved(env_id))
    }

    /// `clearAutoStop(envId)`.
    pub fn clear_auto_stop(&self, env_id: &str) -> Value {
        self.set_auto_stop(env_id, Value::Null)
    }

    /// `remove(envId)`.
    pub fn remove(&self, env_id: &str) {
        if env_id.is_empty() {
            return;
        }
        let mut store = self.read_all();
        if store.shift_remove(env_id).is_none() {
            return;
        }
        self.write_all(store);
    }

    /// `all()`: prunes legacy transient marks, then the raw store.
    pub fn all(&self) -> Map<String, Value> {
        let store = self.read_all();
        for k in store.keys() {
            self.prune_expired(k);
        }
        self.read_all()
    }
}

/// One read of [`SlotPrefs`] (`slotPrefs.snapshot()`): `get` / `resolved` without re-reading
/// the settings row per environment.
pub struct PrefsSnapshot {
    store: Map<String, Value>,
    global: Value,
    now: i64,
}

impl PrefsSnapshot {
    pub fn get_config(&self) -> &Value {
        &self.global
    }

    pub fn get(&self, env_id: &str) -> Value {
        if env_id.is_empty() {
            return empty_raw();
        }
        format_raw(&sanitize_entry(self.store.get(env_id), self.now))
    }

    pub fn resolved(&self, env_id: &str) -> Value {
        format_resolved(&self.get(env_id), &self.global)
    }
}

fn empty_raw() -> Value {
    let mut m = Map::new();
    m.insert("schedulable".into(), Value::Bool(true));
    for k in [
        "schedule_level",
        "weight",
        "display_name",
        "slot_code",
        "slot_seq",
        "telemetry_enabled",
        "unschedulable",
        "auto_stop",
        "subscription_expires_at",
        "subscription_expires_account",
    ] {
        m.insert(k.into(), Value::Null);
    }
    Value::Object(m)
}

/// `formatRawEntry(entry)`.
fn format_raw(raw: &Map<String, Value>) -> Value {
    let mut m = Map::new();
    m.insert(
        "schedulable".into(),
        Value::Bool(raw.get("schedulable") != Some(&Value::Bool(false))),
    );
    for k in [
        "schedule_level",
        "weight",
        "display_name",
        "slot_code",
        "slot_seq",
    ] {
        m.insert(k.into(), or_null(raw, k));
    }
    m.insert(
        "telemetry_enabled".into(),
        match raw.get("telemetry_enabled") {
            Some(Value::Bool(b)) => Value::Bool(*b),
            _ => Value::Null,
        },
    );
    for k in [
        "unschedulable",
        "auto_stop",
        "subscription_expires_at",
        "subscription_expires_account",
    ] {
        m.insert(k.into(), or_null(raw, k));
    }
    Value::Object(m)
}

/// `formatResolvedEntry(raw, globalConfig)`.
fn format_resolved(raw: &Value, global: &Value) -> Value {
    let u = raw.get("unschedulable").filter(|v| !v.is_null());
    let uf = |k: &str| u.and_then(|u| u.get(k)).cloned().unwrap_or(Value::Null);
    let level = raw["schedule_level"].clone();
    let mut m = Map::new();
    m.insert("schedulable".into(), raw["schedulable"].clone());
    m.insert(
        "schedule_level".into(),
        if level.is_null() {
            Value::from(DEFAULT_GEMINI_SCHEDULE_LEVEL)
        } else {
            level.clone()
        },
    );
    m.insert(
        "schedule_level_mode".into(),
        Value::from(if level.is_null() { "auto" } else { "manual" }),
    );
    m.insert(
        "weight".into(),
        if raw["weight"].is_null() {
            Value::from(DEFAULT_GEMINI_WEIGHT)
        } else {
            raw["weight"].clone()
        },
    );
    for k in ["display_name", "slot_code", "slot_seq", "telemetry_enabled"] {
        m.insert(k.into(), raw[k].clone());
    }
    m.insert(
        "effective_telemetry_enabled".into(),
        Value::Bool(resolve_effective_telemetry(
            raw["telemetry_enabled"].as_bool(),
            Some(global),
        )),
    );
    m.insert("unschedulable".into(), raw["unschedulable"].clone());
    m.insert("unschedulable_reason".into(), uf("reason"));
    m.insert("unschedulable_detail".into(), uf("detail"));
    m.insert("unschedulable_at".into(), uf("at"));
    m.insert("unschedulable_pause_until".into(), uf("pause_until"));
    m.insert(
        "unschedulable_upstream_reason".into(),
        uf("upstream_reason"),
    );
    m.insert("unschedulable_validation_url".into(), uf("validation_url"));
    m.insert("unschedulable_appeal_url".into(), uf("appeal_url"));
    m.insert("auto_stop".into(), raw["auto_stop"].clone());
    m.insert(
        "subscription_expires_at".into(),
        raw["subscription_expires_at"].clone(),
    );
    Value::Object(m)
}

/// `mergeGeminiSlotPrefsIntoEnvs(environments, slotPrefs)` (slot-prefs.mjs:483).
pub fn merge_slot_prefs_into_envs(envs: &[Value], prefs: &SlotPrefs) -> Vec<Value> {
    if envs.is_empty() {
        return Vec::new();
    }
    let all = prefs.all();
    envs.iter()
        .map(|env| {
            let Some(id) = env.get("id").filter(|v| jsv::truthy(v)).map(to_js_string) else {
                return env.clone();
            };
            let pref = all.get(&id);
            let code = parse_slot_code(pref.and_then(|p| p.get("slot_code")));
            let seq = parse_slot_seq(pref.and_then(|p| p.get("slot_seq")));
            let slot_code = match env.get("slot_code") {
                Some(c) if jsv::truthy(c) => Some(c.clone()),
                _ => code.ok().flatten().map(Value::from),
            };
            let slot_seq = match safe_int(env.get("slot_seq")).filter(|n| *n >= 1) {
                Some(n) => Some(Value::from(n)),
                None => seq.ok().flatten().map(Value::from),
            };
            if slot_code.is_none() && slot_seq.is_none() {
                return env.clone();
            }
            let mut m = Map::new();
            crate::panel::spread_into(&mut m, env);
            if let Some(c) = slot_code {
                m.insert("slot_code".into(), c);
            }
            if let Some(s) = slot_seq {
                m.insert("slot_seq".into(), s);
            }
            Value::Object(m)
        })
        .collect()
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;
    use serde_json::json;

    type OnReadHook = Box<dyn Fn(&Kv) + Send + Sync>;

    /// A settings table that counts writes and can inject a concurrent PATCH mid-read.
    #[derive(Default)]
    struct Kv {
        map: Mutex<Map<String, Value>>,
        writes: std::sync::atomic::AtomicUsize,
        on_read: Mutex<Option<OnReadHook>>,
    }

    impl SettingsKv for Kv {
        fn get(&self, key: &str) -> Option<Value> {
            let v = self.map.lock().get(key).cloned();
            if key == GEMINI_SLOT_PREFS_KEY {
                let hook = self.on_read.lock().take();
                if let Some(hook) = hook {
                    hook(self);
                }
            }
            v
        }
        fn set(&self, key: &str, value: &Value) {
            self.writes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.map.lock().insert(key.to_owned(), value.clone());
        }
    }

    #[test]
    fn a_snapshot_prunes_transient_marks_in_memory_and_never_writes_back() {
        let kv = Arc::new(Kv::default());
        kv.map.lock().insert(
            GEMINI_SLOT_PREFS_KEY.into(),
            json!({
                "env-a": { "unschedulable": { "reason": "upstream_502", "detail": "x" } },
                "env-b": { "display_name": "B" },
            }),
        );
        let prefs = Arc::new(SlotPrefs::new(
            Some(kv.clone() as Arc<dyn SettingsKv>),
            Arc::new(|| 1_000),
        ));
        let snap = prefs.snapshot();
        // The transient mark is gone from what the poll projects ...
        assert!(
            snap.get("env-a")["unschedulable"].is_null(),
            "{}",
            snap.get("env-a")
        );
        // ... and nothing was persisted by the read.
        assert_eq!(kv.writes.load(std::sync::atomic::Ordering::SeqCst), 0);

        // Simulate a concurrent PATCH on env-b landing right after snapshot() reads the old
        // settings map (which still holds env-a's transient mark). Because snapshot() never writes
        // back the whole map, the concurrent PATCH is preserved.
        let prefs_for_hook = prefs.clone();
        *kv.on_read.lock() = Some(Box::new(move |_| {
            let mut update = Map::new();
            update.insert("schedulable".into(), Value::Bool(false));
            update.insert("display_name".into(), Value::from("B-renamed"));
            prefs_for_hook.patch("env-b", &update).expect("patch");
        }));
        let _ = prefs.snapshot();
        let stored = kv.get(GEMINI_SLOT_PREFS_KEY).unwrap();
        assert_eq!(stored["env-b"]["schedulable"], false, "{stored}");
        assert_eq!(stored["env-b"]["display_name"], "B-renamed", "{stored}");
        assert_eq!(kv.writes.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}
