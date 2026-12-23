//! The Gemini half of the single-slot package (`vm2api-vm-package`, vm/vm-package.mjs):
//! `buildGeminiPackage` (:1234) for export, `unwrapPackageEnvelope` (:915) and the Gemini branch
//! of `parseVmPackage` (:1649 -> `parseGeminiPackage` :1578, `parseGeminiCredential` :1521,
//! `parseEnvironment(.., 'gemini')` :831, `validateUnifiedSystemFiles` :633, `parseProxy` :1438)
//! for import, with the helpers they use (`cloneSafeValue`, `portableSlotName`,
//! `sanitizeProxyGeo`, `cleanIdentityJson`, `proxyDocument`, `exportPortableComputerProfile`).
//!
//! The Claude / Codex package lives in vm2-slot (S6b); a non-Gemini document answers
//! `credential_kind_mismatch` here exactly like Node's Gemini route.
//!
//! Package documents carry credentials and proxy passwords: never log them.

use crate::jsv::{iso, len16, plain, slice16, to_js_string, trim, truthy};
use crate::oauth_import as oi;
use regex::Regex;
use serde_json::{Map, Value};
use std::net::IpAddr;
use std::sync::LazyLock;

pub const VM_PACKAGE_TYPE: &str = "vm2api-vm-package";
pub const VM_PACKAGE_VERSION: i64 = 2;
pub const VM_PACKAGE_LEGACY_VERSION: i64 = 1;
const RUNTIME_HOST: &str = "host";
const GEMINI_MAX_CONCURRENCY: i64 = 64;
const MAX_SYSFILE_ENTRIES: usize = 128;
const MAX_SYSFILE_BYTES: usize = 64 * 1024;
const PROXY_GEO_KEYS: [&str; 12] = [
    "ip",
    "country",
    "country_code",
    "iso3166",
    "region",
    "region_code",
    "city",
    "timezone",
    "locale",
    "isp",
    "org",
    "asn",
];

static AUTO_SLOT_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:(?:gemini:)?(?:g|gemini)-0*[0-9]+|(?:gemini:)?gemini-[0-9a-f]{12,}|vm-(?:[ac]-|codex-)?0*[0-9]+)$",
    )
    .expect("auto slot name")
});
static LEGACY_AUTO_VM_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:0*[0-9]+|vm-(?:[ac]-|codex-)?0*[0-9]+|(?:gemini:)?(?:g|gemini)-0*[0-9]+|(?:gemini:)?gemini-[0-9a-f]{12,})$",
    )
    .expect("legacy auto id")
});
static GEMINI_API_KEY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^AIza[0-9A-Za-z_-]{16,128}$").expect("api key"));
static SAFE_SYSFILE_BASENAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9._-]+$").expect("sysfile name"));

/// `{ ok: false, error: { code, message } }` of the package parser.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PkgError {
    pub code: &'static str,
    pub message: String,
}

fn fail<T>(code: &'static str, message: impl Into<String>) -> Result<T, PkgError> {
    Err(PkgError {
        code,
        message: message.into(),
    })
}

fn has(m: &Map<String, Value>, k: &str) -> bool {
    m.contains_key(k)
}

/// `String(value ?? '').trim().slice(0, max)`.
pub fn clean_text(v: Option<&Value>, max: usize) -> String {
    let s = match v {
        None | Some(Value::Null) => String::new(),
        Some(v) => to_js_string(v),
    };
    slice16(trim(&s), max)
}

fn js_or<'a>(a: Option<&'a Value>, b: Option<&'a Value>) -> Option<&'a Value> {
    match a {
        Some(v) if truthy(v) => Some(v),
        _ => b,
    }
}

fn integer_in(v: Option<&Value>, min: i64, max: i64) -> Option<i64> {
    let x = v?.as_f64()?;
    (x.is_finite() && x.fract() == 0.0 && x >= min as f64 && x <= max as f64).then_some(x as i64)
}

/// `cloneSafeValue(value)` / `cloneSafeIdentityValue(value)`: plain JSON, depth <= 8, no
/// prototype keys; deeper values are dropped (`undefined`).
pub fn clone_safe(v: &Value, depth: usize) -> Option<Value> {
    if depth > 8 {
        return None;
    }
    match v {
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => Some(v.clone()),
        Value::Array(items) => Some(Value::Array(
            items
                .iter()
                .filter_map(|i| clone_safe(i, depth + 1))
                .collect(),
        )),
        Value::Object(m) => {
            let mut out = Map::new();
            for (k, val) in crate::jsv::ordered_entries(m) {
                if matches!(k.as_str(), "__proto__" | "constructor" | "prototype") {
                    continue;
                }
                if let Some(c) = clone_safe(val, depth + 1) {
                    out.insert(k.clone(), c);
                }
            }
            Some(Value::Object(out))
        }
    }
}

/// `parseSlotCode(code) !== null`.
fn is_slot_code(s: &str) -> bool {
    let l = trim(s).to_lowercase();
    for pre in ["vm-a-", "vm-c-", "g-"] {
        if let Some(rest) = l.strip_prefix(pre) {
            return !rest.is_empty()
                && rest.bytes().all(|b| b.is_ascii_digit())
                && rest
                    .trim_start_matches('0')
                    .parse::<u128>()
                    .map_or(!rest.trim_start_matches('0').is_empty(), |n| n >= 1);
        }
    }
    false
}

/// `isLegacyDefaultVmName(name, vmId)` (slot-code.mjs:148).
fn is_legacy_default_vm_name(name: &str, id: Option<&str>) -> bool {
    let t = trim(name);
    if t.is_empty() {
        return true;
    }
    let lower = crate::jsv::ascii_lower(t);
    if lower
        .strip_prefix("vm-")
        .is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit()))
    {
        return true;
    }
    if t.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    let id = trim(id.unwrap_or(""));
    !id.is_empty()
        && LEGACY_AUTO_VM_ID.is_match(&crate::jsv::ascii_lower(id))
        && t.to_lowercase() == id.to_lowercase()
}

/// `isAutoSlotDisplayName(name, id, slotCode)` (vm-package.mjs:168).
fn is_auto_slot_display_name(name: &str, id: Option<&str>, slot_code: Option<&str>) -> bool {
    let t = trim(name);
    if t.is_empty() || is_legacy_default_vm_name(t, id) || is_slot_code(t) {
        return true;
    }
    if AUTO_SLOT_NAME.is_match(&crate::jsv::ascii_lower(t)) {
        return true;
    }
    slot_code.is_some_and(|c| t.to_lowercase() == trim(c).to_lowercase())
}

/// `portableSlotName(name, id, slotCode)`.
fn portable_slot_name(
    name: Option<&Value>,
    id: Option<&str>,
    slot_code: Option<&str>,
) -> Option<String> {
    let t = clean_text(name, 80);
    if t.is_empty() || is_auto_slot_display_name(&t, id, slot_code) {
        return None;
    }
    Some(t)
}

/// `sanitizeProxyGeo(proxy)`.
fn sanitize_proxy_geo(proxy: &Map<String, Value>) -> Option<Value> {
    let src = plain(proxy.get("geo"));
    let flat = |k: &str| -> Option<&Value> {
        let f = match k {
            "ip" => "geo_ip",
            "country" => "geo_country",
            "country_code" | "iso3166" => "geo_country_code",
            "region" => "geo_region",
            "city" => "geo_city",
            "timezone" => "geo_timezone",
            "isp" => "geo_isp",
            "org" => "geo_org",
            "asn" => "geo_asn",
            _ => return None,
        };
        proxy.get(f)
    };
    fn usable(v: Option<&Value>) -> Option<&Value> {
        v.filter(|v| !v.is_null() && v.as_str() != Some(""))
    }
    let mut out = Map::new();
    for key in PROXY_GEO_KEYS {
        let raw = usable(src.and_then(|s| s.get(key))).or_else(|| flat(key));
        let Some(raw) = usable(raw) else { continue };
        let max = if matches!(key, "country_code" | "iso3166") {
            8
        } else {
            120
        };
        let cleaned = clean_text(Some(raw), max);
        if !cleaned.is_empty() {
            out.insert(key.into(), Value::from(cleaned));
        }
    }
    (!out.is_empty()).then_some(Value::Object(out))
}

/// `cleanIdentityJson(raw)`.
fn clean_identity_json(raw: Option<&Value>) -> Option<Value> {
    let m = plain(raw)?;
    let mut cloned = clone_safe(&Value::Object(m.clone()), 0)?;
    if let Value::Object(o) = &mut cloned {
        o.shift_remove("vm_id");
    }
    Some(cloned)
}

/// `exportPortableComputerProfile(profile)` (identity/unified-identity.mjs:1299).
pub fn export_portable_computer_profile(profile: Option<&Value>) -> Option<Value> {
    let m = plain(profile)?;
    let mut cloned = clone_safe(&Value::Object(m.clone()), 0)?;
    if let Value::Object(o) = &mut cloned {
        o.shift_remove("env_id");
        o.shift_remove("seed_id");
    }
    Some(cloned)
}

/// `isLocalEgressProxy(proxy)` (vm/egress.mjs:243).
fn is_local_egress_proxy(p: &Map<String, Value>) -> bool {
    let id = p
        .get("id")
        .filter(|v| truthy(v))
        .map(to_js_string)
        .unwrap_or_default();
    let id = trim(&id);
    if id == "px-local" || id.starts_with("px-local-") {
        return true;
    }
    let s = |k: &str| {
        p.get(k)
            .filter(|v| truthy(v))
            .map(to_js_string)
            .unwrap_or_default()
    };
    let scheme = if s("scheme").is_empty() {
        s("kind")
    } else {
        s("scheme")
    };
    trim(&scheme).to_lowercase() == "local" || trim(&s("host")).to_lowercase() == "local"
}

/// `proxyDocument(proxy, label)` (vm-package.mjs:1046).
pub fn proxy_document(proxy: Option<&Value>, label: Option<&str>) -> Value {
    let Some(p) = plain(proxy) else {
        return Value::Null;
    };
    if is_local_egress_proxy(p) {
        let mut m = Map::new();
        m.insert("kind".into(), Value::from("local"));
        return Value::Object(m);
    }
    let host = clean_text(p.get("host"), 253);
    let port = crate::jsv::to_number(p.get("port"));
    if host.is_empty() || !(port.is_finite() && port.fract() == 0.0) {
        return Value::Null;
    }
    let raw_scheme = {
        let v = js_or(js_or(p.get("scheme"), p.get("kind")), p.get("protocol"));
        clean_text(v, 16).to_lowercase()
    };
    let kind = if raw_scheme == "http" {
        "http"
    } else {
        "socks5"
    };
    let username = match p.get("username") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(v) => Some(to_js_string(v)),
    };
    let password = match (&username, p.get("password")) {
        (None, _) | (_, None | Some(Value::Null)) => Value::Null,
        (_, Some(v)) => Value::from(to_js_string(v)),
    };
    let label_text = {
        let l = label.filter(|l| !l.is_empty()).map(Value::from);
        clean_text(l.as_ref().or(p.get("label")), 80)
    };
    let mut out = Map::new();
    out.insert("kind".into(), Value::from(kind));
    out.insert("host".into(), Value::from(host));
    out.insert("port".into(), crate::jsv::number(port));
    out.insert("username".into(), username.map_or(Value::Null, Value::from));
    out.insert("password".into(), password);
    out.insert(
        "label".into(),
        if label_text.is_empty() {
            Value::Null
        } else {
            Value::from(label_text)
        },
    );
    for k in ["domain_forward", "dns_disable_svcb_https"] {
        if let Some(b @ Value::Bool(_)) = p.get(k) {
            out.insert(k.into(), b.clone());
        }
    }
    if let Some(geo) = sanitize_proxy_geo(p) {
        out.insert("geo".into(), geo);
    }
    Value::Object(out)
}

/// The inputs of `buildGeminiPackage({...})`.
#[derive(Default)]
pub struct GeminiPackageInput<'a> {
    pub env: &'a Value,
    pub prefs: &'a Value,
    pub proxy: Option<&'a Value>,
    pub proxy_label: Option<String>,
    pub credential: Option<&'a Value>,
    pub credential_format: Option<&'a Value>,
    pub api_key: Option<&'a Value>,
    pub computer_profile: Option<&'a Value>,
    pub system_files: Option<&'a Value>,
    pub identity_json: Option<&'a Value>,
    pub now_ms: i64,
}

/// `buildGeminiPackage({...})` (vm-package.mjs:1234).
pub fn build_gemini_package(i: &GeminiPackageInput<'_>) -> Value {
    let env = i.env;
    let prefs = i.prefs;
    let api_key_truthy = i.api_key.is_some_and(truthy);
    let method =
        if env.get("auth_method").and_then(Value::as_str) == Some("api_key") || api_key_truthy {
            "api_key"
        } else {
            "oauth"
        };
    let raw_name = js_or(prefs.get("display_name"), env.get("name"));
    let env_id = env.get("id").map(to_js_string);
    let slot_code = env
        .get("slot_code")
        .filter(|v| !v.is_null())
        .map(to_js_string);
    let custom_name = portable_slot_name(
        raw_name.filter(|v| truthy(v)),
        env.get("id")
            .filter(|v| !v.is_null())
            .and(env_id.as_deref()),
        slot_code.as_deref(),
    );
    let empty = Map::new();
    let env_acc = plain(env.get("account")).unwrap_or(&empty);
    let profile_acc = plain(i.computer_profile.and_then(|p| p.get("account"))).unwrap_or(&empty);
    let cred_obj = plain(i.credential).unwrap_or(&empty);
    let text_or_null = |v: Option<&Value>, max: usize| {
        let t = clean_text(v, max);
        (!t.is_empty()).then_some(t)
    };
    let email = text_or_null(
        js_or(
            js_or(cred_obj.get("email"), env_acc.get("email")),
            profile_acc.get("principal_email"),
        ),
        200,
    );
    let email_v = email.clone().map(Value::from);
    let principal = text_or_null(
        js_or(
            js_or(
                cred_obj.get("principal_email"),
                profile_acc.get("principal_email"),
            ),
            email_v.as_ref(),
        ),
        200,
    );
    let project = text_or_null(
        js_or(cred_obj.get("project_id"), env_acc.get("project_id")),
        128,
    );
    let client = text_or_null(
        js_or(
            cred_obj.get("oauth_client_id"),
            profile_acc.get("oauth_client_id"),
        ),
        240,
    );
    let bool_of = |k: &str| match cred_obj.get(k) {
        Some(Value::Bool(b)) => Some(*b),
        _ => match profile_acc.get(k) {
            Some(Value::Bool(b)) => Some(*b),
            _ => None,
        },
    };
    let mut account = Map::new();
    if let Some(e) = &email {
        account.insert("email".into(), Value::from(e.as_str()));
    }
    if let Some(p) = principal {
        account.insert("principal_email".into(), Value::from(p));
    }
    if let Some(p) = project {
        account.insert("project_id".into(), Value::from(p));
    }
    if let Some(c) = client {
        account.insert("oauth_client_id".into(), Value::from(c));
    }
    if let Some(b) = bool_of("tos_accepted") {
        account.insert("tos_accepted".into(), Value::Bool(b));
    }
    if let Some(b) = bool_of("is_gcp_tos") {
        account.insert("is_gcp_tos".into(), Value::Bool(b));
    }
    if env_acc.get("tier").is_some_and(truthy) {
        account.insert(
            "tier".into(),
            Value::from(clean_text(env_acc.get("tier"), 64)),
        );
    }
    if env.get("auth_state").is_some_and(truthy) {
        account.insert(
            "auth_state".into(),
            Value::from(clean_text(env.get("auth_state"), 32)),
        );
    }
    if let Some(v) = prefs.get("subscription_expires_at")
        && !v.is_null()
        && v.as_str() != Some("")
    {
        account.insert("subscription_expires_at".into(), v.clone());
    }
    let max_conc = crate::jsv::to_number(env.get("max_concurrency"));
    let weight = crate::jsv::to_number(prefs.get("weight"));
    let level = crate::jsv::to_number(prefs.get("schedule_level"));
    let int_in = |x: f64, lo: f64, hi: f64| x.is_finite() && x.fract() == 0.0 && x >= lo && x <= hi;
    let mut policy = Map::new();
    if int_in(weight, 1.0, 100.0) {
        policy.insert("weight".into(), crate::jsv::number(weight));
    }
    if int_in(level, 1.0, 10.0) {
        policy.insert("schedule_level".into(), crate::jsv::number(level));
    }
    let portable = export_portable_computer_profile(i.computer_profile);
    let clean_id = clean_identity_json(i.identity_json);
    let clean_sys = plain(i.system_files).and_then(|m| clone_safe(&Value::Object(m.clone()), 0));
    let environment = if portable.is_some() || clean_sys.is_some() || clean_id.is_some() {
        let mut e = Map::new();
        e.insert("runtime_type".into(), Value::from(RUNTIME_HOST));
        if let Some(p) = portable {
            e.insert("computer_profile".into(), p);
        }
        if let Some(s) = clean_sys {
            e.insert("system_files".into(), s);
        }
        if let Some(c) = clean_id {
            e.insert("identity_json".into(), c);
        }
        Value::Object(e)
    } else {
        Value::Null
    };
    let clean_api_key = i
        .api_key
        .and_then(Value::as_str)
        .map(|s| trim(s).to_owned())
        .unwrap_or_default();
    let cred_block = if method == "api_key" && !clean_api_key.is_empty() {
        let mut c = Map::new();
        c.insert("platform".into(), Value::from("gemini"));
        c.insert("auth_method".into(), Value::from("api_key"));
        c.insert("api_key".into(), Value::from(clean_api_key));
        Value::Object(c)
    } else if method == "oauth"
        && let Some(cm) = plain(i.credential).filter(|m| !m.is_empty())
    {
        let mut c = Map::new();
        c.insert("platform".into(), Value::from("gemini"));
        c.insert("auth_method".into(), Value::from("oauth"));
        if i.credential_format.is_some_and(truthy) {
            c.insert(
                "format".into(),
                Value::from(clean_text(i.credential_format, 48)),
            );
        }
        c.insert(
            "data".into(),
            clone_safe(&Value::Object(cm.clone()), 0).unwrap_or(Value::Null),
        );
        Value::Object(c)
    } else {
        Value::Null
    };
    let mut vm = Map::new();
    vm.insert("name".into(), custom_name.map_or(Value::Null, Value::from));
    vm.insert("platform".into(), Value::from("gemini"));
    vm.insert("family".into(), Value::from("gemini"));
    vm.insert("runtime_type".into(), Value::from(RUNTIME_HOST));
    vm.insert("auth_method".into(), Value::from(method));
    if env["max_sessions_override"] == true {
        vm.insert("max_sessions".into(), env["max_sessions"].clone());
    }
    if env["concurrency_override"] != false && int_in(max_conc, 1.0, GEMINI_MAX_CONCURRENCY as f64)
    {
        vm.insert("max_concurrency".into(), crate::jsv::number(max_conc));
    }
    vm.insert(
        "schedulable".into(),
        Value::Bool(prefs.get("schedulable") != Some(&Value::Bool(false))),
    );
    vm.insert(
        "telemetry_enabled".into(),
        match prefs.get("telemetry_enabled") {
            Some(b @ Value::Bool(_)) => b.clone(),
            _ => Value::Null,
        },
    );
    vm.insert("policy".into(), Value::Object(policy));
    if let Some(Value::Array(list)) = env.get("call_models")
        && !list.is_empty()
    {
        let kept: Vec<Value> = list
            .iter()
            .filter(|m| m.as_str().is_some_and(|s| !trim(s).is_empty()))
            .take(64)
            .cloned()
            .collect();
        vm.insert("call_models".into(), Value::Array(kept));
    }
    let mut doc = Map::new();
    doc.insert("type".into(), Value::from(VM_PACKAGE_TYPE));
    doc.insert("version".into(), Value::from(VM_PACKAGE_VERSION));
    doc.insert("stateless".into(), Value::Bool(true));
    doc.insert(
        "exported_at".into(),
        iso(i.now_ms as f64).map_or(Value::Null, Value::from),
    );
    doc.insert("vm".into(), Value::Object(vm));
    doc.insert(
        "account".into(),
        if account.is_empty() {
            Value::Null
        } else {
            Value::Object(account)
        },
    );
    doc.insert(
        "proxy".into(),
        proxy_document(i.proxy, i.proxy_label.as_deref()),
    );
    doc.insert("environment".into(), environment);
    doc.insert("credential".into(), cred_block);
    Value::Object(doc)
}

/// `unwrapPackageEnvelope(raw)` -> `(doc, options)`.
pub fn unwrap_package_envelope(raw: &Value) -> (Value, Map<String, Value>) {
    let Some(m) = plain(Some(raw)) else {
        return (raw.clone(), Map::new());
    };
    if let Some(pkg @ Value::Object(_)) = m.get("package") {
        let mut rest = m.clone();
        rest.shift_remove("package");
        return (pkg.clone(), rest);
    }
    (raw.clone(), Map::new())
}

fn classify_platform(v: Option<&Value>) -> Option<String> {
    let s = clean_text(v, 24).to_lowercase();
    match s.as_str() {
        "" => None,
        "gemini" => Some("gemini".into()),
        "openai" | "codex" | "gpt" | "chatgpt" => Some("openai".into()),
        "anthropic" | "claude" => Some("anthropic".into()),
        other => Some(format!("unknown:{other}")),
    }
}

/// `resolvePackagePlatform(doc)`.
fn resolve_platform(doc: &Map<String, Value>) -> Result<String, PkgError> {
    let vm = plain(doc.get("vm"));
    let vp = classify_platform(vm.and_then(|v| v.get("platform")));
    let vf = classify_platform(vm.and_then(|v| v.get("family")));
    if let (Some(a), Some(b)) = (&vp, &vf)
        && a != b
    {
        return fail("credential_kind_mismatch", "vm.platform 与 vm.family 冲突");
    }
    match vp.or(vf).as_deref() {
        Some(p @ ("gemini" | "openai" | "anthropic")) => Ok(p.to_owned()),
        Some(_) => Ok("anthropic".into()),
        None => {
            let cred = doc.get("credential").and_then(|c| c.get("platform"));
            match classify_platform(cred).as_deref() {
                Some(p @ ("gemini" | "openai")) => Ok(p.to_owned()),
                _ => Ok("anthropic".into()),
            }
        }
    }
}

/// `net.isIPv6`.
fn is_ipv6(s: &str) -> bool {
    matches!(s.parse::<IpAddr>(), Ok(IpAddr::V6(_)))
        || s.split_once('%')
            .is_some_and(|(a, z)| !z.is_empty() && a.parse::<std::net::Ipv6Addr>().is_ok())
}

/// `normalizeSocksHost(value)` (vm/socks-address.mjs).
fn normalize_socks_host(v: Option<&Value>) -> String {
    let raw = v
        .filter(|v| truthy(v))
        .map(to_js_string)
        .unwrap_or_default();
    let mut host = trim(&raw).to_owned();
    if host.is_empty() {
        return host;
    }
    if host.starts_with('[')
        && host.ends_with(']')
        && host.len() >= 2
        && is_ipv6(&host[1..host.len() - 1])
    {
        host = host[1..host.len() - 1].to_owned();
    }
    if is_ipv6(&host) {
        return match url::Url::parse(&format!("socks5://[{host}]")) {
            Ok(u) => u
                .host_str()
                .map(|h| h.trim_start_matches('[').trim_end_matches(']').to_owned())
                .unwrap_or_default(),
            Err(_) => String::new(),
        };
    }
    if host.chars().any(|c| {
        vm2_catalog::gemini_policy::js::is_js_space(c)
            || matches!(c, '[' | ']' | ':' | '/' | '@' | '?' | '#' | '\\')
    }) {
        return String::new();
    }
    host
}

/// `parseProxy(raw)` (vm-package.mjs:1438): `Ok(None)` for null.
pub fn parse_proxy(raw: Option<&Value>) -> Result<Option<Value>, PkgError> {
    let raw = match raw {
        None | Some(Value::Null) => return Ok(None),
        Some(v) => v,
    };
    let Some(r) = plain(Some(raw)) else {
        return fail("invalid_package", "proxy 必须是对象或 null");
    };
    let raw_kind = clean_text(
        js_or(js_or(r.get("kind"), r.get("scheme")), r.get("protocol")),
        16,
    )
    .to_lowercase();
    if raw_kind == "local" || r.get("host").and_then(Value::as_str) == Some("local") {
        let mut m = Map::new();
        m.insert("kind".into(), Value::from("local"));
        return Ok(Some(Value::Object(m)));
    }
    if !raw_kind.is_empty() && !matches!(raw_kind.as_str(), "socks5" | "socks5h" | "http") {
        return fail("invalid_proxy", "代理协议仅支持 socks5、http 或 local");
    }
    let scheme = if raw_kind == "http" { "http" } else { "socks5" };
    let coalesce = |a: &str, b: &str| match r.get(a) {
        None | Some(Value::Null) => r.get(b),
        v => v,
    };
    if r.get("password").is_some_and(truthy)
        && clean_text(coalesce("username", "user"), 200).is_empty()
    {
        return fail(
            "invalid_proxy",
            format!("{} 不能只有密码没有用户名", scheme.to_uppercase()),
        );
    }
    let bad_addr = || {
        fail(
            "invalid_proxy",
            format!("{} 地址无效", scheme.to_uppercase()),
        )
    };
    // parseSocks5Fields -> socks5Record (scheme is already socks5 / http here).
    let host = normalize_socks_host(r.get("host"));
    if host.is_empty() || host.bytes().all(|b| b.is_ascii_digit()) {
        return bad_addr();
    }
    let port = crate::jsv::to_number(r.get("port"));
    if !(port.is_finite() && port.fract() == 0.0 && (1.0..=65535.0).contains(&port)) {
        return bad_addr();
    }
    let user = match coalesce("username", "user") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(v) => Some(to_js_string(v)),
    };
    let pass = match (&user, coalesce("password", "pass")) {
        (None, _) => None,
        (Some(_), None | Some(Value::Null)) => Some(String::new()),
        (Some(_), Some(v)) => Some(to_js_string(v)),
    };
    for k in ["domain_forward", "dns_disable_svcb_https"] {
        if let Some(v) = r.get(k)
            && !v.is_null()
            && !v.is_boolean()
        {
            return fail("invalid_proxy", format!("proxy.{k} 必须是布尔值"));
        }
    }
    let label = clean_text(r.get("label"), 80);
    let mut out = Map::new();
    out.insert("kind".into(), Value::from(scheme));
    out.insert("scheme".into(), Value::from(scheme));
    out.insert("host".into(), Value::from(trim(&host)));
    out.insert("port".into(), crate::jsv::number(port));
    out.insert("username".into(), user.map_or(Value::Null, Value::from));
    out.insert("password".into(), pass.map_or(Value::Null, Value::from));
    out.insert(
        "label".into(),
        if label.is_empty() {
            Value::Null
        } else {
            Value::from(label)
        },
    );
    for k in ["domain_forward", "dns_disable_svcb_https"] {
        if let Some(b @ Value::Bool(_)) = r.get(k) {
            out.insert(k.into(), b.clone());
        }
    }
    if let Some(geo) = sanitize_proxy_geo(r) {
        out.insert("geo".into(), geo);
    }
    Ok(Some(Value::Object(out)))
}

/// `validateUnifiedSystemFiles(raw)`.
fn validate_system_files(raw: Option<&Value>) -> Result<Option<Value>, PkgError> {
    let raw = match raw {
        None | Some(Value::Null) => return Ok(None),
        Some(v) => v,
    };
    let Some(r) = plain(Some(raw)) else {
        return fail("invalid_environment", "environment.system_files 必须是对象");
    };
    let mut out = Map::new();
    for key in [
        "hostname",
        "machine_id",
        "timezone",
        "locale",
        "os_release",
        "kin_computer",
    ] {
        let v = match r.get(key) {
            None | Some(Value::Null) => continue,
            Some(v) => v,
        };
        let Some(s) = v.as_str() else {
            return fail(
                "invalid_environment",
                format!("system_files.{key} 必须是字符串"),
            );
        };
        if s.len() > MAX_SYSFILE_BYTES {
            return fail(
                "invalid_environment",
                format!("system_files.{key} 超过 64 KiB"),
            );
        }
        out.insert(key.into(), v.clone());
    }
    for map_key in ["dmi", "hardware"] {
        let v = match r.get(map_key) {
            None | Some(Value::Null) => continue,
            Some(v) => v,
        };
        let Some(m) = plain(Some(v)) else {
            return fail(
                "invalid_environment",
                format!("system_files.{map_key} 必须是对象"),
            );
        };
        if m.len() > MAX_SYSFILE_ENTRIES {
            return fail(
                "invalid_environment",
                format!("system_files.{map_key} 条目超过上限 ({MAX_SYSFILE_ENTRIES})"),
            );
        }
        let mut map_out = Map::new();
        for (k, v) in crate::jsv::ordered_entries(m) {
            if !SAFE_SYSFILE_BASENAME.is_match(k) || k == "." || k == ".." {
                return fail(
                    "invalid_environment",
                    format!("system_files.{map_key} 键名无效: {}", slice16(k, 64)),
                );
            }
            if !matches!(v, Value::String(_) | Value::Number(_) | Value::Bool(_)) {
                return fail(
                    "invalid_environment",
                    format!("system_files.{map_key}.{k} 值无效"),
                );
            }
            let s = to_js_string(v);
            if s.len() > MAX_SYSFILE_BYTES {
                return fail(
                    "invalid_environment",
                    format!("system_files.{map_key}.{k} 超过 64 KiB"),
                );
            }
            map_out.insert(k.clone(), Value::from(s));
        }
        out.insert(map_key.into(), Value::Object(map_out));
    }
    Ok((!out.is_empty()).then_some(Value::Object(out)))
}

/// `normalizeRuntimeType(raw, null)`.
fn normalize_runtime_type(v: &Value) -> Option<&'static str> {
    let s = if truthy(v) {
        to_js_string(v)
    } else {
        String::new()
    };
    match trim(&s).to_lowercase().as_str() {
        "kvm" | "qemu" | "libvirt" => Some("kvm"),
        "host" | "host-kernel" => Some("host"),
        "docker" => Some("docker"),
        _ => None,
    }
}

/// `parseEnvironment(raw, { platform: 'gemini' })`.
fn parse_environment(raw: Option<&Value>) -> Result<Option<Value>, PkgError> {
    let raw = match raw {
        None | Some(Value::Null) => return Ok(None),
        Some(v) => v,
    };
    let Some(r) = plain(Some(raw)) else {
        return fail("invalid_environment", "environment 必须是对象或 null");
    };
    let mut out = Map::new();
    if let Some(rt) = r
        .get("runtime_type")
        .filter(|v| !v.is_null() && v.as_str() != Some(""))
    {
        let Some(t) = normalize_runtime_type(rt) else {
            return fail("invalid_environment", "environment.runtime_type 无效");
        };
        out.insert("runtime_type".into(), Value::from(t));
    }
    if let Some(p) = r.get("computer_profile").filter(|v| !v.is_null()) {
        if plain(Some(p)).is_none() || plain(p.get("device")).is_none() {
            return fail(
                "invalid_environment",
                "environment.computer_profile 必须包含 device 对象",
            );
        }
        out.insert(
            "computer_profile".into(),
            export_portable_computer_profile(Some(p)).unwrap_or(Value::Null),
        );
    }
    if let Some(sf) = validate_system_files(r.get("system_files"))? {
        out.insert("system_files".into(), sf);
    }
    if let Some(id) = r.get("identity_json").filter(|v| !v.is_null()) {
        if plain(Some(id)).is_none() {
            return fail(
                "invalid_environment",
                "environment.identity_json 必须是对象",
            );
        }
        out.insert(
            "identity_json".into(),
            clean_identity_json(Some(id)).unwrap_or(Value::Null),
        );
    }
    Ok((!out.is_empty()).then_some(Value::Object(out)))
}

/// `parseGeminiCredential(raw, expectedMethod, accountMeta)`.
fn parse_credential(
    raw: Option<&Value>,
    expected: &str,
    account: Option<&Map<String, Value>>,
) -> Result<Option<Value>, PkgError> {
    let raw = match raw {
        None | Some(Value::Null) => return Ok(None),
        Some(v) => v,
    };
    let Some(r) = plain(Some(raw)) else {
        return fail("invalid_package", "credential 必须是对象或 null");
    };
    let platform = clean_text(r.get("platform"), 16).to_lowercase();
    if !platform.is_empty() && platform != "gemini" {
        return fail("credential_kind_mismatch", "Gemini 包不能携带其他平台凭证");
    }
    let method_src = if r.get("auth_method").is_some_and(truthy) {
        r.get("auth_method").cloned()
    } else if r.get("api_key").is_some_and(truthy) {
        Some(Value::from("api_key"))
    } else {
        Some(Value::from(if expected.is_empty() {
            "oauth"
        } else {
            expected
        }))
    };
    let method = clean_text(method_src.as_ref(), 16).to_lowercase();
    if method != "oauth" && method != "api_key" {
        return fail(
            "invalid_package",
            "Gemini auth_method 必须是 oauth 或 api_key",
        );
    }
    if !expected.is_empty() && method != expected {
        return fail(
            "credential_kind_mismatch",
            "Gemini 凭证类型与 vm.auth_method 不一致",
        );
    }
    if method == "api_key" {
        let key = r
            .get("api_key")
            .and_then(Value::as_str)
            .map(|s| trim(s).to_owned())
            .unwrap_or_default();
        if !GEMINI_API_KEY.is_match(&key) {
            return fail("gemini_invalid_api_key", "请提供有效格式的 Gemini API Key");
        }
        let mut m = Map::new();
        m.insert("platform".into(), Value::from("gemini"));
        m.insert("auth_method".into(), Value::from("api_key"));
        m.insert("api_key".into(), Value::from(key));
        return Ok(Some(Value::Object(m)));
    }
    let data = plain(r.get("data"))
        .or_else(|| plain(r.get("credential")))
        .unwrap_or(r);
    let merged = match account {
        Some(acc) => {
            let mut m = data.clone();
            for k in ["email", "principal_email", "project_id", "oauth_client_id"] {
                if !data.get(k).is_some_and(truthy) && acc.get(k).is_some_and(truthy) {
                    m.insert(k.into(), acc[k].clone());
                }
            }
            for k in ["tos_accepted", "is_gcp_tos"] {
                if !data.get(k).is_some_and(Value::is_boolean)
                    && acc.get(k).is_some_and(Value::is_boolean)
                {
                    m.insert(k.into(), acc[k].clone());
                }
            }
            m
        }
        None => data.clone(),
    };
    let Some(normalized) = oi::normalize_import(&Value::Object(merged), Some(0)) else {
        return fail(
            "gemini_oauth_import_invalid",
            "Google 账号文件中的凭据格式无效",
        );
    };
    let format = clean_text(r.get("format"), 48);
    let mut m = Map::new();
    m.insert("platform".into(), Value::from("gemini"));
    m.insert("auth_method".into(), Value::from("oauth"));
    m.insert(
        "format".into(),
        if format.is_empty() {
            Value::Null
        } else {
            Value::from(format)
        },
    );
    m.insert(
        "data".into(),
        clone_safe(&Value::Object(data.clone()), 0).unwrap_or(Value::Null),
    );
    m.insert("oauth".into(), normalized);
    Ok(Some(Value::Object(m)))
}

/// What the Gemini import route reads from a parsed package.
#[derive(Clone, Debug)]
pub struct GeminiPackageSpec {
    /// `spec.vm` (`name`, `auth_method`, `max_concurrency`, `schedulable`, `telemetry_enabled`,
    /// `policy`).
    pub vm: Value,
    pub account: Option<Value>,
    pub proxy: Option<Value>,
    pub environment: Option<Value>,
    pub credential: Option<Value>,
}

/// `parseVmPackage(doc, { forceStateless: true, ignoreProxy })`, Gemini only: `Ok(None)` = a
/// valid Claude / Codex package (the route answers `credential_kind_mismatch`); the Claude /
/// Codex validation itself is vm2-slot's (a malformed non-Gemini package gets that package's
/// error in Node, here the same 409 as a well-formed one; DIFFERENCES.md).
pub fn parse_gemini_package(
    doc: &Value,
    ignore_proxy: bool,
) -> Result<Option<GeminiPackageSpec>, PkgError> {
    let Some(d) = plain(Some(doc)) else {
        return fail("invalid_package", "包必须是 JSON 对象");
    };
    let version_ok = matches!(
        d.get("version").and_then(Value::as_f64),
        Some(v) if v == VM_PACKAGE_LEGACY_VERSION as f64 || v == VM_PACKAGE_VERSION as f64
    );
    if d.get("type").and_then(Value::as_str) != Some(VM_PACKAGE_TYPE) || !version_ok {
        return fail("invalid_package", "不是 vm2api 单槽包");
    }
    let Some(vm) = plain(d.get("vm")) else {
        return fail("invalid_package", "缺少 vm");
    };
    if let Some(a) = d.get("account")
        && !a.is_null()
        && plain(Some(a)).is_none()
    {
        return fail("invalid_package", "account 必须是对象或 null");
    }
    let account = plain(d.get("account")).and_then(|a| clone_safe(&Value::Object(a.clone()), 0));
    if resolve_platform(d)? != "gemini" {
        return Ok(None);
    }
    // parseGeminiPackage
    let cred_platform =
        clean_text(d.get("credential").and_then(|c| c.get("platform")), 16).to_lowercase();
    if !cred_platform.is_empty() && cred_platform != "gemini" {
        return fail("credential_kind_mismatch", "Gemini 包不能携带其他平台凭证");
    }
    let method_src = js_or(
        js_or(
            vm.get("auth_method"),
            d.get("credential").and_then(|c| c.get("auth_method")),
        ),
        None,
    )
    .filter(|v| truthy(v))
    .cloned()
    .unwrap_or_else(|| Value::from("oauth"));
    let method = clean_text(Some(&method_src), 16).to_lowercase();
    if method != "oauth" && method != "api_key" {
        return fail("invalid_package", "vm.auth_method 必须是 oauth 或 api_key");
    }
    let mut max_conc = Value::Null;
    if let Some(v) = vm.get("max_concurrency").filter(|v| !v.is_null()) {
        let Some(n) = integer_in(Some(v), 1, GEMINI_MAX_CONCURRENCY) else {
            return fail(
                "gemini_invalid_concurrency",
                format!("vm.max_concurrency 必须为 1 到 {GEMINI_MAX_CONCURRENCY} 的整数"),
            );
        };
        max_conc = Value::from(n);
    }
    if let Some(t) = vm.get("telemetry_enabled")
        && !t.is_null()
        && !t.is_boolean()
    {
        return fail(
            "invalid_package",
            "vm.telemetry_enabled 必须是布尔值或 null",
        );
    }
    let empty = Value::Object(Map::new());
    let raw_policy = match vm.get("policy") {
        None | Some(Value::Null) => &empty,
        Some(p) => p,
    };
    let Some(rp) = plain(Some(raw_policy)) else {
        return fail("invalid_package", "vm.policy 必须是对象");
    };
    let mut policy = Map::new();
    if let Some(w) = rp.get("weight").filter(|v| !v.is_null()) {
        let Some(n) = integer_in(Some(w), 1, 100) else {
            return fail("invalid_package", "weight 必须是 1 到 100 的整数");
        };
        policy.insert("weight".into(), Value::from(n));
    }
    if let Some(l) = rp.get("schedule_level").filter(|v| !v.is_null()) {
        let Some(n) = integer_in(Some(l), 1, 10) else {
            return fail("invalid_package", "schedule_level 必须是 1 到 10 的整数");
        };
        policy.insert("schedule_level".into(), Value::from(n));
    }
    let proxy = if ignore_proxy {
        None
    } else {
        parse_proxy(d.get("proxy"))?
    };
    if proxy
        .as_ref()
        .and_then(|p| p.get("kind"))
        .and_then(Value::as_str)
        == Some("local")
    {
        return fail(
            "invalid_proxy",
            "Gemini 不支持本机直连出口，请提供 SOCKS5 或 HTTP 代理",
        );
    }
    let environment = parse_environment(if has(d, "environment") {
        d.get("environment")
    } else {
        None
    })?;
    let credential = parse_credential(
        if has(d, "credential") {
            d.get("credential")
        } else {
            None
        },
        &method,
        account.as_ref().and_then(|a| a.as_object()),
    )?;
    let raw_name = clean_text(vm.get("name"), 80);
    let name = if is_auto_slot_display_name(&raw_name, None, None) {
        String::new()
    } else {
        raw_name
    };
    let mut v = Map::new();
    v.insert("name".into(), Value::from(name));
    v.insert("platform".into(), Value::from("gemini"));
    v.insert("family".into(), Value::from("gemini"));
    v.insert("runtime_type".into(), Value::from(RUNTIME_HOST));
    v.insert("auth_method".into(), Value::from(method));
    v.insert("max_concurrency".into(), max_conc);
    if let Some(value) = vm.get("max_sessions").filter(|v| !v.is_null()) {
        let Some(sessions) = integer_in(Some(value), 1, 256) else {
            return fail(
                "gemini_invalid_sessions",
                "vm.max_sessions 必须为 1 到 256 的整数",
            );
        };
        v.insert("max_sessions".into(), Value::from(sessions));
    }
    v.insert(
        "schedulable".into(),
        Value::Bool(vm.get("schedulable") != Some(&Value::Bool(false))),
    );
    v.insert(
        "telemetry_enabled".into(),
        match vm.get("telemetry_enabled") {
            Some(b @ Value::Bool(_)) => b.clone(),
            _ => Value::Null,
        },
    );
    v.insert("policy".into(), Value::Object(policy));
    Ok(Some(GeminiPackageSpec {
        vm: Value::Object(v),
        account,
        proxy,
        environment,
        credential,
    }))
}

/// `spec` as Node returns it (for golden comparisons).
pub fn spec_json(s: &GeminiPackageSpec) -> Value {
    let mut m = Map::new();
    m.insert("vm".into(), s.vm.clone());
    m.insert("account".into(), s.account.clone().unwrap_or(Value::Null));
    m.insert("proxy".into(), s.proxy.clone().unwrap_or(Value::Null));
    m.insert(
        "environment".into(),
        s.environment.clone().unwrap_or(Value::Null),
    );
    m.insert(
        "credential".into(),
        s.credential.clone().unwrap_or(Value::Null),
    );
    Value::Object(m)
}

/// `name.length` in UTF-16 units (the import route's 80-character check).
pub fn name_len(s: &str) -> usize {
    len16(s)
}
