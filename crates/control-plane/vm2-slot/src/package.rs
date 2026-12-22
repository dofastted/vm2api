//! The single-slot package (`vm2api-vm-package`) — export of a Claude slot:
//! `exportVmPackage` (vm/vm-package.mjs:2224), `buildVmPackage` (:1147) and
//! their helpers (`collectSlotComputerFiles` :253, `readSlotClaudeProfileSafe`
//! :696, `readGuestMachineIdSafe` :760, `backfillMachineSpec` :772,
//! `policyFromVm` :999, `proxyDocument` :1046, `buildAnthropicAccountMeta`
//! :1093, `portableSlotName` :178, `sanitizeProxyGeo` :184), plus
//! `oauthToSub2apiExport` (oauth/sub2api-account.mjs:280),
//! `exportPortableSlotMachineProfile` (identity/slot-machine-profile.mjs:1751)
//! and `activeHoursOf` (pool/active-hours.mjs:68).
//!
//! The document carries the slot's secrets (the credential, the proxy
//! password); callers must never log it. Export is read-only: nothing on disk
//! changes. Golden-tested against `exportVmPackage` (`golden_s6b_package`).

use std::fs;
use std::path::Path;

use vm2_oauth::credfile::{normalize_oauth, read_worker_credential_file};
use vm2_oauth::mode::{credential_mode_from_oauth, normalize_auth_scheme, resolve_auth_scheme};

use crate::jscompat_local::json::{self as jsjson, JsObject, JsValue, js_trim};
use crate::json_bridge::{from_serde, obj_from_serde, to_serde};
use crate::machine_profile::valid_timezone;
use crate::naming::{is_local_egress_proxy, normalize_os_kernel};
use crate::util::iso_from_ms;

pub const VM_PACKAGE_TYPE: &str = "vm2api-vm-package";
pub const VM_PACKAGE_VERSION: f64 = 2.0;
const DEFAULT_KERNEL: &str = "ubuntu-24.04";
const MAX_COMPUTER_FILE_DEPTH: usize = 6;
const MAX_COMPUTER_FILE_COUNT: usize = 256;
const MAX_COMPUTER_FILE_BYTES: u64 = 64 * 1024;
const MAX_COMPUTER_FILES_TOTAL_BYTES: u64 = 1024 * 1024;
const SESSION_SLOT_MIN: f64 = 1.0;
const SESSION_SLOT_MAX: f64 = 20.0;
const CLAUDE_PROFILE_ALLOWLIST: [&str; 7] = [
    "userID",
    "machineID",
    "hasCompletedOnboarding",
    "firstStartTime",
    "installMethod",
    "theme",
    "lastOnboardingVersion",
];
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

fn plain(v: Option<&JsValue>) -> Option<&JsObject> {
    match v {
        Some(JsValue::Object(o)) => Some(o),
        _ => None,
    }
}

/// `String(value ?? '').trim().slice(0, max)` (UTF-16 units; ASCII-safe here).
fn clean_text(v: Option<&JsValue>, max: usize) -> String {
    let s = match v {
        None | Some(JsValue::Null) => String::new(),
        Some(v) => v.to_js_string(),
    };
    let t = js_trim(&s);
    let mut out = String::new();
    let mut n = 0;
    for c in t.chars() {
        let w = c.len_utf16();
        if n + w > max {
            break;
        }
        n += w;
        out.push(c);
    }
    out
}

/// `||` chain over JS values (first truthy, else the last operand).
fn or<'a>(vals: &[Option<&'a JsValue>]) -> Option<&'a JsValue> {
    for v in vals {
        if v.is_some_and(JsValue::truthy) {
            return *v;
        }
    }
    vals.last().copied().flatten()
}

fn integer(v: Option<&JsValue>, min: f64, max: f64) -> bool {
    matches!(v, Some(JsValue::Number(n)) if n.fract() == 0.0 && *n >= min && *n <= max)
}

/// `cloneSafeValue(value)` (depth ≤ 8, drops `__proto__`/`constructor`/`prototype`).
pub fn clone_safe(v: &JsValue, depth: usize) -> Option<JsValue> {
    if depth > 8 {
        return None;
    }
    match v {
        JsValue::Array(a) => Some(JsValue::Array(
            a.iter().filter_map(|x| clone_safe(x, depth + 1)).collect(),
        )),
        JsValue::Object(o) => {
            let mut out = JsObject::new();
            for (k, x) in o.iter() {
                if matches!(k, "__proto__" | "constructor" | "prototype") {
                    continue;
                }
                if let Some(c) = clone_safe(x, depth + 1) {
                    out.set(k, c);
                }
            }
            Some(JsValue::Object(out))
        }
        other => Some(other.clone()),
    }
}

// ---------------------------------------------------------------------------
// Names

static AUTO_SLOT_NAME: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(
        r"(?i)^(?:(?:gemini:)?(?:g|gemini)-0*\d+|(?:gemini:)?gemini-[0-9a-f]{12,}|vm-(?:[ac]-|codex-)?0*\d+)$",
    )
    .expect("re")
});

/// `isAutoSlotDisplayName(name, id, slotCode)`.
pub fn is_auto_slot_display_name(name: &str, id: &str, slot_code: Option<&str>) -> bool {
    let t = js_trim(name);
    if t.is_empty() || crate::slot_code::is_legacy_default_vm_name(t, id) {
        return true;
    }
    if crate::slot_code::parse_slot_code(t).is_some() || AUTO_SLOT_NAME.is_match(t) {
        return true;
    }
    slot_code.is_some_and(|c| t.to_lowercase() == js_trim(c).to_lowercase())
}

/// `portableSlotName(name, id, slotCode)`.
fn portable_slot_name(vm: &JsObject) -> Option<String> {
    let t = clean_text(vm.get("name"), 80);
    let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
    let code = vm
        .get("slot_code")
        .filter(|v| v.truthy())
        .map(JsValue::to_js_string);
    if t.is_empty() || is_auto_slot_display_name(&t, &id, code.as_deref()) {
        None
    } else {
        Some(t)
    }
}

// ---------------------------------------------------------------------------
// Policy / proxy / account

/// `activeHoursOf({ policy })`.
pub fn active_hours_of(policy: &JsObject) -> JsValue {
    let Some(raw) = plain(policy.get("active_hours")) else {
        return JsValue::Null;
    };
    fn minutes(v: Option<&JsValue>) -> Option<u32> {
        let s = match v {
            Some(v) if v.truthy() => v.to_js_string(),
            _ => String::new(),
        };
        let t = js_trim(&s);
        let b = t.as_bytes();
        if b.len() != 5 || b[2] != b':' {
            return None;
        }
        let h: u32 = t[0..2].parse().ok()?;
        let m: u32 = t[3..5].parse().ok()?;
        if !t[0..2].bytes().all(|c| c.is_ascii_digit())
            || !t[3..5].bytes().all(|c| c.is_ascii_digit())
        {
            return None;
        }
        (h <= 23 && m <= 59).then_some(h * 60 + m)
    }
    let (Some(start), Some(end)) = (minutes(raw.get("start")), minutes(raw.get("end"))) else {
        return JsValue::Null;
    };
    if start == end {
        return JsValue::Null;
    }
    let hhmm = |m: u32| format!("{:02}:{:02}", m / 60, m % 60);
    let mut out = JsObject::new();
    out.set("start", hhmm(start));
    out.set("end", hhmm(end));
    let zone = valid_timezone(
        &raw.get("timezone")
            .filter(|v| v.truthy())
            .map(JsValue::to_js_string)
            .unwrap_or_default(),
    );
    if !zone.is_empty() {
        out.set("timezone", zone);
    }
    if let Some(JsValue::Array(days)) = raw.get("days") {
        let mut set: Vec<f64> = Vec::new();
        for d in days {
            let n = crate::engine::js_number(Some(d));
            if n.fract() == 0.0 && (0.0..=6.0).contains(&n) && !set.contains(&n) {
                set.push(n);
            }
        }
        if !set.is_empty() {
            set.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            out.set(
                "days",
                JsValue::Array(set.into_iter().map(JsValue::Number).collect()),
            );
        }
    }
    JsValue::Object(out)
}

/// `policyFromVm(vm, isCodexVm(vm))`.
pub fn policy_from_vm(vm: &JsObject) -> JsObject {
    let codex = crate::kind::is_codex_vm(&JsValue::Object(vm.clone()));
    policy_from_vm_kind(vm, codex)
}

fn policy_from_vm_kind(vm: &JsObject, codex: bool) -> JsObject {
    let empty = JsObject::new();
    let policy = plain(vm.get("policy")).unwrap_or(&empty);
    let mut out = JsObject::new();
    out.set(
        "weight",
        if integer(policy.get("weight"), 1.0, 100.0) {
            policy.get("weight").cloned().unwrap_or(JsValue::Null)
        } else {
            JsValue::Number(10.0)
        },
    );
    if policy.get("weightPinned") == Some(&JsValue::Bool(true)) {
        out.set("weightPinned", true);
    }
    if integer(
        policy.get("maxConcurrency"),
        if codex { 1.0 } else { 0.0 },
        256.0,
    ) {
        out.set(
            "maxConcurrency",
            policy
                .get("maxConcurrency")
                .cloned()
                .unwrap_or(JsValue::Null),
        );
        out.set(
            "concurrencyOverride",
            policy.get("concurrencyOverride") != Some(&JsValue::Bool(false)),
        );
    }
    if integer(policy.get("maxRpm"), 0.0, 1_000_000.0) {
        out.set(
            "maxRpm",
            policy.get("maxRpm").cloned().unwrap_or(JsValue::Null),
        );
        out.set(
            "rpmOverride",
            policy.get("rpmOverride") == Some(&JsValue::Bool(true)),
        );
    }
    if codex && integer(policy.get("maxSessions"), 0.0, 256.0) {
        out.set(
            "maxSessions",
            policy.get("maxSessions").cloned().unwrap_or(JsValue::Null),
        );
        out.set(
            "sessionsOverride",
            policy.get("sessionsOverride") == Some(&JsValue::Bool(true)),
        );
    }
    if !codex
        && integer(
            policy.get("sessionSlots"),
            SESSION_SLOT_MIN,
            SESSION_SLOT_MAX,
        )
    {
        out.set(
            "sessionSlots",
            policy.get("sessionSlots").cloned().unwrap_or(JsValue::Null),
        );
        out.set(
            "sessionSlotsOverride",
            policy.get("sessionSlotsOverride") != Some(&JsValue::Bool(false)),
        );
    }
    if !codex {
        if policy.get("maxPrimarySessionsOverride") == Some(&JsValue::Bool(true))
            && integer(policy.get("maxPrimarySessions"), 1.0, SESSION_SLOT_MAX)
        {
            out.set(
                "maxPrimarySessions",
                policy
                    .get("maxPrimarySessions")
                    .cloned()
                    .unwrap_or(JsValue::Null),
            );
            out.set("maxPrimarySessionsOverride", true);
        } else {
            out.set("maxPrimarySessions", JsValue::Null);
            out.set("maxPrimarySessionsOverride", false);
        }
        if policy.get("maxSubagentsPerSessionOverride") != Some(&JsValue::Bool(false))
            && integer(policy.get("maxSubagentsPerSession"), 0.0, SESSION_SLOT_MAX)
        {
            out.set(
                "maxSubagentsPerSession",
                policy
                    .get("maxSubagentsPerSession")
                    .cloned()
                    .unwrap_or(JsValue::Null),
            );
            out.set("maxSubagentsPerSessionOverride", true);
        } else {
            out.set("maxSubagentsPerSession", JsValue::Null);
            out.set("maxSubagentsPerSessionOverride", false);
        }
    }
    if let Some(p) = policy.get("priority").filter(|v| !v.is_null()) {
        out.set("priority", p.clone());
    }
    if let Some(q) = policy
        .get("quota")
        .filter(|v| matches!(v, JsValue::Object(_) | JsValue::Array(_)))
    {
        out.set("quota", q.clone());
    }
    if let Some(m @ JsValue::Array(_)) = policy.get("allowed_models") {
        out.set("allowed_models", m.clone());
    }
    out.set("active_hours", active_hours_of(policy));
    out
}

/// `sanitizeProxyGeo(proxy)`.
fn sanitize_proxy_geo(proxy: &JsObject) -> Option<JsObject> {
    let src = plain(proxy.get("geo"));
    let flat = |k: &str| -> Option<&JsValue> {
        match k {
            "ip" => proxy.get("geo_ip"),
            "country" => proxy.get("geo_country"),
            "country_code" | "iso3166" => proxy.get("geo_country_code"),
            "region" => proxy.get("geo_region"),
            "city" => proxy.get("geo_city"),
            "timezone" => proxy.get("geo_timezone"),
            "isp" => proxy.get("geo_isp"),
            "org" => proxy.get("geo_org"),
            "asn" => proxy.get("geo_asn"),
            _ => None,
        }
    };
    let mut out = JsObject::new();
    for k in PROXY_GEO_KEYS {
        let from_src = src
            .and_then(|s| s.get(k))
            .filter(|v| !v.is_null() && v.as_str() != Some(""));
        let raw = from_src.or_else(|| flat(k));
        let Some(raw) = raw.filter(|v| !v.is_null() && v.as_str() != Some("")) else {
            continue;
        };
        let max = if k == "country_code" || k == "iso3166" {
            8
        } else {
            120
        };
        let c = clean_text(Some(raw), max);
        if !c.is_empty() {
            out.set(k, c);
        }
    }
    (!out.is_empty()).then_some(out)
}

/// `proxyDocument(proxy, label)`.
pub fn proxy_document(proxy: Option<&JsValue>, label: Option<&str>) -> JsValue {
    let Some(p) = plain(proxy) else {
        return JsValue::Null;
    };
    if is_local_egress_proxy(proxy) {
        return JsValue::Object(JsObject::new().with("kind", "local"));
    }
    let host = clean_text(p.get("host"), 253);
    let port = crate::engine::js_number(p.get("port"));
    if host.is_empty() || !(port.is_finite() && port.fract() == 0.0) {
        return JsValue::Null;
    }
    let raw_scheme =
        clean_text(or(&[p.get("scheme"), p.get("kind"), p.get("protocol")]), 16).to_lowercase();
    let kind = if raw_scheme == "http" {
        "http"
    } else {
        "socks5"
    };
    let username = match p.get("username") {
        None | Some(JsValue::Null) => JsValue::Null,
        Some(JsValue::String(s)) if s.is_empty() => JsValue::Null,
        Some(v) => JsValue::from(v.to_js_string()),
    };
    let password = if username.is_null() {
        JsValue::Null
    } else {
        match p.get("password") {
            None | Some(JsValue::Null) => JsValue::Null,
            Some(v) => JsValue::from(v.to_js_string()),
        }
    };
    let mut out = JsObject::new();
    out.set("kind", kind);
    out.set("host", host);
    out.set("port", port);
    out.set("username", username);
    out.set("password", password);
    let lbl = clean_text(or(&[label.map(JsValue::from).as_ref(), p.get("label")]), 80);
    out.set(
        "label",
        if lbl.is_empty() {
            JsValue::Null
        } else {
            JsValue::from(lbl)
        },
    );
    if let Some(b @ JsValue::Bool(_)) = p.get("domain_forward") {
        out.set("domain_forward", b.clone());
    }
    if let Some(b @ JsValue::Bool(_)) = p.get("dns_disable_svcb_https") {
        out.set("dns_disable_svcb_https", b.clone());
    }
    if let Some(geo) = sanitize_proxy_geo(p) {
        out.set("geo", geo);
    }
    JsValue::Object(out)
}

/// `resolveCredObject(raw)` (oauth/sub2api-account.mjs:52) on a credential view.
fn resolve_cred_object(raw: &JsObject) -> JsObject {
    // readWorkerCredentialFile already returns the flat view; neither
    // `claudeAiOauth` nor `anthropicApiKey` is present there.
    raw.clone()
}

/// `buildAnthropicAccountMeta(vm, claudeCred)`.
fn anthropic_account_meta(vm: &JsObject, cred: Option<&JsObject>) -> Option<JsObject> {
    let empty = JsObject::new();
    let c = plain(vm.get("claude")).unwrap_or(&empty);
    let rc = cred.map(resolve_cred_object).unwrap_or_default();
    let mut out = JsObject::new();
    let email = clean_text(
        or(&[
            rc.get("email"),
            rc.get("email_address"),
            rc.get("emailAddress"),
            c.get("email"),
            vm.get("email"),
        ]),
        200,
    );
    if !email.is_empty() {
        out.set("email", email);
    }
    let acct = clean_text(
        or(&[
            rc.get("account_uuid"),
            rc.get("accountUuid"),
            c.get("account_uuid"),
            vm.get("account_uuid"),
        ]),
        120,
    );
    if !acct.is_empty() {
        out.set("account_uuid", acct);
    }
    let org = clean_text(
        or(&[
            rc.get("org_uuid"),
            rc.get("orgUuid"),
            c.get("org_uuid"),
            vm.get("org_uuid"),
        ]),
        120,
    );
    if !org.is_empty() {
        out.set("org_uuid", org);
    }
    let mode = clean_text(or(&[rc.get("mode"), rc.get("type"), c.get("mode")]), 32);
    if !mode.is_empty() {
        out.set("mode", mode.as_str());
    }
    let scheme_raw = or(&[
        rc.get("auth_scheme"),
        rc.get("authScheme"),
        c.get("auth_scheme"),
        vm.get("auth_scheme"),
    ]);
    let scheme = normalize_auth_scheme(
        &scheme_raw
            .filter(|v| v.truthy())
            .map(JsValue::to_js_string)
            .unwrap_or_default(),
    );
    if !scheme.is_empty() {
        out.set("auth_scheme", scheme);
    }
    for (key, vals, max) in [
        (
            "subscription_type",
            vec![
                rc.get("subscription_type"),
                rc.get("subscriptionType"),
                c.get("subscription_type"),
            ],
            64,
        ),
        (
            "rate_limit_tier",
            vec![
                rc.get("rate_limit_tier"),
                rc.get("rateLimitTier"),
                c.get("rate_limit_tier"),
            ],
            80,
        ),
        (
            "account_tier",
            vec![rc.get("account_tier"), c.get("account_tier")],
            32,
        ),
        (
            "account_tier_source",
            vec![rc.get("account_tier_source"), c.get("account_tier_source")],
            32,
        ),
    ] {
        let v = clean_text(or(&vals), max);
        if !v.is_empty() {
            out.set(key, v);
        }
    }
    let reg = clean_text(
        or(&[rc.get("oauth_registration"), c.get("oauth_registration")]),
        32,
    )
    .to_lowercase();
    if reg == "console" || reg == "oauth" {
        out.set("oauth_registration", reg);
    }
    let sub_profile = match (
        rc.get("subscription_profile"),
        c.get("subscription_profile"),
    ) {
        (Some(v @ JsValue::Object(_)), _) => clone_safe(v, 0),
        (_, Some(v @ JsValue::Object(_))) => clone_safe(v, 0),
        _ => None,
    };
    if let Some(p) = sub_profile {
        out.set("subscription_profile", p);
    }
    let sub_exp = [
        rc.get("subscription_expires_at"),
        c.get("subscription_expires_at"),
        vm.get("subscription_expires_at"),
    ]
    .into_iter()
    .find(|v| v.is_some_and(|x| !x.is_null()))
    .flatten();
    if let Some(v) = sub_exp.filter(|v| v.as_str() != Some("")) {
        out.set("subscription_expires_at", v.clone());
    }
    let base = clean_text(
        or(&[rc.get("base_url"), rc.get("baseUrl"), c.get("base_url")]),
        240,
    );
    if mode == "apikey" && !base.is_empty() {
        out.set("base_url", base);
    }
    (!out.is_empty()).then_some(out)
}

/// `oauthToSub2apiExport(vm, cred, { now, accountName })`.
pub fn oauth_to_sub2api_export(
    vm: &JsObject,
    cred: &JsObject,
    now_ms: i64,
    account_name: Option<&str>,
) -> JsObject {
    let empty = JsObject::new();
    let rc = resolve_cred_object(cred);
    let meta = plain(vm.get("claude")).unwrap_or(&empty);
    let mut input = rc.clone();
    let set_or_remove =
        |o: &mut JsObject, k: &str, v: Option<&JsValue>| match v.filter(|v| v.truthy()) {
            Some(v) => o.set(k, v.clone()),
            None => {
                if o.contains_key(k) {
                    o.set(k, JsValue::Null);
                    o.remove(k);
                }
            }
        };
    let email = or(&[
        rc.get("email"),
        rc.get("email_address"),
        rc.get("emailAddress"),
        meta.get("email"),
        vm.get("email"),
    ])
    .cloned();
    let acct = or(&[
        rc.get("account_uuid"),
        rc.get("accountUuid"),
        meta.get("account_uuid"),
        vm.get("account_uuid"),
    ])
    .cloned();
    let org = or(&[
        rc.get("org_uuid"),
        rc.get("orgUuid"),
        meta.get("org_uuid"),
        vm.get("org_uuid"),
    ])
    .cloned();
    let sub = or(&[
        rc.get("subscription_type"),
        rc.get("subscriptionType"),
        meta.get("subscription_type"),
    ])
    .cloned();
    let rlt = or(&[
        rc.get("rate_limit_tier"),
        rc.get("rateLimitTier"),
        meta.get("rate_limit_tier"),
    ])
    .cloned();
    input.set("email", email.unwrap_or(JsValue::Null));
    input.set("account_uuid", acct.unwrap_or(JsValue::Null));
    input.set("org_uuid", org.unwrap_or(JsValue::Null));
    set_or_remove(&mut input, "subscription_type", sub.as_ref());
    set_or_remove(&mut input, "rate_limit_tier", rlt.as_ref());
    let n = obj_from_serde(
        &normalize_oauth(&to_serde(&JsValue::Object(input)), now_ms)
            .as_object()
            .cloned()
            .unwrap_or_default(),
    );
    let scopes: Vec<String> = match rc.get("scopes") {
        Some(JsValue::Array(a)) => a
            .iter()
            .filter(|v| v.truthy())
            .map(JsValue::to_js_string)
            .collect(),
        _ => js_trim(
            &or(&[n.get("scope"), rc.get("scope")])
                .filter(|v| v.truthy())
                .map(JsValue::to_js_string)
                .unwrap_or_default(),
        )
        .split_whitespace()
        .map(str::to_string)
        .collect(),
    };
    let tv = |k: &str| n.get(k).filter(|v| v.truthy()).cloned();
    let mut creds = JsObject::new();
    creds.set(
        "access_token",
        tv("access_token").unwrap_or_else(|| JsValue::from("")),
    );
    creds.set(
        "refresh_token",
        tv("refresh_token").unwrap_or_else(|| JsValue::from("")),
    );
    creds.set("expires_at", tv("expires_at").unwrap_or(JsValue::Null));
    if let Some(e) = tv("email") {
        creds.set("email", e.clone());
        creds.set("email_address", e);
    }
    for k in [
        "account_uuid",
        "org_uuid",
        "subscription_type",
        "rate_limit_tier",
    ] {
        if let Some(v) = tv(k) {
            creds.set(k, v);
        }
    }
    if !scopes.is_empty() {
        creds.set(
            "scopes",
            JsValue::Array(scopes.iter().map(|s| JsValue::from(s.as_str())).collect()),
        );
        creds.set("scope", scopes.join(" "));
    }
    let mut extra = JsObject::new();
    if let Some(e) = tv("email") {
        extra.set("email_address", e);
    }
    for k in [
        "account_uuid",
        "org_uuid",
        "subscription_type",
        "rate_limit_tier",
    ] {
        if let Some(v) = tv(k) {
            extra.set(k, v);
        }
    }
    if let Some(t) = or(&[rc.get("account_tier"), meta.get("account_tier")]).filter(|v| v.truthy())
    {
        extra.set("account_tier", t.clone());
    }
    if let Some(t) = or(&[
        rc.get("account_tier_source"),
        meta.get("account_tier_source"),
    ])
    .filter(|v| v.truthy())
    {
        extra.set("account_tier_source", t.clone());
    }
    let reg = clean_text(
        or(&[rc.get("oauth_registration"), meta.get("oauth_registration")]),
        usize::MAX,
    )
    .to_lowercase();
    if reg == "console" || reg == "oauth" {
        extra.set("oauth_registration", reg);
    }
    let sp = or(&[
        rc.get("subscription_profile"),
        meta.get("subscription_profile"),
    ]);
    if let Some(p @ JsValue::Object(_)) = sp {
        extra.set(
            "subscription_profile",
            clone_safe(p, 0).unwrap_or(JsValue::Null),
        );
    }
    let sub_exp = [
        rc.get("subscription_expires_at"),
        meta.get("subscription_expires_at"),
        vm.get("subscription_expires_at"),
    ]
    .into_iter()
    .find(|v| v.is_some_and(|x| !x.is_null()))
    .flatten();
    if let Some(v) = sub_exp.filter(|v| v.as_str() != Some("")) {
        extra.set("subscription_expires_at", v.clone());
    }
    let mut mode_in = rc.clone();
    mode_in.set(
        "type",
        or(&[rc.get("type"), rc.get("mode"), meta.get("mode")])
            .cloned()
            .unwrap_or(JsValue::Null),
    );
    mode_in.set(
        "api_key",
        or(&[rc.get("api_key"), rc.get("apiKey")])
            .cloned()
            .unwrap_or(JsValue::Null),
    );
    mode_in.set(
        "scopes",
        JsValue::Array(scopes.iter().map(|s| JsValue::from(s.as_str())).collect()),
    );
    mode_in.set("scope", scopes.join(" "));
    let mode = credential_mode_from_oauth(&to_serde(&JsValue::Object(mode_in)));
    let scheme_raw = or(&[
        rc.get("auth_scheme"),
        rc.get("authScheme"),
        meta.get("auth_scheme"),
    ]);
    let scheme = resolve_auth_scheme(mode, scheme_raw.map(to_serde).as_ref());
    if !scheme.is_empty() {
        extra.set("anthropic_apikey_auth_scheme", scheme);
    }
    if mode == "apikey" {
        creds.set(
            "api_key",
            or(&[rc.get("api_key"), rc.get("apiKey"), n.get("access_token")])
                .filter(|v| v.truthy())
                .cloned()
                .unwrap_or_else(|| JsValue::from("")),
        );
        creds.set(
            "base_url",
            or(&[rc.get("base_url"), rc.get("baseUrl"), meta.get("base_url")])
                .filter(|v| v.truthy())
                .cloned()
                .unwrap_or_else(|| JsValue::from("https://api.anthropic.com")),
        );
        for k in [
            "access_token",
            "refresh_token",
            "expires_at",
            "subscription_type",
            "rate_limit_tier",
        ] {
            creds.remove(k);
        }
    }
    let mut account = JsObject::new();
    let name = match account_name.map(js_trim) {
        Some(n2) if !n2.is_empty() => JsValue::from(n2),
        Some(_) => tv("email").unwrap_or_else(|| JsValue::from("claude-oauth")),
        None => or(&[vm.get("name"), vm.get("id"), n.get("email")])
            .filter(|v| v.truthy())
            .cloned()
            .unwrap_or_else(|| JsValue::from("claude-oauth")),
    };
    account.set("name", name);
    account.set("platform", "anthropic");
    account.set("type", mode);
    account.set("credentials", creds);
    if !extra.is_empty() {
        account.set("extra", extra);
    }
    let conc = crate::engine::js_number(vm.get("max_concurrency"));
    if conc.is_finite() && conc > 0.0 {
        account.set("concurrency", conc);
    }
    let mut doc = JsObject::new();
    doc.set("type", "sub2api-data");
    doc.set("version", 1.0);
    doc.set("exported_at", iso_from_ms(now_ms));
    doc.set("accounts", JsValue::Array(vec![JsValue::Object(account)]));
    doc
}

// ---------------------------------------------------------------------------
// Environment (files in the slot)

fn segment_ok(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && b[0].is_ascii_alphanumeric()
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

fn skipped_rel(rel: &str, base: &str) -> bool {
    if rel == "runtime-etc" || rel.starts_with("runtime-etc/") || rel == "system/etc/localtime" {
        return true;
    }
    let lower = base.to_lowercase();
    lower.contains(".tmp.") || lower.ends_with(".tmp")
}

fn strip_vm_id_rel(rel: &str) -> bool {
    let base = rel.rsplit('/').next().unwrap_or(rel);
    matches!(rel, "identity.json" | "pc_identity.json")
        || matches!(base, "identity.json" | "pc_identity.json")
}

/// `stripVmIdFromJsonText(text)`.
fn strip_vm_id_text(text: &str) -> String {
    match jsjson::parse(text) {
        Ok(JsValue::Object(o)) if o.contains_key("vm_id") => {
            let mut c = clone_safe(&JsValue::Object(o), 0).unwrap_or(JsValue::Null);
            if let JsValue::Object(m) = &mut c {
                m.remove("vm_id");
            }
            format!("{}\n", jsjson::stringify_pretty(&c))
        }
        _ => text.to_string(),
    }
}

fn encode_file(rel: &str, buf: &[u8]) -> JsValue {
    if !buf.contains(&0) {
        if let Ok(text) = std::str::from_utf8(buf) {
            return JsValue::from(if strip_vm_id_rel(rel) {
                strip_vm_id_text(text)
            } else {
                text.to_string()
            });
        }
    }
    use base64::Engine as _;
    let mut o = JsObject::new();
    o.set("encoding", "base64");
    o.set(
        "data",
        base64::engine::general_purpose::STANDARD.encode(buf),
    );
    JsValue::Object(o)
}

/// `collectSlotComputerFiles(fpDir)`.
pub fn collect_slot_computer_files(fp_dir: &Path) -> Option<JsObject> {
    let root = fs::symlink_metadata(fp_dir).ok()?;
    if !root.is_dir() {
        return None;
    }
    let mut out = JsObject::new();
    let mut count = 0usize;
    let mut total = 0u64;
    fn walk(
        dir: &Path,
        prefix: &str,
        depth: usize,
        out: &mut JsObject,
        count: &mut usize,
        total: &mut u64,
    ) -> bool {
        if depth > MAX_COMPUTER_FILE_DEPTH {
            return true;
        }
        let Ok(rd) = fs::read_dir(dir) else {
            return true;
        };
        let mut names: Vec<String> = rd
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        names.sort();
        for name in names {
            if !segment_ok(&name) {
                continue;
            }
            let rel = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            if skipped_rel(&rel, &name) {
                continue;
            }
            let full = dir.join(&name);
            let Ok(st) = fs::symlink_metadata(&full) else {
                continue;
            };
            if st.file_type().is_symlink() {
                continue;
            }
            if st.is_dir() {
                if !walk(&full, &rel, depth + 1, out, count, total) {
                    return false;
                }
                continue;
            }
            if !st.is_file() || st.len() > MAX_COMPUTER_FILE_BYTES {
                continue;
            }
            if *count >= MAX_COMPUTER_FILE_COUNT {
                return false;
            }
            let Ok(buf) = fs::read(&full) else { continue };
            if buf.len() as u64 > MAX_COMPUTER_FILE_BYTES
                || *total + buf.len() as u64 > MAX_COMPUTER_FILES_TOTAL_BYTES
            {
                continue;
            }
            out.set(rel.as_str(), encode_file(&rel, &buf));
            *count += 1;
            *total += buf.len() as u64;
        }
        true
    }
    walk(fp_dir, "", 1, &mut out, &mut count, &mut total);
    (!out.is_empty()).then_some(out)
}

/// `sanitizeClaudeProfile(raw)`.
pub fn sanitize_claude_profile(raw: &JsValue) -> Option<JsObject> {
    let o = raw.as_object()?;
    let mut out = JsObject::new();
    for k in CLAUDE_PROFILE_ALLOWLIST {
        match o.get(k) {
            Some(JsValue::String(s)) => out.set(k, s.chars().take(200).collect::<String>()),
            Some(v @ (JsValue::Bool(_) | JsValue::Number(_))) => out.set(k, v.clone()),
            _ => {}
        }
    }
    if let Some(acct) = plain(o.get("oauthAccount")) {
        let mut a = JsObject::new();
        for k in [
            "accountUuid",
            "organizationUuid",
            "organizationRole",
            "organizationName",
        ] {
            if let Some(JsValue::String(s)) = acct.get(k) {
                let t = js_trim(s);
                if !t.is_empty() {
                    a.set(k, t.chars().take(200).collect::<String>());
                }
            }
        }
        if !a.is_empty() {
            out.set("oauthAccount", a);
        }
    }
    (!out.is_empty()).then_some(out)
}

/// `readSlotClaudeProfileSafe(homeDir)`.
fn read_slot_claude_profile(home: &Path) -> Option<JsObject> {
    for rel in [".claude.json", ".claude/.claude.json"] {
        let f = home.join(rel);
        let Ok(st) = fs::symlink_metadata(&f) else {
            continue;
        };
        if !st.is_file() || st.len() > MAX_COMPUTER_FILE_BYTES {
            continue;
        }
        let Ok(t) = fs::read_to_string(&f) else {
            continue;
        };
        if let Ok(v) = jsjson::parse(&t) {
            if let Some(p) = sanitize_claude_profile(&v) {
                return Some(p);
            }
        }
    }
    None
}

fn is_machine_id(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// `readGuestMachineIdSafe(projectRoot, id)`.
fn read_guest_machine_id(project_root: &str, id: &str) -> Option<String> {
    let f = Path::new(project_root)
        .join("vms")
        .join(id)
        .join("machine-id");
    let st = fs::symlink_metadata(&f).ok()?;
    if !st.is_file() || st.len() > 128 {
        return None;
    }
    let v = js_trim(&fs::read_to_string(&f).ok()?).to_lowercase();
    is_machine_id(&v).then_some(v)
}

fn mac_ok(s: &str) -> bool {
    let p: Vec<&str> = s.split(':').collect();
    p.len() == 6
        && p.iter()
            .all(|x| x.len() == 2 && x.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// `backfillMachineSpec(vm, computerFiles)`.
fn backfill_machine_spec(vm: &JsObject, files: Option<&JsObject>) -> Option<JsObject> {
    let mut base = match vm.get("machine") {
        Some(m @ JsValue::Object(_)) => clone_safe(m, 0)
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default(),
        _ => JsObject::new(),
    };
    if !base.get("mac").is_some_and(JsValue::truthy) {
        let mut cand: Option<JsValue> = None;
        if let Some(f) = files {
            if let Some(JsValue::String(hw)) = f.get("hardware.json") {
                if let Ok(v) = jsjson::parse(hw) {
                    cand = or(&[v.get("mac"), v.get("mac_address")])
                        .filter(|x| x.truthy())
                        .cloned();
                }
            }
            if cand.is_none() {
                if let Some(JsValue::String(m)) = f.get("system/hardware/mac") {
                    cand = Some(JsValue::from(js_trim(m)));
                }
            }
        }
        if cand.as_ref().is_none_or(|c| !c.truthy()) {
            cand = or(&[
                vm.get("fingerprint")
                    .and_then(|f| f.get("hardware"))
                    .and_then(|h| h.get("mac")),
                vm.get("machine_profile")
                    .and_then(|m| m.get("hardware"))
                    .and_then(|h| h.get("mac")),
            ])
            .filter(|x| x.truthy())
            .cloned();
        }
        if let Some(JsValue::String(c)) = cand {
            let t = js_trim(&c);
            if mac_ok(t) {
                base.set("mac", t.to_lowercase());
            }
        }
    }
    (!base.is_empty()).then_some(base)
}

/// `exportPortableSlotMachineProfile(profile)`.
fn export_portable_profile(profile: Option<&JsValue>) -> Option<JsObject> {
    let p = profile.filter(|p| matches!(p, JsValue::Object(_)))?;
    let mut c = clone_safe(p, 0)?.as_object()?.clone();
    c.remove("account_key");
    if c.get("os_family").and_then(JsValue::as_str) != Some("linux") {
        let keys: Vec<String> = c
            .keys()
            .filter(|k| k.starts_with("linux_"))
            .map(str::to_string)
            .collect();
        for k in keys {
            c.remove(&k);
        }
    }
    Some(c)
}

/// The proxy pool reads the export needs (`getProxyByIdWithAuth`, `labelOf`).
pub trait PackageProxies {
    fn with_auth(&self, proxy_id: &str) -> Option<JsObject>;
    fn label_of(&self, proxy_id: &str) -> Option<String>;
}

fn read_codex_accounts_js(project_root: &str, id: &str) -> Vec<JsObject> {
    let path = Path::new(project_root)
        .join("vms")
        .join(id)
        .join("codex-credentials.json");
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(JsValue::Object(doc)) = jsjson::parse(&raw) else {
        return Vec::new();
    };
    if let Some(JsValue::Array(items)) = doc.get("accounts") {
        return items
            .iter()
            .filter_map(|v| v.as_object().cloned())
            .collect();
    }
    if doc.get("access_token").is_some_and(JsValue::truthy)
        || doc.get("refresh_token").is_some_and(JsValue::truthy)
    {
        return vec![doc];
    }
    Vec::new()
}

/// `exportPortableComputerProfile(profile)` (`vm-package.mjs`): strips host-local `env_id`.
fn export_portable_computer_profile(profile: Option<JsObject>) -> Option<JsObject> {
    let p = profile?;
    let mut c = clone_safe(&JsValue::Object(p), 0)?.as_object()?.clone();
    c.remove("env_id");
    Some(c)
}

fn codex_account_export(row: &JsObject) -> Option<JsObject> {
    let access = clean_text(row.get("access_token"), 16_384);
    let refresh = clean_text(row.get("refresh_token"), 16_384);
    if access.is_empty() && refresh.is_empty() {
        return None;
    }
    let id = clean_text(
        or(&[
            row.get("id"),
            row.get("email"),
            row.get("chatgpt_account_id"),
        ]),
        120,
    );
    let mut out = JsObject::new();
    out.set(
        "id",
        if id.is_empty() {
            "codex".to_string()
        } else {
            id
        },
    );
    out.set("access_token", access);
    out.set("refresh_token", refresh);
    out.set("id_token", clean_text(row.get("id_token"), 16_384));
    let exp = crate::engine::js_number(row.get("expires_at"));
    out.set("expires_at", if exp.is_finite() { exp } else { 0.0 });
    out.set(
        "chatgpt_account_id",
        clean_text(row.get("chatgpt_account_id"), 80),
    );
    let email = clean_text(row.get("email"), 120);
    out.set(
        "email",
        if email.is_empty() {
            JsValue::Null
        } else {
            JsValue::from(email)
        },
    );
    for (k, max) in [
        ("account_id", 120usize),
        ("chatgpt_plan_type", 64),
        ("chatgpt_subscription_active_until", 64),
    ] {
        let v = clean_text(row.get(k), max);
        if !v.is_empty() {
            out.set(k, v);
        }
    }
    Some(out)
}

fn codex_account_meta(vm: &JsObject, accounts: &[JsObject]) -> Option<JsObject> {
    let empty = JsObject::new();
    let c = plain(vm.get("codex")).unwrap_or(&empty);
    let primary = accounts.first().unwrap_or(&empty);
    let mut out = JsObject::new();
    let email = clean_text(
        or(&[primary.get("email"), c.get("email"), vm.get("email")]),
        200,
    );
    if !email.is_empty() {
        out.set("email", email);
    }
    let acct_id = clean_text(
        or(&[
            primary.get("chatgpt_account_id"),
            c.get("chatgpt_account_id"),
        ]),
        120,
    );
    if !acct_id.is_empty() {
        out.set("chatgpt_account_id", acct_id);
    }
    let plan = clean_text(
        or(&[primary.get("chatgpt_plan_type"), c.get("chatgpt_plan_type")]),
        64,
    );
    if !plan.is_empty() {
        out.set("chatgpt_plan_type", plan);
    }
    let until = clean_text(
        or(&[
            primary.get("chatgpt_subscription_active_until"),
            c.get("chatgpt_subscription_active_until"),
        ]),
        64,
    );
    if !until.is_empty() {
        out.set("chatgpt_subscription_active_until", until);
    }
    let sub_exp = c
        .get("subscription_expires_at")
        .filter(|v| !v.is_null() && v.as_str() != Some(""))
        .or_else(|| {
            vm.get("subscription_expires_at")
                .filter(|v| !v.is_null() && v.as_str() != Some(""))
        });
    if let Some(se) = sub_exp {
        out.set("subscription_expires_at", se.clone());
    }
    (!out.is_empty()).then_some(out)
}

/// `exportVmPackage(projectRoot, id, proxyPool, now)`:
/// `Err((status, code, message))` like Node's `fail(...)`.
pub fn export_vm_package(
    project_root: &str,
    env: &crate::env::SlotEnv,
    vm: &JsObject,
    proxies: &dyn PackageProxies,
    now_ms: i64,
) -> Result<JsObject, (u16, &'static str, &'static str)> {
    let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
    let vm_val = JsValue::Object(vm.clone());
    let is_codex = crate::kind::is_codex_vm(&vm_val);
    let rt_kind = crate::kind::runtime_kind(&vm_val);
    let host_codex = is_codex && rt_kind == crate::kind::RuntimeKind::Host;
    let proxy_id = vm
        .get("proxy")
        .and_then(|p| p.get("id"))
        .filter(|v| v.truthy())
        .map(JsValue::to_js_string);
    let proxy = proxy_id.as_deref().and_then(|p| proxies.with_auth(p));
    let label = proxy_id.as_deref().and_then(|p| proxies.label_of(p));
    let slot = Path::new(project_root).join("vms").join(&id);
    let home = slot.join("cli-home");
    let environment = if host_codex {
        let computer_dir = Path::new(project_root)
            .join("data")
            .join("computers")
            .join(&id);
        let computer_dir_s = computer_dir.to_string_lossy().to_string();
        let computer_profile = export_portable_computer_profile(
            crate::identity::unified::read_computer_profile(&computer_dir_s),
        );
        let system_files = if computer_dir.join("system").exists() {
            let sf = crate::identity::unified::collect_computer_system_files(
                &computer_dir_s,
                None,
                None,
            );
            (!sf.is_empty()).then_some(sf)
        } else {
            None
        };
        let identity_json = crate::identity::computer::read_computer_identity_json(&computer_dir_s)
            .and_then(|o| clone_safe(&JsValue::Object(o), 0))
            .and_then(|v| v.as_object().cloned());
        if computer_profile.is_some() || system_files.is_some() || identity_json.is_some() {
            let mut e = JsObject::new();
            e.set("runtime_type", "host");
            if let Some(cp) = computer_profile {
                e.set("computer_profile", cp);
            }
            if let Some(sf) = system_files {
                e.set("system_files", sf);
            }
            if let Some(ij) = identity_json {
                e.set("identity_json", ij);
            }
            Some(e)
        } else {
            None
        }
    } else {
        let fp_dir = slot.join("kvm").join("fingerprint");
        let files = collect_slot_computer_files(&fp_dir);
        let fingerprint = match vm.get("fingerprint") {
            Some(f @ JsValue::Object(_)) => clone_safe(f, 0)
                .and_then(|v| v.as_object().cloned())
                .map(|mut f| {
                    f.remove("vm_id");
                    f
                }),
            _ => None,
        };
        let machine_profile = if is_codex {
            None
        } else {
            export_portable_profile(vm.get("machine_profile"))
        };
        let machine = if crate::kind::is_host_runtime(&vm_val) {
            None
        } else {
            backfill_machine_spec(vm, files.as_ref())
        };
        let gmid = if crate::kind::is_host_runtime(&vm_val) {
            None
        } else {
            read_guest_machine_id(project_root, &id)
                .or_else(|| {
                    vm.get("fingerprint")
                        .and_then(|f| f.get("guest_machine_id"))
                        .and_then(JsValue::as_str)
                        .filter(|s| is_machine_id(s))
                        .map(str::to_lowercase)
                })
                .or_else(|| {
                    vm.get("machine_profile")
                        .and_then(|f| f.get("guest_machine_id"))
                        .and_then(JsValue::as_str)
                        .filter(|s| is_machine_id(s))
                        .map(str::to_lowercase)
                })
        };
        let claude_profile = if is_codex {
            None
        } else {
            read_slot_claude_profile(&home)
        };
        let runtime_type = rt_kind.as_str();
        if fingerprint.is_some()
            || machine_profile.is_some()
            || machine.is_some()
            || gmid.is_some()
            || files.is_some()
            || claude_profile.is_some()
        {
            let mut e = JsObject::new();
            e.set("runtime_type", runtime_type);
            if let Some(f) = fingerprint {
                e.set("fingerprint", f);
            }
            if let Some(m) = machine_profile {
                e.set("machine_profile", m);
            }
            if let Some(m) = machine {
                e.set("machine", m);
            }
            if let Some(g) = gmid {
                e.set("guest_machine_id", g);
            }
            if let Some(f) = files {
                e.set("computer_files", f);
            }
            if let Some(p) = claude_profile {
                e.set("claude_profile", p);
            }
            Some(e)
        } else {
            None
        }
    };
    let cred = if is_codex {
        None
    } else {
        read_worker_credential_file(&home).and_then(|v| from_serde(&v).as_object().cloned())
    };
    let codex_accounts = if is_codex {
        read_codex_accounts_js(project_root, &id)
    } else {
        Vec::new()
    };
    let proxy_v = proxy
        .map(JsValue::Object)
        .or_else(|| vm.get("proxy").cloned());
    // A custom spec / shared-database slot carries its pinned copy (validated again on import),
    // so it rebuilds from the same source elsewhere (Codex round 1 P2-7). Builtin: unchanged.
    let computer_spec = if is_codex {
        None
    } else {
        crate::identity::custom_spec::export_slot_source(project_root, env, &vm_val).map_err(
            |e| {
                (
                    e.status,
                    e.code,
                    "槽位的自定义规格 / 真机库固定副本缺失或已损坏，无法导出",
                )
            },
        )?
    };
    let mut doc = build_vm_package_full(
        vm,
        proxy_v.as_ref(),
        label.as_deref(),
        cred.as_ref(),
        &codex_accounts,
        environment,
        now_ms,
    );
    if let (Some(cs), Some(JsValue::Object(sec))) = (computer_spec, doc.get_mut("vm")) {
        sec.set("computer_spec", from_serde(&cs));
    }
    Ok(doc)
}

/// `buildVmPackage({ vm, proxy, proxyLabel, claudeCred, environment, stateless: true, version: 2, now })`.
pub fn build_vm_package(
    vm: &JsObject,
    proxy: Option<&JsValue>,
    proxy_label: Option<&str>,
    claude_cred: Option<&JsObject>,
    environment: Option<JsObject>,
    now_ms: i64,
) -> JsObject {
    build_vm_package_full(
        vm,
        proxy,
        proxy_label,
        claude_cred,
        &[],
        environment,
        now_ms,
    )
}

fn build_vm_package_full(
    vm: &JsObject,
    proxy: Option<&JsValue>,
    proxy_label: Option<&str>,
    claude_cred: Option<&JsObject>,
    codex_accounts: &[JsObject],
    environment: Option<JsObject>,
    now_ms: i64,
) -> JsObject {
    let vm_val = JsValue::Object(vm.clone());
    let is_codex = crate::kind::is_codex_vm(&vm_val);
    let rt_kind = crate::kind::runtime_kind(&vm_val);
    let host_codex = is_codex && rt_kind == crate::kind::RuntimeKind::Host;
    let custom_name = portable_slot_name(vm);
    let mut sec = JsObject::new();
    sec.set(
        "name",
        custom_name
            .clone()
            .map(JsValue::from)
            .unwrap_or(JsValue::Null),
    );
    sec.set("platform", if is_codex { "openai" } else { "anthropic" });
    sec.set("family", if is_codex { "codex" } else { "claude" });
    sec.set("runtime_type", rt_kind.as_str());
    let kernel = normalize_os_kernel(
        &vm.get("kernel")
            .filter(|v| v.truthy())
            .map(JsValue::to_js_string)
            .unwrap_or_default(),
    );
    sec.set(
        "kernel",
        if host_codex {
            if kernel.is_empty() {
                JsValue::Null
            } else {
                JsValue::from(kernel)
            }
        } else if kernel.is_empty() {
            JsValue::from(DEFAULT_KERNEL)
        } else {
            JsValue::from(kernel)
        },
    );
    sec.set(
        "timezone",
        vm.get("timezone")
            .filter(|v| v.truthy())
            .cloned()
            .unwrap_or(JsValue::Null),
    );
    sec.set(
        "timezone_source",
        vm.get("timezone_source")
            .filter(|v| v.truthy())
            .cloned()
            .unwrap_or_else(|| JsValue::from("auto")),
    );
    sec.set(
        "locale",
        vm.get("locale")
            .filter(|v| v.truthy())
            .cloned()
            .unwrap_or_else(|| JsValue::from("en_US.UTF-8")),
    );
    sec.set(
        "region",
        vm.get("region")
            .filter(|v| v.truthy())
            .cloned()
            .unwrap_or(JsValue::Null),
    );
    sec.set(
        "note",
        vm.get("note")
            .filter(|v| v.truthy())
            .cloned()
            .unwrap_or_else(|| JsValue::from("")),
    );
    let persona = match vm.get("persona_preset") {
        None | Some(JsValue::Null) => "",
        Some(JsValue::String(s)) if s.is_empty() => "",
        Some(v) => {
            let raw = js_trim(&v.to_js_string()).to_lowercase();
            if matches!(raw.as_str(), "inherit" | "global" | "default") {
                ""
            } else {
                crate::kernel_config::parse_persona_preset(Some(v), None, false).unwrap_or("")
            }
        }
    };
    sec.set("persona_preset", persona);
    let engine = match vm.get("inference_engine") {
        None | Some(JsValue::Null) => "",
        Some(v) => match js_trim(&v.to_js_string()).to_lowercase().as_str() {
            "rust" | "kernel" | "kin-kernel" => "rust",
            "go" | "worker" | "go-worker" => "go",
            _ => "",
        },
    };
    sec.set("inference_engine", engine);
    // The slot's computer system choice (Claude slots created with one); slots
    // created before it existed export neither key, as before.
    if !is_codex {
        for k in ["computer_os", "target_computer_os"] {
            if let Some(os) =
                crate::machine_spec::normalize_computer_os(vm.get(k).and_then(JsValue::as_str))
            {
                sec.set(k, os);
            }
        }
    }
    sec.set(
        "dataplane",
        crate::engine::normalize_kernel_dataplane(vm.get("dataplane"), true),
    );
    sec.set(
        "crag_kernel_version",
        crate::engine::normalize_crag_kernel_version(vm.get("crag_kernel_version"), true)
            .unwrap_or(""),
    );
    if is_codex {
        sec.set("auth_scheme", "");
    } else {
        let scheme_raw = or(&[
            vm.get("claude").and_then(|c| c.get("auth_scheme")),
            vm.get("auth_scheme"),
        ]);
        sec.set(
            "auth_scheme",
            normalize_auth_scheme(
                &scheme_raw
                    .filter(|v| v.truthy())
                    .map(JsValue::to_js_string)
                    .unwrap_or_default(),
            ),
        );
    }
    sec.set(
        "proxy_cli_enabled",
        crate::naming::has_bound_exit(proxy.or(vm.get("proxy"))),
    );
    sec.set(
        "schedulable",
        !(vm.get("schedule_manual") == Some(&JsValue::Bool(true))
            && vm.get("schedulable") == Some(&JsValue::Bool(false))),
    );
    sec.set(
        "schedule_manual",
        vm.get("schedule_manual") == Some(&JsValue::Bool(true)),
    );
    sec.set("policy", policy_from_vm_kind(vm, is_codex));
    sec.set(
        "seed_policy",
        crate::lifecycle::remove::default_seed_policy(plain(vm.get("seed_policy"))),
    );
    let normalized_codex: Vec<JsObject> = if is_codex {
        codex_accounts
            .iter()
            .filter_map(codex_account_export)
            .collect()
    } else {
        Vec::new()
    };
    let meta = if is_codex {
        codex_account_meta(vm, &normalized_codex)
    } else {
        anthropic_account_meta(vm, claude_cred)
    };
    let mut doc = JsObject::new();
    doc.set("type", VM_PACKAGE_TYPE);
    doc.set("version", VM_PACKAGE_VERSION);
    doc.set("stateless", true);
    doc.set("exported_at", iso_from_ms(now_ms));
    doc.set("vm", sec);
    doc.set(
        "account",
        meta.clone().map(JsValue::Object).unwrap_or(JsValue::Null),
    );
    doc.set("proxy", proxy_document(proxy, proxy_label));
    doc.set(
        "environment",
        environment
            .and_then(|e| clone_safe(&JsValue::Object(e), 0))
            .unwrap_or(JsValue::Null),
    );
    doc.set("credential", JsValue::Null);
    if is_codex {
        if !normalized_codex.is_empty() {
            let mut c = JsObject::new();
            c.set("platform", "openai");
            c.set(
                "accounts",
                JsValue::Array(normalized_codex.into_iter().map(JsValue::Object).collect()),
            );
            doc.set("credential", c);
        }
    } else {
        let has_secret = claude_cred.is_some_and(|c| {
            [
                "access_token",
                "accessToken",
                "refresh_token",
                "refreshToken",
                "api_key",
                "apiKey",
            ]
            .iter()
            .any(|k| c.get(k).is_some_and(JsValue::truthy))
        });
        if let (true, Some(cred)) = (has_secret, claude_cred) {
            let account_name = custom_name
                .clone()
                .or_else(|| {
                    meta.as_ref()
                        .and_then(|m| m.get("email"))
                        .map(JsValue::to_js_string)
                })
                .unwrap_or_else(|| "claude-oauth".into());
            let mut c = JsObject::new();
            c.set("platform", "anthropic");
            c.set(
                "export",
                oauth_to_sub2api_export(vm, cred, now_ms, Some(&account_name)),
            );
            doc.set("credential", c);
        }
    }
    doc
}
