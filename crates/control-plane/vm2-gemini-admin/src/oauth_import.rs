//! Gemini OAuth / refresh-token import normalization (gemini/oauth-import.mjs): accepts a single
//! account object (sub2api `credentials`, Antigravity `token`, flat), multi-account bundles,
//! arrays, bare refresh-token text, and returns deduplicated minimal host credentials.

use crate::jsv::{date_parse, trim};
use regex::Regex;
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::sync::LazyLock;

fn re(p: &str) -> Regex {
    Regex::new(p).expect("static regex")
}

static ACCESS_TOKEN: LazyLock<Regex> = LazyLock::new(|| re(r"^[A-Za-z0-9._~+/-]{1,4096}={0,2}$"));
static REFRESH_TOKEN: LazyLock<Regex> = LazyLock::new(|| re(r"^1//[0-9A-Za-z._~+/-]{6,2048}$"));
static BARE_REFRESH_TOKEN: LazyLock<Regex> = LazyLock::new(|| re(r"1//[0-9A-Za-z._~+/-]{6,2048}"));
static ISO_DATETIME: LazyLock<Regex> =
    LazyLock::new(|| re(r"^\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}"));
static DIGITS: LazyLock<Regex> = LazyLock::new(|| re(r"^\d+$"));
static DECIMAL: LazyLock<Regex> = LazyLock::new(|| re(r"^\d+(?:\.\d+)?$"));
static WIF_PROVIDER: LazyLock<Regex> = LazyLock::new(|| re(r"^[A-Za-z0-9._:/-]{1,512}$"));
static OAUTH_CLIENT_KEY: LazyLock<Regex> = LazyLock::new(|| re(r"^[A-Za-z0-9._:-]{1,128}$"));
static OAUTH_CLIENT_ID: LazyLock<Regex> = LazyLock::new(|| re(r"^[A-Za-z0-9._:/-]{1,256}$"));
static PROJECT_ID: LazyLock<Regex> = LazyLock::new(|| re(r"^[A-Za-z0-9._:/-]{1,128}$"));
static EMAIL: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r"^[^{s}\x00-\x1f\x7f@]{{1,64}}@[^{s}\x00-\x1f\x7f@]{{1,189}}$",
        s = vm2_catalog::gemini_policy::js::JS_SPACE_CLASS
    ))
});
static FIREBASE_ID_TOKEN: LazyLock<Regex> =
    LazyLock::new(|| re(r"^[A-Za-z0-9._~+/-]{16,8192}={0,2}$"));
static WHITESPACE: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        "[\r\n{}]",
        vm2_catalog::gemini_policy::js::JS_SPACE_CLASS
    ))
});

const MAX_EXPIRY_SECONDS: f64 = 253_402_300_800.0;
const MILLISECOND_THRESHOLD: f64 = 1_000_000_000_000.0;
const MAX_RECURSION_DEPTH: usize = 16;
const MAX_SAFE: f64 = 9_007_199_254_740_991.0;

const GEMINI_PLATFORMS: &[&str] = &[
    "gemini",
    "antigravity",
    "gemini-cli",
    "google",
    "google-gemini",
    "google-oauth",
    "antigravity_enterprise",
    "antigravity-enterprise",
    "code-assist",
    "code_assist",
    "cloudcode",
];
const NON_GEMINI_PROVIDERS: &[&str] = &[
    "claude",
    "claude-code",
    "anthropic",
    "openai",
    "codex",
    "chatgpt",
    "kimi",
    "moonshot",
    "xai",
    "grok",
    "deepseek",
    "qwen",
    "mistral",
    "cohere",
    "cursor",
    "copilot",
    "perplexity",
    "openrouter",
    "zhipu",
    "minimax",
    "doubao",
    "azure",
    "bedrock",
    "iflow",
];
const ALLOWED_AUTH_METHODS: &[&str] = &[
    "consumer",
    "personal_consumer",
    "gcp",
    "business_licensed_enterprise",
];
const TOP_LEVEL_KEYS: &[&str] = &[
    "oauth_account",
    "raw_json",
    "refresh_token",
    "refreshToken",
    "rt",
    "access_token",
    "accessToken",
    "token",
    "credentials",
    "accounts",
];
const OS_PLATFORM_TAGS: &[&str] = &["windows", "win", "win32", "linux", "darwin", "macos"];

fn record(v: Option<&Value>) -> Option<&Map<String, Value>> {
    match v {
        Some(Value::Object(m)) => Some(m),
        _ => None,
    }
}

fn tag(v: Option<&Value>) -> String {
    v.and_then(Value::as_str)
        .map(|s| trim(s).to_lowercase())
        .unwrap_or_default()
}

fn safe_int(x: f64) -> bool {
    x.is_finite() && x.fract() == 0.0 && x.abs() <= MAX_SAFE
}

fn valid_expiry(s: f64) -> Option<i64> {
    (safe_int(s) && s > 0.0 && s < MAX_EXPIRY_SECONDS).then_some(s as i64)
}

fn seconds_from_numeric(n: f64) -> Option<i64> {
    if !safe_int(n) || n <= 0.0 {
        return None;
    }
    let s = if n >= MILLISECOND_THRESHOLD {
        (n / 1000.0).floor()
    } else {
        n
    };
    valid_expiry(s)
}

/// `parseGeminiExpirySeconds(value)`.
pub fn parse_expiry_seconds(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::Number(n) => seconds_from_numeric(n.as_f64()?),
        Value::String(s) => {
            let t = trim(s);
            if t.is_empty() {
                return None;
            }
            if DIGITS.is_match(t) {
                return seconds_from_numeric(t.parse::<f64>().ok()?);
            }
            if ISO_DATETIME.is_match(t)
                && let Some(ms) = date_parse(t)
                && ms > 0.0
            {
                return valid_expiry((ms / 1000.0).floor());
            }
            None
        }
        _ => None,
    }
}

fn timestamp_plus_expires_in(src: &Map<String, Value>) -> Option<i64> {
    let ts = parse_expiry_seconds(src.get("timestamp"))?;
    let expires_in = match src.get("expires_in") {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) if DECIMAL.is_match(trim(s)) => trim(s).parse().unwrap_or(f64::NAN),
        _ => f64::NAN,
    };
    if !expires_in.is_finite() || expires_in <= 0.0 {
        return None;
    }
    valid_expiry((ts as f64 + expires_in).floor())
}

fn present(v: Option<&Value>) -> bool {
    !matches!(v, None | Some(Value::Null)) && v.and_then(Value::as_str) != Some("")
}

fn extract_expiry(sources: &[Option<&Value>]) -> Option<i64> {
    for src in sources {
        let Some(src) = record(*src) else { continue };
        for key in [
            "expiry_timestamp",
            "expires_at",
            "expiresAt",
            "expired",
            "expiry",
        ] {
            if present(src.get(key))
                && let Some(p) = parse_expiry_seconds(src.get(key))
            {
                return Some(p);
            }
        }
        if let Some(p) = timestamp_plus_expires_in(src) {
            return Some(p);
        }
    }
    None
}

/// `extractAccessToken`: the first non-empty string wins (valid or not).
fn extract_access_token(sources: &[Option<&Value>]) -> Option<String> {
    for src in sources {
        let Some(src) = record(*src) else { continue };
        for key in ["access_token", "accessToken"] {
            if let Some(Value::String(s)) = src.get(key) {
                let t = trim(s);
                if t.is_empty() {
                    continue;
                }
                return ACCESS_TOKEN.is_match(t).then(|| t.to_owned());
            }
        }
    }
    None
}

/// `normalizeGeminiRefreshToken(raw)`.
pub fn normalize_refresh_token(raw: &str) -> Option<String> {
    let t = trim(raw);
    if t.is_empty() {
        return None;
    }
    let candidate = trim(t.split('|').next().unwrap_or(""));
    REFRESH_TOKEN
        .is_match(candidate)
        .then(|| candidate.to_owned())
}

fn parse_project_id(raw: Option<&Value>, depth: usize) -> Option<String> {
    match raw? {
        Value::String(s) => {
            let t = trim(s);
            (!t.is_empty() && PROJECT_ID.is_match(t)).then(|| t.to_owned())
        }
        Value::Object(m) if depth < 64 => {
            let inner = crate::jsv::coalesce(
                crate::jsv::coalesce(
                    crate::jsv::coalesce(m.get("id"), m.get("project_id")),
                    m.get("projectId"),
                ),
                m.get("name"),
            );
            parse_project_id(inner, depth + 1)
        }
        _ => None,
    }
}

fn extract_refresh_token(sources: &[Option<&Value>]) -> Option<(String, Option<String>)> {
    for src in sources {
        let Some(src) = record(*src) else { continue };
        for key in ["refresh_token", "refreshToken", "rt"] {
            if let Some(Value::String(s)) = src.get(key) {
                let t = trim(s);
                if t.is_empty() {
                    continue;
                }
                if let Some(token) = normalize_refresh_token(t) {
                    let project = t
                        .find('|')
                        .and_then(|i| parse_project_id(Some(&Value::from(&t[i + 1..])), 0));
                    return Some((token, project));
                }
            }
        }
    }
    None
}

fn has_explicit_invalid_token(sources: &[Option<&Value>]) -> bool {
    for src in sources {
        let Some(src) = record(*src) else { continue };
        for key in ["access_token", "accessToken"] {
            if let Some(Value::String(s)) = src.get(key) {
                let t = trim(s);
                if !t.is_empty() && !ACCESS_TOKEN.is_match(t) {
                    return true;
                }
            }
        }
        for key in ["refresh_token", "refreshToken", "rt"] {
            if let Some(Value::String(s)) = src.get(key) {
                let t = trim(s);
                if !t.is_empty() && WHITESPACE.is_match(t) {
                    return true;
                }
            }
        }
    }
    false
}

/// `a ?? b ?? ...`.
fn first<'v>(m: &'v Map<String, Value>, keys: &[&str]) -> Option<&'v Value> {
    keys.iter()
        .map(|k| m.get(*k))
        .find(|v| !matches!(v, None | Some(Value::Null)))
        .flatten()
}

fn extract_meta(
    sources: &[Option<&Value>],
    fallback_project: Option<String>,
) -> Map<String, Value> {
    let mut out = Map::new();
    for doc in sources {
        let Some(doc) = record(*doc) else { continue };
        if !out.contains_key("auth_method") {
            let m = tag(first(doc, &["auth_method", "authMethod"]));
            if !m.is_empty() && ALLOWED_AUTH_METHODS.contains(&m.as_str()) {
                out.insert("auth_method".into(), Value::from(m));
            }
        }
        let mut pick = |key: &str, src: &[&str], pat: &Regex, extra: &dyn Fn(&str) -> bool| {
            if out.contains_key(key) {
                return;
            }
            if let Some(Value::String(s)) = first(doc, src) {
                let t = trim(s);
                if !t.is_empty() && pat.is_match(t) && extra(t) {
                    out.insert(key.to_owned(), Value::from(t));
                }
            }
        };
        let any = |_: &str| true;
        pick(
            "wif_provider",
            &["wif_provider", "wifProvider", "saved_wif_provider"],
            &WIF_PROVIDER,
            &any,
        );
        pick(
            "oauth_client_key",
            &["oauth_client_key", "oauthClientKey"],
            &OAUTH_CLIENT_KEY,
            &any,
        );
        pick(
            "oauth_client_id",
            &["oauth_client_id", "oauthClientId", "client_id", "clientId"],
            &OAUTH_CLIENT_ID,
            &any,
        );
        if !out.contains_key("is_gcp_tos") {
            let raw = if doc.contains_key("is_gcp_tos") {
                doc.get("is_gcp_tos")
            } else {
                doc.get("isGcpTos")
            };
            if let Some(Value::Bool(b)) = raw {
                out.insert("is_gcp_tos".into(), Value::Bool(*b));
            }
        }
        if !out.contains_key("tos_accepted") {
            let raw = if doc.contains_key("tos_accepted") {
                doc.get("tos_accepted")
            } else {
                doc.get("tosAccepted")
            };
            if let Some(Value::Bool(b)) = raw {
                out.insert("tos_accepted".into(), Value::Bool(*b));
            }
        }
        // `unified` marks an AGY >= 1.5.2x unified consumer token (#4392). Only an explicit
        // boolean counts: a missing key stays missing, so the host never infers the account
        // type from a bare refresh token or from whichever OAuth client accepted the refresh.
        if !out.contains_key("unified") {
            let raw = if doc.contains_key("unified") {
                doc.get("unified")
            } else {
                doc.get("isUnified")
            };
            if let Some(Value::Bool(b)) = raw {
                out.insert("unified".into(), Value::Bool(*b));
            }
        }
        let mut pick2 = |key: &str, src: &[&str], pat: &Regex, extra: &dyn Fn(&str) -> bool| {
            if out.contains_key(key) {
                return;
            }
            if let Some(Value::String(s)) = first(doc, src) {
                let t = trim(s);
                if !t.is_empty() && pat.is_match(t) && extra(t) {
                    out.insert(key.to_owned(), Value::from(t));
                }
            }
        };
        pick2(
            "principal_email",
            &[
                "principal_email",
                "principalEmail",
                "id_token_email",
                "email",
                "account_email",
                "email_address",
            ],
            &EMAIL,
            &|t: &str| crate::jsv::len16(t) <= 254,
        );
        pick2(
            "firebase_id_token",
            &["firebase_id_token", "firebaseIdToken"],
            &FIREBASE_ID_TOKEN,
            &any,
        );
        if !out.contains_key("project_id")
            && let Some(p) = parse_project_id(
                first(doc, &["project_id", "projectId", "cloudaicompanionProject"]),
                0,
            )
        {
            out.insert("project_id".into(), Value::from(p));
        }
    }
    if !out.contains_key("project_id")
        && let Some(p) = fallback_project
    {
        out.insert("project_id".into(), Value::from(p));
    }
    out
}

fn merge_inherited(inherited: Option<&Value>, node: &Value) -> Option<Value> {
    let local = extract_meta(&[Some(node)], None);
    if inherited.is_none() && local.is_empty() {
        return None;
    }
    let mut m = Map::new();
    if let Some(Value::Object(i)) = inherited {
        for (k, v) in i {
            m.insert(k.clone(), v.clone());
        }
    }
    for (k, v) in local {
        m.insert(k, v);
    }
    Some(Value::Object(m))
}

fn build_credential(
    rt: Option<String>,
    at: Option<String>,
    exp: Option<i64>,
    meta: Map<String, Value>,
) -> Option<Value> {
    let mut m = Map::new();
    if let Some(rt) = rt {
        m.insert("refresh_token".into(), Value::from(rt));
        if let (Some(at), Some(exp)) = (at, exp) {
            m.insert("access_token".into(), Value::from(at));
            m.insert("expiry_timestamp".into(), Value::from(exp));
        }
    } else if let (Some(at), Some(exp)) = (at, exp) {
        m.insert("access_token".into(), Value::from(at));
        m.insert("expiry_timestamp".into(), Value::from(exp));
    } else {
        return None;
    }
    for (k, v) in meta {
        m.insert(k, v);
    }
    Some(Value::Object(m))
}

fn non_gemini_type(t: &str) -> bool {
    NON_GEMINI_PROVIDERS.contains(&t) || t == "apikey" || t == "api_key"
}

fn normalize_single(doc: &Value, inherited: Option<&Value>) -> Option<Value> {
    let d = record(Some(doc))?;
    let platform = tag(d.get("platform"));
    if !platform.is_empty() && !GEMINI_PLATFORMS.contains(&platform.as_str()) {
        return None;
    }
    if let Some(creds @ Value::Object(_)) = d.get("credentials") {
        let t = tag(d.get("type"));
        if !t.is_empty() && non_gemini_type(&t) {
            return None;
        }
        if has_explicit_invalid_token(&[Some(creds), Some(doc)]) {
            return None;
        }
        let extra = d.get("extra").filter(|e| e.is_object());
        let rt = extract_refresh_token(&[Some(creds), Some(doc)]);
        let at = extract_access_token(&[Some(creds)]);
        let exp = extract_expiry(&[Some(creds)]);
        let project = rt.as_ref().and_then(|(_, p)| p.clone());
        let meta = extract_meta(&[Some(creds), Some(doc), extra, inherited], project);
        return build_credential(rt.map(|(t, _)| t), at, exp, meta);
    }
    let t = tag(d.get("type"));
    if !t.is_empty() && non_gemini_type(&t) {
        return None;
    }
    if let Some(tok @ Value::Object(_)) = d.get("token") {
        if has_explicit_invalid_token(&[Some(tok), Some(doc)]) {
            return None;
        }
        let rt = extract_refresh_token(&[Some(tok), Some(doc)]);
        let at = extract_access_token(&[Some(tok), Some(doc)]);
        let exp = extract_expiry(&[Some(tok), Some(doc)]);
        let project = rt.as_ref().and_then(|(_, p)| p.clone());
        let meta = extract_meta(&[Some(doc), Some(tok), inherited], project);
        return build_credential(rt.map(|(t, _)| t), at, exp, meta);
    }
    if has_explicit_invalid_token(&[Some(doc)]) {
        return None;
    }
    let rt = extract_refresh_token(&[Some(doc)]);
    let at = extract_access_token(&[Some(doc)]);
    let exp = extract_expiry(&[Some(doc)]);
    let project = rt.as_ref().and_then(|(_, p)| p.clone());
    let meta = extract_meta(&[Some(doc), inherited], project);
    build_credential(rt.map(|(t, _)| t), at, exp, meta)
}

fn dedupe_key(item: &Value) -> String {
    match item.get("refresh_token").and_then(Value::as_str) {
        Some(rt) => format!("rt:{rt}"),
        None => format!(
            "at:{}:{}",
            item.get("access_token")
                .and_then(Value::as_str)
                .unwrap_or(""),
            item.get("expiry_timestamp")
                .map(crate::jsv::to_js_string)
                .unwrap_or_default()
        ),
    }
}

fn push(item: Value, results: &mut Vec<Value>, seen: &mut HashSet<String>) {
    if seen.insert(dedupe_key(&item)) {
        results.push(item);
    }
}

fn collect(
    node: &Value,
    results: &mut Vec<Value>,
    seen: &mut HashSet<String>,
    depth: usize,
    inherited: Option<&Value>,
) {
    if depth > MAX_RECURSION_DEPTH {
        return;
    }
    match node {
        Value::Null => {}
        Value::String(s) => {
            if let Some(token) = normalize_refresh_token(s) {
                let project = s
                    .find('|')
                    .and_then(|i| parse_project_id(Some(&Value::from(&s[i + 1..])), 0));
                let meta = extract_meta(&[inherited], project);
                if let Some(item) = build_credential(Some(token), None, None, meta) {
                    push(item, results, seen);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                collect(item, results, seen, depth + 1, inherited);
            }
        }
        Value::Object(m) => {
            let platform = tag(m.get("platform"));
            if !platform.is_empty() && !GEMINI_PLATFORMS.contains(&platform.as_str()) {
                return;
            }
            let t = tag(m.get("type"));
            if !t.is_empty() && NON_GEMINI_PROVIDERS.contains(&t.as_str()) {
                return;
            }
            if let Some(item) = normalize_single(node, inherited) {
                push(item, results, seen);
                return;
            }
            let next = merge_inherited(inherited, node);
            for child in m.values() {
                if matches!(child, Value::Object(_) | Value::Array(_)) {
                    collect(child, results, seen, depth + 1, next.as_ref());
                }
            }
        }
        _ => {}
    }
}

/// `normalizeGeminiOAuthImportList(input)`.
pub fn normalize_import_list(input: &Value) -> Vec<Value> {
    if let Value::String(s) = input {
        let t = trim(s);
        if t.is_empty() {
            return Vec::new();
        }
        if let Ok(parsed) = serde_json::from_str::<Value>(t)
            && matches!(parsed, Value::Object(_) | Value::Array(_))
        {
            return normalize_import_list(&parsed);
        }
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for m in BARE_REFRESH_TOKEN.find_iter(t) {
            if let Some(token) = normalize_refresh_token(m.as_str())
                && seen.insert(token.clone())
            {
                let mut o = Map::new();
                o.insert("refresh_token".into(), Value::from(token));
                out.push(Value::Object(o));
            }
        }
        return out;
    }
    if !matches!(input, Value::Object(_) | Value::Array(_)) {
        return Vec::new();
    }
    let mut results = Vec::new();
    let mut seen = HashSet::new();
    collect(input, &mut results, &mut seen, 0, None);
    results
}

/// `normalizeGeminiOAuthImport(input, { accountIndex })`; `account_index` `None` = invalid.
pub fn normalize_import(input: &Value, account_index: Option<usize>) -> Option<Value> {
    let idx = account_index?;
    normalize_import_list(input).into_iter().nth(idx)
}

/// Whether a create / re-credential body asks for a Gemini API key, which is retired: an
/// explicit key or method, or an account document whose only Gemini accounts are API keys.
pub fn requests_api_key(body: &Value, fallback_to_body: bool) -> bool {
    if body.get("auth_method").and_then(Value::as_str) == Some("api_key")
        || !crate::jsv::nullish(body.get("api_key"))
    {
        return true;
    }
    let Some(mut doc) = extract_import_candidate(body, fallback_to_body) else {
        return false;
    };
    if let Some(parsed) = doc.as_str().and_then(|s| serde_json::from_str(s).ok()) {
        doc = parsed;
    }
    has_api_key_account(&doc) && normalize_import_list(&doc).is_empty()
}

fn has_api_key_account(node: &Value) -> bool {
    match node {
        Value::Object(m) => {
            let platform = tag(m.get("platform"));
            (platform.is_empty() || GEMINI_PLATFORMS.contains(&platform.as_str()))
                && !NON_GEMINI_PROVIDERS.contains(&tag(m.get("type")).as_str())
                && (["api_key", "apiKey"].iter().any(|k| {
                    m.get(*k)
                        .and_then(Value::as_str)
                        .is_some_and(|v| !trim(v).is_empty())
                }) || m.values().any(has_api_key_account))
        }
        Value::Array(items) => items.iter().any(has_api_key_account),
        _ => false,
    }
}

/// `accountIndex` of a body (`body.oauth_account_index`, default 0): `Number.isSafeInteger &&
/// >= 0`.
pub fn account_index_of(v: Option<&Value>) -> Option<usize> {
    match v {
        None => Some(0),
        Some(Value::Number(n)) => n
            .as_f64()
            .filter(|x| safe_int(*x) && *x >= 0.0)
            .map(|x| x as usize),
        _ => None,
    }
}

fn has_present(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::String(s)) => !trim(s).is_empty(),
        Some(_) => true,
    }
}

/// `hasGeminiOAuthImportInput(body)`.
pub fn has_import_input(body: &Value) -> bool {
    let Value::Object(m) = body else { return false };
    if m.get("mode").and_then(Value::as_str) == Some("refresh_token") {
        return true;
    }
    TOP_LEVEL_KEYS.iter().any(|k| has_present(m.get(*k)))
}

/// `extractGeminiOAuthImportCandidate(body, { fallbackToBody })`.
pub fn extract_import_candidate(body: &Value, fallback_to_body: bool) -> Option<Value> {
    let Value::Object(m) = body else { return None };
    if let Some(Value::String(raw)) = m.get("raw_json")
        && !trim(raw).is_empty()
    {
        let t = trim(raw);
        return Some(serde_json::from_str(t).unwrap_or_else(|_| Value::from(t)));
    }
    if has_present(m.get("oauth_account")) {
        return m.get("oauth_account").cloned();
    }
    if has_import_input(body) || fallback_to_body {
        if OS_PLATFORM_TAGS.contains(&tag(m.get("platform")).as_str()) {
            let mut rest = m.clone();
            rest.shift_remove("platform");
            return Some(Value::Object(rest));
        }
        return Some(body.clone());
    }
    None
}

/// `formatOAuthAccountForHost(normalizedImport)` (routes.mjs:1931).
pub fn format_for_host(n: &Value) -> Value {
    let mut m = Map::new();
    let Value::Object(src) = n else {
        return Value::Null;
    };
    for k in [
        "refresh_token",
        "access_token",
        "expiry_timestamp",
        "auth_method",
        "wif_provider",
        "oauth_client_key",
        "oauth_client_id",
        "is_gcp_tos",
        "tos_accepted",
        "unified",
        "project_id",
        "principal_email",
        "firebase_id_token",
    ] {
        let Some(v) = src.get(k) else { continue };
        let keep = match k {
            "expiry_timestamp" => !v.is_null(),
            "is_gcp_tos" | "tos_accepted" | "unified" => v.is_boolean(),
            _ => crate::jsv::truthy(v),
        };
        if keep {
            m.insert(k.into(), v.clone());
        }
    }
    Value::Object(m)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Fabricated values only: structurally valid, matching no real account.
    const RT: &str = "1//synthetic-refresh-token-for-tests";
    const AT: &str = "ya29.synthetic-access-token-for-tests";

    fn host_payload(input: &Value) -> Value {
        let n = normalize_import(input, Some(0)).expect("import must normalize");
        format_for_host(&n)
    }

    /// #4392: AGY's unified consumer export nests the credential under `token` and marks the
    /// account with `unified: true`. That boolean must reach the host, or the host cannot tell a
    /// unified consumer token from a GCP one once a cloud client accepts the refresh.
    #[test]
    fn unified_boolean_survives_nested_token_import() {
        let out = host_payload(&json!({
            "token": {"access_token": AT, "refresh_token": RT, "expiry": "2099-01-01T00:00:00Z"},
            "auth_method": "consumer",
            "unified": true,
            "id_token_email": "synthetic@example.invalid",
        }));
        assert_eq!(out.get("unified"), Some(&Value::Bool(true)));
        assert_eq!(
            out.get("auth_method").and_then(Value::as_str),
            Some("consumer")
        );
        assert_eq!(out.get("refresh_token").and_then(Value::as_str), Some(RT));
    }

    /// `false` is a real answer ("explicitly not unified") and must not be dropped like a
    /// missing key, which is what a truthiness filter would do.
    #[test]
    fn unified_false_is_preserved_and_missing_stays_missing() {
        let explicit_false = host_payload(&json!({
            "refresh_token": RT, "auth_method": "consumer", "unified": false,
        }));
        assert_eq!(explicit_false.get("unified"), Some(&Value::Bool(false)));

        let absent = host_payload(&json!({"refresh_token": RT, "auth_method": "consumer"}));
        assert!(
            !absent.as_object().expect("object").contains_key("unified"),
            "a missing marker must stay missing, never default to a value"
        );
    }

    /// Only a real boolean counts. A string/number/null `unified` is ignored rather than
    /// coerced, so no account type can be inferred from untrusted shapes.
    #[test]
    fn non_boolean_unified_is_ignored() {
        for raw in [json!("true"), json!(1), json!(null), json!({"v": true})] {
            let out = host_payload(&json!({"refresh_token": RT, "unified": raw}));
            assert!(
                !out.as_object().expect("object").contains_key("unified"),
                "non-boolean unified must be ignored, got {raw}"
            );
        }
    }

    /// The marker also has to survive the wrapper/array shapes the panel accepts, including
    /// inheritance from an enclosing account object.
    #[test]
    fn unified_survives_wrapper_and_credentials_shapes() {
        let wrapped = host_payload(&json!({
            "oauth_account": {"refresh_token": RT, "auth_method": "consumer", "unified": true},
        }));
        assert_eq!(wrapped.get("unified"), Some(&Value::Bool(true)));

        let creds = host_payload(&json!({
            "credentials": {"refresh_token": RT},
            "auth_method": "consumer",
            "unified": true,
        }));
        assert_eq!(creds.get("unified"), Some(&Value::Bool(true)));

        let list = normalize_import_list(&json!([{
            "refresh_token": RT, "auth_method": "consumer", "unified": true,
        }]));
        assert_eq!(list.len(), 1);
        assert_eq!(
            format_for_host(&list[0]).get("unified"),
            Some(&Value::Bool(true))
        );
    }

    /// A bare refresh token carries no account evidence: nothing may be invented for it.
    #[test]
    fn bare_refresh_token_gets_no_unified_marker() {
        let out = host_payload(&json!(RT));
        assert_eq!(out.get("refresh_token").and_then(Value::as_str), Some(RT));
        assert!(!out.as_object().expect("object").contains_key("unified"));
        assert!(!out.as_object().expect("object").contains_key("auth_method"));
    }
}
