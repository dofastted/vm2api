//! The unified computer identity of a Gemini or Codex environment —
//! identity/unified-identity.mjs: `sanitizeComputerProfileForApi` (:1039),
//! `readComputerProfile` (:635), `collectComputerSystemFiles` (:581),
//! `materializeUnifiedComputerIdentity` (:1313) with its helpers
//! (`normalizeGeoCandidate`, `pickFallbackGeo`, `normalizeIso3166`,
//! `normalizeBcp47Locale`, `toPosixLocale`, `normalizeIp`,
//! `normalizeAccountMeta`, `ensureSafeSubdir`, `writeSafeSystemTextFile`,
//! `cloneSafeIdentityValue`), and identity/slot-computer.mjs
//! `syncComputerSystemTimezone` (:573) with `readValidatedZoneinfoBytes` /
//! `overwriteRegularFileInPlaceOrCreate`.

use std::fs;
use std::io::{Seek as _, Write as _};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::Path;

use crate::jscompat_local::json::{self as jsjson, JsObject, JsValue, js_trim};
use crate::jscompat_local::path as jspath;
use crate::machine_profile::valid_timezone;
use crate::machine_spec::MachineRandom;

use super::profile::clone_safe;

pub const UNIFIED_IDENTITY_SCHEMA_VERSION: f64 = 1.0;
pub const DEFAULT_UNIFIED_PLATFORM: &str = "windows";
pub const CODEX_DEFAULT_PLATFORM: &str = "linux";
pub const CODEX_MACHINE_ARCH: &str = "x86_64";
pub const CODEX_SUPPORTED_OS_IDS: [&str; 3] = ["debian", "ubuntu", "fedora"];
pub const COMPUTER_PROFILE_FILENAME: &str = "computer-profile.json";
/// `DEFAULT_TIMEZONE` (core/timezone.mjs).
pub const DEFAULT_TIMEZONE: &str = "America/Los_Angeles";
const MAX_SYSTEM_FILE_BYTES: usize = 64 * 1024;
const MAX_RESTORE_SYSFILE_ENTRIES: usize = 128;
const MAX_LOCALTIME_BYTES: u64 = 64 * 1024;
/// The zoneinfo tree Node reads (`/usr/share/zoneinfo`).
pub const ZONEINFO_ROOT: &str = concat!("/usr", "/share", "/zoneinfo");

/// `FALLBACK_US_GEOS`: (region, region_code, city, timezone).
const FALLBACK_US_GEOS: [(&str, &str, &str, &str); 3] = [
    ("New York", "NY", "New York", "America/New_York"),
    ("California", "CA", "Los Angeles", "America/Los_Angeles"),
    ("Oregon", "OR", "Portland", "America/Los_Angeles"),
];

fn country_default_locale(iso: &str) -> Option<&'static str> {
    Some(match iso {
        "US" => "en-US",
        "GB" | "UK" => "en-GB",
        "CA" => "en-CA",
        "AU" => "en-AU",
        "NZ" => "en-NZ",
        "SG" => "en-SG",
        "IE" => "en-IE",
        "JP" => "ja-JP",
        "KR" => "ko-KR",
        "DE" => "de-DE",
        "FR" => "fr-FR",
        "NL" => "nl-NL",
        "ES" => "es-ES",
        "IT" => "it-IT",
        "BR" => "pt-BR",
        "TW" => "zh-TW",
        "HK" => "zh-HK",
        "CN" => "zh-CN",
        _ => return None,
    })
}

fn country_default_timezone(iso: &str) -> Option<&'static str> {
    Some(match iso {
        "US" => "America/Los_Angeles",
        "GB" | "UK" => "Europe/London",
        "CA" => "America/Toronto",
        "AU" => "Australia/Sydney",
        "NZ" => "Pacific/Auckland",
        "SG" => "Asia/Singapore",
        "IE" => "Europe/Dublin",
        "JP" => "Asia/Tokyo",
        "KR" => "Asia/Seoul",
        "DE" => "Europe/Berlin",
        "FR" => "Europe/Paris",
        "NL" => "Europe/Amsterdam",
        "ES" => "Europe/Madrid",
        "IT" => "Europe/Rome",
        "BR" => "America/Sao_Paulo",
        "TW" => "Asia/Taipei",
        "HK" => "Asia/Hong_Kong",
        "CN" => "Asia/Shanghai",
        _ => return None,
    })
}

fn us_region_code(key: &str) -> Option<&'static str> {
    Some(match key {
        "new york" => "NY",
        "california" => "CA",
        "oregon" => "OR",
        "washington" => "WA",
        "texas" => "TX",
        "florida" => "FL",
        "illinois" => "IL",
        "virginia" => "VA",
        "new jersey" => "NJ",
        "massachusetts" => "MA",
        "georgia" => "GA",
        "arizona" => "AZ",
        "colorado" => "CO",
        "nevada" => "NV",
        _ => return None,
    })
}

/// A failure with Node's `err.code` (`invalid_computer_profile` /
/// `invalid_computer_file`, `None` = plain `Error`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnifiedError {
    pub code: Option<&'static str>,
    pub message: String,
}

impl std::fmt::Display for UnifiedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for UnifiedError {}

fn file_err(message: impl Into<String>) -> UnifiedError {
    UnifiedError {
        code: Some("invalid_computer_file"),
        message: message.into(),
    }
}

fn io_err(e: std::io::Error) -> UnifiedError {
    UnifiedError {
        code: None,
        message: e.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Small JS helpers

/// `String(v ?? '')`.
pub(super) fn str_nullish(v: Option<&JsValue>) -> String {
    super::profile::string_nullish(v)
}

/// `cleanText(value)`: trimmed string or `null`.
pub(super) fn clean_text(v: Option<&JsValue>) -> JsValue {
    let s = js_trim(&str_nullish(v)).to_string();
    if s.is_empty() {
        JsValue::Null
    } else {
        JsValue::String(s)
    }
}

pub(super) fn clean_str(v: Option<&JsValue>) -> Option<String> {
    match clean_text(v) {
        JsValue::String(s) => Some(s),
        _ => None,
    }
}

/// `a || b || …` over values (first truthy, else the last).
pub(super) fn or<'a>(chain: &[Option<&'a JsValue>]) -> Option<&'a JsValue> {
    for v in chain.iter().flatten() {
        if v.truthy() {
            return Some(v);
        }
    }
    chain.last().copied().flatten()
}

pub(super) fn plain(v: Option<&JsValue>) -> Option<&JsObject> {
    match v {
        Some(JsValue::Object(o)) => Some(o),
        _ => None,
    }
}

/// `typeof v === 'boolean' ? v : d`.
fn bool_or(v: Option<&JsValue>, d: JsValue) -> JsValue {
    match v {
        Some(JsValue::Bool(b)) => JsValue::Bool(*b),
        _ => d,
    }
}

fn is_ascii_alpha_len(s: &str, lo: usize, hi: usize) -> bool {
    (lo..=hi).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_alphabetic())
}

/// `normalizeTelemetryMode(mode)`.
pub(super) fn normalize_telemetry_mode(v: Option<&JsValue>) -> &'static str {
    let raw = match v {
        None | Some(JsValue::Null) => "inherit".to_string(),
        Some(v) => v.to_js_string(),
    };
    match js_trim(&raw).to_lowercase().as_str() {
        "enabled" | "on" | "true" => "enabled",
        "disabled" | "off" | "false" => "disabled",
        _ => "inherit",
    }
}

/// `normalizeIso3166(value, countryName)`.
pub(super) fn normalize_iso3166(value: Option<&JsValue>, country: Option<&JsValue>) -> JsValue {
    let raw = js_trim(&str_nullish(value)).to_uppercase();
    if raw.len() == 2 && raw.bytes().all(|c| c.is_ascii_uppercase()) {
        return JsValue::from(if raw == "UK" { "GB".to_string() } else { raw });
    }
    let c = js_trim(&str_nullish(country)).to_lowercase();
    if c == "united states" || c == "united states of america" || c == "usa" {
        return JsValue::from("US");
    }
    JsValue::Null
}

/// `normalizeBcp47Locale(value, iso3166)`.
pub(super) fn normalize_bcp47_locale(value: Option<&JsValue>, iso: Option<&str>) -> String {
    let raw = js_trim(&str_nullish(value)).to_string();
    if !raw.is_empty() {
        let stripped = raw
            .split('.')
            .next()
            .unwrap_or("")
            .split('@')
            .next()
            .unwrap_or("")
            .replace('_', "-");
        let parts: Vec<&str> = stripped.split('-').filter(|p| !p.is_empty()).collect();
        if parts.len() >= 2
            && is_ascii_alpha_len(parts[0], 2, 3)
            && is_ascii_alpha_len(parts[1], 2, 2)
        {
            return format!("{}-{}", parts[0].to_lowercase(), parts[1].to_uppercase());
        }
        if parts.len() == 1 && is_ascii_alpha_len(parts[0], 2, 3) {
            return parts[0].to_lowercase();
        }
    }
    if let Some(l) = iso.and_then(country_default_locale) {
        return l.into();
    }
    "en-US".into()
}

/// `toPosixLocale(locale)` (unified-identity.mjs:300).
pub fn to_posix_locale(v: Option<&JsValue>) -> String {
    crate::machine_profile::to_posix_locale(&str_nullish(v))
}

/// `normalizeIp(value)`: trimmed, `[v6]` unwrapped when it is an IP; `None` when blank.
pub(super) fn normalize_ip(v: Option<&JsValue>) -> Option<String> {
    let s = js_trim(&str_nullish(v)).to_string();
    if s.is_empty() {
        return None;
    }
    if s.parse::<std::net::IpAddr>().is_ok() {
        return Some(s);
    }
    if s.len() >= 2 && s.starts_with('[') && s.ends_with(']') {
        let inner = &s[1..s.len() - 1];
        if inner.parse::<std::net::IpAddr>().is_ok() {
            return Some(inner.to_string());
        }
    }
    Some(s)
}

#[allow(clippy::too_many_arguments)] // the eight geo fields in Node's key order
fn geo_object(
    country: JsValue,
    iso: JsValue,
    region: JsValue,
    region_code: JsValue,
    city: JsValue,
    timezone: &str,
    locale: &str,
    source: &str,
) -> JsObject {
    let mut g = JsObject::new();
    g.set("country", country);
    g.set("iso3166", iso);
    g.set("region", region);
    g.set("region_code", region_code);
    g.set("city", city);
    g.set("timezone", timezone);
    g.set("locale", locale);
    g.set("source", source);
    g
}

/// `normalizeGeoCandidate(raw, source)`.
pub(super) fn normalize_geo_candidate(raw: Option<&JsValue>, source: &str) -> Option<JsObject> {
    let r = plain(raw)?;
    let country = clean_text(or(&[r.get("country"), r.get("country_name")]));
    let iso = normalize_iso3166(
        or(&[
            r.get("iso3166"),
            r.get("country_code"),
            r.get("countryCode"),
        ]),
        Some(&country),
    );
    let region = clean_text(or(&[
        r.get("region"),
        r.get("regionName"),
        r.get("region_name"),
    ]));
    let rc_raw = or(&[r.get("region_code"), r.get("regionCode")]);
    let region_code = if iso.as_str() == Some("US") {
        match clean_str(rc_raw) {
            Some(c) => JsValue::from(c.to_uppercase()),
            None => us_region_code(&js_trim(&str_nullish(Some(&region))).to_lowercase())
                .filter(|_| !region.is_null())
                .map(JsValue::from)
                .unwrap_or(JsValue::Null),
        }
    } else {
        clean_text(rc_raw)
    };
    let city = clean_text(r.get("city"));
    let tz = valid_timezone(&str_or_empty(or(&[
        r.get("timezone"),
        r.get("time_zone"),
        r.get("timeZone"),
    ])));
    if country.is_null() && iso.is_null() && region.is_null() && city.is_null() && tz.is_empty() {
        return None;
    }
    let resolved_country = if !country.is_null() {
        country
    } else if iso.as_str() == Some("US") {
        JsValue::from("United States")
    } else {
        JsValue::Null
    };
    let timezone = if !tz.is_empty() {
        tz
    } else {
        // inferFallbackTimezoneForCandidate
        let rk = js_trim(&str_nullish(Some(&region))).to_lowercase();
        let ck = js_trim(&str_nullish(Some(&city))).to_lowercase();
        FALLBACK_US_GEOS
            .iter()
            .find(|g| {
                (!rk.is_empty() && region.is_string() && g.0.to_lowercase() == rk)
                    || (!ck.is_empty() && city.is_string() && g.2.to_lowercase() == ck)
            })
            .map(|g| g.3.to_string())
            .or_else(|| {
                iso.as_str()
                    .and_then(country_default_timezone)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| DEFAULT_TIMEZONE.to_string())
    };
    let locale = normalize_bcp47_locale(r.get("locale"), iso.as_str());
    Some(geo_object(
        resolved_country,
        iso,
        region,
        region_code,
        city,
        &timezone,
        &locale,
        source,
    ))
}

trait IsString {
    fn is_string(&self) -> bool;
}

impl IsString for JsValue {
    fn is_string(&self) -> bool {
        matches!(self, JsValue::String(_))
    }
}

/// `String(v || '')`.
pub(super) fn str_or_empty(v: Option<&JsValue>) -> String {
    super::profile::string_or_empty(v)
}

/// `pickFallbackGeo({ fallbackSeed })`: SHA-256 of the seed picks NY / LA / OR;
/// without a seed `crypto.randomInt(0, 3)`.
pub(super) fn pick_fallback_geo(seed: Option<&JsValue>, r: &dyn MachineRandom) -> JsObject {
    use sha2::{Digest as _, Sha256};
    let seed_s = match seed {
        None | Some(JsValue::Null) => None,
        Some(v) => Some(js_trim(&v.to_js_string()).to_string()).filter(|s| !s.is_empty()),
    };
    let idx = match seed_s {
        Some(s) => {
            let d = Sha256::digest(format!("kin-geo-fallback-v1:{s}").as_bytes());
            (u32::from_be_bytes([d[0], d[1], d[2], d[3]]) % 3) as usize
        }
        None => r.int_below(3),
    };
    let g = FALLBACK_US_GEOS[idx];
    geo_object(
        JsValue::from("United States"),
        JsValue::from("US"),
        JsValue::from(g.0),
        JsValue::from(g.1),
        JsValue::from(g.2),
        g.3,
        "en-US",
        "fallback_random",
    )
}

/// `normalizeProvider(provider)`: `codex` / `openai` → `codex`, else `gemini`.
pub(super) fn normalize_provider(v: Option<&JsValue>) -> &'static str {
    match js_trim(&str_nullish(v)).to_lowercase().as_str() {
        "codex" | "openai" => "codex",
        _ => "gemini",
    }
}

/// `normalizeAccountMeta(account, provider)`.
pub(super) fn normalize_account_meta(src: &JsObject, provider: &str) -> JsObject {
    let mut o = JsObject::new();
    if provider == "codex" {
        o.set(
            "email",
            clean_text(or(&[src.get("email"), src.get("principal_email")])),
        );
        o.set(
            "chatgpt_account_id",
            clean_text(or(&[src.get("chatgpt_account_id"), src.get("account_id")])),
        );
        return o;
    }
    o.set(
        "principal_email",
        clean_text(or(&[src.get("principal_email"), src.get("email")])),
    );
    o.set("oauth_client_id", clean_text(src.get("oauth_client_id")));
    o.set(
        "tos_accepted",
        bool_or(src.get("tos_accepted"), JsValue::Null),
    );
    o.set("is_gcp_tos", bool_or(src.get("is_gcp_tos"), JsValue::Null));
    o.set(
        "has_firebase_id_token",
        or(&[
            src.get("has_firebase_id_token"),
            src.get("firebase_id_token"),
        ])
        .is_some_and(JsValue::truthy),
    );
    o
}

// ---------------------------------------------------------------------------
// sanitizeComputerProfileForApi / readComputerProfile / collectComputerSystemFiles

/// `Number(v) || d` and the `fingerprint_rev` rule.
fn num_or(v: Option<&JsValue>, d: f64) -> f64 {
    let n = crate::engine::js_number(v);
    if n.is_nan() || n == 0.0 { d } else { n }
}

fn rev_of(v: Option<&JsValue>, min1: bool) -> f64 {
    let n = crate::engine::js_number(v);
    if n.is_finite() && n.fract() == 0.0 && (!min1 || n >= 1.0) {
        n
    } else {
        1.0
    }
}

/// `sanitizeComputerProfileForApi(profile)` (Gemini and Codex shapes).
pub fn sanitize_computer_profile_for_api(profile: &JsValue) -> Option<JsObject> {
    let p = plain(Some(profile))?;
    let is_codex = normalize_provider(p.get("provider")) == "codex";
    let obj_of = |k: &str| -> JsObject {
        match p.get(k) {
            Some(JsValue::Object(o)) => o.clone(),
            _ => JsObject::new(),
        }
    };
    let egress = obj_of("egress");
    let device = obj_of("device");
    let account = obj_of("account");
    let telemetry = obj_of("telemetry");
    // `geo && typeof geo === 'object'`: an array counts (all fields null).
    let geo = match egress.get("geo") {
        Some(g @ (JsValue::Object(_) | JsValue::Array(_))) => {
            let mut o = JsObject::new();
            for k in [
                "country",
                "iso3166",
                "region",
                "region_code",
                "city",
                "timezone",
                "locale",
                "source",
            ] {
                o.set(k, clean_text(g.get(k)));
            }
            JsValue::Object(o)
        }
        _ => JsValue::Null,
    };
    if is_codex {
        let codex_os_rel = match device.get("os_release") {
            Some(JsValue::Object(rel)) => {
                let mut o = JsObject::new();
                o.set("id", clean_text(rel.get("id")));
                o.set("version_id", clean_text(rel.get("version_id")));
                JsValue::Object(o)
            }
            _ => JsValue::Null,
        };
        let mut out = JsObject::new();
        out.set(
            "schema_version",
            num_or(p.get("schema_version"), UNIFIED_IDENTITY_SCHEMA_VERSION),
        );
        out.set("provider", "codex");
        out.set(
            "platform",
            clean_str(p.get("platform")).unwrap_or_else(|| CODEX_DEFAULT_PLATFORM.into()),
        );
        out.set("fingerprint_rev", rev_of(p.get("fingerprint_rev"), false));
        out.set("created_at", clean_text(p.get("created_at")));
        out.set("updated_at", clean_text(p.get("updated_at")));
        let mut e = JsObject::new();
        e.set("bound_ip", clean_text(egress.get("bound_ip")));
        e.set(
            "request_ip_address",
            clean_text(egress.get("request_ip_address")),
        );
        e.set("geo", geo);
        out.set("egress", e);
        let mut d = JsObject::new();
        for k in [
            "hostname",
            "mac_address",
            "machine_id",
            "hardware_uuid",
            "hardware_identifier",
            "device_fingerprint",
            "installation_id",
            "source_profile",
            "os_id",
            "os_name",
            "os_version",
        ] {
            d.set(k, clean_text(device.get(k)));
        }
        d.set("os_release", codex_os_rel);
        d.set(
            "machine",
            clean_str(device.get("machine")).unwrap_or_else(|| CODEX_MACHINE_ARCH.into()),
        );
        d.set("term", clean_text(device.get("term")));
        d.set("timezone", clean_text(device.get("timezone")));
        d.set("locale", clean_text(device.get("locale")));
        out.set("device", d);
        let mut a = JsObject::new();
        a.set(
            "email",
            clean_text(or(&[account.get("email"), account.get("principal_email")])),
        );
        a.set(
            "chatgpt_account_id",
            clean_text(account.get("chatgpt_account_id")),
        );
        out.set("account", a);
        let mut t = JsObject::new();
        t.set(
            "enabled",
            bool_or(telemetry.get("enabled"), JsValue::Bool(false)),
        );
        t.set("mode", normalize_telemetry_mode(telemetry.get("mode")));
        out.set("telemetry", t);
        return Some(out);
    }
    let mut out = JsObject::new();
    out.set(
        "schema_version",
        num_or(p.get("schema_version"), UNIFIED_IDENTITY_SCHEMA_VERSION),
    );
    out.set(
        "platform",
        clean_str(p.get("platform")).unwrap_or_else(|| DEFAULT_UNIFIED_PLATFORM.into()),
    );
    out.set("fingerprint_rev", rev_of(p.get("fingerprint_rev"), false));
    out.set("created_at", clean_text(p.get("created_at")));
    out.set("updated_at", clean_text(p.get("updated_at")));
    let mut e = JsObject::new();
    e.set("bound_ip", clean_text(egress.get("bound_ip")));
    e.set(
        "request_ip_address",
        clean_text(egress.get("request_ip_address")),
    );
    e.set(
        "use_client_ip_as_quota_user",
        bool_or(
            egress.get("use_client_ip_as_quota_user"),
            JsValue::Bool(true),
        ),
    );
    e.set(
        "block_in_embargoed_countries",
        bool_or(
            egress.get("block_in_embargoed_countries"),
            JsValue::Bool(false),
        ),
    );
    e.set("geo", geo);
    out.set("egress", e);
    let mut d = JsObject::new();
    for k in [
        "hostname",
        "mac_address",
        "machine_id",
        "hardware_uuid",
        "hardware_identifier",
        "device_fingerprint",
        "installation_id",
        "clearcut_device_id",
        "source_profile",
        "os_name",
        "os_version",
        "timezone",
        "locale",
    ] {
        d.set(k, clean_text(device.get(k)));
    }
    out.set("device", d);
    let mut a = JsObject::new();
    a.set(
        "principal_email",
        clean_text(account.get("principal_email")),
    );
    a.set(
        "oauth_client_id",
        clean_text(account.get("oauth_client_id")),
    );
    a.set(
        "tos_accepted",
        bool_or(account.get("tos_accepted"), JsValue::Null),
    );
    a.set(
        "is_gcp_tos",
        bool_or(account.get("is_gcp_tos"), JsValue::Null),
    );
    a.set(
        "has_firebase_id_token",
        account
            .get("has_firebase_id_token")
            .is_some_and(JsValue::truthy),
    );
    out.set("account", a);
    let mut t = JsObject::new();
    t.set(
        "enabled",
        bool_or(telemetry.get("enabled"), JsValue::Bool(true)),
    );
    t.set("mode", normalize_telemetry_mode(telemetry.get("mode")));
    t.set(
        "clearcut_per_device_sampling",
        bool_or(
            telemetry.get("clearcut_per_device_sampling"),
            JsValue::Bool(true),
        ),
    );
    out.set("telemetry", t);
    Some(out)
}

/// `readComputerProfile(computerDir)`.
pub fn read_computer_profile(computer_dir: &str) -> Option<JsObject> {
    if computer_dir.is_empty() {
        return None;
    }
    let text = fs::read_to_string(jspath::join(&[computer_dir, COMPUTER_PROFILE_FILENAME])).ok()?;
    match jsjson::parse(&text).ok()? {
        JsValue::Object(o) => Some(o),
        _ => None,
    }
}

fn safe_basename(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

/// `readSmallTextFile(path)`.
fn read_small_text(path: &str) -> Option<String> {
    let st = fs::symlink_metadata(path).ok()?;
    if !st.is_file() || st.len() > MAX_SYSTEM_FILE_BYTES as u64 {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn read_flat_text_dir(dir: &str) -> JsObject {
    let mut out = JsObject::new();
    let Ok(rd) = fs::read_dir(dir) else {
        return out;
    };
    let mut names: Vec<String> = rd
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    // `Array.prototype.sort()`: UTF-16 code-unit order.
    names.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    for name in names {
        if !safe_basename(&name) {
            continue;
        }
        if let Some(t) = read_small_text(&jspath::join(&[dir, &name])) {
            out.set(name, js_trim(&t));
        }
    }
    out
}

/// `collectComputerSystemFiles(computerDir, { timezone, locale })`.
pub fn collect_computer_system_files(
    computer_dir: &str,
    timezone: Option<&JsValue>,
    locale: Option<&JsValue>,
) -> JsObject {
    let etc = jspath::join(&[computer_dir, "system", "etc"]);
    let rd = |n: &str| read_small_text(&jspath::join(&[&etc, n])).unwrap_or_default();
    let hostname = js_trim(&rd("hostname")).to_string();
    let machine_id = js_trim(&rd("machine-id")).to_lowercase();
    let disk_tz = js_trim(&rd("timezone")).to_string();
    let mut tz = valid_timezone(&str_or_empty(timezone));
    if tz.is_empty() {
        tz = valid_timezone(&disk_tz);
    }
    if tz.is_empty() {
        tz = DEFAULT_TIMEZONE.into();
    }
    let mut o = JsObject::new();
    o.set("hostname", hostname);
    o.set("machine_id", machine_id);
    o.set("timezone", tz);
    o.set("locale", to_posix_locale(locale));
    o.set("os_release", rd("os-release"));
    o.set("kin_computer", rd("kin-computer"));
    o.set(
        "dmi",
        read_flat_text_dir(&jspath::join(&[computer_dir, "system", "dmi", "id"])),
    );
    o.set(
        "hardware",
        read_flat_text_dir(&jspath::join(&[computer_dir, "system", "hardware"])),
    );
    o
}

// ---------------------------------------------------------------------------
// Safe writes

/// `assertNotSymlinkPath(path)` → the metadata, `None` when missing.
fn assert_not_symlink(path: &str) -> Result<Option<fs::Metadata>, UnifiedError> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => Err(file_err(format!(
            "refusing to traverse symlink: {}",
            jspath::basename(path)
        ))),
        Ok(m) => Ok(Some(m)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_err(e)),
    }
}

fn chmod(path: &str, mode: u32) -> Result<(), UnifiedError> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(io_err)
}

/// `ensureSafeSubdir(rootDir, segments)`.
fn ensure_safe_subdir(root: &str, segments: &[&str]) -> Result<String, UnifiedError> {
    let root_st = assert_not_symlink(root)?;
    if root_st.as_ref().is_some_and(|m| !m.is_dir()) {
        return Err(file_err("computer directory is not a directory"));
    }
    if root_st.is_none() {
        super::mkdir_p_755(root).map_err(io_err)?;
    }
    if root_st
        .as_ref()
        .is_none_or(|m| m.permissions().mode() & 0o777 != 0o755)
    {
        chmod(root, 0o755)?;
    }
    let mut current = root.to_string();
    for seg in segments {
        if !safe_basename(seg) {
            return Err(file_err(format!(
                "invalid computer directory segment: {seg}"
            )));
        }
        current = jspath::join(&[&current, seg]);
        let st = assert_not_symlink(&current)?;
        if st.as_ref().is_some_and(|m| !m.is_dir()) {
            return Err(file_err(format!("expected directory: {seg}")));
        }
        if st.is_none() {
            fs::create_dir(&current).map_err(io_err)?;
        }
        if st
            .as_ref()
            .is_none_or(|m| m.permissions().mode() & 0o777 != 0o755)
        {
            chmod(&current, 0o755)?;
        }
    }
    Ok(current)
}

fn tmp_name(dir: &str, file: &str) -> String {
    let rnd = crate::util::random_hex(4).unwrap_or_else(|_| "00000000".into());
    jspath::join(&[dir, &format!(".{file}.{}.{rnd}.tmp", std::process::id())])
}

fn write_tmp_rename(dest: &str, tmp: &str, bytes: &[u8], mode: u32) -> Result<(), UnifiedError> {
    let res = (|| -> std::io::Result<()> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(mode)
            .open(tmp)?;
        f.write_all(bytes)?;
        drop(f);
        fs::set_permissions(tmp, fs::Permissions::from_mode(mode))?;
        fs::rename(tmp, dest)
    })();
    if let Err(e) = res {
        let _ = fs::remove_file(tmp);
        return Err(io_err(e));
    }
    Ok(())
}

/// `writeSafeSystemTextFile(dirPath, fileName, text, { mode: 0o644 })`.
fn write_safe_system_text_file(dir: &str, name: &str, text: &str) -> Result<(), UnifiedError> {
    if !safe_basename(name) {
        return Err(file_err(format!("invalid system file name: {name}")));
    }
    if text.len() > MAX_SYSTEM_FILE_BYTES {
        return Err(file_err(format!("system file exceeds 64 KiB: {name}")));
    }
    let dest = jspath::join(&[dir, name]);
    if assert_not_symlink(&dest)?.is_some_and(|m| !m.is_file()) {
        return Err(file_err(format!(
            "system file target is not a regular file: {name}"
        )));
    }
    write_tmp_rename(&dest, &tmp_name(dir, name), text.as_bytes(), 0o644)
}

/// `atomicWriteJson(path, "<pretty>\n", { mode: 0o644 })` + `chmod 0644`, refusing
/// symlinks and non-files.
fn write_json_file(path: &str, value: &JsObject, what: &str) -> Result<(), UnifiedError> {
    if assert_not_symlink(path)?.is_some_and(|m| !m.is_file()) {
        return Err(file_err(format!("{what} target is not a regular file")));
    }
    let text = format!(
        "{}\n",
        jsjson::stringify_pretty(&JsValue::Object(value.clone()))
    );
    crate::vm_file::write_atomic_text(path, &text, Some(0o644)).map_err(io_err)?;
    chmod(path, 0o644)
}

// ---------------------------------------------------------------------------
// syncComputerSystemTimezone

fn safe_tz(zone: &str) -> bool {
    // SAFE_TZ_RE = /^[A-Za-z0-9_+-]+(?:\/[A-Za-z0-9_+-]+)*$/
    !zone.is_empty()
        && zone.split('/').all(|seg| {
            !seg.is_empty()
                && seg
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'+' | b'-'))
        })
}

fn inside(root: &Path, p: &Path) -> bool {
    p != root && p.starts_with(root)
}

/// `readValidatedZoneinfoBytes(zone, zoneinfoRoot)`.
fn read_validated_zoneinfo(zone: &str, root: &str) -> Option<Vec<u8>> {
    let clean = js_trim(zone);
    if clean.is_empty()
        || clean.encode_utf16().count() > 64
        || clean.contains("..")
        || !safe_tz(clean)
    {
        return None;
    }
    let root_real = fs::canonicalize(root).ok()?;
    let candidate = root_real.join(clean);
    if !inside(&root_real, &candidate) {
        return None;
    }
    let resolved = fs::canonicalize(&candidate).ok()?;
    if !inside(&root_real, &resolved) {
        return None;
    }
    let st = fs::metadata(&resolved).ok()?;
    if !st.is_file() || st.len() < 44 || st.len() > MAX_LOCALTIME_BYTES {
        return None;
    }
    let buf = fs::read(&resolved).ok()?;
    (buf.get(..4) == Some(b"TZif")).then_some(buf)
}

/// `writeFileAtomicMode644(dest, data)` (slot-computer.mjs:428): parent 0755,
/// `<dest>.tmp.<pid>.<rand>` written 0644, renamed over `dest`.
pub(crate) fn write_file_atomic_mode_644(dest: &str, bytes: &[u8]) -> std::io::Result<()> {
    super::mkdir_p_755(&jspath::dirname(dest))?;
    let rnd = crate::util::random_hex(4)?;
    let tmp = format!("{dest}.tmp.{}.{rnd}", std::process::id());
    write_tmp_rename(dest, &tmp, bytes, 0o644).map_err(|e| std::io::Error::other(e.message))
}

/// `overwriteRegularFileInPlaceOrCreate(dest, bytes)`: an existing regular file
/// keeps its inode (single-file `:ro` bind mounts); otherwise temp + rename 0644.
pub(crate) fn overwrite_in_place_or_create(dest: &str, bytes: &[u8]) -> std::io::Result<()> {
    let dir = jspath::dirname(dest);
    super::mkdir_p_755(&dir)?;
    let existing = match fs::symlink_metadata(dest) {
        Ok(m) if m.is_file() => true,
        Ok(m) => {
            if m.is_dir() {
                fs::remove_dir_all(dest)?;
            } else {
                fs::remove_file(dest)?;
            }
            false
        }
        Err(_) => false,
    };
    if !existing {
        return write_file_atomic_mode_644(dest, bytes);
    }
    let mut f = fs::OpenOptions::new().read(true).write(true).open(dest)?;
    f.seek(std::io::SeekFrom::Start(0))?;
    f.write_all(bytes)?;
    f.set_len(bytes.len() as u64)?;
    f.sync_all()?;
    drop(f);
    fs::set_permissions(dest, fs::Permissions::from_mode(0o644))
}

/// `syncComputerSystemTimezone(computerDir, timezone, { zoneinfoRoot })`.
pub fn sync_computer_system_timezone(
    computer_dir: &str,
    timezone: &str,
    zoneinfo_root: &str,
) -> JsObject {
    let mut out = JsObject::new();
    if computer_dir.is_empty() {
        out.set("ok", false);
        out.set("skipped", true);
        out.set("reason", "dir_required");
        return out;
    }
    let zone = valid_timezone(timezone);
    if zone.is_empty() || !safe_tz(&zone) || zone.contains("..") {
        out.set("ok", false);
        out.set("skipped", true);
        out.set("reason", "invalid_timezone");
        return out;
    }
    let etc = jspath::join(&[computer_dir, "system", "etc"]);
    let tz_path = jspath::join(&[&etc, "timezone"]);
    let lt_path = jspath::join(&[&etc, "localtime"]);
    let next = format!("{zone}\n");
    let prev = fs::read(&tz_path)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    let tz_changed = prev != next;
    if tz_changed || !Path::new(&tz_path).exists() {
        let _ = overwrite_in_place_or_create(&tz_path, next.as_bytes());
    }
    let bytes = read_validated_zoneinfo(&zone, zoneinfo_root);
    let mut lt_written = false;
    let mut lt_changed = false;
    if let Some(b) = bytes {
        let prev = fs::read(&lt_path).ok();
        lt_changed = prev.as_deref() != Some(b.as_slice());
        if lt_changed || !Path::new(&lt_path).exists() {
            let _ = overwrite_in_place_or_create(&lt_path, &b);
        }
        lt_written = true;
    }
    out.set("ok", true);
    out.set("timezone", zone);
    out.set("timezonePath", tz_path);
    out.set("localtimePath", lt_path);
    out.set("timezoneChanged", tz_changed);
    out.set("localtimeWritten", lt_written);
    out.set("localtimeChanged", lt_changed);
    out
}

// ---------------------------------------------------------------------------
// materializeUnifiedComputerIdentity

/// `materializeUnifiedComputerIdentity({...})` arguments (the JS option names
/// in [`MaterializeArgs::from_js`]).
#[derive(Clone, Debug, Default)]
pub struct MaterializeArgs {
    pub out_dir: String,
    pub env_id: String,
    pub provider: Option<JsValue>,
    pub computer_profile: Option<JsValue>,
    pub system_files: Option<JsValue>,
    pub identity_json: Option<JsValue>,
    pub request_ip: Option<JsValue>,
    pub proxy_geo: Option<JsValue>,
    pub telemetry_enabled: Option<JsValue>,
    pub telemetry_mode: Option<JsValue>,
    pub account: Option<JsValue>,
    pub fallback_seed: Option<JsValue>,
    pub zoneinfo_root: Option<String>,
}

impl MaterializeArgs {
    /// From the Node option object (`computerProfile`, `systemFiles`, `identityJson`,
    /// `requestIp`, `proxyGeo`, `telemetryEnabled`, `telemetryMode`, `account`,
    /// `fallbackSeed`, `provider`).
    pub fn from_js(out_dir: &str, env_id: &str, o: &JsValue) -> Self {
        let g = |k: &str| o.get(k).cloned();
        Self {
            out_dir: out_dir.into(),
            env_id: env_id.into(),
            provider: g("provider"),
            computer_profile: g("computerProfile"),
            system_files: g("systemFiles"),
            identity_json: g("identityJson"),
            request_ip: g("requestIp"),
            proxy_geo: g("proxyGeo"),
            telemetry_enabled: g("telemetryEnabled"),
            telemetry_mode: g("telemetryMode"),
            account: g("account"),
            fallback_seed: g("fallbackSeed"),
            zoneinfo_root: o
                .get("zoneinfoRoot")
                .and_then(JsValue::as_str)
                .map(str::to_string),
        }
    }
}

fn profile_err(message: &str) -> UnifiedError {
    UnifiedError {
        code: Some("invalid_computer_profile"),
        message: message.into(),
    }
}

fn byte_len_js(v: &JsValue) -> usize {
    v.to_js_string().len()
}

/// `materializeUnifiedComputerIdentity(args)` → `{ profile, computerDir,
/// profilePath, systemFiles, timezoneSync }`. `now_iso` = `new Date().toISOString()`.
pub fn materialize_unified_computer_identity(
    a: &MaterializeArgs,
    now_iso: &str,
    r: &dyn MachineRandom,
) -> Result<JsObject, UnifiedError> {
    let env_id = js_trim(&a.env_id).to_string();
    if env_id.is_empty() {
        return Err(UnifiedError {
            code: None,
            message: "envId required".into(),
        });
    }
    let out_dir = js_trim(&a.out_dir).to_string();
    if out_dir.is_empty() {
        return Err(UnifiedError {
            code: None,
            message: "outDir required".into(),
        });
    }
    let Some(JsValue::Object(_)) = &a.computer_profile else {
        return Err(profile_err("computerProfile must be an object"));
    };
    let Some(JsValue::Object(mut base)) =
        clone_safe(a.computer_profile.as_ref().expect("checked"), 0)
    else {
        return Err(profile_err("computerProfile must be an object"));
    };
    let Some(JsValue::Object(device)) = base.get("device").cloned() else {
        return Err(profile_err("computerProfile.device must be an object"));
    };
    let prev_egress = plain(base.get("egress")).cloned().unwrap_or_default();
    let prev_geo = plain(prev_egress.get("geo")).cloned();
    let mut prev_tz = valid_timezone(&str_or_empty(
        prev_geo.as_ref().and_then(|g| g.get("timezone")),
    ));
    if prev_tz.is_empty() {
        prev_tz = valid_timezone(&str_or_empty(device.get("timezone")));
    }
    let resolved_geo: JsObject = match (&prev_geo, prev_tz.is_empty()) {
        (Some(g), false) => {
            let iso = normalize_iso3166(g.get("iso3166"), g.get("country"));
            geo_object(
                clean_text(g.get("country")),
                iso,
                clean_text(g.get("region")),
                clean_text(g.get("region_code")),
                clean_text(g.get("city")),
                &prev_tz,
                &normalize_bcp47_locale(
                    or(&[g.get("locale"), device.get("locale")]),
                    // Node passes the raw `prevGeo.iso3166` here.
                    g.get("iso3166").and_then(JsValue::as_str),
                ),
                &clean_str(g.get("source")).unwrap_or_else(|| "imported".into()),
            )
        }
        _ => match normalize_geo_candidate(a.proxy_geo.as_ref(), "proxy_geo") {
            Some(g) => g,
            None if !prev_tz.is_empty() => geo_object(
                JsValue::from(""),
                JsValue::from("US"),
                JsValue::from(""),
                JsValue::from(""),
                JsValue::from(""),
                &prev_tz,
                &normalize_bcp47_locale(device.get("locale"), Some("US")),
                "imported",
            ),
            None => {
                let seed = or(&[a.fallback_seed.as_ref()])
                    .filter(|v| v.truthy())
                    .cloned()
                    .unwrap_or_else(|| JsValue::from(env_id.as_str()));
                pick_fallback_geo(Some(&seed), r)
            }
        },
    };
    let resolved_tz = match resolved_geo.get("timezone") {
        Some(v) if v.truthy() => v.to_js_string(),
        _ => DEFAULT_TIMEZONE.into(),
    };
    let resolved_posix = to_posix_locale(or(&[
        resolved_geo.get("locale"),
        device.get("posix_locale"),
    ]));
    let bound_ip = normalize_ip(prev_egress.get("bound_ip"));
    let request_ip = normalize_ip(a.request_ip.as_ref())
        .or_else(|| normalize_ip(a.proxy_geo.as_ref().and_then(|g| g.get("ip"))))
        .or_else(|| normalize_ip(prev_egress.get("request_ip_address")))
        .or_else(|| bound_ip.clone());
    let provider_src = or(&[a.provider.as_ref(), base.get("provider")]);
    let provider = normalize_provider(provider_src);
    let is_codex = provider == "codex";
    let prev_tel = plain(base.get("telemetry")).cloned().unwrap_or_default();
    let tel_enabled = match (&a.telemetry_enabled, prev_tel.get("enabled")) {
        (Some(JsValue::Bool(b)), _) => *b,
        (_, Some(JsValue::Bool(b))) => *b,
        _ => !is_codex,
    };
    let tel_mode = if a.telemetry_mode.is_some() {
        normalize_telemetry_mode(a.telemetry_mode.as_ref())
    } else {
        normalize_telemetry_mode(prev_tel.get("mode"))
    };
    let prev_account = plain(base.get("account")).cloned().unwrap_or_default();
    let account = match a.account.as_ref().filter(|v| v.truthy()) {
        Some(acc) => {
            let mut merged = prev_account.clone();
            if let Some(o) = plain(Some(acc)) {
                for (k, v) in o.iter() {
                    merged.set(k, v.clone());
                }
            }
            normalize_account_meta(&merged, provider)
        }
        None => normalize_account_meta(&prev_account, provider),
    };
    base.remove("seed_id");
    let mut next = base.clone();
    next.set(
        "schema_version",
        num_or(base.get("schema_version"), UNIFIED_IDENTITY_SCHEMA_VERSION),
    );
    next.set("provider", provider);
    next.set(
        "platform",
        clean_str(base.get("platform")).unwrap_or_else(|| {
            if is_codex {
                CODEX_DEFAULT_PLATFORM.into()
            } else {
                DEFAULT_UNIFIED_PLATFORM.into()
            }
        }),
    );
    next.set("env_id", env_id.as_str());
    next.set("fingerprint_rev", rev_of(base.get("fingerprint_rev"), true));
    next.set(
        "created_at",
        clean_str(base.get("created_at")).unwrap_or_else(|| now_iso.to_string()),
    );
    next.set("updated_at", now_iso);
    let mut eg = prev_egress.clone();
    eg.set(
        "bound_ip",
        bound_ip.map(JsValue::from).unwrap_or(JsValue::Null),
    );
    eg.set(
        "request_ip_address",
        request_ip.map(JsValue::from).unwrap_or(JsValue::Null),
    );
    if !is_codex {
        eg.set(
            "use_client_ip_as_quota_user",
            bool_or(
                prev_egress.get("use_client_ip_as_quota_user"),
                JsValue::Bool(true),
            ),
        );
        eg.set(
            "block_in_embargoed_countries",
            bool_or(
                prev_egress.get("block_in_embargoed_countries"),
                JsValue::Bool(false),
            ),
        );
    }
    eg.set("geo", resolved_geo.clone());
    next.set("egress", eg);
    let mut dev = device.clone();
    dev.set(
        "timezone",
        clean_str(device.get("timezone")).unwrap_or_else(|| resolved_tz.clone()),
    );
    dev.set(
        "locale",
        match clean_text(device.get("locale")) {
            JsValue::String(l) => JsValue::String(l),
            _ => resolved_geo.get("locale").cloned().unwrap_or(JsValue::Null),
        },
    );
    dev.set(
        "posix_locale",
        clean_str(device.get("posix_locale")).unwrap_or_else(|| resolved_posix.clone()),
    );
    next.set("device", dev.clone());
    next.set("account", account);
    let mut tel = prev_tel.clone();
    tel.set("enabled", tel_enabled);
    tel.set("mode", tel_mode);
    if !is_codex {
        tel.set(
            "clearcut_per_device_sampling",
            bool_or(
                prev_tel.get("clearcut_per_device_sampling"),
                JsValue::Bool(true),
            ),
        );
    }
    next.set("telemetry", tel);

    // Pre-validate systemFiles before touching the disk.
    let sf = plain(a.system_files.as_ref()).cloned().unwrap_or_default();
    for k in [
        "hostname",
        "machine_id",
        "timezone",
        "locale",
        "os_release",
        "kin_computer",
    ] {
        match sf.get(k) {
            None | Some(JsValue::Null) => {}
            Some(JsValue::String(s)) => {
                if s.len() > MAX_SYSTEM_FILE_BYTES {
                    return Err(file_err(format!("system_files.{k} exceeds 64 KiB")));
                }
            }
            Some(_) => return Err(file_err(format!("system_files.{k} must be a string"))),
        }
    }
    for k in ["dmi", "hardware"] {
        match sf.get(k) {
            None | Some(JsValue::Null) => {}
            Some(JsValue::Object(m)) => {
                if m.len() > MAX_RESTORE_SYSFILE_ENTRIES {
                    return Err(file_err(format!(
                        "system_files.{k} exceeds {MAX_RESTORE_SYSFILE_ENTRIES} entries"
                    )));
                }
                for (name, v) in m.iter() {
                    if !safe_basename(name) {
                        return Err(file_err(format!("invalid system_files.{k} key: {name}")));
                    }
                    if !matches!(
                        v,
                        JsValue::String(_) | JsValue::Number(_) | JsValue::Bool(_)
                    ) {
                        return Err(file_err(format!("invalid system_files.{k}.{name} value")));
                    }
                    if byte_len_js(v) > MAX_SYSTEM_FILE_BYTES {
                        return Err(file_err(format!("system_files.{k}.{name} exceeds 64 KiB")));
                    }
                }
            }
            Some(_) => return Err(file_err(format!("system_files.{k} must be an object"))),
        }
    }

    ensure_safe_subdir(&out_dir, &[])?;
    let etc = ensure_safe_subdir(&out_dir, &["system", "etc"])?;
    let sfs = |k: &str| sf.get(k).filter(|v| !v.is_null());
    let hostname = js_trim(&str_nullish(super::profile::nullish(&[
        sfs("hostname"),
        dev.get("hostname"),
    ])))
    .to_string();
    if !hostname.is_empty() {
        write_safe_system_text_file(&etc, "hostname", &format!("{hostname}\n"))?;
    }
    let mid = js_trim(&str_nullish(super::profile::nullish(&[
        sfs("machine_id"),
        dev.get("machine_id"),
    ])))
    .to_lowercase();
    if !mid.is_empty() {
        write_safe_system_text_file(&etc, "machine-id", &format!("{mid}\n"))?;
    }
    let mut file_tz = valid_timezone(&str_or_empty(sf.get("timezone")));
    if file_tz.is_empty() {
        file_tz = resolved_tz.clone();
    }
    write_safe_system_text_file(&etc, "timezone", &format!("{file_tz}\n"))?;
    let posix_src = or(&[sf.get("locale"), dev.get("posix_locale")])
        .filter(|v| v.truthy())
        .cloned()
        .unwrap_or_else(|| JsValue::from(resolved_posix.as_str()));
    let file_locale = to_posix_locale(Some(&posix_src));
    if !file_locale.is_empty() {
        write_safe_system_text_file(&etc, "locale.conf", &format!("LANG={file_locale}\n"))?;
    }
    for (k, name) in [
        ("os_release", "os-release"),
        ("kin_computer", "kin-computer"),
    ] {
        if let Some(JsValue::String(s)) = sf.get(k) {
            if !s.is_empty() {
                write_safe_system_text_file(&etc, name, s)?;
            }
        }
    }
    for (k, rel) in [
        ("dmi", &["system", "dmi", "id"][..]),
        ("hardware", &["system", "hardware"][..]),
    ] {
        let Some(JsValue::Object(m)) = sf.get(k) else {
            continue;
        };
        let dir = ensure_safe_subdir(&out_dir, rel)?;
        for (name, v) in m.iter() {
            let s = v.to_js_string();
            let text = if s.ends_with('\n') {
                s
            } else {
                format!("{s}\n")
            };
            write_safe_system_text_file(&dir, name, &text)?;
        }
    }
    let zoneinfo = a
        .zoneinfo_root
        .clone()
        .unwrap_or_else(|| ZONEINFO_ROOT.to_string());
    let tz_sync = sync_computer_system_timezone(&out_dir, &file_tz, &zoneinfo);
    if let Some(JsValue::Object(_)) = &a.identity_json {
        if let Some(JsValue::Object(mut clean)) =
            clone_safe(a.identity_json.as_ref().expect("checked"), 0)
        {
            clean.remove("vm_id");
            write_json_file(
                &jspath::join(&[&out_dir, "identity.json"]),
                &clean,
                "identity.json",
            )?;
        }
    }
    let profile_path = jspath::join(&[&out_dir, COMPUTER_PROFILE_FILENAME]);
    write_json_file(&profile_path, &next, COMPUTER_PROFILE_FILENAME)?;
    let collected = collect_computer_system_files(
        &out_dir,
        Some(&JsValue::from(file_tz.as_str())),
        Some(&JsValue::from(file_locale.as_str())),
    );
    let mut out = JsObject::new();
    out.set("profile", next);
    out.set("computerDir", out_dir.as_str());
    out.set("profilePath", profile_path);
    out.set("systemFiles", collected);
    out.set("timezoneSync", tz_sync);
    Ok(out)
}
