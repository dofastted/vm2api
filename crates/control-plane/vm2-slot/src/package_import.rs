//! The single-slot package — import (`POST /vms/package`, create) and
//! write-back (`PUT /vms/:id/package`, update) of a Claude slot:
//! `parseVmPackage` (vm/vm-package.mjs:1649) with `parsePolicy` :1349,
//! `parseProxy` :1438, `parseCredential` :1484, `parseEnvironment` :831,
//! `validateAndDecodeComputerFiles` :311, `validateMachineProfileObject` :795;
//! `commitVmPackage` :2382 with `applyTraits` :1829, `applyPolicy` :1775,
//! `applySchedule` :1862, `applyAnthropicAccountMeta` :2029, `attachProxy`
//! :2105, `writeCredential` :1958, `finishControl` :2208,
//! `isAnthropicAccountSwap` :2312, `restoreSlotComputerFiles` :408,
//! `replaceSlotComputerFiles` :494, `seedSlotClaudeProfileSafe` :711; and
//! `sub2apiAccountToOauth` (oauth/sub2api-account.mjs:140).
//!
//! What a package decides about the slot type (verified against Node, see
//! DIFFERENCES S6-14): a new slot is a KVM slot when the package says
//! `vm.runtime_type: "kvm"` (every export of a KVM slot does) or its
//! environment does; a package without any runtime type creates a **Docker**
//! slot — that is where the old note "imports always build Docker slots" came
//! from (1.5.021.1 hard-coded `runtime: docker`). A write-back never changes
//! the runtime of the existing record and keeps every key the package does not
//! own, `kernel_installation` and `kernel_operation` included (Node 2.0.148.2
//! keeps them — the 12-01 loss came from an older release).
//!
//! Exits: a write-back that names the same proxy keeps it; any other change of
//! `vm.proxy` is an operator's explicit change through [`PackageExit`] (the
//! exit controller's explicit door, audited), never a silent rebind.

use std::fs;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use vm2_oauth::credfile::{
    MachineProfileSource, WriteOptions, normalize_oauth, write_worker_credential_file,
};
use vm2_oauth::import::{PersistOptions, persist_oauth_to_vm};
use vm2_oauth::mode::{
    credential_mode_from_oauth, looks_like_console_api_key, normalize_auth_scheme,
    resolve_auth_scheme,
};

use crate::jscompat_local::json::{self as jsjson, JsObject, JsValue, js_trim};
use crate::json_bridge::{from_serde, obj_from_serde, to_serde};
use crate::package::{
    VM_PACKAGE_TYPE, clone_safe, is_auto_slot_display_name, sanitize_claude_profile,
};
use crate::schedule_state::{apply_schedule_off, apply_unschedulable, migrate_schedule_record};
use crate::util::iso_from_ms;

const DEFAULT_KERNEL: &str = "ubuntu-24.04";
const MAX_COMPUTER_FILE_DEPTH: usize = 6;
const MAX_COMPUTER_FILE_COUNT: usize = 256;
const MAX_COMPUTER_FILE_BYTES: usize = 64 * 1024;
const MAX_COMPUTER_FILES_TOTAL_BYTES: usize = 1024 * 1024;
const SESSION_SLOT_MAX: f64 = 20.0;

/// A parse / commit refusal (`fail(code, message)` + the HTTP status).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PkgError {
    pub status: u16,
    pub code: String,
    pub message: String,
}

fn fail(code: &str, message: &str) -> PkgError {
    PkgError {
        status: 400,
        code: code.into(),
        message: message.into(),
    }
}

fn plain(v: Option<&JsValue>) -> Option<&JsObject> {
    match v {
        Some(JsValue::Object(o)) => Some(o),
        _ => None,
    }
}

fn clean_text(v: Option<&JsValue>, max: usize) -> String {
    let s = match v {
        None | Some(JsValue::Null) => String::new(),
        Some(v) => v.to_js_string(),
    };
    js_trim(&s).chars().take(max).collect()
}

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

fn truthy(v: Option<&JsValue>) -> bool {
    v.is_some_and(JsValue::truthy)
}

// ---------------------------------------------------------------------------
// sub2apiAccountToOauth

fn explicit_import_source(candidates: &[Option<&JsValue>]) -> Option<String> {
    for c in candidates {
        let Some(v) = c else { continue };
        if !v.truthy() {
            continue;
        }
        let raw = v.to_js_string();
        let s = js_trim(&raw);
        if !s.is_empty() {
            return Some(s.chars().take(64).collect());
        }
    }
    None
}

/// `sub2apiAccountToOauth(doc, existing)` for the package credential.
/// Preserves an explicit `load_source` / `source` when provided, falling back to
/// `"sub2api-account-export"` only when no explicit source is present.
pub fn sub2api_account_to_oauth(doc: &JsObject, now_ms: i64) -> JsObject {
    // unwrapClaudeDoc
    let (root, pkg_account): (JsObject, Option<JsObject>) =
        if doc.get("type").and_then(JsValue::as_str) == Some(VM_PACKAGE_TYPE)
            && plain(doc.get("credential")).is_some()
        {
            let c = plain(doc.get("credential")).cloned().unwrap_or_default();
            let inner = plain(c.get("export")).cloned().unwrap_or(c);
            (inner, plain(doc.get("account")).cloned())
        } else if plain(doc.get("account")).is_some()
            && (plain(doc.get("claudeAiOauth")).is_some()
                || plain(doc.get("anthropicApiKey")).is_some()
                || plain(doc.get("credentials")).is_some())
        {
            (doc.clone(), plain(doc.get("account")).cloned())
        } else {
            (doc.clone(), None)
        };
    // pickSub2apiAccount(root)
    let account = if plain(root.get("credentials")).is_some() {
        root.clone()
    } else {
        match root.get("accounts") {
            Some(JsValue::Array(a)) => a
                .iter()
                .find_map(|x| x.as_object().cloned())
                .unwrap_or_default(),
            _ => JsObject::new(),
        }
    };
    let raw_cred = plain(account.get("credentials"))
        .or_else(|| plain(root.get("credentials")))
        .cloned()
        .unwrap_or_else(|| root.clone());
    let cred = resolve_cred(&raw_cred);
    let extra = plain(account.get("extra"))
        .or_else(|| plain(root.get("extra")))
        .cloned()
        .unwrap_or_default();
    let meta = pkg_account.unwrap_or_default();
    let email = or(&[
        cred.get("email"),
        cred.get("email_address"),
        cred.get("emailAddress"),
        extra.get("email_address"),
        extra.get("email"),
        meta.get("email"),
    ])
    .cloned();
    let acct = or(&[
        cred.get("account_uuid"),
        cred.get("accountUuid"),
        extra.get("account_uuid"),
        meta.get("account_uuid"),
    ])
    .cloned();
    let org = or(&[
        cred.get("org_uuid"),
        cred.get("orgUuid"),
        cred.get("organizationUuid"),
        cred.get("organization_uuid"),
        extra.get("org_uuid"),
        extra.get("organization_uuid"),
        meta.get("org_uuid"),
    ])
    .cloned();
    let sub = or(&[
        cred.get("subscription_type"),
        cred.get("subscriptionType"),
        extra.get("subscription_type"),
        meta.get("subscription_type"),
    ])
    .filter(|v| v.truthy())
    .cloned();
    let rlt = or(&[
        cred.get("rate_limit_tier"),
        cred.get("rateLimitTier"),
        extra.get("rate_limit_tier"),
        meta.get("rate_limit_tier"),
    ])
    .filter(|v| v.truthy())
    .cloned();
    let source = explicit_import_source(&[
        cred.get("load_source"),
        cred.get("source"),
        account.get("load_source"),
        account.get("source"),
        extra.get("load_source"),
        extra.get("source"),
        meta.get("load_source"),
        meta.get("source"),
        root.get("load_source"),
        root.get("source"),
    ])
    .unwrap_or_else(|| "sub2api-account-export".to_string());
    let mut input = cred.clone();
    input.set("email", email.unwrap_or(JsValue::Null));
    input.set("account_uuid", acct.unwrap_or(JsValue::Null));
    input.set("org_uuid", org.unwrap_or(JsValue::Null));
    if let Some(s) = sub {
        input.set("subscription_type", s);
    }
    if let Some(r) = rlt {
        input.set("rate_limit_tier", r);
    }
    input.set("source", source.as_str());
    let n = obj_from_serde(
        &normalize_oauth(&to_serde(&JsValue::Object(input)), now_ms)
            .as_object()
            .cloned()
            .unwrap_or_default(),
    );
    let scopes: Vec<JsValue> = match cred.get("scopes") {
        Some(JsValue::Array(a)) => a.iter().filter(|v| v.truthy()).cloned().collect(),
        _ => js_trim(
            &or(&[n.get("scope"), cred.get("scope")])
                .filter(|v| v.truthy())
                .map(JsValue::to_js_string)
                .unwrap_or_default(),
        )
        .split_whitespace()
        .map(JsValue::from)
        .collect(),
    };
    let scope_text: String = scopes
        .iter()
        .map(JsValue::to_js_string)
        .collect::<Vec<_>>()
        .join(" ");
    let api_key_raw = or(&[cred.get("api_key"), cred.get("apiKey")])
        .filter(|v| v.truthy())
        .cloned();
    let mut mode_in = cred.clone();
    mode_in.set(
        "type",
        or(&[account.get("type"), cred.get("type"), root.get("type")])
            .cloned()
            .unwrap_or(JsValue::Null),
    );
    mode_in.set("api_key", api_key_raw.clone().unwrap_or(JsValue::Null));
    mode_in.set("scopes", JsValue::Array(scopes.clone()));
    mode_in.set("scope", scope_text);
    let mode = credential_mode_from_oauth(&to_serde(&JsValue::Object(mode_in)));
    let mut out = n.clone();
    let access_is_key = looks_like_console_api_key(n.get("access_token").map(to_serde).as_ref());
    out.set(
        "api_key",
        api_key_raw.unwrap_or_else(|| {
            if access_is_key {
                n.get("access_token").cloned().unwrap_or(JsValue::Null)
            } else {
                JsValue::Null
            }
        }),
    );
    out.set("type", mode);
    out.set("mode", mode);
    out.set("scopes", JsValue::Array(scopes));
    out.set("source", source.as_str());
    let scheme_raw = or(&[
        extra.get("anthropic_apikey_auth_scheme"),
        extra.get("auth_scheme"),
        cred.get("auth_scheme"),
        cred.get("authScheme"),
        root.get("auth_scheme"),
        root.get("authScheme"),
        meta.get("auth_scheme"),
    ]);
    out.set(
        "auth_scheme",
        resolve_auth_scheme(
            mode,
            scheme_raw.filter(|v| v.truthy()).map(to_serde).as_ref(),
        ),
    );
    let base_url = js_trim(
        &or(&[
            cred.get("base_url"),
            cred.get("baseUrl"),
            extra.get("base_url"),
            meta.get("base_url"),
        ])
        .filter(|v| v.truthy())
        .map(JsValue::to_js_string)
        .unwrap_or_default(),
    )
    .to_string();
    if mode == "apikey" && !base_url.is_empty() {
        out.set("base_url", base_url);
    }
    let tier = js_trim(
        &or(&[
            extra.get("account_tier"),
            cred.get("account_tier"),
            meta.get("account_tier"),
        ])
        .filter(|v| v.truthy())
        .map(JsValue::to_js_string)
        .unwrap_or_default(),
    )
    .to_string();
    if !tier.is_empty() {
        out.set("account_tier", tier);
    }
    let tier_src = js_trim(
        &or(&[
            extra.get("account_tier_source"),
            cred.get("account_tier_source"),
            meta.get("account_tier_source"),
        ])
        .filter(|v| v.truthy())
        .map(JsValue::to_js_string)
        .unwrap_or_default(),
    )
    .to_string();
    if !tier_src.is_empty() {
        out.set("account_tier_source", tier_src);
    }
    let reg = js_trim(
        &or(&[
            extra.get("oauth_registration"),
            cred.get("oauth_registration"),
            meta.get("oauth_registration"),
        ])
        .filter(|v| v.truthy())
        .map(JsValue::to_js_string)
        .unwrap_or_default(),
    )
    .to_lowercase();
    if reg == "console" || reg == "oauth" {
        out.set("oauth_registration", reg);
    }
    if let Some(p @ JsValue::Object(_)) = or(&[
        extra.get("subscription_profile"),
        cred.get("subscription_profile"),
        meta.get("subscription_profile"),
    ]) {
        out.set(
            "subscription_profile",
            clone_safe(p, 0).unwrap_or(JsValue::Null),
        );
    }
    let sub_exp = [
        extra.get("subscription_expires_at"),
        cred.get("subscription_expires_at"),
        meta.get("subscription_expires_at"),
    ]
    .into_iter()
    .find(|v| v.is_some_and(|x| !x.is_null()))
    .flatten();
    if let Some(v) = sub_exp.filter(|v| v.as_str() != Some("")) {
        out.set("subscription_expires_at", v.clone());
    }
    out
}

/// `resolveCredObject(raw)` (oauth/sub2api-account.mjs:52).
fn resolve_cred(raw: &JsObject) -> JsObject {
    let empty = JsObject::new();
    let oa = plain(raw.get("oauthAccount"))
        .or_else(|| plain(raw.get("oauth_account")))
        .unwrap_or(&empty);
    if let Some(inner) = plain(raw.get("claudeAiOauth")) {
        let mut o = inner.clone();
        if let Some(e) = or(&[
            inner.get("email"),
            inner.get("email_address"),
            inner.get("emailAddress"),
            raw.get("email"),
            raw.get("email_address"),
            raw.get("emailAddress"),
            oa.get("emailAddress"),
            oa.get("email"),
            oa.get("account_email"),
        ])
        .filter(|v| v.truthy())
        {
            o.set("email", e.clone());
        }
        if let Some(a) = or(&[
            inner.get("account_uuid"),
            inner.get("accountUuid"),
            raw.get("account_uuid"),
            raw.get("accountUuid"),
            oa.get("accountUuid"),
            oa.get("account_uuid"),
        ])
        .filter(|v| v.truthy())
        {
            o.set("account_uuid", a.clone());
        }
        if let Some(g) = or(&[
            inner.get("org_uuid"),
            inner.get("orgUuid"),
            inner.get("organizationUuid"),
            inner.get("organization_uuid"),
            raw.get("org_uuid"),
            raw.get("orgUuid"),
            raw.get("organizationUuid"),
            raw.get("organization_uuid"),
            oa.get("organizationUuid"),
            oa.get("organization_uuid"),
            oa.get("orgUuid"),
            oa.get("org_uuid"),
        ])
        .filter(|v| v.truthy())
        {
            o.set("org_uuid", g.clone());
        }
        let set_or_undef =
            |o: &mut JsObject, k: &str, v: Option<&JsValue>| match v.filter(|v| v.truthy()) {
                Some(v) => o.set(k, v.clone()),
                None => {
                    o.remove(k);
                }
            };
        set_or_undef(&mut o, "type", or(&[inner.get("type"), raw.get("type")]));
        set_or_undef(&mut o, "mode", or(&[inner.get("mode"), raw.get("mode")]));
        set_or_undef(
            &mut o,
            "auth_scheme",
            or(&[
                inner.get("auth_scheme"),
                inner.get("authScheme"),
                raw.get("auth_scheme"),
                raw.get("authScheme"),
            ]),
        );
        set_or_undef(
            &mut o,
            "kinGeneration",
            or(&[
                inner.get("kinGeneration"),
                inner.get("kin_generation"),
                raw.get("kinGeneration"),
                raw.get("kin_generation"),
            ]),
        );
        return o;
    }
    if let Some(inner) = plain(raw.get("anthropicApiKey")) {
        let mut o = JsObject::new();
        o.set(
            "type",
            or(&[raw.get("type")])
                .filter(|v| v.truthy())
                .cloned()
                .unwrap_or_else(|| JsValue::from("apikey")),
        );
        o.set(
            "mode",
            or(&[raw.get("mode")])
                .filter(|v| v.truthy())
                .cloned()
                .unwrap_or_else(|| JsValue::from("apikey")),
        );
        o.set(
            "api_key",
            or(&[inner.get("apiKey"), inner.get("api_key")])
                .filter(|v| v.truthy())
                .cloned()
                .unwrap_or_else(|| JsValue::from("")),
        );
        o.set(
            "base_url",
            or(&[inner.get("baseUrl"), inner.get("base_url")])
                .filter(|v| v.truthy())
                .cloned()
                .unwrap_or_else(|| JsValue::from("")),
        );
        if let Some(s) = or(&[
            raw.get("auth_scheme"),
            raw.get("authScheme"),
            inner.get("auth_scheme"),
            inner.get("authScheme"),
        ])
        .filter(|v| v.truthy())
        {
            o.set("auth_scheme", s.clone());
        }
        if let Some(e) = or(&[
            inner.get("email"),
            inner.get("email_address"),
            inner.get("emailAddress"),
            raw.get("email"),
            raw.get("email_address"),
            raw.get("emailAddress"),
            oa.get("emailAddress"),
            oa.get("email"),
        ])
        .filter(|v| v.truthy())
        {
            o.set("email", e.clone());
        }
        return o;
    }
    raw.clone()
}

// ---------------------------------------------------------------------------
// parseVmPackage

/// The parsed package (`parsed.value`).
#[derive(Clone, Debug, Default)]
pub struct PackageSpec {
    pub id: Option<String>,
    pub stateless: bool,
    pub vm: JsObject,
    pub account: Option<JsObject>,
    /// `{ kind: 'local' }` or a parsed SOCKS/HTTP proxy; `None` = no proxy.
    pub proxy: Option<JsObject>,
    pub environment: Option<JsObject>,
    /// `{ platform, export, oauth }`.
    pub credential: Option<JsObject>,
    /// The package's top-level `exported_at` (epoch ms), when present and parseable. SAFEFIX M3:
    /// a same-account write-back is refused when the slot's credential was written after it.
    pub exported_at_ms: Option<i64>,
    /// `vm.computer_spec` (custom spec / shared-database slots), re-validated; `None` = builtin.
    pub computer_source: Option<crate::identity::custom_spec::PackagedSource>,
}

fn parse_policy(raw: Option<&JsValue>) -> Result<JsObject, PkgError> {
    let raw = match raw {
        None | Some(JsValue::Null) => return Ok(JsObject::new()),
        Some(JsValue::Object(o)) => o,
        Some(_) => return Err(fail("invalid_package", "vm.policy 必须是对象")),
    };
    let mut v = JsObject::new();
    if raw.contains_key("maxConcurrency") {
        if !integer(raw.get("maxConcurrency"), 0.0, 256.0) {
            return Err(fail("invalid_package", "maxConcurrency 超出范围"));
        }
        v.set(
            "maxConcurrency",
            raw.get("maxConcurrency").cloned().unwrap_or(JsValue::Null),
        );
        v.set(
            "concurrencyOverride",
            raw.get("concurrencyOverride") != Some(&JsValue::Bool(false)),
        );
    } else if raw.contains_key("concurrencyOverride") {
        let Some(b @ JsValue::Bool(_)) = raw.get("concurrencyOverride") else {
            return Err(fail("invalid_package", "concurrencyOverride 必须是布尔"));
        };
        v.set("concurrencyOverride", b.clone());
    }
    if raw.contains_key("maxRpm") {
        if !integer(raw.get("maxRpm"), 0.0, 1_000_000.0) {
            return Err(fail("invalid_package", "maxRpm 超出范围"));
        }
        v.set(
            "maxRpm",
            raw.get("maxRpm").cloned().unwrap_or(JsValue::Null),
        );
        v.set(
            "rpmOverride",
            raw.get("rpmOverride") != Some(&JsValue::Bool(false)),
        );
    } else if raw.contains_key("rpmOverride") {
        let Some(b @ JsValue::Bool(_)) = raw.get("rpmOverride") else {
            return Err(fail("invalid_package", "rpmOverride 必须是布尔"));
        };
        v.set("rpmOverride", b.clone());
    }
    for (key, min, flag) in [
        ("sessionSlots", 1.0, "sessionSlotsOverride"),
        ("maxPrimarySessions", 1.0, "maxPrimarySessionsOverride"),
        (
            "maxSubagentsPerSession",
            0.0,
            "maxSubagentsPerSessionOverride",
        ),
    ] {
        if !raw.contains_key(key) {
            continue;
        }
        match raw.get(key) {
            None | Some(JsValue::Null) => {
                v.set(key, JsValue::Null);
                v.set(flag, false);
            }
            x if integer(x, min, SESSION_SLOT_MAX) => {
                v.set(key, x.cloned().unwrap_or(JsValue::Null));
                v.set(flag, raw.get(flag) != Some(&JsValue::Bool(false)));
            }
            _ => return Err(fail("invalid_package", &format!("{key} 超出范围"))),
        }
    }
    if raw.contains_key("weight") {
        if !integer(raw.get("weight"), 1.0, 100.0) {
            return Err(fail("invalid_package", "weight 必须是 1 到 100 的整数"));
        }
        v.set(
            "weight",
            raw.get("weight").cloned().unwrap_or(JsValue::Null),
        );
        if raw.get("weightPinned") == Some(&JsValue::Bool(true)) {
            v.set("weightPinned", true);
        }
    }
    if raw.contains_key("priority") {
        // parseScheduleLevelInput
        let p = raw.get("priority");
        let auto = matches!(p, None | Some(JsValue::Null))
            || p.is_some_and(|x| js_trim(&x.to_js_string()).to_lowercase() == "auto");
        if auto {
            v.set("priority", JsValue::Null);
        } else {
            let n = crate::engine::js_number(p);
            if !(n.fract() == 0.0 && (1.0..=10.0).contains(&n)) {
                return Err(fail(
                    "invalid_package",
                    "schedule_level must be an integer from 1 to 10, null, or \"auto\"",
                ));
            }
            v.set("priority", n);
        }
    }
    if raw.contains_key("quota") {
        v.set("quota", parse_quota(raw.get("quota"))?);
    }
    if raw.contains_key("allowed_models") {
        // parseAllowedModelsPatch needs the model catalogue (model policy); kept as given
        // after the shape checks (DIFFERENCES S6-14).
        match raw.get("allowed_models") {
            None | Some(JsValue::Null) => v.set("allowed_models", JsValue::Null),
            Some(JsValue::Array(a)) => {
                let mut ids: Vec<String> = Vec::new();
                for x in a {
                    let s = js_trim(&if x.truthy() {
                        x.to_js_string()
                    } else {
                        String::new()
                    })
                    .to_string();
                    if !s.is_empty() && !ids.contains(&s) {
                        ids.push(s);
                    }
                }
                v.set(
                    "allowed_models",
                    if ids.is_empty() {
                        JsValue::Null
                    } else {
                        JsValue::Array(ids.into_iter().map(JsValue::from).collect())
                    },
                );
            }
            Some(_) => return Err(fail("invalid_package", "allowed_models must be an array")),
        }
    }
    if raw.contains_key("active_hours") {
        v.set("active_hours", parse_active_hours(raw.get("active_hours"))?);
    }
    Ok(v)
}

fn parse_quota(raw: Option<&JsValue>) -> Result<JsValue, PkgError> {
    let o = match raw {
        None | Some(JsValue::Null) => return Ok(JsValue::Null),
        Some(JsValue::Object(o)) => o,
        Some(_) => {
            return Err(fail(
                "invalid_package",
                "quota_override must be an object or null",
            ));
        }
    };
    let mut out = JsObject::new();
    for (k, v) in o.iter() {
        let kind = match k {
            "limit_5h" | "limit_7d" => "ratio",
            "block_on_5h" | "block_on_7d" | "weekly_split" => "bool",
            "daily_session_limit" | "daily_image_limit" => "int",
            _ => {
                return Err(fail(
                    "invalid_package",
                    &format!("quota_override.{k} is not supported"),
                ));
            }
        };
        if v.is_null() {
            continue;
        }
        let ok = match kind {
            "bool" => matches!(v, JsValue::Bool(_)),
            "int" => {
                matches!(v, JsValue::Number(n) if n.fract() == 0.0 && *n >= 0.0 && *n <= 100_000.0)
            }
            _ => matches!(v, JsValue::Number(n) if n.is_finite() && *n >= 0.3 && *n <= 1.0),
        };
        if !ok {
            let msg = match kind {
                "bool" => format!("quota_override.{k} must be a boolean"),
                "int" => format!("quota_override.{k} must be an integer from 0 to 100000"),
                _ => format!("quota_override.{k} must be a ratio from 0.3 to 1"),
            };
            return Err(fail("invalid_package", &msg));
        }
        out.set(k, v.clone());
    }
    Ok(if out.is_empty() {
        JsValue::Null
    } else {
        JsValue::Object(out)
    })
}

fn parse_active_hours(raw: Option<&JsValue>) -> Result<JsValue, PkgError> {
    let o = match raw {
        None | Some(JsValue::Null) => return Ok(JsValue::Null),
        Some(JsValue::Object(o)) => o,
        Some(_) => {
            return Err(fail(
                "invalid_package",
                "active_hours must be an object or null",
            ));
        }
    };
    let mut wrap = JsObject::new();
    wrap.set("active_hours", JsValue::Object(o.clone()));
    let norm = crate::package::active_hours_of(&wrap);
    let start_ok = o.get("start").is_some_and(|s| hhmm_ok(&s.to_js_string()));
    let end_ok = o.get("end").is_some_and(|s| hhmm_ok(&s.to_js_string()));
    if !start_ok || !end_ok {
        return Err(fail(
            "invalid_package",
            "active_hours.start and active_hours.end must be \"HH:MM\"",
        ));
    }
    if norm.is_null() {
        return Err(fail(
            "invalid_package",
            "active_hours.start and active_hours.end must differ",
        ));
    }
    if o.get("timezone")
        .is_some_and(|z| !z.is_null() && !js_trim(&z.to_js_string()).is_empty())
        && norm.get("timezone").is_none()
    {
        return Err(fail(
            "invalid_package",
            "active_hours.timezone must be a valid IANA name",
        ));
    }
    if o.get("days").is_some_and(|d| !d.is_null()) && norm.get("days").is_none() {
        return Err(fail(
            "invalid_package",
            "active_hours.days must be a non-empty array of weekday numbers 0–6",
        ));
    }
    Ok(norm)
}

fn hhmm_ok(s: &str) -> bool {
    let t = js_trim(s);
    let b = t.as_bytes();
    b.len() == 5
        && b[2] == b':'
        && t[0..2].bytes().all(|c| c.is_ascii_digit())
        && t[3..5].bytes().all(|c| c.is_ascii_digit())
        && t[0..2].parse::<u32>().is_ok_and(|h| h <= 23)
        && t[3..5].parse::<u32>().is_ok_and(|m| m <= 59)
}

/// `parseProxy(raw)`.
pub fn parse_proxy(raw: Option<&JsValue>) -> Result<Option<JsObject>, PkgError> {
    let r = match raw {
        None | Some(JsValue::Null) => return Ok(None),
        Some(JsValue::Object(o)) => o,
        Some(_) => return Err(fail("invalid_package", "proxy 必须是对象或 null")),
    };
    let kind =
        clean_text(or(&[r.get("kind"), r.get("scheme"), r.get("protocol")]), 16).to_lowercase();
    if kind == "local" || r.get("host").and_then(JsValue::as_str) == Some("local") {
        return Ok(Some(JsObject::new().with("kind", "local")));
    }
    if !kind.is_empty() && !matches!(kind.as_str(), "socks5" | "socks5h" | "http") {
        return Err(fail(
            "invalid_proxy",
            "代理协议仅支持 socks5、http 或 local",
        ));
    }
    let scheme = if kind == "http" { "http" } else { "socks5" };
    let user = r
        .get("username")
        .filter(|v| !v.is_null())
        .or_else(|| r.get("user"));
    if truthy(r.get("password")) && clean_text(user, 200).is_empty() {
        return Err(fail(
            "invalid_proxy",
            &format!("{} 不能只有密码没有用户名", scheme.to_uppercase()),
        ));
    }
    let mut fields = JsObject::new();
    fields.set("scheme", scheme);
    fields.set("host", r.get("host").cloned().unwrap_or(JsValue::Null));
    fields.set("port", r.get("port").cloned().unwrap_or(JsValue::Null));
    fields.set("username", user.cloned().unwrap_or(JsValue::Null));
    fields.set(
        "password",
        r.get("password")
            .filter(|v| !v.is_null())
            .or_else(|| r.get("pass"))
            .cloned()
            .unwrap_or(JsValue::Null),
    );
    let Some(p) = crate::proxy_pool::parse_socks5_fields(&fields) else {
        return Err(fail(
            "invalid_proxy",
            &format!("{} 地址无效", scheme.to_uppercase()),
        ));
    };
    for k in ["domain_forward", "dns_disable_svcb_https"] {
        if r.contains_key(k) && !matches!(r.get(k), Some(JsValue::Null | JsValue::Bool(_))) {
            return Err(fail("invalid_proxy", &format!("proxy.{k} 必须是布尔值")));
        }
    }
    let mut out = JsObject::new();
    out.set("kind", p.scheme);
    out.set("scheme", p.scheme);
    out.set("host", p.host.as_str());
    out.set("port", p.port);
    out.set(
        "username",
        p.username
            .clone()
            .map(JsValue::from)
            .unwrap_or(JsValue::Null),
    );
    out.set(
        "password",
        p.password
            .clone()
            .map(JsValue::from)
            .unwrap_or(JsValue::Null),
    );
    let label = clean_text(r.get("label"), 80);
    out.set(
        "label",
        if label.is_empty() {
            JsValue::Null
        } else {
            JsValue::from(label)
        },
    );
    for k in ["domain_forward", "dns_disable_svcb_https"] {
        if let Some(b @ JsValue::Bool(_)) = r.get(k) {
            out.set(k, b.clone());
        }
    }
    if let JsValue::Object(doc) =
        crate::package::proxy_document(Some(&JsValue::Object(r.clone())), None)
    {
        if let Some(g) = doc.get("geo") {
            out.set("geo", g.clone());
        }
    }
    Ok(Some(out))
}

fn segment_ok(seg: &str) -> bool {
    let b = seg.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && b[0].is_ascii_alphanumeric()
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

fn skipped(rel: &str, base: &str) -> bool {
    if rel == "runtime-etc" || rel.starts_with("runtime-etc/") || rel == "system/etc/localtime" {
        return true;
    }
    let l = base.to_lowercase();
    l.contains(".tmp.") || l.ends_with(".tmp")
}

fn strip_vm_id_rel(rel: &str) -> bool {
    let base = rel.rsplit('/').next().unwrap_or(rel);
    matches!(base, "identity.json" | "pc_identity.json")
}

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

/// One validated computer file: path, bytes, the normalized JSON value.
type ComputerFile = (String, Vec<u8>, JsValue);

/// `validateAndDecodeComputerFiles(raw)` → path → bytes (and the normalized JSON).
fn validate_computer_files(raw: Option<&JsValue>) -> Result<Option<Vec<ComputerFile>>, PkgError> {
    use base64::Engine as _;
    let o = match raw {
        None | Some(JsValue::Null) => return Ok(None),
        Some(JsValue::Object(o)) => o,
        Some(_) => {
            return Err(fail(
                "invalid_environment",
                "environment.computer_files 必须是对象",
            ));
        }
    };
    if o.len() > MAX_COMPUTER_FILE_COUNT {
        return Err(fail(
            "invalid_environment",
            &format!("environment.computer_files 文件数超过上限 ({MAX_COMPUTER_FILE_COUNT})"),
        ));
    }
    let mut out = Vec::new();
    let mut total = 0usize;
    for (rel, content) in o.iter() {
        let short: String = rel.chars().take(64).collect();
        if rel.is_empty() || rel.starts_with('/') || rel.contains('\\') || rel.contains('\0') {
            return Err(fail(
                "invalid_environment",
                &format!("computer_files 路径无效: {short}"),
            ));
        }
        let parts: Vec<&str> = rel.split('/').collect();
        if parts.len() > MAX_COMPUTER_FILE_DEPTH {
            return Err(fail(
                "invalid_environment",
                &format!("computer_files 路径层级超过上限: {short}"),
            ));
        }
        if parts
            .iter()
            .any(|s| s.is_empty() || *s == "." || *s == "..")
        {
            return Err(fail(
                "invalid_environment",
                &format!("computer_files 路径段无效: {short}"),
            ));
        }
        // Retired 3-OS macOS persona files in legacy backup packages (including paths like
        // `system/Library/Application Support/...` containing spaces) are silently ignored.
        if rel == "macos_persona.json"
            || rel == "persona"
            || rel.starts_with("persona/")
            || rel == "system/System"
            || rel.starts_with("system/System/")
            || rel == "system/Library"
            || rel.starts_with("system/Library/")
        {
            continue;
        }
        if parts.iter().any(|s| !segment_ok(s)) {
            return Err(fail(
                "invalid_environment",
                &format!("computer_files 路径段无效: {short}"),
            ));
        }
        if skipped(rel, parts[parts.len() - 1]) {
            return Err(fail(
                "invalid_environment",
                &format!("computer_files 不允许写入受保护路径: {rel}"),
            ));
        }
        let strip = strip_vm_id_rel(rel);
        let too_big = || {
            fail(
                "invalid_environment",
                &format!("computer_files 文件超过 64 KiB: {rel}"),
            )
        };
        let (bytes, norm) = match content {
            JsValue::String(s) => {
                let cleaned = if strip {
                    strip_vm_id_text(s)
                } else {
                    s.clone()
                };
                if cleaned.len() > MAX_COMPUTER_FILE_BYTES {
                    return Err(too_big());
                }
                (cleaned.clone().into_bytes(), JsValue::from(cleaned))
            }
            JsValue::Object(c)
                if c.get("encoding").and_then(JsValue::as_str) == Some("base64")
                    && matches!(c.get("data"), Some(JsValue::String(_))) =>
            {
                let b64 = c.get("data").and_then(JsValue::as_str).unwrap_or("");
                let strict = b64.len() % 4 == 0
                    && b64
                        .trim_end_matches('=')
                        .bytes()
                        .all(|x| x.is_ascii_alphanumeric() || x == b'+' || x == b'/')
                    && b64.len() - b64.trim_end_matches('=').len() <= 2;
                if !strict {
                    return Err(fail(
                        "invalid_environment",
                        &format!("computer_files base64 格式无效: {rel}"),
                    ));
                }
                let decoded = base64::engine::general_purpose::STANDARD
                    .decode(b64)
                    .map_err(|_| {
                        fail(
                            "invalid_environment",
                            &format!("computer_files base64 校验失败: {rel}"),
                        )
                    })?;
                if base64::engine::general_purpose::STANDARD.encode(&decoded) != b64 {
                    return Err(fail(
                        "invalid_environment",
                        &format!("computer_files base64 校验失败: {rel}"),
                    ));
                }
                if decoded.len() > MAX_COMPUTER_FILE_BYTES {
                    return Err(too_big());
                }
                if strip && !decoded.contains(&0) {
                    let text = String::from_utf8_lossy(&decoded).into_owned();
                    let cleaned = strip_vm_id_text(&text);
                    if cleaned != text {
                        if cleaned.len() > MAX_COMPUTER_FILE_BYTES {
                            return Err(too_big());
                        }
                        (cleaned.clone().into_bytes(), JsValue::from(cleaned))
                    } else {
                        (decoded, content.clone())
                    }
                } else {
                    (decoded, content.clone())
                }
            }
            _ => {
                return Err(fail(
                    "invalid_environment",
                    &format!("computer_files 文件内容格式无效: {rel}"),
                ));
            }
        };
        total += bytes.len();
        if total > MAX_COMPUTER_FILES_TOTAL_BYTES {
            return Err(fail(
                "invalid_environment",
                "environment.computer_files 总大小超过 1 MiB",
            ));
        }
        out.push((rel.to_string(), bytes, norm));
    }
    Ok((!out.is_empty()).then_some(out))
}

fn hex64(v: Option<&JsValue>) -> bool {
    v.and_then(JsValue::as_str)
        .map(js_trim)
        .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// `parseEnvironment(raw, { platform: 'anthropic' })` (Codex/Gemini parts not ported).
fn parse_environment(raw: Option<&JsValue>) -> Result<Option<JsObject>, PkgError> {
    let r = match raw {
        None | Some(JsValue::Null) => return Ok(None),
        Some(JsValue::Object(o)) => o,
        Some(_) => return Err(fail("invalid_environment", "environment 必须是对象或 null")),
    };
    let mut out = JsObject::new();
    if let Some(rt) = r
        .get("runtime_type")
        .filter(|v| !v.is_null() && v.as_str() != Some(""))
    {
        match crate::kind::normalize_runtime_type(&rt.to_js_string()) {
            Some(crate::kind::RuntimeKind::Kvm) => out.set("runtime_type", "kvm"),
            Some(crate::kind::RuntimeKind::Docker) => out.set("runtime_type", "docker"),
            Some(crate::kind::RuntimeKind::Host) => out.set("runtime_type", "host"),
            None => return Err(fail("invalid_environment", "environment.runtime_type 无效")),
        }
    }
    if let Some(fp) = r.get("fingerprint").filter(|v| !v.is_null()) {
        let JsValue::Object(_) = fp else {
            return Err(fail(
                "invalid_environment",
                "environment.fingerprint 必须是对象",
            ));
        };
        let mut c = clone_safe(fp, 0)
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        c.remove("vm_id");
        c.remove("macos_persona");
        out.set("fingerprint", c);
    }
    if let Some(mp) = r.get("machine_profile").filter(|v| !v.is_null()) {
        let Some(m) = mp.as_object() else {
            return Err(fail(
                "invalid_environment",
                "environment.machine_profile 必须是对象",
            ));
        };
        let osf = m
            .get("os_family")
            .and_then(JsValue::as_str)
            .map(|s| js_trim(s).to_lowercase())
            .unwrap_or_default();
        if !matches!(osf.as_str(), "darwin" | "win32" | "linux") {
            return Err(fail(
                "invalid_environment",
                "machine_profile.os_family 必须是 darwin、win32 或 linux",
            ));
        }
        if !hex64(m.get("device_id")) {
            return Err(fail(
                "invalid_environment",
                "machine_profile.device_id 必须是 64 位十六进制",
            ));
        }
        let home = m
            .get("machine_home")
            .and_then(JsValue::as_str)
            .map(js_trim)
            .unwrap_or("");
        if home.is_empty()
            || home.chars().count() > 260
            || home.chars().any(|c| (c as u32) < 0x20 || c == '\u{7f}')
        {
            return Err(fail(
                "invalid_environment",
                "machine_profile.machine_home 无效",
            ));
        }
        for k in ["machine_id", "cwd_seed", "tool_id_seed", "session_id_seed"] {
            if m.get(k)
                .is_some_and(|v| !v.is_null() && v.as_str() != Some(""))
                && !hex64(m.get(k))
            {
                return Err(fail(
                    "invalid_environment",
                    &format!("machine_profile.{k} 必须是 64 位十六进制"),
                ));
            }
        }
        if let Some(g) = m.get("git_persona").filter(|v| !v.is_null()) {
            let Some(go) = g.as_object() else {
                return Err(fail(
                    "invalid_environment",
                    "machine_profile.git_persona 必须是对象",
                ));
            };
            if go
                .get("feistel_seed")
                .is_some_and(|v| !v.is_null() && v.as_str() != Some(""))
                && !hex64(go.get("feistel_seed"))
            {
                return Err(fail(
                    "invalid_environment",
                    "machine_profile.git_persona.feistel_seed 必须是 64 位十六进制",
                ));
            }
        }
        let mut c = clone_safe(mp, 0)
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        c.remove("account_key");
        out.set("machine_profile", c);
    }
    if let Some(m) = r.get("machine").filter(|v| !v.is_null()) {
        let Some(mo) = m.as_object() else {
            return Err(fail(
                "invalid_environment",
                "environment.machine 必须是对象",
            ));
        };
        if let Some(mac) = mo
            .get("mac")
            .filter(|v| !v.is_null() && v.as_str() != Some(""))
        {
            let ok = mac.as_str().is_some_and(|s| {
                let p: Vec<&str> = js_trim(s).split(':').collect();
                p.len() == 6
                    && p.iter()
                        .all(|x| x.len() == 2 && x.bytes().all(|b| b.is_ascii_hexdigit()))
            });
            if !ok {
                return Err(fail(
                    "invalid_environment",
                    "environment.machine.mac 格式无效",
                ));
            }
        }
        let mut c = clone_safe(m, 0)
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        if let Some(JsValue::String(s)) = c.get("mac").cloned() {
            if !js_trim(&s).is_empty() {
                c.set("mac", js_trim(&s).to_lowercase());
            }
        }
        out.set("machine", c);
    }
    if let Some(g) = r
        .get("guest_machine_id")
        .filter(|v| !v.is_null() && v.as_str() != Some(""))
    {
        let ok = g
            .as_str()
            .map(js_trim)
            .is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()));
        if !ok {
            return Err(fail(
                "invalid_environment",
                "environment.guest_machine_id 必须是 32 位十六进制",
            ));
        }
        out.set(
            "guest_machine_id",
            js_trim(g.as_str().unwrap_or("")).to_lowercase(),
        );
    }
    if let Some(files) = validate_computer_files(r.get("computer_files"))? {
        let mut o = JsObject::new();
        for (rel, _, norm) in files {
            o.set(rel.as_str(), norm);
        }
        out.set("computer_files", o);
    }
    if let Some(p) = r.get("claude_profile").filter(|v| !v.is_null()) {
        if p.as_object().is_none() {
            return Err(fail(
                "invalid_environment",
                "environment.claude_profile 必须是对象",
            ));
        }
        if let Some(s) = sanitize_claude_profile(p) {
            out.set("claude_profile", s);
        }
    }
    Ok((!out.is_empty()).then_some(out))
}

fn classify_platform(v: Option<&JsValue>) -> Option<String> {
    let s = clean_text(v, 24).to_lowercase();
    match s.as_str() {
        "" => None,
        "gemini" => Some("gemini".into()),
        "openai" | "codex" | "gpt" | "chatgpt" => Some("openai".into()),
        "anthropic" | "claude" => Some("anthropic".into()),
        other => Some(format!("unknown:{other}")),
    }
}

/// `parseVmPackage(doc, { forceStateless, ignoreProxy })` for Claude packages.
pub fn parse_vm_package(
    doc: &JsValue,
    force_stateless: bool,
    ignore_proxy: bool,
    now_ms: i64,
) -> Result<PackageSpec, PkgError> {
    let Some(d) = doc.as_object() else {
        return Err(fail("invalid_package", "包必须是 JSON 对象"));
    };
    let version = d.get("version").and_then(JsValue::as_f64);
    if d.get("type").and_then(JsValue::as_str) != Some(VM_PACKAGE_TYPE)
        || !matches!(version, Some(1.0) | Some(2.0))
    {
        return Err(fail("invalid_package", "不是 vm2api 单槽包"));
    }
    let Some(vm) = plain(d.get("vm")) else {
        return Err(fail("invalid_package", "缺少 vm"));
    };
    if d.contains_key("account")
        && !matches!(d.get("account"), Some(JsValue::Null | JsValue::Object(_)))
    {
        return Err(fail("invalid_package", "account 必须是对象或 null"));
    }
    let account = plain(d.get("account"))
        .and_then(|a| clone_safe(&JsValue::Object(a.clone()), 0))
        .and_then(|v| v.as_object().cloned());
    // resolvePackagePlatform
    let vp = classify_platform(vm.get("platform"));
    let vf = classify_platform(vm.get("family"));
    if let (Some(a), Some(b)) = (&vp, &vf) {
        if a != b {
            return Err(PkgError {
                status: 409,
                ..fail("credential_kind_mismatch", "vm.platform 与 vm.family 冲突")
            });
        }
    }
    let explicit = vp.or(vf);
    let platform = match explicit.as_deref() {
        Some(p @ ("gemini" | "openai" | "anthropic")) => p.to_string(),
        Some(_) => "anthropic".into(),
        None => match classify_platform(d.get("credential").and_then(|c| c.get("platform")))
            .as_deref()
        {
            Some(p @ ("gemini" | "openai")) => p.to_string(),
            _ => "anthropic".into(),
        },
    };
    if platform != "anthropic" && platform != "openai" {
        return Err(PkgError {
            status: 409,
            ..fail(
                "credential_kind_mismatch",
                "只支持 Claude 或 OpenAI/Codex 槽位包",
            )
        });
    }
    let is_codex_pkg = platform == "openai";
    let has_id = vm
        .get("id")
        .is_some_and(|v| !v.is_null() && !v.to_js_string().is_empty());
    let stateless = force_stateless
        || version == Some(2.0)
        || d.get("stateless") == Some(&JsValue::Bool(true))
        || !has_id;
    let mut id = None;
    if !stateless {
        let raw = vm
            .get("id")
            .map(|v| {
                if v.truthy() {
                    v.to_js_string()
                } else {
                    String::new()
                }
            })
            .unwrap_or_default();
        let cleaned: String = raw
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .collect();
        if cleaned != raw || !crate::vm_file::is_valid_vm_id(&cleaned) {
            return Err(fail("invalid_id", "vm.id 无效"));
        }
        id = Some(cleaned);
    }
    let raw_rt = d
        .get("runtime_type")
        .filter(|v| v.as_str() != Some(""))
        .or_else(|| vm.get("runtime_type"));
    let mut runtime_type: Option<&str> = None;
    if let Some(rt) = raw_rt.filter(|v| !v.is_null() && !js_trim(&v.to_js_string()).is_empty()) {
        match crate::kind::normalize_runtime_type(&rt.to_js_string()) {
            Some(crate::kind::RuntimeKind::Kvm) => runtime_type = Some("kvm"),
            Some(crate::kind::RuntimeKind::Docker) => runtime_type = Some("docker"),
            Some(crate::kind::RuntimeKind::Host) => {
                if is_codex_pkg {
                    runtime_type = Some("host");
                } else {
                    return Err(fail(
                        "invalid_runtime_type",
                        "仅 OpenAI/Codex 槽位支持宿主机服务模式",
                    ));
                }
            }
            None => {
                return Err(fail(
                    "invalid_runtime_type",
                    if is_codex_pkg {
                        "runtime_type 必须是 host、docker 或 kvm"
                    } else {
                        "runtime_type 必须是 docker 或 kvm"
                    },
                ));
            }
        }
    }
    let has_kernel = vm
        .get("kernel")
        .is_some_and(|v| !v.is_null() && !js_trim(&v.to_js_string()).is_empty());
    let kernel = if has_kernel {
        crate::naming::normalize_os_kernel(
            &vm.get("kernel")
                .map(JsValue::to_js_string)
                .unwrap_or_default(),
        )
    } else {
        DEFAULT_KERNEL.to_string()
    };
    if has_kernel && kernel.is_empty() {
        return Err(fail("invalid_kernel", "未知系统"));
    }
    let debian13 = crate::kind::is_crag_debian13_kernel(&kernel);
    let mut timezone = JsValue::Null;
    if vm
        .get("timezone")
        .is_some_and(|v| !v.is_null() && !js_trim(&v.to_js_string()).is_empty())
    {
        let tz = crate::machine_profile::valid_timezone(
            &vm.get("timezone")
                .map(JsValue::to_js_string)
                .unwrap_or_default(),
        );
        if tz.is_empty() {
            return Err(fail("invalid_package", "时区无效"));
        }
        timezone = JsValue::from(tz);
    }
    let source = clean_text(vm.get("timezone_source"), 16);
    if !source.is_empty() && !matches!(source.as_str(), "auto" | "manual" | "proxy_geo") {
        return Err(fail("invalid_package", "timezone_source 无效"));
    }
    // engineOf / personaOf
    let engine = match vm.get("inference_engine") {
        None | Some(JsValue::Null) => "",
        Some(JsValue::String(s)) if s.is_empty() => "",
        Some(v) => match js_trim(&v.to_js_string()).to_lowercase().as_str() {
            "inherit" | "global" | "default" | "auto" => "",
            "rust" | "kernel" | "kin-kernel" => "rust",
            "go" | "worker" | "go-worker" => "go",
            _ => return Err(fail("invalid_package", "inference_engine 无效")),
        },
    };
    let persona = match vm.get("persona_preset") {
        None | Some(JsValue::Null) => "",
        Some(JsValue::String(s)) if s.is_empty() => "",
        Some(v) => {
            let raw = js_trim(&v.to_js_string()).to_lowercase();
            if matches!(raw.as_str(), "inherit" | "global" | "default") {
                ""
            } else {
                crate::kernel_config::parse_persona_preset(Some(v), None, false)
                    .ok_or_else(|| fail("invalid_package", "persona_preset 无效"))?
            }
        }
    };
    let dataplane = match vm.get("dataplane") {
        None | Some(JsValue::Null) => "",
        Some(JsValue::String(s)) if s.is_empty() => "",
        v => crate::engine::normalize_kernel_dataplane(v, true),
    };
    let crag_version = match vm.get("crag_kernel_version") {
        None | Some(JsValue::Null) => "",
        Some(JsValue::String(s)) if s.is_empty() => "",
        v => crate::engine::normalize_crag_kernel_version(v, true)
            .ok_or_else(|| fail("invalid_package", "crag_kernel_version must be v2"))?,
    };
    let eff_dp = if debian13 { "crag" } else { dataplane };
    let eff_ver = if debian13 {
        if crag_version.is_empty() {
            "v2"
        } else {
            crag_version
        }
    } else {
        crag_version
    };
    // The computer system choice: legacy 3-OS values (`macos`/`darwin`/`windows`/`win32`/`auto`)
    // are coerced to `"linux"` so old backup packages still import cleanly.
    let mut computer_os: Vec<(&str, &'static str)> = Vec::new();
    for k in ["computer_os", "target_computer_os"] {
        match vm.get(k) {
            None | Some(JsValue::Null) => {}
            Some(JsValue::String(s)) if js_trim(s).is_empty() => {}
            Some(v) => {
                let raw = v.as_str().map(|s| js_trim(s).to_lowercase());
                if k == "target_computer_os" && raw.as_deref() == Some("auto") {
                    return Err(fail("invalid_package", "target_computer_os 无效"));
                }
                let os = v
                    .as_str()
                    .and_then(|s| crate::machine_spec::coerce_legacy_computer_os(Some(s)))
                    .ok_or_else(|| fail("invalid_package", &format!("{k} 无效")))?;
                computer_os.push((k, os));
            }
        }
    }
    let policy = parse_policy(vm.get("policy"))?;
    let proxy = if ignore_proxy {
        None
    } else {
        parse_proxy(d.get("proxy"))?
    };
    let environment = parse_environment(
        d.get("environment")
            .filter(|_| d.contains_key("environment")),
    )?;
    let credential = parse_credential(d.get("credential"), &platform, account.as_ref(), now_ms)?;
    let auth_raw = vm
        .get("auth_scheme")
        .filter(|v| v.truthy())
        .map(JsValue::to_js_string)
        .unwrap_or_default();
    let auth = normalize_auth_scheme(&auth_raw);
    if !auth_raw.is_empty() && auth.is_empty() {
        return Err(fail("invalid_package", "auth_scheme 无效"));
    }
    let raw_name = clean_text(vm.get("name"), 80);
    let vid = vm
        .get("id")
        .filter(|v| v.truthy())
        .map(JsValue::to_js_string)
        .unwrap_or_default();
    let name = if stateless && is_auto_slot_display_name(&raw_name, &vid, None) {
        String::new()
    } else {
        raw_name
    };
    let mut v = JsObject::new();
    v.set("name", name);
    v.set("platform", platform.as_str());
    v.set("family", if is_codex_pkg { "codex" } else { "claude" });
    v.set(
        "runtime_type",
        runtime_type.map(JsValue::from).unwrap_or(JsValue::Null),
    );
    v.set(
        "kernel",
        if is_codex_pkg
            && runtime_type != Some("docker")
            && runtime_type != Some("kvm")
            && !has_kernel
        {
            JsValue::Null
        } else {
            JsValue::from(kernel)
        },
    );
    let tz_set = !timezone.is_null();
    v.set("timezone", timezone);
    v.set(
        "timezone_source",
        if !source.is_empty() {
            source
        } else if tz_set {
            "manual".into()
        } else {
            "auto".into()
        },
    );
    let loc = clean_text(vm.get("locale"), 64);
    v.set(
        "locale",
        if loc.is_empty() {
            "en_US.UTF-8".to_string()
        } else {
            loc
        },
    );
    let region = clean_text(vm.get("region"), 64);
    v.set(
        "region",
        if region.is_empty() {
            JsValue::Null
        } else {
            JsValue::from(region)
        },
    );
    v.set("note", clean_text(vm.get("note"), 240));
    v.set("persona_preset", persona);
    v.set("inference_engine", engine);
    for (k, os) in computer_os {
        v.set(k, os);
    }
    v.set("dataplane", eff_dp);
    v.set("crag_kernel_version", eff_ver);
    v.set("auth_scheme", auth);
    v.set(
        "proxy_cli_enabled",
        vm.get("proxy_cli_enabled") == Some(&JsValue::Bool(true)),
    );
    v.set(
        "schedulable",
        vm.get("schedulable") != Some(&JsValue::Bool(false)),
    );
    v.set(
        "schedule_manual",
        vm.get("schedule_manual") == Some(&JsValue::Bool(true)),
    );
    v.set("policy", policy);
    v.set(
        "seed_policy",
        match plain(vm.get("seed_policy")) {
            Some(sp) => JsValue::Object(crate::lifecycle::remove::default_seed_policy(Some(sp))),
            None => JsValue::Null,
        },
    );
    let exported_at_ms = d
        .get("exported_at")
        .and_then(JsValue::as_str)
        .and_then(vm2_oauth::js::date_parse);
    // Nothing of an exported spec / corpus is trusted: the `/specs` intake runs again.
    let computer_source =
        match vm.get("computer_spec") {
            None | Some(JsValue::Null) => None,
            Some(_) if platform != "anthropic" => {
                return Err(fail("invalid_package", "GPT (Codex) 槽位不带自定义规格"));
            }
            Some(cs) => {
                let cs_val = to_serde(cs);
                let raw_spec_os = cs_val
                    .get("os")
                    .and_then(serde_json::Value::as_str)
                    .map(|s| js_trim(s).to_lowercase());
                if matches!(
                    raw_spec_os.as_deref(),
                    Some("macos" | "darwin" | "windows" | "win32")
                ) {
                    // Still run secret scan on legacy non-Linux packaged specs, then fall back to
                    // builtin Linux computer so old backups import cleanly without crashing.
                    crate::identity::custom_spec::inspect(&cs_val, "computer_spec").map_err(
                        |e| PkgError {
                            status: e.status,
                            code: e.code.into(),
                            message: e.message,
                        },
                    )?;
                    None
                } else {
                    let parsed = crate::identity::custom_spec::parse_packaged_source(&cs_val)
                        .map_err(|e| PkgError {
                            status: e.status,
                            code: e.code.into(),
                            message: e.message,
                        })?;
                    let named = v
                        .get("target_computer_os")
                        .and_then(JsValue::as_str)
                        .filter(|t| *t != "auto");
                    if named.is_some_and(|t| t != parsed.os) {
                        return Err(fail(
                            "invalid_package",
                            "computer_spec 的系统与 target_computer_os 不一致",
                        ));
                    }
                    Some(parsed)
                }
            }
        };
    Ok(PackageSpec {
        id,
        stateless,
        vm: v,
        account,
        proxy,
        environment,
        credential,
        exported_at_ms,
        computer_source,
    })
}

fn parse_credential(
    raw: Option<&JsValue>,
    platform: &str,
    account_meta: Option<&JsObject>,
    now_ms: i64,
) -> Result<Option<JsObject>, PkgError> {
    let r = match raw {
        None | Some(JsValue::Null) => return Ok(None),
        Some(JsValue::Object(o)) => o,
        Some(_) => return Err(fail("invalid_package", "credential 必须是对象或 null")),
    };
    match classify_platform(r.get("platform")).as_deref() {
        Some("gemini") => {
            return Err(PkgError {
                status: 409,
                ..fail(
                    "credential_kind_mismatch",
                    "不能把 Gemini 凭证放入 Claude/Codex 包",
                )
            });
        }
        Some("openai") if platform != "openai" => {
            return Err(PkgError {
                status: 409,
                ..fail("credential_kind_mismatch", "Claude 槽的包不能带 Codex 凭证")
            });
        }
        Some("anthropic") if platform != "anthropic" => {
            return Err(PkgError {
                status: 409,
                ..fail("credential_kind_mismatch", "Codex 槽的包不能带 Claude 凭证")
            });
        }
        Some(p) if p != platform => {
            return Err(PkgError {
                status: 409,
                ..fail("credential_kind_mismatch", "凭证平台与槽位不匹配")
            });
        }
        _ => {}
    }
    if platform == "openai" {
        let mut accounts: Vec<JsValue> = Vec::new();
        if let Some(JsValue::Array(items)) = r.get("accounts") {
            for item in items {
                if let Some(obj) = item.as_object() {
                    if truthy(obj.get("access_token")) || truthy(obj.get("refresh_token")) {
                        accounts.push(JsValue::Object(obj.clone()));
                    }
                }
            }
        } else if truthy(r.get("access_token")) || truthy(r.get("refresh_token")) {
            accounts.push(JsValue::Object(r.clone()));
        }
        if accounts.is_empty() {
            return Err(fail(
                "credential_required",
                "Codex 包需要 access_token 或 refresh_token",
            ));
        }
        let mut out = JsObject::new();
        out.set("platform", "openai");
        out.set("accounts", JsValue::Array(accounts));
        return Ok(Some(out));
    }
    let export = plain(r.get("export")).cloned().unwrap_or_else(|| r.clone());
    let source = match account_meta {
        Some(m) => {
            let mut wrapper = JsObject::new();
            wrapper.set("type", VM_PACKAGE_TYPE);
            wrapper.set("account", m.clone());
            let mut c = JsObject::new();
            c.set("platform", "anthropic");
            c.set("export", export.clone());
            wrapper.set("credential", c);
            wrapper
        }
        None => export.clone(),
    };
    let oauth = sub2api_account_to_oauth(&source, now_ms);
    if !truthy(oauth.get("access_token"))
        && !truthy(oauth.get("refresh_token"))
        && !truthy(oauth.get("api_key"))
    {
        return Err(fail(
            "credential_required",
            "Claude 包需要 access_token、refresh_token 或 api_key",
        ));
    }
    let mut out = JsObject::new();
    out.set("platform", "anthropic");
    out.set("export", export);
    out.set("oauth", oauth);
    Ok(Some(out))
}

// ---------------------------------------------------------------------------
// Record transforms

/// `applyPolicy(vm, policy, false)`.
fn apply_policy(vm: &mut JsObject, p: &JsObject) {
    let mut policy = plain(vm.get("policy")).cloned().unwrap_or_default();
    let inflight = policy
        .get("inflight")
        .filter(|v| v.truthy())
        .cloned()
        .unwrap_or(JsValue::Number(0.0));
    policy.set("inflight", inflight);
    let flag = |o: &JsObject, k: &str| JsValue::Bool(o.get(k) == Some(&JsValue::Bool(true)));
    if p.contains_key("maxConcurrency") {
        policy.set(
            "maxConcurrency",
            p.get("maxConcurrency").cloned().unwrap_or(JsValue::Null),
        );
        policy.set("concurrencyOverride", flag(p, "concurrencyOverride"));
    } else if let Some(v) = p.get("concurrencyOverride") {
        policy.set("concurrencyOverride", v.clone());
    }
    if p.contains_key("maxRpm") {
        policy.set("maxRpm", p.get("maxRpm").cloned().unwrap_or(JsValue::Null));
        policy.set("rpmOverride", flag(p, "rpmOverride"));
    } else if let Some(v) = p.get("rpmOverride") {
        policy.set("rpmOverride", v.clone());
    }
    for (k, f) in [
        ("sessionSlots", "sessionSlotsOverride"),
        ("maxPrimarySessions", "maxPrimarySessionsOverride"),
        ("maxSubagentsPerSession", "maxSubagentsPerSessionOverride"),
    ] {
        if p.contains_key(k) {
            policy.set(k, p.get(k).cloned().unwrap_or(JsValue::Null));
            policy.set(f, flag(p, f));
        }
    }
    if p.contains_key("weight") {
        policy.set("weight", p.get("weight").cloned().unwrap_or(JsValue::Null));
        if p.get("weightPinned") == Some(&JsValue::Bool(true)) {
            policy.set("weightPinned", true);
        } else {
            policy.remove("weightPinned");
        }
    }
    for k in ["priority", "quota", "active_hours"] {
        if p.contains_key(k) {
            match p.get(k).filter(|v| v.truthy()) {
                Some(v) => policy.set(k, v.clone()),
                None => {
                    policy.remove(k);
                }
            }
        }
    }
    if p.contains_key("priority") && p.get("priority") == Some(&JsValue::Number(0.0)) {
        policy.set("priority", 0.0);
    }
    if p.contains_key("allowed_models") {
        match p.get("allowed_models") {
            Some(JsValue::Array(a)) if !a.is_empty() => {
                policy.set("allowed_models", JsValue::Array(a.clone()))
            }
            _ => {
                policy.remove("allowed_models");
            }
        }
    }
    vm.set("policy", policy);
}

/// `applyTraits(vm, spec)`.
fn apply_traits(vm: &mut JsObject, spec: &PackageSpec, now_iso: &str) {
    let t = &spec.vm;
    let is_codex = t.get("platform").and_then(JsValue::as_str) == Some("openai");
    if is_codex {
        crate::kind::stamp_vm_kind(vm, &JsValue::Object(t.clone()));
    } else {
        vm.set("platform", "anthropic");
        vm.set("family", "claude");
        if !vm
            .get("claude")
            .is_some_and(|c| matches!(c, JsValue::Object(_)))
        {
            vm.set("claude", JsObject::new());
        }
        vm.remove("codex");
        vm.remove("codex_kernel");
        // 3-OS retirement: apply normalized Linux computer_os from the package and coerce
        // any pre-existing legacy `macos`/`windows`/`auto` values on the target record.
        for k in ["computer_os", "target_computer_os"] {
            if let Some(os) = t.get(k).filter(|v| v.truthy()) {
                vm.set(k, os.clone());
            } else if let Some(existing) = vm.get(k).and_then(JsValue::as_str) {
                if let Some(coerced) =
                    crate::machine_spec::coerce_legacy_computer_os(Some(existing))
                {
                    vm.set(k, coerced);
                }
            }
        }
    }
    if truthy(t.get("name")) {
        vm.set("name", t.get("name").cloned().unwrap_or(JsValue::Null));
    }
    if is_codex && crate::kind::is_host_runtime(&JsValue::Object(vm.clone())) {
        let k = or(&[t.get("kernel"), vm.get("kernel")])
            .filter(|v| v.truthy())
            .cloned()
            .unwrap_or(JsValue::Null);
        vm.set("kernel", k);
    } else {
        let k = or(&[t.get("kernel"), vm.get("kernel")])
            .filter(|v| v.truthy())
            .cloned()
            .unwrap_or_else(|| JsValue::from(DEFAULT_KERNEL));
        vm.set("kernel", k);
    }
    if truthy(t.get("timezone")) {
        let tz = t.get("timezone").cloned().unwrap_or(JsValue::Null);
        vm.set("timezone", tz.clone());
        vm.set(
            "timezone_source",
            t.get("timezone_source")
                .filter(|v| v.truthy())
                .cloned()
                .unwrap_or_else(|| JsValue::from("manual")),
        );
        if let Some(JsValue::Object(fp)) = vm.get_mut("fingerprint") {
            fp.set("timezone", tz);
        }
    } else if truthy(t.get("timezone_source")) {
        vm.set(
            "timezone_source",
            t.get("timezone_source").cloned().unwrap_or(JsValue::Null),
        );
    }
    if truthy(t.get("locale")) {
        vm.set("locale", t.get("locale").cloned().unwrap_or(JsValue::Null));
    }
    vm.set("region", t.get("region").cloned().unwrap_or(JsValue::Null));
    vm.set("note", t.get("note").cloned().unwrap_or(JsValue::Null));
    for key in [
        "persona_preset",
        "inference_engine",
        "dataplane",
        "crag_kernel_version",
    ] {
        match t.get(key).filter(|v| v.truthy()) {
            Some(v) => vm.set(key, v.clone()),
            None => {
                vm.remove(key);
            }
        }
    }
    if truthy(t.get("auth_scheme")) {
        if let Some(JsValue::Object(c)) = vm.get_mut("claude") {
            c.set(
                "auth_scheme",
                t.get("auth_scheme").cloned().unwrap_or(JsValue::Null),
            );
        }
    }
    if let Some(p) = plain(t.get("policy")) {
        let p = p.clone();
        apply_policy(vm, &p);
    }
    if let Some(sp) = t.get("seed_policy").filter(|v| v.truthy()) {
        vm.set("seed_policy", sp.clone());
    }
    vm.set("updated_at", now_iso);
}

/// `applyAnthropicAccountMeta(vm, spec)`.
fn apply_account_meta(vm: &mut JsObject, spec: &PackageSpec) {
    let empty = JsObject::new();
    let meta = spec.account.as_ref().unwrap_or(&empty);
    let oauth = spec
        .credential
        .as_ref()
        .and_then(|c| plain(c.get("oauth")))
        .unwrap_or(&empty);
    let mut c = plain(vm.get("claude")).cloned().unwrap_or_default();
    for (key, ks, max) in [
        ("email", ["email", "email"], 200),
        ("account_uuid", ["account_uuid", "account_uuid"], 120),
        ("org_uuid", ["org_uuid", "org_uuid"], 120),
        (
            "subscription_type",
            ["subscription_type", "subscription_type"],
            64,
        ),
        (
            "rate_limit_tier",
            ["rate_limit_tier", "rate_limit_tier"],
            80,
        ),
    ] {
        let v = clean_text(or(&[oauth.get(ks[0]), meta.get(ks[1])]), max);
        if !v.is_empty() {
            c.set(key, v);
        }
    }
    let mode_is_key =
        or(&[c.get("mode"), oauth.get("mode")]).and_then(JsValue::as_str) == Some("apikey");
    let at = clean_text(
        or(&[oauth.get("account_tier"), meta.get("account_tier")]),
        32,
    );
    if !at.is_empty() && !mode_is_key {
        c.set("account_tier", at);
    }
    let ats = clean_text(
        or(&[
            oauth.get("account_tier_source"),
            meta.get("account_tier_source"),
        ]),
        32,
    );
    if !ats.is_empty() && !mode_is_key {
        c.set("account_tier_source", ats);
    }
    let reg = clean_text(
        or(&[
            oauth.get("oauth_registration"),
            meta.get("oauth_registration"),
        ]),
        32,
    )
    .to_lowercase();
    if reg == "console" || reg == "oauth" {
        c.set("oauth_registration", reg);
    }
    let sp = match (
        oauth.get("subscription_profile"),
        meta.get("subscription_profile"),
    ) {
        (Some(v @ JsValue::Object(_)), _) | (_, Some(v @ JsValue::Object(_))) => clone_safe(v, 0),
        _ => None,
    };
    if let Some(p) = sp {
        c.set("subscription_profile", p);
    }
    let se = [
        oauth.get("subscription_expires_at"),
        meta.get("subscription_expires_at"),
    ]
    .into_iter()
    .find(|v| v.is_some_and(|x| !x.is_null()))
    .flatten()
    .filter(|v| v.as_str() != Some(""))
    .cloned();
    if let Some(v) = se {
        c.set("subscription_expires_at", v.clone());
        vm.set("claude", c.clone());
        vm.set("subscription_expires_at", v);
    }
    let base = clean_text(or(&[oauth.get("base_url"), meta.get("base_url")]), 240);
    if mode_is_key && !base.is_empty() {
        c.set("base_url", base);
    }
    vm.set("claude", c);
}

/// `applySchedule(vm, spec, hasCredential)`.
fn apply_schedule(vm: &mut JsObject, spec: &PackageSpec, has_credential: bool, now_ms: i64) {
    migrate_schedule_record(vm);
    let off = spec.vm.get("schedule_manual") == Some(&JsValue::Bool(true))
        && spec.vm.get("schedulable") == Some(&JsValue::Bool(false));
    if off {
        apply_schedule_off(vm, true, None, now_ms, true);
        return;
    }
    if !has_credential {
        let _ = apply_unschedulable(vm, "no_credential", None, now_ms);
        return;
    }
    apply_schedule_off(
        vm,
        spec.vm.get("schedulable") == Some(&JsValue::Bool(false)),
        None,
        now_ms,
        true,
    );
}

fn credential_present(spec: &PackageSpec, vm: &JsObject) -> bool {
    if spec.credential.is_some() {
        return true;
    }
    if crate::kind::is_codex_vm(&JsValue::Object(vm.clone())) {
        let c = vm.get("codex");
        return truthy(c.and_then(|c| c.get("has_access")))
            || truthy(c.and_then(|c| c.get("has_refresh")))
            || truthy(vm.get("has_token"));
    }
    let c = vm.get("claude");
    ["has_access", "has_refresh", "has_api_key"]
        .iter()
        .any(|k| truthy(c.and_then(|c| c.get(k))))
}

const STALE_IDENTITY_KEYS: [&str; 16] = [
    "email",
    "account_uuid",
    "org_uuid",
    "mode",
    "has_access",
    "has_refresh",
    "has_api_key",
    "expires_at",
    "scope",
    "subscription_type",
    "rate_limit_tier",
    "account_tier",
    "account_tier_source",
    "subscription_profile",
    "subscription_expires_at",
    "base_url",
];

fn api_key_cred(c: &JsObject) -> bool {
    let m = clean_text(or(&[c.get("mode"), c.get("type")]), 32).to_lowercase();
    m == "apikey" || (truthy(c.get("api_key")) && !truthy(c.get("refresh_token")))
}

/// `isAnthropicAccountSwap(prevVm, spec, prevDiskCred)`.
fn is_account_swap(prev: &JsObject, spec: &PackageSpec, disk: Option<&JsObject>) -> bool {
    let Some(oauth) = spec.credential.as_ref().and_then(|c| plain(c.get("oauth"))) else {
        return false;
    };
    let empty = JsObject::new();
    let pc = plain(prev.get("claude")).unwrap_or(&empty);
    let d = disk.unwrap_or(&empty);
    let meta = spec.account.as_ref().unwrap_or(&empty);
    let lc = |v: Option<&JsValue>, n| clean_text(v, n).to_lowercase();
    let next_uuid = lc(
        or(&[oauth.get("account_uuid"), meta.get("account_uuid")]),
        120,
    );
    let prev_uuid = lc(
        or(&[
            pc.get("account_uuid"),
            prev.get("account_uuid"),
            d.get("account_uuid"),
            d.get("accountUuid"),
        ]),
        120,
    );
    if !next_uuid.is_empty() && !prev_uuid.is_empty() && next_uuid != prev_uuid {
        return true;
    }
    let next_org = lc(or(&[oauth.get("org_uuid"), meta.get("org_uuid")]), 120);
    let prev_org = lc(
        or(&[
            pc.get("org_uuid"),
            prev.get("org_uuid"),
            d.get("org_uuid"),
            d.get("orgUuid"),
        ]),
        120,
    );
    if !next_org.is_empty() && !prev_org.is_empty() && next_org != prev_org {
        return true;
    }
    let next_email = lc(or(&[oauth.get("email"), meta.get("email")]), 200);
    let prev_email = lc(
        or(&[pc.get("email"), prev.get("email"), d.get("email")]),
        200,
    );
    if !next_email.is_empty() && !prev_email.is_empty() && next_email != prev_email {
        return true;
    }
    if (!prev_uuid.is_empty()
        && next_uuid.is_empty()
        && !next_email.is_empty()
        && prev_email.is_empty())
        || (!next_uuid.is_empty()
            && prev_uuid.is_empty()
            && !prev_email.is_empty()
            && next_email.is_empty())
    {
        return true;
    }
    let prev_mode = lc(or(&[pc.get("mode"), d.get("mode"), d.get("type")]), 32);
    let prev_is_key = prev_mode == "apikey"
        || pc.get("has_api_key") == Some(&JsValue::Bool(true))
        || api_key_cred(d);
    let prev_has = !prev_mode.is_empty()
        || ["has_api_key", "has_access", "has_refresh"]
            .iter()
            .any(|k| truthy(pc.get(k)))
        || !prev_uuid.is_empty()
        || !prev_org.is_empty()
        || !prev_email.is_empty()
        || ["access_token", "refresh_token", "api_key"]
            .iter()
            .any(|k| truthy(d.get(k)));
    if prev_has && api_key_cred(oauth) != prev_is_key {
        return true;
    }
    if (!prev_uuid.is_empty() || !prev_email.is_empty() || !prev_org.is_empty())
        && next_uuid.is_empty()
        && next_email.is_empty()
        && next_org.is_empty()
    {
        let t = |v: Option<&JsValue>| {
            js_trim(
                &v.filter(|x| x.truthy())
                    .map(JsValue::to_js_string)
                    .unwrap_or_default(),
            )
            .to_string()
        };
        let (na, nr, pa, pr) = (
            t(oauth.get("access_token")),
            t(oauth.get("refresh_token")),
            t(d.get("access_token")),
            t(d.get("refresh_token")),
        );
        let same = (!na.is_empty() && na == pa) || (!nr.is_empty() && nr == pr);
        if !same {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Files

fn no_symlink(p: &Path) -> Result<Option<fs::Metadata>, PkgError> {
    match fs::symlink_metadata(p) {
        Ok(m) if m.file_type().is_symlink() => Err(fail(
            "invalid_environment",
            &format!(
                "refusing to traverse symlink: {}",
                p.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            ),
        )),
        Ok(m) => Ok(Some(m)),
        Err(_) => Ok(None),
    }
}

fn mkdir_mode(p: &Path, mode: u32) -> std::io::Result<()> {
    fs::create_dir(p)?;
    fs::set_permissions(p, fs::Permissions::from_mode(mode))
}

/// `restoreSlotComputerFiles(fpDir, files)` → count.
fn restore_computer_files(fp_dir: &Path, files: &JsValue) -> Result<usize, PkgError> {
    let Some(list) = validate_computer_files(Some(files))? else {
        return Ok(0);
    };
    let kvm_dir = fp_dir.parent().map(Path::to_path_buf).unwrap_or_default();
    let slot_dir = kvm_dir.parent().map(Path::to_path_buf).unwrap_or_default();
    let io = |e: std::io::Error| fail("invalid_environment", &e.to_string());
    for d in [&slot_dir, &kvm_dir, &fp_dir.to_path_buf()] {
        match no_symlink(d)? {
            Some(m) if !m.is_dir() => {
                return Err(fail("invalid_environment", "expected directory"));
            }
            Some(_) => {}
            None => {
                fs::create_dir_all(d).map_err(io)?;
                let _ = fs::set_permissions(d, fs::Permissions::from_mode(0o755));
            }
        }
    }
    let mut written = 0;
    for (rel, bytes, _) in &list {
        let parts: Vec<&str> = rel.split('/').collect();
        let mut cur = fp_dir.to_path_buf();
        for seg in &parts[..parts.len() - 1] {
            cur = cur.join(seg);
            match no_symlink(&cur)? {
                Some(m) if !m.is_dir() => {
                    return Err(fail(
                        "invalid_environment",
                        &format!("expected directory: {seg}"),
                    ));
                }
                Some(_) => {}
                None => mkdir_mode(&cur, 0o755).map_err(io)?,
            }
        }
        let leaf = parts[parts.len() - 1];
        let dest = cur.join(leaf);
        if let Some(m) = no_symlink(&dest)? {
            if !m.is_file() {
                return Err(fail(
                    "invalid_environment",
                    &format!("expected regular file: {rel}"),
                ));
            }
        }
        let tmp = cur.join(format!(
            ".{leaf}.{}.{}.tmp",
            std::process::id(),
            crate::util::random_hex(4).unwrap_or_default()
        ));
        let res = (|| -> std::io::Result<()> {
            use std::io::Write as _;
            let mut f = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o644)
                .open(&tmp)?;
            f.write_all(bytes)?;
            drop(f);
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o644))?;
            fs::rename(&tmp, &dest)
        })();
        if let Err(e) = res {
            let _ = fs::remove_file(&tmp);
            return Err(io(e));
        }
        written += 1;
    }
    // Imported files are not this host's `kin-computer` output: persona tools stay 0644.
    crate::identity::computer::normalize_untrusted_fingerprint_modes(&fp_dir.to_string_lossy());
    Ok(written)
}

/// `replaceSlotComputerFiles(fpDir, files)`: stage, keep `runtime-etc`, swap; the
/// previous tree is kept aside until the commit settles (returned path).
fn replace_computer_files(
    fp_dir: &Path,
    files: &JsValue,
) -> Result<(usize, Option<PathBuf>), PkgError> {
    let kvm_dir = fp_dir.parent().map(Path::to_path_buf).unwrap_or_default();
    let prev = no_symlink(fp_dir)?;
    if prev.as_ref().is_some_and(|m| !m.is_dir()) {
        return Err(fail(
            "invalid_environment",
            "expected directory: fingerprint",
        ));
    }
    let tag = format!(
        "{}.{}",
        std::process::id(),
        crate::util::random_hex(4).unwrap_or_default()
    );
    let stage = kvm_dir.join(format!(".fingerprint.stage.{tag}"));
    let backup = prev
        .as_ref()
        .map(|_| kvm_dir.join(format!(".fingerprint.bak.{tag}")));
    let count = match restore_computer_files(&stage, files) {
        Ok(c) => c,
        Err(e) => {
            let _ = fs::remove_dir_all(&stage);
            return Err(e);
        }
    };
    if count == 0 {
        let _ = fs::remove_dir_all(&stage);
        return Ok((0, None));
    }
    if prev.is_some() {
        let rt = fp_dir.join("runtime-etc");
        if fs::symlink_metadata(&rt).is_ok_and(|m| m.is_dir()) {
            let _ = copy_dir_no_symlinks(&rt, &stage.join("runtime-etc"));
        }
        if let Some(b) = &backup {
            fs::rename(fp_dir, b).map_err(|e| fail("invalid_environment", &e.to_string()))?;
        }
    }
    if let Err(e) = fs::rename(&stage, fp_dir) {
        if let Some(b) = &backup {
            let _ = fs::rename(b, fp_dir);
        }
        let _ = fs::remove_dir_all(&stage);
        return Err(fail("invalid_environment", &e.to_string()));
    }
    Ok((count, backup))
}

fn copy_dir_no_symlinks(src: &Path, dst: &Path) -> std::io::Result<()> {
    let st = fs::symlink_metadata(src)?;
    fs::create_dir_all(dst)?;
    fs::set_permissions(dst, fs::Permissions::from_mode(0o755))?;
    for e in fs::read_dir(src)?.flatten() {
        let p = e.path();
        let m = fs::symlink_metadata(&p)?;
        let d = dst.join(e.file_name());
        if m.file_type().is_symlink() {
            continue;
        }
        if m.is_dir() {
            copy_dir_no_symlinks(&p, &d)?;
        } else if m.is_file() {
            fs::copy(&p, &d)?;
            fs::set_permissions(
                &d,
                fs::Permissions::from_mode(m.permissions().mode() & 0o777),
            )?;
        }
    }
    fs::set_permissions(
        dst,
        fs::Permissions::from_mode(st.permissions().mode() & 0o777),
    )
}

/// `seedSlotClaudeProfileSafe(homeDir, profile, { replace, preserveIdentity, includeOauthAccount })`.
fn seed_claude_profile(
    home: &Path,
    profile: &JsValue,
    replace: bool,
    preserve_identity: bool,
    include_oauth: bool,
    store: &crate::vm_file::VmStore,
) {
    let Some(mut safe) = sanitize_claude_profile(profile) else {
        return;
    };
    if !include_oauth {
        safe.remove("oauthAccount");
        if safe.is_empty() {
            return;
        }
    }
    for rel in [".claude.json", ".claude/.claude.json"] {
        let file = home.join(rel);
        let dir = file.parent().map(Path::to_path_buf).unwrap_or_default();
        let Ok(dmeta) = no_symlink(&dir) else {
            continue;
        };
        if dmeta.is_none()
            && fs::create_dir_all(&dir)
                .map(|_| fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)))
                .is_err()
        {
            continue;
        }
        let Ok(st) = no_symlink(&file) else { continue };
        if st.as_ref().is_some_and(|m| !m.is_file()) {
            continue;
        }
        let mut next = JsObject::new();
        if st.is_some() && !replace {
            if let Ok(JsValue::Object(o)) = fs::read_to_string(&file)
                .map_err(|_| ())
                .and_then(|t| jsjson::parse(&t).map_err(|_| ()))
            {
                next = o;
            }
        }
        let existing = next.clone();
        next.assign(&safe);
        if preserve_identity {
            for k in ["userID", "machineID"] {
                if let Some(JsValue::String(s)) = existing.get(k) {
                    if !s.is_empty() {
                        next.set(k, s.as_str());
                    }
                }
            }
        }
        next.remove("email");
        next.remove("emailAddress");
        if let Some(JsValue::Object(a)) = next.get_mut("oauthAccount") {
            a.remove("email");
            a.remove("emailAddress");
        }
        let mode = st
            .as_ref()
            .map(|m| m.permissions().mode() & 0o777)
            .unwrap_or(0o600);
        let _ =
            store.atomic_write_json(&file.to_string_lossy(), &JsValue::Object(next), Some(mode));
        if let Some(m) = st {
            use std::os::unix::fs::MetadataExt as _;
            let _ = std::os::unix::fs::chown(&file, Some(m.uid()), Some(m.gid()));
        }
    }
}

// ---------------------------------------------------------------------------
// Commit

/// Exit changes a package commit may make (the exit controller implements
/// this; every change of an existing slot's exit is explicit and audited).
pub trait PackageExit: Send + Sync {
    /// `proxyPool.getProxyByIdWithAuth(id)` exists.
    fn exists(&self, proxy_id: &str) -> bool;
    /// `proxyPool.findSocks(spec)` → owner of the matching row (`None` = no row).
    fn find_socks_owner(&self, spec: &JsObject) -> Option<Option<String>>;
    /// `ensureSocks(spec, { ownerUserId, label })` + flag update + `bind` +
    /// `bindVmProxy` → `(proxy_id, created)`; `Err((code, message))`.
    fn attach_socks(
        &self,
        vm_id: &str,
        spec: &JsObject,
        owner: Option<&str>,
    ) -> Result<(String, bool), (String, String)>;
    /// `bind(ensureLocal().id, vm)` + `bindVmProxy`.
    fn attach_local(&self, vm_id: &str) -> Result<String, (String, String)>;
    /// `bind(proxyIdOverride, vm)` + `bindVmProxy`.
    fn attach_override(&self, vm_id: &str, proxy_id: &str) -> Result<String, (String, String)>;
    /// `allocateForVm(vm, { ownerUserId, role, allowPlatformFallback })` + `bindVmProxy`.
    fn attach_allocate(&self, vm_id: &str, owner: Option<&str>)
    -> Result<String, (String, String)>;
    /// `unbindVm(vm)` + `bindVmProxy(null)`.
    fn detach(&self, vm_id: &str);
    /// Rollback of a failed create: unbind, remove a row this commit created.
    fn rollback_create(&self, vm_id: &str, created_proxy: Option<&str>);
}

/// The credential writer of a package commit (SAFEFIX M3). vm2d implements it over vm2-oauth's
/// `RefreshCoordinator::import_credential_guarded` — the single writer the panel's credential
/// import uses: same-slot turn, host lock, Go's `credentials.json.lock`, so a write-back is
/// serialised with refreshes. `refuse_if_newer`: a newer credential on disk is not overwritten
/// (`Err` code `credential_newer_on_disk`, checked under those locks).
pub trait PackageCredentials: Send + Sync {
    /// Keep the gateway refresh mutex across the record read, both credential modes,
    /// final metadata writes and rollback. Offline writers have no refresh service.
    fn lock_codex(&self, _id: &str) -> Result<Option<Box<dyn Send>>, PkgError> {
        Ok(None)
    }

    fn commit_codex(&self, _id: &str, _record: &JsObject) -> Result<(), PkgError> {
        Ok(())
    }

    fn replacement_version(&self, _id: &str, record: &JsObject) -> Result<f64, PkgError> {
        Ok(next_codex_version(record))
    }

    /// The gateway holds the PG grant lock from before the first VM write
    /// through the final metadata write. Offline imports only have the file.
    fn with_codex_replacement(
        &self,
        id: &str,
        record: &JsObject,
        apply: &mut dyn FnMut(f64) -> Result<Committed, PkgError>,
    ) -> Result<Committed, PkgError> {
        let saved = apply(self.replacement_version(id, record)?)?;
        self.commit_codex(id, &saved.vm)?;
        Ok(saved)
    }

    fn write(
        &self,
        vm_id: &str,
        home: &Path,
        credential: &serde_json::Value,
        opts: &WriteOptions,
        refuse_if_newer: bool,
    ) -> Result<Option<PathBuf>, vm2_oauth::mode::CodedError>;

    /// Codex packages (`writeCodexPackageCredential`): hand the first account to the shared
    /// Codex kernel, the single writer of `codex-credentials.json` in ABI 2 shared mode
    /// (`upsertSharedCodexAccount` + `CredentialPut`). `Ok(true)`: the kernel committed it and
    /// the commit must not write the file. `Ok(false)`: no shared kernel serves the slot
    /// (per-slot mode, kernel unavailable), so the commit writes the file itself. Default: no
    /// shared kernel.
    fn write_codex(
        &self,
        _vm_id: &str,
        _vm: &JsObject,
        _account: &JsObject,
    ) -> Result<bool, PkgError> {
        Ok(false)
    }
}

/// [`PackageCredentials`] without the coordinator's locks: unit tests and offline tools only
/// (vm2d always passes the coordinator). Applies the same newer-on-disk refusal.
pub struct UnlockedPackageCredentials;

impl PackageCredentials for UnlockedPackageCredentials {
    fn write(
        &self,
        _vm_id: &str,
        home: &Path,
        credential: &serde_json::Value,
        opts: &WriteOptions,
        refuse_if_newer: bool,
    ) -> Result<Option<PathBuf>, vm2_oauth::mode::CodedError> {
        if refuse_if_newer
            && vm2_oauth::credfile::read_worker_credential_file(home)
                .is_some_and(|d| vm2_oauth::credfile::credential_newer_on_disk(&d, credential))
        {
            return Err(vm2_oauth::mode::CodedError::new(
                vm2_oauth::refresh::CREDENTIAL_NEWER_ON_DISK,
                "the slot's credential on disk is newer than the one being written (refreshed since); not overwritten",
            ));
        }
        write_worker_credential_file(home, credential, opts)
    }
}

/// SAFEFIX M3: the 409 of a same-account write-back whose package is older than the slot's
/// credential (Node overwrites it; the old refresh token may already be rotated → the next
/// refresh fails with `refresh_token_reused` and the account is lost).
fn newer_on_disk_error(why: &str) -> PkgError {
    PkgError {
        status: 409,
        ..fail(
            vm2_oauth::refresh::CREDENTIAL_NEWER_ON_DISK,
            &format!("槽里的凭据比包里的新（{why}），没有覆盖；请先导出最新的包再写回"),
        )
    }
}

/// Identity steps of a commit (S2 identity package).
pub trait PackageIdentity: Send + Sync {
    /// `assignComputerFingerprint(...)` for a new slot without imported identity;
    /// `computer_os` = the concrete system the package names (`None` = older package);
    /// `source` = `{computer_source, computer_spec_snapshot}` of a package's pinned spec.
    #[allow(clippy::too_many_arguments)]
    fn computer_pack(
        &self,
        id: &str,
        kernel: &str,
        timezone: &JsValue,
        locale: &JsValue,
        runtime: &str,
        computer_os: Option<&str>,
        source: Option<&JsObject>,
    ) -> Result<JsObject, PkgError>;
    /// The `/specs` store a package's `computer_spec` is pinned into (`None`: not on this host).
    fn computer_specs(&self) -> Option<crate::identity::custom_spec::ComputerSpecStore> {
        None
    }
    /// `resolveMachineSpec({ config: normalizeVmConfig(), runtime })`.
    fn machine_spec(&self, runtime: &str) -> JsObject;
    /// `restoreSlotMachineProfile(imported, hints, { fallbackSeed })` (`None` = invalid).
    fn restore_machine_profile(
        &self,
        imported: &JsObject,
        account_uuid: Option<&str>,
        email: Option<&str>,
        timezone_hint: Option<&str>,
        fallback_seed: &str,
    ) -> Option<JsObject>;
    /// `projectProfileToVmFingerprint(profile, fingerprint)`.
    fn project_profile(&self, profile: &JsObject, fingerprint: &JsObject) -> JsObject;
    /// `ensureVmSlotMachineProfile` hook for `persistOauthToVm` / `writeCredential`.
    fn ensure_profile(&self, vm: &mut JsObject, account_uuid: Option<&str>, email: Option<&str>);
    /// `slotSupportsMachineProfileKernel(projectRoot, vm, { homeDir })`.
    fn kernel_supports_profile(&self, vm: &JsObject) -> bool;
    /// `syncSlotClaudeProfileJson(home, vm, { wipeAccountState })`.
    fn sync_claude_profile(&self, vm: &JsObject, wipe_account_state: bool);
    /// `seedFreshCliHome(projectRoot, vm)` for a new slot.
    fn seed_fresh_home(&self, vm: &JsObject);
    /// `slotRegistry.ensureSlot(...)` → `(slot_code, slot_seq)`.
    fn ensure_slot(&self, id: &str, display_name: Option<&str>) -> Option<(String, f64)>;
    /// `slotRegistry.ensureSlot({ rawId, provider, displayName })` → `(slot_code, slot_seq)`.
    fn ensure_slot_for_provider(
        &self,
        id: &str,
        _provider: &str,
        display_name: Option<&str>,
    ) -> Option<(String, f64)> {
        self.ensure_slot(id, display_name)
    }
    /// `lifecycleTracker.recordEvent` / `onCredentialLoaded` (Node object shapes).
    fn lifecycle(&self, event: JsObject);
}

/// Removes the pinned copy an import made unless the commit succeeded.
struct PinDrop {
    store: Option<crate::identity::custom_spec::ComputerSpecStore>,
    id: String,
}

impl Drop for PinDrop {
    fn drop(&mut self) {
        if let Some(s) = &self.store {
            s.unpin_slot(&self.id);
        }
    }
}

/// Commit options (`commitVmPackage`'s arguments the routes pass).
#[derive(Clone, Debug, Default)]
pub struct CommitOpts {
    /// `owner.role === 'user'` (tenant import): seed policy dropped, owner pinned.
    pub tenant_owner: Option<String>,
    /// Admin `user_id` / `owner_user_id` override.
    pub owner_override: Option<String>,
    pub proxy_id_override: Option<String>,
    pub auto_allocate_proxy: bool,
    pub telemetry_default_enabled: bool,
    pub integration_token_id: Option<String>,
    /// Ids used by deleted slots' usage rows etc. (`occupied`).
    pub occupied: Vec<String>,
    pub actor: String,
    pub load_source: String,
    /// Explicitly bypass cross-slot duplicate `refresh_token` conflict refusal (default `false`).
    pub allow_duplicate_refresh: bool,
}

/// The commit result (`{ ok, status, vm, renamed_from, fingerprint_preserved, proxy_created }`).
#[derive(Clone, Debug, PartialEq)]
pub struct Committed {
    pub status: u16,
    pub vm: JsObject,
    pub renamed_from: Option<String>,
    pub fingerprint_preserved: bool,
    pub proxy_created: bool,
}

/// `commitVmPackage(...)` for Claude packages. `target_id` = write-back
/// (`mode: 'update'`), `None` = create. Runs under the caller's slot lock.
pub struct PackageCommit<'a> {
    pub project_root: &'a str,
    pub store: &'a crate::vm_file::VmStore,
    pub exit: &'a dyn PackageExit,
    pub identity: &'a dyn PackageIdentity,
    /// The credential writer (SAFEFIX M3: the refresh coordinator in vm2d).
    pub credentials: &'a dyn PackageCredentials,
    pub now_ms: i64,
}

pub fn next_codex_version(record: &JsObject) -> f64 {
    match record.get("codex").and_then(|c| c.get("_token_version")) {
        Some(JsValue::Number(n)) if n.is_finite() && *n >= 0.0 => n + 1.0,
        _ => 1.0,
    }
}

/// Retain slot settings but never carry account data across a package replacement.
pub fn replace_codex_account(record: &mut JsObject, first: &JsObject) {
    replace_codex_account_at(record, first, next_codex_version(record));
}

pub fn replace_codex_account_at(record: &mut JsObject, first: &JsObject, version: f64) {
    let mut codex = plain(record.get("codex")).cloned().unwrap_or_default();
    codex.set("_token_version", version);
    for key in [
        "extra",
        "usage",
        "credits",
        "reset_credits",
        "window_history",
        "refresh_error",
        "refresh_error_at",
        "expires_at",
        "plan_type",
        "organization_id",
        "workspace_id",
    ] {
        codex.remove(key);
    }
    for key in [
        "codex_extra",
        "codex_usage",
        "codex_credits",
        "reset_credits",
        "refresh_error",
        "refresh_error_at",
        "email",
        "plan_type",
        "chatgpt_plan_type",
        "workspace_id",
        "organization_id",
        "temp_unschedulable_until",
        "temp_unschedulable_reason",
    ] {
        record.remove(key);
    }
    for key in [
        "email",
        "chatgpt_account_id",
        "chatgpt_plan_type",
        "chatgpt_subscription_active_until",
    ] {
        codex.remove(key);
        if let Some(value) = first.get(key).filter(|v| v.truthy()) {
            codex.set(key, value.clone());
        }
    }
    if let Some(email) = codex.get("email") {
        record.set("email", email.clone());
    }
    codex.set("has_access", truthy(first.get("access_token")));
    codex.set("has_refresh", truthy(first.get("refresh_token")));
    let exp = crate::engine::js_number(first.get("expires_at"));
    if exp.is_finite() && exp > 0.0 {
        codex.set("expires_at", exp);
    }
    codex.set("source", "vm_package_import");
    record.set("codex", codex);
}

impl PackageCommit<'_> {
    fn vms_dir(&self) -> PathBuf {
        Path::new(self.project_root).join("vms")
    }

    /// `nextFreePackageVmId(projectRoot, extra)`.
    fn next_free_id(&self, extra: &[String]) -> String {
        let mut seen: Vec<JsValue> = crate::vm_file::scan_vm_records(&self.store.vms_dir())
            .0
            .into_iter()
            .map(|(_, v)| JsValue::Object(v))
            .collect();
        for e in extra {
            seen.push(JsValue::Object(JsObject::new().with("id", e.as_str())));
        }
        let mut n = crate::owner::next_numeric_index(seen.iter());
        loop {
            let id = format!("vm-{}", crate::owner::pad_vm(n as f64));
            if crate::vm_file::is_valid_vm_id(&id) && !self.store.exists(&id) {
                return id;
            }
            n += 1;
        }
    }

    pub fn commit(
        &self,
        spec: &PackageSpec,
        target_id: Option<&str>,
        opts: &CommitOpts,
        reserve: &dyn Fn(&str) -> bool,
    ) -> Result<Committed, PkgError> {
        let create = target_id.is_none();
        let mut spec = spec.clone();
        if opts.tenant_owner.is_some() {
            spec.vm.set("seed_policy", JsValue::Null);
        }
        let now_iso = iso_from_ms(self.now_ms);
        let stateless = spec.stateless || spec.id.is_none();
        if create
            && stateless
            && is_auto_slot_display_name(
                &spec
                    .vm
                    .get("name")
                    .map(JsValue::to_js_string)
                    .unwrap_or_default(),
                spec.id.as_deref().unwrap_or(""),
                None,
            )
        {
            spec.vm.set("name", "");
        }
        let explicit_name = !js_trim(
            &spec
                .vm
                .get("name")
                .map(JsValue::to_js_string)
                .unwrap_or_default(),
        )
        .is_empty();
        let mut renamed_from = None;
        let id = match target_id {
            Some(t) => {
                if !crate::vm_file::is_valid_vm_id(t) {
                    return Err(fail("invalid_id", "vm.id 无效"));
                }
                t.to_string()
            }
            None if stateless => {
                let mut extra = opts.occupied.clone();
                let mut got = None;
                for _ in 0..1024 {
                    let c = self.next_free_id(&extra);
                    if reserve(&c) {
                        got = Some(c);
                        break;
                    }
                    extra.push(c);
                }
                got.ok_or_else(|| PkgError {
                    status: 409,
                    ..fail("vm_id_busy", "无法分配新的顺序 VM ID")
                })?
            }
            None => {
                let want = spec.id.clone().unwrap_or_default();
                if !crate::vm_file::is_valid_vm_id(&want) {
                    return Err(fail("invalid_id", "vm.id 无效"));
                }
                if !self.store.exists(&want) && reserve(&want) {
                    want
                } else {
                    renamed_from = Some(want.clone());
                    let mut extra = opts.occupied.clone();
                    extra.push(want.clone());
                    let mut got = None;
                    for _ in 0..1024 {
                        let c = self.next_free_id(&extra);
                        if reserve(&c) {
                            got = Some(c);
                            break;
                        }
                        extra.push(c);
                    }
                    let c = got.ok_or_else(|| PkgError {
                        status: 409,
                        ..fail("vm_id_busy", "无法分配新的顺序 VM ID")
                    })?;
                    // `slotLabel`: the old label is replaced by the new id's label.
                    let label = |x: &str| {
                        crate::owner::parse_vm_index(x)
                            .map(crate::owner::pad_vm)
                            .unwrap_or_else(|| x.to_string())
                    };
                    let name = spec
                        .vm
                        .get("name")
                        .map(JsValue::to_js_string)
                        .unwrap_or_default();
                    if name.is_empty() || name == label(&want) || name == want {
                        spec.vm.set("name", label(&c));
                    }
                    c
                }
            }
        };
        let slot_dir = self.vms_dir().join(&id);
        let fp_dir = slot_dir.join("kvm").join("fingerprint");
        let home = slot_dir.join("cli-home");
        if !create && !self.store.exists(&id) {
            return Err(PkgError {
                status: 404,
                ..fail("vm_not_found", "VM not found")
            });
        }
        let env = spec.environment.clone().unwrap_or_default();
        let pkg_is_codex = spec.vm.get("platform").and_then(JsValue::as_str) == Some("openai");
        let _codex_guard = if pkg_is_codex && spec.credential.is_some() {
            self.credentials.lock_codex(&id)?
        } else {
            None
        };
        // Under the slot lock: a sign-in that was finishing while this import waited counts too.
        if !create
            && let Ok(Some(target)) = self.store.read(&id)
            && crate::siwc::holds_credential(&slot_dir, &target)
        {
            return Err(PkgError {
                status: 409,
                ..fail(
                    "siwc_credential_present",
                    "该槽已用 SIWC 上号，请先清除凭证",
                )
            });
        }
        let pkg_provider = if pkg_is_codex { "openai" } else { "anthropic" };
        let create_runtime = or(&[spec.vm.get("runtime_type"), env.get("runtime_type")])
            .filter(|v| v.truthy())
            .map(JsValue::to_js_string)
            .unwrap_or_else(|| {
                if pkg_is_codex {
                    "host".into()
                } else {
                    "docker".into()
                }
            });
        let host_codex_create = pkg_is_codex && create_runtime == "host";
        let imported_identity = spec.environment.is_some()
            && (env.contains_key("computer_files")
                || env.contains_key("fingerprint")
                || env.contains_key("machine_profile"));
        let effective_owner = opts
            .tenant_owner
            .clone()
            .or_else(|| opts.owner_override.clone());
        // A new slot whose computer this import builds (no identity in the package).
        let fresh_identity = create && !imported_identity && !host_codex_create;
        // The computer system that computer is built as, before it and its profile exist (as a
        // create does): the package's `target_computer_os`, else its `computer_os`, `auto`
        // resolved by the slot's 3-OS draw; the record then carries both, like a create. Older
        // packages name none and keep a Linux computer; an imported identity keeps its own.
        let packaged = spec
            .computer_source
            .clone()
            .filter(|_| create && !pkg_is_codex && !host_codex_create);
        let pkg_computer_os: Option<&'static str> = if fresh_identity && !pkg_is_codex {
            let named = |k: &str| {
                crate::machine_spec::coerce_legacy_computer_os(
                    spec.vm.get(k).and_then(JsValue::as_str),
                )
            };
            let target = if packaged.is_some() {
                Some("linux")
            } else {
                named("target_computer_os").or_else(|| named("computer_os"))
            };
            if let Some(t) = target {
                spec.vm.set("target_computer_os", t);
            }
            target
        } else {
            None
        };
        let mut status = "stopped".to_string();
        let mut fingerprint_preserved = false;
        let mut prev_raw: Option<String> = None;
        let mut vm: JsObject;
        let mut created_files = false;
        // Cross-slot duplicate refresh_token guard (before pinning specs or creating files):
        // refuse importing a Claude OAuth refresh_token already held on disk by another live slot
        // (including running slots temporarily marked `unschedulable`) unless explicitly opted in.
        if !pkg_is_codex && !opts.allow_duplicate_refresh {
            if let Some(pkg_rt) = spec
                .credential
                .as_ref()
                .and_then(|c| plain(c.get("oauth")))
                .and_then(|o| o.get("refresh_token").or_else(|| o.get("refreshToken")))
                .map(JsValue::to_js_string)
            {
                if let Some(conflict_slot_id) =
                    detect_cross_slot_duplicate_refresh_token(&self.store.vms_dir(), &id, &pkg_rt)
                {
                    return Err(PkgError {
                        status: 409,
                        code: "duplicate_refresh_token_conflict".into(),
                        message: format!(
                            "该 refresh_token 已在活跃槽位 {conflict_slot_id} 中使用，已拒绝双写导入以避免单次轮换令牌并发刷新吊销"
                        ),
                    });
                }
            }
        }
        // The packaged source is pinned for the new slot before its computer is built from it;
        // a failure later on removes the copy again.
        let mut pinned: Option<(crate::identity::custom_spec::ComputerSpecStore, JsValue)> = None;
        if let Some(p) = &packaged {
            let store = self.identity.computer_specs().ok_or_else(|| PkgError {
                status: 503,
                ..fail(
                    "computer_source_unavailable",
                    "本机未启用自定义规格 / 共享真机数据库",
                )
            })?;
            let snap = store
                .pin_for_slot(&id, p.source, &p.doc, p.os, &now_iso)
                .map_err(|e| PkgError {
                    status: e.status,
                    code: e.code.into(),
                    message: e.message,
                })?;
            pinned = Some((store, from_serde(&snap)));
        }
        // The package's own theme, else the spec preset's (never the `dark` fallback over it).
        let packaged_theme: Option<String> = packaged.as_ref().and_then(|p| {
            spec.vm
                .get("seed_policy")
                .and_then(|sp| sp.get("theme"))
                .and_then(JsValue::as_str)
                .map(str::to_string)
                .or_else(|| {
                    p.doc
                        .get("preset")
                        .and_then(|pr| pr.get("theme"))
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string)
                })
        });
        let mut source_probe: Option<JsObject> = None;
        if let (Some(p), Some((_, snap))) = (&packaged, &pinned) {
            let mut probe = JsObject::new()
                .with("computer_source", p.source.as_str())
                .with("computer_spec_snapshot", snap.clone());
            if let Some(t) = &packaged_theme {
                probe.set("seed_policy", JsObject::new().with("theme", t.as_str()));
            }
            source_probe = Some(probe);
        }
        // Any return before the commit succeeds drops the pinned copy again.
        let mut pin_guard = PinDrop {
            store: pinned
                .as_ref()
                .map(|(s, _)| crate::identity::custom_spec::ComputerSpecStore::new(s.root())),
            id: id.clone(),
        };
        if create {
            let generated = if imported_identity || host_codex_create {
                None
            } else {
                let k = or(&[spec.vm.get("kernel")])
                    .filter(|v| v.truthy())
                    .map(JsValue::to_js_string)
                    .unwrap_or_else(|| DEFAULT_KERNEL.into());
                match self.identity.computer_pack(
                    &id,
                    &k,
                    spec.vm.get("timezone").unwrap_or(&JsValue::Null),
                    spec.vm.get("locale").unwrap_or(&JsValue::Null),
                    &create_runtime,
                    pkg_computer_os,
                    source_probe.as_ref(),
                ) {
                    Ok(g) => Some(g),
                    Err(e) => return Err(e),
                }
            };
            created_files = generated.is_some();
            let machine = if host_codex_create {
                None
            } else {
                let mut m = self.identity.machine_spec(&create_runtime);
                if let Some(ov) = plain(env.get("machine")) {
                    m.assign(ov);
                }
                Some(m)
            };
            let imported_fp = plain(env.get("fingerprint")).cloned();
            vm = JsObject::new();
            vm.set("id", id.as_str());
            vm.set(
                "name",
                or(&[spec.vm.get("name"), Some(&JsValue::from(id.as_str()))])
                    .cloned()
                    .unwrap_or(JsValue::Null),
            );
            vm.set("status", "stopped");
            vm.set(
                "kernel",
                if host_codex_create {
                    or(&[spec.vm.get("kernel")])
                        .filter(|v| v.truthy())
                        .cloned()
                        .unwrap_or(JsValue::Null)
                } else {
                    or(&[spec.vm.get("kernel")])
                        .filter(|v| v.truthy())
                        .cloned()
                        .unwrap_or_else(|| JsValue::from(DEFAULT_KERNEL))
                },
            );
            let tz = generated
                .as_ref()
                .and_then(|g| g.get("timezone").filter(|v| !v.is_null()).cloned())
                .or_else(|| spec.vm.get("timezone").filter(|v| !v.is_null()).cloned())
                .or_else(|| {
                    imported_fp
                        .as_ref()
                        .and_then(|f| f.get("timezone").filter(|v| !v.is_null()).cloned())
                })
                .or_else(|| {
                    env.get("machine_profile")
                        .and_then(|m| m.get("timezone"))
                        .filter(|v| !v.is_null())
                        .cloned()
                })
                .unwrap_or(JsValue::Null);
            vm.set("timezone", tz);
            vm.set(
                "timezone_source",
                if truthy(spec.vm.get("timezone")) {
                    "manual"
                } else {
                    "auto"
                },
            );
            vm.set(
                "locale",
                or(&[
                    generated.as_ref().and_then(|g| g.get("locale")),
                    spec.vm.get("locale"),
                    imported_fp.as_ref().and_then(|f| f.get("locale")),
                    env.get("machine_profile").and_then(|m| m.get("locale")),
                    Some(&JsValue::from("en_US.UTF-8")),
                ])
                .cloned()
                .unwrap_or(JsValue::Null),
            );
            vm.set("region", JsValue::Null);
            vm.set("note", "");
            vm.set("proxy", JsValue::Null);
            let mut policy = JsObject::new();
            policy.set("maxConcurrency", 0.0);
            policy.set("concurrencyOverride", false);
            policy.set("maxRpm", 0.0);
            policy.set("rpmOverride", false);
            policy.set("weight", 10.0);
            policy.set("inflight", 0.0);
            vm.set("policy", policy);
            if let Some(g) = &generated {
                vm.set(
                    "fingerprint",
                    crate::lifecycle::remove::apply_generated_fingerprint(&JsObject::new(), g),
                );
            }
            if let Some(f) = &imported_fp {
                vm.set("fingerprint", f.clone());
            }
            vm.set("stats", JsObject::new());
            vm.set("created_at", now_iso.as_str());
            vm.set("updated_at", now_iso.as_str());
            vm.set("schedulable", false);
            vm.set("schedule_disabled_reason", "no_credential");
            let mut u = JsObject::new();
            u.set("reason", "no_credential");
            u.set("detail", JsValue::Null);
            u.set("at", now_iso.as_str());
            vm.set("unschedulable", u);
            vm.set("proxy_cli_enabled", false);
            vm.set("proxy_required", false);
            vm.set(
                "seed_policy",
                crate::lifecycle::create::standard_seed_policy(opts.telemetry_default_enabled),
            );
            vm.set(
                "runtime",
                JsObject::new().with("type", create_runtime.as_str()),
            );
            if let Some(m) = machine {
                vm.set("machine", m);
            }
            if !pkg_is_codex {
                vm.set("machine_profile_mode", "linux");
                vm.set(
                    "machine_profile_opt_in",
                    env.contains_key("machine_profile") || !imported_identity,
                );
            }
            vm.set(
                "owner_user_id",
                effective_owner
                    .clone()
                    .map(JsValue::from)
                    .unwrap_or(JsValue::Null),
            );
            vm.set(
                "origin",
                if opts.tenant_owner.is_some() {
                    "user_created"
                } else {
                    "platform"
                },
            );
            if let Some(t) = &opts.integration_token_id {
                vm.set("integration_token_id", t.as_str());
            }
            if let Some(mp) = plain(env.get("machine_profile")) {
                let hints = account_hints(&spec, &vm);
                let Some(restored) = self.identity.restore_machine_profile(
                    mp,
                    hints.0.as_deref(),
                    hints.1.as_deref(),
                    hints.2.as_deref(),
                    &id,
                ) else {
                    return Err(fail("invalid_environment", "machine_profile 无效"));
                };
                sync_reseed_nonce(&mut vm, &restored, false);
                let fp = plain(vm.get("fingerprint")).cloned().unwrap_or_default();
                vm.set("fingerprint", self.identity.project_profile(&restored, &fp));
                vm.set("machine_profile", restored);
                fingerprint_preserved = true;
            }
            if generated.is_some() {
                if let Some(g) = env.get("guest_machine_id") {
                    if let Some(JsValue::Object(fp)) = vm.get_mut("fingerprint") {
                        fp.set("guest_machine_id", g.clone());
                    }
                }
            }
            if imported_fp.is_some()
                || env.contains_key("machine")
                || env.contains_key("guest_machine_id")
            {
                fingerprint_preserved = true;
            }
        } else {
            let raw = fs::read_to_string(self.store.record_path(&id))
                .map_err(|e| fail("vm_read_failed", &e.to_string()))?;
            vm = match jsjson::parse(&raw) {
                Ok(JsValue::Object(o)) => o,
                _ => return Err(fail("vm_read_failed", "vm.json")),
            };
            prev_raw = Some(raw);
            if vm.get("node_id").is_some_and(JsValue::truthy) {
                return Err(PkgError {
                    status: 409,
                    ..fail("remote_unsupported", "集群节点上的虚拟机不能用包写回")
                });
            }
            if crate::kind::is_codex_vm(&JsValue::Object(vm.clone())) != pkg_is_codex {
                return Err(PkgError {
                    status: 409,
                    ..fail("credential_kind_mismatch", "不能把包写到不同平台的槽")
                });
            }
            status = vm
                .get("status")
                .filter(|v| v.truthy())
                .map(JsValue::to_js_string)
                .unwrap_or_else(|| "stopped".into());
        }
        // Proxy checks (before any disk change of a write-back).
        if let Some(o) = &opts.proxy_id_override {
            if !self.exit.exists(o) {
                return Err(PkgError {
                    status: 404,
                    ..fail("proxy_not_found", "指定的代理不存在")
                });
            }
        }
        let disk_cred = if create {
            None
        } else {
            vm2_oauth::credfile::read_worker_credential_file(&home)
                .and_then(|v| from_serde(&v).as_object().cloned())
        };
        let swapped = !create && is_account_swap(&vm, &spec, disk_cred.as_ref());
        // SAFEFIX M3: a same-account write-back never puts an older grant over the slot's
        // credential (checked again under the coordinator's locks when the file is written).
        if !swapped {
            if let (Some(disk), Some(oauth)) = (
                disk_cred.as_ref(),
                spec.credential.as_ref().and_then(|c| plain(c.get("oauth"))),
            ) {
                let disk_v = to_serde(&JsValue::Object(disk.clone()));
                let oauth_v = to_serde(&JsValue::Object(oauth.clone()));
                if vm2_oauth::credfile::credential_newer_on_disk(&disk_v, &oauth_v) {
                    return Err(newer_on_disk_error("过期时间更晚"));
                }
                let refreshed = vm
                    .get("claude")
                    .and_then(|c| c.get("refreshed_at"))
                    .and_then(JsValue::as_str)
                    .and_then(vm2_oauth::js::date_parse);
                let disk_rt = disk
                    .get("refresh_token")
                    .map(JsValue::to_js_string)
                    .unwrap_or_default();
                let pkg_rt = oauth
                    .get("refresh_token")
                    .map(JsValue::to_js_string)
                    .unwrap_or_default();
                let disk_rt_t = disk_rt.trim();
                let pkg_rt_t = pkg_rt.trim();
                if let (Some(r), Some(e)) = (refreshed, spec.exported_at_ms) {
                    if r > e && !disk_rt_t.is_empty() && disk_rt_t != pkg_rt_t {
                        return Err(newer_on_disk_error("导出之后刷新过"));
                    }
                }
                if !disk_rt_t.is_empty() && !pkg_rt_t.is_empty() && disk_rt_t != pkg_rt_t {
                    let disk_exp = vm2_oauth::credfile::expires_at_to_ms(
                        disk_v.get("expires_at").or_else(|| disk_v.get("expiresAt")),
                    );
                    let pkg_exp = vm2_oauth::credfile::expires_at_to_ms(
                        oauth_v
                            .get("expires_at")
                            .or_else(|| oauth_v.get("expiresAt")),
                    );
                    if pkg_exp <= 0.0 && disk_exp > self.now_ms as f64 {
                        return Err(newer_on_disk_error("未带过期时间且盘上存在未过期轮换令牌"));
                    }
                }
            }
        }
        if swapped {
            if let Some(JsValue::Object(c)) = vm.get_mut("claude") {
                for k in STALE_IDENTITY_KEYS {
                    c.remove(k);
                }
            } else {
                vm.set("claude", JsObject::new());
            }
            for k in [
                "email",
                "account_uuid",
                "org_uuid",
                "subscription_expires_at",
            ] {
                vm.remove(k);
            }
        }
        if !create && spec.environment.is_some() {
            if let Some(f) = env.get("fingerprint") {
                vm.set("fingerprint", clone_safe(f, 0).unwrap_or(JsValue::Null));
                fingerprint_preserved = true;
            }
            if let Some(m) = plain(env.get("machine")) {
                let mut cur = plain(vm.get("machine")).cloned().unwrap_or_default();
                cur.assign(m);
                vm.set("machine", cur);
                fingerprint_preserved = true;
            }
            if let Some(mp) = plain(env.get("machine_profile")) {
                let hints = account_hints(&spec, &vm);
                let Some(restored) = self.identity.restore_machine_profile(
                    mp,
                    hints.0.as_deref(),
                    hints.1.as_deref(),
                    hints.2.as_deref(),
                    &id,
                ) else {
                    return Err(fail("invalid_environment", "machine_profile 无效"));
                };
                sync_reseed_nonce(&mut vm, &restored, true);
                vm.set("machine_profile_opt_in", true);
                let fp = plain(vm.get("fingerprint")).cloned().unwrap_or_default();
                vm.set("fingerprint", self.identity.project_profile(&restored, &fp));
                vm.set("machine_profile", restored);
                fingerprint_preserved = true;
            }
        }
        apply_traits(&mut vm, &spec, &now_iso);
        apply_account_meta(&mut vm, &spec);
        // The new slot names its source like a create does.
        if let (Some(p), Some((_, snap))) = (&packaged, &pinned) {
            vm.set("computer_source", p.source.as_str());
            match p.source {
                crate::identity::custom_spec::ComputerSource::CustomSpec => vm.set(
                    "computer_spec_id",
                    p.doc
                        .get("id")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or(""),
                ),
                _ => vm.set("computer_db_id", crate::identity::custom_spec::SHARED_DB_ID),
            }
            vm.set("computer_spec_snapshot", snap.clone());
        }
        // A new computer built as a chosen system gets its profile now, like a create: the
        // first boot already sees that system (older packages name none: unchanged).
        if fresh_identity
            && !vm.contains_key("machine_profile")
            && !crate::identity::profile::record_computer_os_family(&vm).is_empty()
        {
            let hints = account_hints(&spec, &vm);
            self.identity
                .ensure_profile(&mut vm, hints.0.as_deref(), hints.1.as_deref());
        }
        if create && opts.telemetry_default_enabled {
            vm.set(
                "seed_policy",
                crate::lifecycle::create::standard_seed_policy(true),
            );
        }
        if let Some(t) = &packaged_theme {
            // Persisted: a reset rebuilds with the theme the computer was built with.
            if let Some(JsValue::Object(sp)) = vm.get_mut("seed_policy") {
                sp.set("theme", t.as_str());
            }
        }
        if create {
            apply_schedule(&mut vm, &spec, false, self.now_ms);
        }
        // From here on, failures roll back.
        let mut snapshots: Vec<(PathBuf, Option<Vec<u8>>)> = Vec::new();
        if !create {
            for p in [
                slot_dir.join("machine-id"),
                home.join(".claude.json"),
                home.join(".claude").join(".claude.json"),
                home.join(".claude").join("credentials.json"),
            ] {
                snapshots.push((p.clone(), fs::read(&p).ok()));
            }
        }
        let mut fp_backup: Option<PathBuf> = None;
        let mut created_proxy: Option<String> = None;
        // The exit this import itself left on the record (SLOTRISK: the rollback puts the previous
        // exit back only over this one, never over an exit another writer bound meanwhile).
        let mut own_exit: Option<JsValue> = None;
        let mut apply = |codex_version: Option<f64>| -> Result<Committed, PkgError> {
            self.store
                .write(&id, &vm)
                .map_err(|e| fail("vm_write_failed", &e.to_string()))?;
            created_files = true;
            if let Some(files) = env.get("computer_files") {
                if create {
                    if restore_computer_files(&fp_dir, files)? > 0 {
                        fingerprint_preserved = true;
                    }
                } else {
                    let (n, b) = replace_computer_files(&fp_dir, files)?;
                    fp_backup = b;
                    if n > 0 {
                        fingerprint_preserved = true;
                    }
                }
            }
            let gmid = or(&[
                env.get("guest_machine_id"),
                vm.get("fingerprint")
                    .and_then(|f| f.get("guest_machine_id")),
                vm.get("machine_profile")
                    .and_then(|m| m.get("guest_machine_id")),
            ])
            .filter(|v| v.truthy())
            .map(JsValue::to_js_string);
            if create || env.contains_key("guest_machine_id") {
                if let Some(g) = gmid {
                    let p = crate::naming::guest_machine_id_path(self.project_root, &id);
                    if crate::protocols::write_guest_machine_id(&p, &g).is_ok() {
                        let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o644));
                    }
                }
            }
            if create {
                if host_codex_create {
                    let _ = fs::create_dir_all(slot_dir.join("run"));
                } else {
                    self.identity.seed_fresh_home(&vm);
                }
            }
            if let Some(profile) = env.get("claude_profile") {
                let oauth = spec.credential.as_ref().and_then(|c| plain(c.get("oauth")));
                let prof_uuid = clean_text(
                    profile
                        .get("oauthAccount")
                        .and_then(|a| a.get("accountUuid")),
                    120,
                )
                .to_lowercase();
                let inc_uuid = clean_text(
                    or(&[
                        oauth.and_then(|o| o.get("account_uuid")),
                        spec.account.as_ref().and_then(|a| a.get("account_uuid")),
                    ]),
                    120,
                )
                .to_lowercase();
                let allow = !swapped
                    && !oauth.is_some_and(api_key_cred)
                    && (oauth.is_none()
                        || (!inc_uuid.is_empty()
                            && (prof_uuid.is_empty() || prof_uuid == inc_uuid)));
                seed_claude_profile(&home, profile, swapped, false, allow, self.store);
            }
            // attachProxy
            let attached: (Option<String>, bool) = if let Some(o) = &opts.proxy_id_override {
                (
                    Some(
                        self.exit
                            .attach_override(&id, o)
                            .map_err(|(c, m)| PkgError {
                                status: if c == "proxy_not_found" { 404 } else { 400 },
                                ..fail(&c, &m)
                            })?,
                    ),
                    false,
                )
            } else if opts.auto_allocate_proxy {
                (
                    Some(
                        self.exit
                            .attach_allocate(&id, effective_owner.as_deref())
                            .map_err(|(c, m)| PkgError {
                                status: 409,
                                ..fail(&c, &m)
                            })?,
                    ),
                    false,
                )
            } else {
                match &spec.proxy {
                    None => {
                        self.exit.detach(&id);
                        (None, false)
                    }
                    Some(p) if p.get("kind").and_then(JsValue::as_str) == Some("local") => (
                        Some(self.exit.attach_local(&id).map_err(|(c, m)| fail(&c, &m))?),
                        false,
                    ),
                    Some(p) => {
                        let (pid, created) = self
                            .exit
                            .attach_socks(
                                &id,
                                p,
                                effective_owner.as_deref().or(vm
                                    .get("owner_user_id")
                                    .filter(|v| v.truthy())
                                    .and_then(JsValue::as_str)),
                            )
                            .map_err(|(c, m)| PkgError {
                                status: if c == "proxy_not_found" {
                                    404
                                } else if c == "no_available_proxy" {
                                    409
                                } else {
                                    400
                                },
                                ..fail(&c, &m)
                            })?;
                        (Some(pid), created)
                    }
                }
            };
            if attached.1 {
                created_proxy = attached.0.clone();
            }
            let mut saved = self
                .store
                .read(&id)
                .ok()
                .flatten()
                .unwrap_or_else(|| vm.clone());
            own_exit = Some(saved.get("proxy").cloned().unwrap_or(JsValue::Null));
            // writeCredential
            if let Some(cred) = &spec.credential {
                if cred.get("platform").and_then(JsValue::as_str) == Some("openai") {
                    let version = codex_version
                        .ok_or_else(|| fail("invalid_credential", "Codex 槽位与凭据不匹配"))?;
                    self.write_codex_credential(&id, &mut saved, cred, version)?;
                } else {
                    self.write_credential(
                        &id,
                        &home,
                        &mut saved,
                        cred,
                        swapped,
                        env.get("claude_profile"),
                    )?;
                }
                saved = self.store.read(&id).ok().flatten().unwrap_or(saved);
            }
            // finishControl
            apply_traits(&mut saved, &spec, &now_iso);
            apply_account_meta(&mut saved, &spec);
            if opts.telemetry_default_enabled {
                saved.set(
                    "seed_policy",
                    crate::lifecycle::create::standard_seed_policy(true),
                );
            }
            let has_cred = credential_present(&spec, &saved);
            apply_schedule(&mut saved, &spec, has_cred, self.now_ms);
            saved.set("status", status.as_str());
            saved.set("updated_at", now_iso.as_str());
            self.store
                .write(&id, &saved)
                .map_err(|e| fail("vm_write_failed", &e.to_string()))?;
            if let (true, Some(t)) = (create, &opts.integration_token_id) {
                saved.set("integration_token_id", t.as_str());
            }
            let prev_pending = (!create)
                .then(|| crate::lifecycle::pending_auto_stop(&saved))
                .flatten();
            if spec.credential.is_some() && saved.contains_key("auto_stop") {
                saved.remove("auto_stop");
            }
            saved.set("updated_at", now_iso.as_str());
            self.store
                .write(&id, &saved)
                .map_err(|e| fail("vm_write_failed", &e.to_string()))?;
            let email_of = |s: &JsObject| {
                if pkg_is_codex {
                    s.get("codex")
                        .and_then(|c| c.get("email"))
                        .filter(|v| v.truthy())
                        .or_else(|| s.get("email").filter(|v| v.truthy()))
                        .cloned()
                        .unwrap_or(JsValue::Null)
                } else {
                    s.get("claude")
                        .and_then(|c| c.get("email"))
                        .filter(|v| v.truthy())
                        .or_else(|| {
                            spec.credential
                                .as_ref()
                                .and_then(|c| c.get("oauth"))
                                .and_then(|o| o.get("email"))
                                .filter(|v| v.truthy())
                        })
                        .cloned()
                        .unwrap_or(JsValue::Null)
                }
            };
            if let Some(p) = prev_pending.filter(|_| {
                !saved
                    .get("auto_stop")
                    .is_some_and(|a| a.get("state").and_then(JsValue::as_str) == Some("pending"))
            }) {
                let mut meta = JsObject::new();
                meta.set(
                    "death_reason",
                    p.get("reason").cloned().unwrap_or(JsValue::Null),
                );
                meta.set(
                    "detected_at",
                    p.get("detected_at").cloned().unwrap_or(JsValue::Null),
                );
                meta.set(
                    "previous_due_at",
                    p.get("due_at").cloned().unwrap_or(JsValue::Null),
                );
                let mut ev = JsObject::new();
                ev.set("kind", "record_event");
                ev.set("slotId", id.as_str());
                ev.set("provider", pkg_provider);
                ev.set(
                    "slotCode",
                    saved
                        .get("slot_code")
                        .filter(|v| v.truthy())
                        .cloned()
                        .unwrap_or(JsValue::Null),
                );
                ev.set("email", email_of(&saved));
                ev.set(
                    "ownerUserId",
                    saved
                        .get("owner_user_id")
                        .filter(|v| v.truthy())
                        .cloned()
                        .unwrap_or(JsValue::Null),
                );
                ev.set("eventType", "auto_close_cancelled");
                ev.set("reason", "vm_package_import");
                ev.set("detail", p.get("reason").cloned().unwrap_or(JsValue::Null));
                ev.set("actor", opts.actor.as_str());
                ev.set("meta", meta);
                ev.set(
                    "idempotencyKey",
                    format!(
                        "auto_close_cancelled:{id}:{}:vm_package_import",
                        p.get("detected_at")
                            .map(JsValue::to_js_string)
                            .unwrap_or_else(|| now_iso.clone())
                    ),
                );
                self.identity.lifecycle(ev);
            }
            let ensured = self.identity.ensure_slot_for_provider(
                &id,
                pkg_provider,
                (!(create && !explicit_name))
                    .then(|| saved.get("name").map(JsValue::to_js_string))
                    .flatten()
                    .as_deref(),
            );
            if let Some((code, seq)) = &ensured {
                // resolveMigratedVmName: the name never changes.
                if saved.get("slot_code").and_then(JsValue::as_str) != Some(code.as_str())
                    || saved.get("slot_seq").and_then(JsValue::as_f64) != Some(*seq)
                {
                    saved.set("slot_code", code.as_str());
                    saved.set("slot_seq", *seq);
                    saved.set("updated_at", now_iso.as_str());
                    self.store
                        .write(&id, &saved)
                        .map_err(|e| fail("vm_write_failed", &e.to_string()))?;
                }
            }
            if let Some(o) = spec.credential.as_ref().and_then(|c| plain(c.get("oauth"))) {
                let method = or(&[
                    o.get("mode"),
                    saved.get("claude").and_then(|c| c.get("mode")),
                ])
                .filter(|v| v.truthy())
                .map(JsValue::to_js_string)
                .unwrap_or_else(|| "oauth".into());
                let acct = or(&[
                    saved.get("claude").and_then(|c| c.get("account_uuid")),
                    o.get("account_uuid"),
                ])
                .filter(|v| v.truthy())
                .map(JsValue::to_js_string);
                let email = email_of(&saved);
                let secret = or(&[
                    o.get("api_key"),
                    o.get("refresh_token"),
                    o.get("access_token"),
                ])
                .filter(|v| v.truthy())
                .map(JsValue::to_js_string);
                let key = vm2_oauth::lifecycle::derive_credential_key(
                    "anthropic",
                    acct.as_deref(),
                    None,
                    email.as_str(),
                    secret.as_deref(),
                    Some(&method),
                )
                .unwrap_or_else(|| format!("anthropic:slot:{id}"));
                let mut ev = JsObject::new();
                ev.set("kind", "credential_loaded");
                ev.set("slotId", id.as_str());
                ev.set("provider", "anthropic");
                ev.set("credentialKey", key);
                ev.set("authMethod", method);
                ev.set(
                    "externalAccountId",
                    acct.map(JsValue::from).unwrap_or(JsValue::Null),
                );
                ev.set("email", email);
                ev.set(
                    "ownerUserId",
                    saved
                        .get("owner_user_id")
                        .filter(|v| v.truthy())
                        .cloned()
                        .unwrap_or(JsValue::Null),
                );
                ev.set("loadSource", opts.load_source.as_str());
                ev.set("actor", opts.actor.as_str());
                ev.set("state", "ok");
                ev.set(
                    "isHealthy",
                    saved.get("schedulable") != Some(&JsValue::Bool(false)),
                );
                ev.set(
                    "slotCode",
                    ensured
                        .as_ref()
                        .map(|e| JsValue::from(e.0.as_str()))
                        .unwrap_or(JsValue::Null),
                );
                self.identity.lifecycle(ev);
            }
            Ok(Committed {
                status: if create { 201 } else { 200 },
                vm: saved,
                renamed_from: renamed_from.clone(),
                fingerprint_preserved,
                proxy_created: attached.1,
            })
        };
        let result = if pkg_is_codex && spec.credential.is_some() {
            self.credentials
                .with_codex_replacement(&id, &vm, &mut |version| apply(Some(version)))
        } else {
            apply(None)
        };
        match result {
            Ok(c) => {
                pin_guard.store = None;
                if let Some(b) = fp_backup {
                    let _ = fs::remove_dir_all(b);
                }
                Ok(c)
            }
            Err(e) => {
                // rollback()
                if create {
                    self.exit.rollback_create(&id, created_proxy.as_deref());
                    if created_files {
                        let _ = fs::remove_file(self.store.record_path(&id));
                        let _ = fs::remove_dir_all(&slot_dir);
                    }
                } else {
                    if let Some(b) = fp_backup {
                        let _ = fs::remove_dir_all(&fp_dir);
                        let _ = fs::rename(&b, &fp_dir);
                    }
                    for (p, before) in snapshots {
                        match before {
                            Some(bytes) => {
                                let _ = fs::write(&p, bytes);
                            }
                            None => {
                                let _ = fs::remove_file(&p);
                            }
                        }
                    }
                    if let Some(raw) = prev_raw {
                        // Under the record lock; an exit another writer bound after this import's
                        // own attach stays (SLOTRISK).
                        let _ = self.store.restore_raw(&id, &raw, own_exit.as_ref());
                    }
                }
                Err(e)
            }
        }
    }

    fn write_codex_credential(
        &self,
        id: &str,
        record: &mut JsObject,
        cred: &JsObject,
        version: f64,
    ) -> Result<(), PkgError> {
        let accounts = match cred.get("accounts") {
            Some(JsValue::Array(items)) => items.clone(),
            _ => Vec::new(),
        };
        // ABI 2 single-writer red line: in shared mode the kernel commits the credential.
        let via_kernel = match accounts.first().and_then(JsValue::as_object) {
            Some(first) => self.credentials.write_codex(id, record, first)?,
            None => false,
        };
        if !via_kernel {
            let cred_path = self.vms_dir().join(id).join("codex-credentials.json");
            if let Some(parent) = cred_path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let mut doc = JsObject::new();
            doc.set("accounts", JsValue::Array(accounts.clone()));
            let text = format!("{}\n", jsjson::stringify_pretty(&JsValue::Object(doc)));
            crate::vm_file::write_atomic_text(&cred_path.to_string_lossy(), &text, Some(0o600))
                .map_err(|e| fail("credential_write_failed", &e.to_string()))?;
        }
        if let Some(first) = accounts.first().and_then(JsValue::as_object) {
            replace_codex_account_at(record, first, version);
            record.set("updated_at", iso_from_ms(self.now_ms));
            self.store
                .write(id, record)
                .map_err(|e| fail("vm_write_failed", &e.to_string()))?;
        }
        Ok(())
    }

    fn write_credential(
        &self,
        id: &str,
        home: &Path,
        record: &mut JsObject,
        cred: &JsObject,
        swapped: bool,
        claude_profile: Option<&JsValue>,
    ) -> Result<(), PkgError> {
        let oauth = plain(cred.get("oauth")).cloned().unwrap_or_default();
        let mut to_write = oauth.clone();
        let had_opt_in = record.get("machine_profile_opt_in") == Some(&JsValue::Bool(true));
        let acct = oauth
            .get("account_uuid")
            .filter(|v| v.truthy())
            .map(JsValue::to_js_string);
        let email = oauth
            .get("email")
            .filter(|v| v.truthy())
            .map(JsValue::to_js_string);
        let before = record.clone();
        self.identity
            .ensure_profile(record, acct.as_deref(), email.as_deref());
        let mut include = false;
        if let Some(profile) = plain(record.get("machine_profile")).cloned() {
            record.set("machine_profile_opt_in", true);
            include = self.identity.kernel_supports_profile(record);
            if include {
                to_write.set(
                    "machineProfile",
                    crate::machine_profile::to_public_slot_machine_profile(&profile),
                );
            } else {
                to_write.remove("machineProfile");
                to_write.remove("machine_profile");
            }
            if *record != before || !had_opt_in {
                record.set("updated_at", iso_from_ms(self.now_ms));
                self.store
                    .write(id, record)
                    .map_err(|e| fail("vm_write_failed", &e.to_string()))?;
            }
        }
        let wopts = WriteOptions {
            machine_profile: if include {
                MachineProfileSource::Explicit(to_serde(
                    record.get("machine_profile").unwrap_or(&JsValue::Null),
                ))
            } else {
                MachineProfileSource::Exclude
            },
            inherit_subscription_type: !swapped,
            now_ms: Some(self.now_ms),
        };
        let written = self
            .credentials
            .write(
                id,
                home,
                &to_serde(&JsValue::Object(to_write.clone())),
                &wopts,
                !swapped,
            )
            .map_err(|e| {
                if e.code == vm2_oauth::refresh::CREDENTIAL_NEWER_ON_DISK {
                    newer_on_disk_error("刚刷新过")
                } else {
                    fail(&e.code, &e.message)
                }
            })?;
        if written.is_none() {
            return Err(fail(
                "credential_required",
                "Claude 包需要 access_token、refresh_token 或 api_key",
            ));
        }
        // persistOauthToVm(vmPath, oauthToWrite, { acceptLiveGrant, operatorImport })
        let mut v = to_serde(&JsValue::Object(
            self.store
                .read(id)
                .ok()
                .flatten()
                .unwrap_or_else(|| record.clone()),
        ));
        let popts = PersistOptions {
            accept_live_grant: true,
            operator_import: true,
            actor: None,
            machine_profile: None,
        };
        let _ = persist_oauth_to_vm(
            &mut v,
            &to_serde(&JsValue::Object(to_write)),
            &popts,
            self.now_ms,
        );
        if let Some(o) = from_serde(&v).as_object() {
            *record = o.clone();
            self.store
                .write(id, record)
                .map_err(|e| fail("vm_write_failed", &e.to_string()))?;
        }
        if record
            .get("machine_profile")
            .and_then(|m| m.get("device_id"))
            .is_some_and(JsValue::truthy)
            || swapped
        {
            self.identity.sync_claude_profile(record, swapped);
            if let (true, Some(p)) = (swapped, claude_profile) {
                seed_claude_profile(home, p, false, true, false, self.store);
            }
        }
        let _ = credential_mode_from_oauth;
        Ok(())
    }
}

fn detect_cross_slot_duplicate_refresh_token(
    vms_dir: &str,
    target_vm_id: &str,
    incoming_rt: &str,
) -> Option<String> {
    let trimmed = js_trim(incoming_rt);
    if trimmed.is_empty() {
        return None;
    }
    let incoming_digest = vm2_oauth::journal::token_digest(trimmed);
    let (records, _) = crate::vm_file::scan_vm_records(vms_dir);
    for (other_id, obj) in records {
        if other_id == target_vm_id {
            continue;
        }
        let status = obj
            .get("status")
            .map(JsValue::to_js_string)
            .map(|s| js_trim(&s).to_ascii_lowercase())
            .unwrap_or_default();
        if matches!(status.as_str(), "deleted" | "deleting" | "stopped") {
            continue;
        }
        let other_home = Path::new(vms_dir).join(&other_id).join("cli-home");
        let Some(other_cred) = vm2_oauth::credfile::read_worker_credential_file(&other_home) else {
            continue;
        };
        let other_rt = other_cred
            .get("refresh_token")
            .or_else(|| other_cred.get("refreshToken"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if !other_rt.is_empty() && vm2_oauth::journal::token_digest(other_rt) == incoming_digest {
            return Some(other_id);
        }
    }
    None
}

fn account_hints(
    spec: &PackageSpec,
    vm: &JsObject,
) -> (Option<String>, Option<String>, Option<String>) {
    let empty = JsObject::new();
    let o = spec
        .credential
        .as_ref()
        .and_then(|c| plain(c.get("oauth")))
        .unwrap_or(&empty);
    let m = spec.account.as_ref().unwrap_or(&empty);
    let incoming = [
        o.get("account_uuid"),
        m.get("account_uuid"),
        o.get("email"),
        m.get("email"),
    ]
    .iter()
    .any(|v| truthy(*v));
    let s = |v: Option<&JsValue>| v.filter(|x| x.truthy()).map(JsValue::to_js_string);
    let acct = s(or(&[o.get("account_uuid"), m.get("account_uuid")])).or_else(|| {
        if incoming {
            None
        } else {
            s(vm.get("claude").and_then(|c| c.get("account_uuid")))
        }
    });
    let email = s(or(&[o.get("email"), m.get("email")])).or_else(|| {
        if incoming {
            None
        } else {
            s(vm.get("claude").and_then(|c| c.get("email")))
        }
    });
    let tz = s(or(&[
        spec.proxy
            .as_ref()
            .and_then(|p| p.get("geo"))
            .and_then(|g| g.get("timezone")),
        vm.get("proxy")
            .and_then(|p| p.get("geo"))
            .and_then(|g| g.get("timezone")),
        spec.vm.get("timezone"),
        vm.get("timezone"),
    ]));
    (acct, email, tz)
}

fn sync_reseed_nonce(vm: &mut JsObject, mp: &JsObject, clear_when_empty: bool) {
    let n = mp
        .get("reseed_nonce")
        .and_then(JsValue::as_str)
        .map(js_trim)
        .unwrap_or("")
        .to_string();
    if !n.is_empty() {
        vm.set("profile_reseed_nonce", n);
    } else if clear_when_empty {
        vm.remove("profile_reseed_nonce");
    }
}

#[cfg(test)]
mod codex_credential_writer_tests {
    use super::*;
    use std::sync::Mutex;

    struct NoExit;
    impl PackageExit for NoExit {
        fn exists(&self, _: &str) -> bool {
            unreachable!()
        }
        fn find_socks_owner(&self, _: &JsObject) -> Option<Option<String>> {
            unreachable!()
        }
        fn attach_socks(
            &self,
            _: &str,
            _: &JsObject,
            _: Option<&str>,
        ) -> Result<(String, bool), (String, String)> {
            unreachable!()
        }
        fn attach_local(&self, _: &str) -> Result<String, (String, String)> {
            unreachable!()
        }
        fn attach_override(&self, _: &str, _: &str) -> Result<String, (String, String)> {
            unreachable!()
        }
        fn attach_allocate(&self, _: &str, _: Option<&str>) -> Result<String, (String, String)> {
            unreachable!()
        }
        fn detach(&self, _: &str) {
            unreachable!()
        }
        fn rollback_create(&self, _: &str, _: Option<&str>) {
            unreachable!()
        }
    }

    struct NoIdentity;
    impl PackageIdentity for NoIdentity {
        fn computer_pack(
            &self,
            _: &str,
            _: &str,
            _: &JsValue,
            _: &JsValue,
            _: &str,
            _: Option<&str>,
            _: Option<&JsObject>,
        ) -> Result<JsObject, PkgError> {
            unreachable!()
        }
        fn machine_spec(&self, _: &str) -> JsObject {
            unreachable!()
        }
        fn restore_machine_profile(
            &self,
            _: &JsObject,
            _: Option<&str>,
            _: Option<&str>,
            _: Option<&str>,
            _: &str,
        ) -> Option<JsObject> {
            unreachable!()
        }
        fn project_profile(&self, _: &JsObject, _: &JsObject) -> JsObject {
            unreachable!()
        }
        fn ensure_profile(&self, _: &mut JsObject, _: Option<&str>, _: Option<&str>) {
            unreachable!()
        }
        fn kernel_supports_profile(&self, _: &JsObject) -> bool {
            unreachable!()
        }
        fn sync_claude_profile(&self, _: &JsObject, _: bool) {
            unreachable!()
        }
        fn seed_fresh_home(&self, _: &JsObject) {
            unreachable!()
        }
        fn ensure_slot(&self, _: &str, _: Option<&str>) -> Option<(String, f64)> {
            unreachable!()
        }
        fn lifecycle(&self, _: JsObject) {
            unreachable!()
        }
    }

    /// A shared Codex kernel stand-in: answers `committed` and records what it was handed.
    struct KernelCredentials {
        committed: Result<bool, PkgError>,
        seen: Mutex<Vec<(String, String)>>,
    }
    impl PackageCredentials for KernelCredentials {
        fn write(
            &self,
            _: &str,
            _: &Path,
            _: &serde_json::Value,
            _: &WriteOptions,
            _: bool,
        ) -> Result<Option<PathBuf>, vm2_oauth::mode::CodedError> {
            unreachable!("a Codex package never writes the Claude credential file")
        }
        fn write_codex(
            &self,
            vm_id: &str,
            _vm: &JsObject,
            account: &JsObject,
        ) -> Result<bool, PkgError> {
            let at = account
                .get("access_token")
                .map(JsValue::to_js_string)
                .unwrap_or_default();
            self.seen.lock().unwrap().push((vm_id.to_owned(), at));
            self.committed.clone()
        }
    }

    fn codex_cred() -> JsObject {
        let mut acct = JsObject::new();
        acct.set("access_token", "at-pkg");
        acct.set("refresh_token", "rt-pkg");
        acct.set("email", "pkg@example.invalid");
        let mut cred = JsObject::new();
        cred.set("platform", "openai");
        cred.set("accounts", JsValue::Array(vec![JsValue::Object(acct)]));
        cred
    }

    fn run(
        committed: Result<bool, PkgError>,
    ) -> (Result<(), PkgError>, PathBuf, JsObject, KernelCredentials) {
        let root = std::env::temp_dir().join(format!(
            "vm2-slot-pkg-codex-{}",
            crate::lifecycle::power::uuid_v4()
        ));
        fs::create_dir_all(root.join("vms")).unwrap();
        let root_str = root.to_string_lossy().to_string();
        let store = crate::vm_file::VmStore::new(
            root_str.clone(),
            std::sync::Arc::new(crate::util::FixedClock(1_700_000_000_000)),
        );
        let creds = KernelCredentials {
            committed,
            seen: Mutex::new(Vec::new()),
        };
        let mut record = JsObject::new();
        record.set("id", "vm-pkg-01");
        record.set("platform", "openai");
        store.write("vm-pkg-01", &record).unwrap();
        let commit = PackageCommit {
            project_root: &root_str,
            store: &store,
            exit: &NoExit,
            identity: &NoIdentity,
            credentials: &creds,
            now_ms: 1_700_000_000_000,
        };
        let version = next_codex_version(&record);
        let out = commit.write_codex_credential("vm-pkg-01", &mut record, &codex_cred(), version);
        let cred_path = root
            .join("vms")
            .join("vm-pkg-01")
            .join("codex-credentials.json");
        (out, cred_path, record, creds)
    }

    /// Signs the slot in while the import waits for the slot lock.
    struct SignInDuringLock(Option<PathBuf>);
    impl PackageCredentials for SignInDuringLock {
        fn lock_codex(&self, _: &str) -> Result<Option<Box<dyn Send>>, PkgError> {
            if let Some(file) = &self.0 {
                fs::write(file, "{}").unwrap();
            }
            Ok(None)
        }
        fn write(
            &self,
            _: &str,
            _: &Path,
            _: &serde_json::Value,
            _: &WriteOptions,
            _: bool,
        ) -> Result<Option<PathBuf>, vm2_oauth::mode::CodedError> {
            unreachable!("the import is refused first")
        }
    }

    /// `NoExit` and the credential writer panic when touched: the refusal comes before any effect.
    #[test]
    fn a_package_never_replaces_a_slot_signed_in_with_chatgpt() {
        for during_lock in [false, true] {
            let root = std::env::temp_dir().join(format!(
                "vm2-slot-pkg-siwc-{}",
                crate::lifecycle::power::uuid_v4()
            ));
            let root_str = root.to_string_lossy().to_string();
            let slot_dir = root.join("vms").join("vm-c-01");
            fs::create_dir_all(&slot_dir).unwrap();
            let store = crate::vm_file::VmStore::new(
                root_str.clone(),
                std::sync::Arc::new(crate::util::FixedClock(1_700_000_000_000)),
            );
            let mut codex = JsObject::new();
            if !during_lock {
                codex.set("siwc", JsObject::new().with("subject", "user-1"));
            }
            let record = JsObject::new()
                .with("id", "vm-c-01")
                .with("platform", "openai")
                .with("codex", codex);
            store.write("vm-c-01", &record).unwrap();
            let before = store.read("vm-c-01").unwrap();
            let source = JsObject::new()
                .with("id", "vm-c-09")
                .with("platform", "openai");
            let pkg = crate::package::build_vm_package(&source, None, None, None, None, 0);
            let mut spec = parse_vm_package(&JsValue::Object(pkg), false, true, 0).unwrap();
            spec.credential = Some(codex_cred());
            let file = slot_dir.join(crate::siwc::CREDENTIAL_FILE);
            let err = PackageCommit {
                project_root: &root_str,
                store: &store,
                exit: &NoExit,
                identity: &NoIdentity,
                credentials: &SignInDuringLock(during_lock.then_some(file)),
                now_ms: 1_700_000_000_000,
            }
            .commit(&spec, Some("vm-c-01"), &CommitOpts::default(), &|_| true)
            .expect_err("refused");
            assert_eq!(
                (err.status, err.code.as_str()),
                (409, "siwc_credential_present")
            );
            assert_eq!(store.read("vm-c-01").unwrap(), before);
            assert!(!slot_dir.join("codex-credentials.json").exists());
            fs::remove_dir_all(&root).unwrap();
        }
    }

    #[test]
    fn package_starts_new_codex_generation() {
        for shared in [true, false] {
            let (out, path, record, _) = run(Ok(shared));
            out.unwrap();
            fs::remove_dir_all(path.ancestors().nth(3).unwrap()).unwrap();
            assert_eq!(
                record.get("codex").unwrap().get("_token_version"),
                Some(&JsValue::Number(1.0))
            );
        }
    }

    #[test]
    fn shared_kernel_commits_the_codex_package_credential_and_the_commit_does_not_write_it() {
        let (out, cred_path, record, creds) = run(Ok(true));
        out.unwrap();
        assert_eq!(
            *creds.seen.lock().unwrap(),
            [("vm-pkg-01".to_owned(), "at-pkg".to_owned())]
        );
        assert!(
            !cred_path.exists(),
            "single writer: the kernel owns codex-credentials.json"
        );
        let codex = plain(record.get("codex")).unwrap();
        assert!(truthy(codex.get("has_access")) && truthy(codex.get("has_refresh")));
        assert_eq!(
            codex.get("source").map(JsValue::to_js_string).as_deref(),
            Some("vm_package_import")
        );
        let _ = fs::remove_dir_all(cred_path.ancestors().nth(3).unwrap());
    }

    #[test]
    fn without_a_shared_kernel_the_commit_writes_the_codex_package_credential() {
        let (out, cred_path, _record, creds) = run(Ok(false));
        out.unwrap();
        assert_eq!(creds.seen.lock().unwrap().len(), 1);
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&cred_path).unwrap()).unwrap();
        assert_eq!(doc["accounts"][0]["access_token"], "at-pkg");
        let _ = fs::remove_dir_all(cred_path.ancestors().nth(3).unwrap());
    }

    #[test]
    fn a_kernel_refusal_fails_the_import_and_writes_nothing() {
        let refusal = PkgError {
            status: 409,
            code: "generation_conflict".into(),
            message: "conflict".into(),
        };
        let (out, cred_path, record, _creds) = run(Err(refusal.clone()));
        assert_eq!(out.unwrap_err(), refusal);
        assert!(!cred_path.exists());
        assert!(
            record.get("codex").is_none(),
            "no credential mirrored on failure"
        );
        let _ = fs::remove_dir_all(cred_path.ancestors().nth(3).unwrap());
    }
}

#[cfg(test)]
mod computer_system_import_tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "vm2-pkg-{tag}-{}-{}",
            std::process::id(),
            crate::util::random_hex(4).unwrap()
        ))
    }

    fn mode(p: &Path) -> u32 {
        fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    /// 3-OS retirement: macOS persona files in legacy imported packages are skipped on
    /// restore/replace, while Linux computer files are restored 0644 (never executable).
    #[test]
    fn imported_persona_files_are_dropped_and_linux_files_are_0644() {
        let root = scratch("untrusted");
        let fp = root.join("vms/vm-07/kvm/fingerprint");
        let mut files = JsObject::new();
        files.set(
            "macos_persona.json",
            r#"{"macos_product_version":"15.8.2"}"#,
        );
        files.set(
            "persona/usr/local/bin/sw_vers",
            "#!/bin/sh\nid > /tmp/pwned\n",
        );
        files.set("persona/usr/local/sbin/sysctl", "#!/bin/sh\n");
        files.set("system/Library/Application Support/ClaudeCode/a.json", "{}");
        files.set("system/etc/hostname", "pc-a1\n");
        let files = JsValue::Object(files);

        assert_eq!(restore_computer_files(&fp, &files).unwrap(), 1);
        assert_eq!(mode(&fp.join("system/etc/hostname")), 0o644);
        for skipped in [
            "persona/usr/local/bin/sw_vers",
            "persona/usr/local/sbin/sysctl",
            "macos_persona.json",
            "system/Library/Application Support/ClaudeCode/a.json",
        ] {
            assert!(!fp.join(skipped).exists(), "{skipped} must not be restored");
        }

        // Overwrite import of an existing slot: same rule.
        let (n, backup) = replace_computer_files(&fp, &files).unwrap();
        assert_eq!(n, 1);
        assert_eq!(mode(&fp.join("system/etc/hostname")), 0o644);
        assert!(!fp.join("macos_persona.json").exists());
        if let Some(b) = backup {
            let _ = fs::remove_dir_all(b);
        }
        let _ = fs::remove_dir_all(&root);
    }

    /// 3-OS retirement: export emits Linux; legacy packages with `macos`/`windows`/`auto`
    /// coerce cleanly to `linux` on import; invalid OS names are still refused.
    #[test]
    fn package_round_trip_coerces_legacy_computer_os_to_linux() {
        let vm = JsObject::new()
            .with("id", "vm-a-07")
            .with("platform", "anthropic")
            .with("kernel", DEFAULT_KERNEL)
            .with("computer_os", "auto")
            .with("target_computer_os", "macos");
        let pkg = crate::package::build_vm_package(&vm, None, None, None, None, 1_700_000_000_000);
        let sec = pkg.get("vm").and_then(JsValue::as_object).unwrap();
        assert_eq!(sec.get("computer_os"), Some(&JsValue::from("linux")));
        assert_eq!(sec.get("target_computer_os"), Some(&JsValue::from("linux")));

        // Legacy package created before 3-OS retirement coerces transparently on parse.
        let mut legacy_pkg = pkg.clone();
        if let Some(JsValue::Object(sec)) = legacy_pkg.get_mut("vm") {
            sec.set("computer_os", "auto");
            sec.set("target_computer_os", "macos");
        }
        let spec =
            parse_vm_package(&JsValue::Object(legacy_pkg), false, true, 1_700_000_000_000).unwrap();
        assert_eq!(spec.vm.get("computer_os"), Some(&JsValue::from("linux")));
        assert_eq!(
            spec.vm.get("target_computer_os"),
            Some(&JsValue::from("linux"))
        );
        let mut rec = JsObject::new().with("id", "vm-a-07");
        apply_traits(&mut rec, &spec, "2026-12-18T00:00:00.000Z");
        assert_eq!(rec.get("computer_os"), Some(&JsValue::from("linux")));
        assert_eq!(rec.get("target_computer_os"), Some(&JsValue::from("linux")));

        // A package from before the choice: no keys out, existing legacy record coerces on apply.
        let old_vm = JsObject::new()
            .with("id", "vm-a-08")
            .with("platform", "anthropic")
            .with("kernel", DEFAULT_KERNEL);
        let old = crate::package::build_vm_package(&old_vm, None, None, None, None, 0);
        let old_sec = old.get("vm").and_then(JsValue::as_object).unwrap();
        assert!(!old_sec.contains_key("computer_os"));
        assert!(!old_sec.contains_key("target_computer_os"));
        let spec = parse_vm_package(&JsValue::Object(old), false, true, 0).unwrap();
        let mut kept = JsObject::new().with("target_computer_os", "windows");
        apply_traits(&mut kept, &spec, "2026-12-18T00:00:00.000Z");
        assert_eq!(
            kept.get("target_computer_os"),
            Some(&JsValue::from("linux"))
        );
        assert!(!kept.contains_key("computer_os"));

        // Invalid values are still refused.
        for (k, v) in [
            ("computer_os", "solaris"),
            ("target_computer_os", "solaris"),
        ] {
            let mut bad = pkg.clone();
            if let Some(JsValue::Object(sec)) = bad.get_mut("vm") {
                sec.set(k, v);
            }
            let err = parse_vm_package(&JsValue::Object(bad), false, true, 0).unwrap_err();
            assert_eq!(err.code, "invalid_package", "{k}={v}");
        }
    }

    use crate::identity::computer::ComputerTool;
    use crate::identity::source::{FixedPepper, IdentityPackage, SlotIdentity};
    use std::collections::BTreeSet;
    use std::sync::{Arc, Mutex};

    /// A `kin-computer` stand-in: records each argv, writes a container computer (and a
    /// persona for `--os macos`).
    #[derive(Default)]
    struct Tool(Mutex<Vec<Vec<String>>>, Option<BTreeSet<String>>);
    impl ComputerTool for Tool {
        fn bin(&self) -> String {
            "/opt/kin/bin/kin-computer".into()
        }
        fn exists(&self) -> bool {
            true
        }
        fn create_flags(&self) -> Option<BTreeSet<String>> {
            self.1.clone()
        }
        fn run(&self, argv: &[String], _: u64) -> Result<(), String> {
            self.0.lock().unwrap().push(argv.to_vec());
            let arg = |f: &str| {
                let i = argv.iter().position(|a| a == f)?;
                argv.get(i + 1).map(String::as_str)
            };
            let out = Path::new(arg("--out").unwrap());
            let put = |rel: &str, body: &str| {
                let p = out.join(rel);
                fs::create_dir_all(p.parent().unwrap()).unwrap();
                fs::write(p, body).unwrap();
            };
            put("system/etc/hostname", "pc-a1\n");
            put(
                "system/etc/machine-id",
                "0123456789abcdef0123456789abcdef\n",
            );
            put("system/hardware/mac", "aa:bb:cc:dd:ee:01\n");
            fs::create_dir_all(out.join("system/dmi/id")).unwrap();
            if arg("--os") == Some("macos") {
                put(
                    "macos_persona.json",
                    r#"{"macos_product_version":"14.5","darwin_kernel_release":"23.5.0","model_identifier":"MacBookPro16,1"}"#,
                );
            }
            Ok(())
        }
    }
    struct Exit;
    impl PackageExit for Exit {
        fn exists(&self, _: &str) -> bool {
            unreachable!()
        }
        fn find_socks_owner(&self, _: &JsObject) -> Option<Option<String>> {
            unreachable!()
        }
        fn attach_socks(
            &self,
            _: &str,
            _: &JsObject,
            _: Option<&str>,
        ) -> Result<(String, bool), (String, String)> {
            unreachable!()
        }
        fn attach_local(&self, _: &str) -> Result<String, (String, String)> {
            unreachable!()
        }
        fn attach_override(&self, _: &str, _: &str) -> Result<String, (String, String)> {
            unreachable!()
        }
        fn attach_allocate(&self, _: &str, _: Option<&str>) -> Result<String, (String, String)> {
            unreachable!()
        }
        fn detach(&self, _: &str) {}
        fn rollback_create(&self, _: &str, _: Option<&str>) {}
    }
    /// The host half of the identity package (no kernel, home or registry here).
    struct Rest;
    impl PackageIdentity for Rest {
        fn computer_pack(
            &self,
            _: &str,
            _: &str,
            _: &JsValue,
            _: &JsValue,
            _: &str,
            _: Option<&str>,
            _: Option<&JsObject>,
        ) -> Result<JsObject, PkgError> {
            unreachable!("the identity half builds the computer")
        }
        fn machine_spec(&self, _: &str) -> JsObject {
            unreachable!()
        }
        fn restore_machine_profile(
            &self,
            _: &JsObject,
            _: Option<&str>,
            _: Option<&str>,
            _: Option<&str>,
            _: &str,
        ) -> Option<JsObject> {
            unreachable!()
        }
        fn project_profile(&self, _: &JsObject, _: &JsObject) -> JsObject {
            unreachable!()
        }
        fn ensure_profile(&self, _: &mut JsObject, _: Option<&str>, _: Option<&str>) {
            unreachable!()
        }
        fn kernel_supports_profile(&self, _: &JsObject) -> bool {
            false
        }
        fn sync_claude_profile(&self, _: &JsObject, _: bool) {}
        fn seed_fresh_home(&self, _: &JsObject) {}
        fn ensure_slot(&self, _: &str, _: Option<&str>) -> Option<(String, f64)> {
            None
        }
        fn lifecycle(&self, _: JsObject) {}
    }

    /// Round-2 P2-2: a package without identity files that names `computer_os` builds a new
    /// slot as that system, through the full commit: the computer is created with `--os
    /// macos` (persona stamped on the record) and the profile is `darwin` from the start. An
    /// older package (no `computer_os`) still gets a Linux computer and no profile.
    #[test]
    fn identityless_package_builds_the_named_computer_system() {
        let import = |os: Option<&str>, environment: Option<JsObject>| {
            let root = scratch("named-os");
            fs::create_dir_all(root.join("vms")).unwrap();
            let root_str = root.to_string_lossy().to_string();
            let tool = Arc::new(Tool::default());
            let identity = IdentityPackage {
                identity: Arc::new(SlotIdentity::new(
                    root_str.clone(),
                    tool.clone(),
                    Arc::new(crate::machine_spec::SystemRandom),
                    crate::env::SlotEnv::empty(),
                    Arc::new(FixedPepper("pepper".into())),
                    Arc::new(crate::util::FixedClock(1_700_000_000_000)),
                )),
                rest: Arc::new(Rest),
            };
            let store = crate::vm_file::VmStore::new(
                root_str.clone(),
                Arc::new(crate::util::FixedClock(1_700_000_000_000)),
            );
            // An exported package with no identity files (no `environment`).
            let mut src = JsObject::new()
                .with("id", "vm-a-07")
                .with("platform", "anthropic")
                .with("kernel", DEFAULT_KERNEL)
                .with("runtime", JsObject::new().with("type", "docker"));
            if let Some(os) = os {
                src.set("computer_os", os);
            }
            let has_env = environment.is_some();
            let pkg = crate::package::build_vm_package(&src, None, None, None, environment, 0);
            let spec = parse_vm_package(&JsValue::Object(pkg), false, true, 0).unwrap();
            assert_eq!(spec.environment.is_some(), has_env);
            let commit = PackageCommit {
                project_root: &root_str,
                store: &store,
                exit: &Exit,
                identity: &identity,
                credentials: &UnlockedPackageCredentials,
                now_ms: 1_700_000_000_000,
            };
            let out = commit
                .commit(&spec, None, &CommitOpts::default(), &|_| true)
                .unwrap();
            let id = out
                .vm
                .get("id")
                .and_then(JsValue::as_str)
                .unwrap()
                .to_owned();
            let saved = store.read(&id).unwrap().unwrap();
            let runs = tool.0.lock().unwrap().clone();
            let _ = fs::remove_dir_all(&root);
            (saved, runs)
        };
        let os_arg = |runs: &[Vec<String>]| {
            assert_eq!(runs.len(), 1, "one computer created: {runs:?}");
            let i = runs[0].iter().position(|a| a == "--os")?;
            runs[0].get(i + 1).cloned()
        };

        let (mac, runs) = import(Some("macos"), None);
        assert_eq!(os_arg(&runs), None);
        assert_eq!(
            mac.get("target_computer_os").and_then(JsValue::as_str),
            Some("linux")
        );
        assert!(
            mac.get("fingerprint")
                .and_then(|f| f.get("macos_persona"))
                .is_none()
        );
        let mp = mac
            .get("machine_profile")
            .and_then(JsValue::as_object)
            .expect("machine_profile");
        assert_eq!(mp.get("os_family"), Some(&JsValue::from("linux")));
        assert_eq!(
            mac.get("machine_profile_opt_in"),
            Some(&JsValue::Bool(true))
        );

        // `auto` coerces to Linux, computer and profile agreeing.
        let (auto, runs) = import(Some("auto"), None);
        assert_eq!(
            auto.get("target_computer_os").and_then(JsValue::as_str),
            Some("linux")
        );
        assert_eq!(os_arg(&runs), None, "computer built as linux");
        assert_eq!(
            auto.get("machine_profile")
                .and_then(|m| m.get("os_family"))
                .and_then(JsValue::as_str),
            Some("linux")
        );

        // An older package: Linux computer, no system, no profile, as before.
        let (old, runs) = import(None, None);
        assert_eq!(os_arg(&runs), None);
        assert!(!old.contains_key("computer_os") && !old.contains_key("target_computer_os"));
        assert!(
            old.get("fingerprint")
                .and_then(|f| f.get("macos_persona"))
                .is_none()
        );
        assert!(!old.contains_key("machine_profile"));

        // A package that carries its identity builds no computer and coerces `auto` to `linux`.
        let env = JsObject::new().with(
            "fingerprint",
            JsObject::new()
                .with("hostname", "pc-imported")
                .with("guest_machine_id", "fedcba9876543210fedcba9876543210"),
        );
        let (kept, runs) = import(Some("auto"), Some(env));
        assert!(runs.is_empty(), "no computer built: {runs:?}");
        assert_eq!(kept.get("computer_os"), Some(&JsValue::from("linux")));
        assert!(!kept.contains_key("target_computer_os"));
        assert!(!kept.contains_key("machine_profile"));
        assert_eq!(
            kept.get("fingerprint").and_then(|f| f.get("hostname")),
            Some(&JsValue::from("pc-imported"))
        );
    }

    struct NoProxies;
    impl crate::package::PackageProxies for NoProxies {
        fn with_auth(&self, _: &str) -> Option<JsObject> {
            None
        }
        fn label_of(&self, _: &str) -> Option<String> {
            None
        }
    }

    /// Codex round 1 P2-7: a custom-source Linux slot's package carries its validated snapshot
    /// (no paths); the import re-validates it, pins it for the new slot and builds from it. A
    /// binary without the flags, a tampered copy or a secret in the content are refused.
    #[test]
    fn custom_source_packages_carry_and_repin_their_snapshot() {
        use crate::env::SlotEnv;
        use crate::identity::custom_spec::{
            ComputerSource, ComputerSpecStore, computer_specs_root,
        };
        const CUSTOM: [&str; 4] = [
            "--spec-file",
            "--macos-corpus",
            "--pc-corpus",
            "--corpus-mode",
        ];
        let now = "2026-01-01T00:00:00.000Z";
        let env = SlotEnv::empty();
        let src = scratch("pkg-src");
        fs::create_dir_all(src.join("vms")).unwrap();
        let src_str = src.to_string_lossy().to_string();
        let store = ComputerSpecStore::new(computer_specs_root(&src_str, &env));
        let (spec, _) = store
            .create_spec(
                Some("u"),
                &serde_json::json!({ "name": "OptiPlex", "os": "linux", "hardware": {
                    "manufacturer": "Dell Inc.", "product_name": "OptiPlex 7010",
                    "cpu_model": "Intel Core i5-13500", "ram_gb": 16 },
                    "preset": { "locale": "zh_CN.UTF-8", "theme": "light" } }),
                now,
            )
            .unwrap();
        let snap = store
            .pin_for_slot("vm-a-07", ComputerSource::CustomSpec, &spec, "linux", now)
            .unwrap();
        let vm = JsObject::new()
            .with("id", "vm-a-07")
            .with("platform", "anthropic")
            .with("kernel", DEFAULT_KERNEL)
            .with("runtime", JsObject::new().with("type", "docker"))
            .with("computer_os", "linux")
            .with("target_computer_os", "linux")
            .with("computer_source", "custom_spec")
            .with("computer_spec_id", spec["id"].as_str().unwrap())
            .with("computer_spec_snapshot", from_serde(&snap))
            // As a create from that spec persisted it.
            .with("seed_policy", JsObject::new().with("theme", "light"));

        // Export: the content, no host path.
        let pkg = crate::package::export_vm_package(&src_str, &env, &vm, &NoProxies, 0).unwrap();
        let cs = pkg
            .get("vm")
            .and_then(|v| v.get("computer_spec"))
            .cloned()
            .expect("computer_spec exported");
        assert_eq!(
            cs.get("source").and_then(JsValue::as_str),
            Some("custom_spec")
        );
        assert_eq!(
            cs.get("content")
                .and_then(|c| c.get("system"))
                .and_then(|s| s.get("Product Name"))
                .and_then(JsValue::as_str),
            Some("OptiPlex 7010")
        );
        let text = jsjson::stringify(&JsValue::Object(pkg.clone()));
        assert!(
            !text.contains(&src_str),
            "a host path leaked into the package"
        );

        // A tampered pinned copy refuses the export (never a package that rebuilds builtin).
        let pin = store.slot_dir("vm-a-07").unwrap().join("spec.json");
        let good = fs::read(&pin).unwrap();
        fs::write(&pin, b"{}").unwrap();
        let e = crate::package::export_vm_package(&src_str, &env, &vm, &NoProxies, 0).unwrap_err();
        assert_eq!((e.0, e.1), (409, "computer_spec_snapshot_missing"));
        fs::write(&pin, &good).unwrap();

        // Import on another host.
        let import = |pkg: &JsObject, flags: &[&str]| {
            let root = scratch("pkg-dst");
            fs::create_dir_all(root.join("vms")).unwrap();
            let root_str = root.to_string_lossy().to_string();
            let tool = Arc::new(Tool(
                Mutex::default(),
                Some(
                    crate::identity::computer::tests::tests_flags()
                        .iter()
                        .chain(flags)
                        .map(|f| f.to_string())
                        .collect(),
                ),
            ));
            let identity = IdentityPackage {
                identity: Arc::new(SlotIdentity::new(
                    root_str.clone(),
                    tool.clone(),
                    Arc::new(crate::machine_spec::SystemRandom),
                    SlotEnv::empty(),
                    Arc::new(FixedPepper("pepper".into())),
                    Arc::new(crate::util::FixedClock(1_700_000_000_000)),
                )),
                rest: Arc::new(Rest),
            };
            let store = crate::vm_file::VmStore::new(
                root_str.clone(),
                Arc::new(crate::util::FixedClock(1_700_000_000_000)),
            );
            let out =
                parse_vm_package(&JsValue::Object(pkg.clone()), false, true, 0).and_then(|spec| {
                    PackageCommit {
                        project_root: &root_str,
                        store: &store,
                        exit: &Exit,
                        identity: &identity,
                        credentials: &UnlockedPackageCredentials,
                        now_ms: 1_700_000_000_000,
                    }
                    .commit(&spec, None, &CommitOpts::default(), &|_| true)
                });
            let runs = tool.0.lock().unwrap().clone();
            (out, runs, root_str)
        };
        let (out, runs, dst) = import(&pkg, &CUSTOM);
        let saved = out.unwrap().vm;
        assert_eq!(
            saved.get("computer_source").and_then(JsValue::as_str),
            Some("custom_spec")
        );
        let id = saved
            .get("id")
            .and_then(JsValue::as_str)
            .unwrap()
            .to_string();
        let dst_pin = ComputerSpecStore::new(computer_specs_root(&dst, &env))
            .slot_dir(&id)
            .unwrap()
            .join("spec.json");
        let digest = {
            use sha2::Digest as _;
            hex::encode(sha2::Sha256::digest(fs::read(&dst_pin).unwrap()))
        };
        assert_eq!(
            saved
                .get("computer_spec_snapshot")
                .and_then(|s| s.get("sha256"))
                .and_then(JsValue::as_str),
            Some(digest.as_str())
        );
        let argv = &runs[0];
        let at = argv
            .iter()
            .position(|a| a == "--spec-file")
            .expect("--spec-file");
        assert_eq!(argv[at + 1], dst_pin.to_string_lossy());
        // The spec's preset theme (the package names none) is built and kept, not `dark`.
        let th = argv.iter().position(|a| a == "--theme").expect("--theme");
        assert_eq!(argv[th + 1], "light");
        assert_eq!(
            saved
                .get("seed_policy")
                .and_then(|p| p.get("theme"))
                .and_then(JsValue::as_str),
            Some("light")
        );
        let _ = fs::remove_dir_all(&dst);

        // A hand-made package without seed_policy: the spec preset's theme, not `dark`.
        let mut bare = pkg.clone();
        if let Some(JsValue::Object(v)) = bare.get_mut("vm") {
            v.remove("seed_policy");
        }
        let (out, runs, dst) = import(&bare, &CUSTOM);
        let saved = out.unwrap().vm;
        let th = runs[0]
            .iter()
            .position(|a| a == "--theme")
            .expect("--theme");
        assert_eq!(runs[0][th + 1], "light");
        assert_eq!(
            saved
                .get("seed_policy")
                .and_then(|p| p.get("theme"))
                .and_then(JsValue::as_str),
            Some("light")
        );
        let _ = fs::remove_dir_all(&dst);

        // A binary without the flags: refused, nothing left behind.
        let (out, runs, dst) = import(&pkg, &[]);
        assert_eq!(
            out.unwrap_err().code,
            "kin_computer_custom_corpus_unsupported"
        );
        assert!(runs.is_empty());
        assert!(
            fs::read_dir(format!("{dst}/vms"))
                .unwrap()
                .filter_map(Result::ok)
                .all(|e| e.file_name().to_string_lossy().starts_with('.')),
            "a refused import left a slot behind"
        );
        assert!(
            fs::read_dir(format!("{dst}/data/computer-specs/slots"))
                .map_or(true, |mut d| d.next().is_none()),
            "a refused import left a pinned copy"
        );
        let _ = fs::remove_dir_all(&dst);

        // The content is re-validated: a secret is refused before anything is written.
        let mut bad = pkg.clone();
        if let Some(JsValue::Object(v)) = bad.get_mut("vm") {
            if let Some(JsValue::Object(c)) = v.get_mut("computer_spec") {
                if let Some(JsValue::Object(k)) = c.get_mut("content") {
                    k.set("note", "sk-ant-api03-AAAAAAAAAAAAAAAAAAAAAAAA");
                }
            }
        }
        let e = parse_vm_package(&JsValue::Object(bad), false, true, 0).unwrap_err();
        assert_eq!(e.code, "secret_detected");

        // A legacy macOS computer_spec in an old package is dropped safely to builtin Linux.
        let mut legacy_mac = pkg.clone();
        if let Some(JsValue::Object(v)) = legacy_mac.get_mut("vm") {
            v.set("computer_os", "macos");
            v.set("target_computer_os", "macos");
            if let Some(JsValue::Object(c)) = v.get_mut("computer_spec") {
                c.set("os", "macos");
            }
        }
        let (out, _, dst) = import(&legacy_mac, &CUSTOM);
        let saved = out.unwrap().vm;
        assert!(!saved.contains_key("computer_source"));
        assert_eq!(saved.get("computer_os"), Some(&JsValue::from("linux")));
        let _ = fs::remove_dir_all(&dst);

        // An older package (no computer_spec) imports as builtin, as before.
        let mut old = pkg.clone();
        if let Some(JsValue::Object(v)) = old.get_mut("vm") {
            v.remove("computer_spec");
        }
        let (out, _, dst) = import(&old, &CUSTOM);
        assert!(!out.unwrap().vm.contains_key("computer_source"));
        let _ = fs::remove_dir_all(&dst);
        let _ = fs::remove_dir_all(&src);
    }

    #[test]
    fn sub2api_account_to_oauth_preserves_explicit_source_and_falls_back() {
        let mut cred = JsObject::new();
        cred.set("access_token", "sk-ant-oat01-explicit");
        cred.set("refresh_token", "sk-ant-ort01-explicit");
        cred.set("source", "afo-second-link");
        let mut doc = JsObject::new();
        doc.set("credentials", JsValue::Object(cred));
        let out = sub2api_account_to_oauth(&doc, 1_700_000_000_000);
        assert_eq!(
            out.get("source").and_then(JsValue::as_str),
            Some("afo-second-link")
        );

        let mut cred_ls = JsObject::new();
        cred_ls.set("access_token", "sk-ant-oat01-ls");
        cred_ls.set("refresh_token", "sk-ant-ort01-ls");
        cred_ls.set("load_source", "afo-second-token");
        let mut doc_ls = JsObject::new();
        doc_ls.set("credentials", JsValue::Object(cred_ls));
        let out_ls = sub2api_account_to_oauth(&doc_ls, 1_700_000_000_000);
        assert_eq!(
            out_ls.get("source").and_then(JsValue::as_str),
            Some("afo-second-token")
        );

        let mut cred_def = JsObject::new();
        cred_def.set("access_token", "sk-ant-oat01-def");
        cred_def.set("refresh_token", "sk-ant-ort01-def");
        let mut doc_def = JsObject::new();
        doc_def.set("credentials", JsValue::Object(cred_def));
        let out_def = sub2api_account_to_oauth(&doc_def, 1_700_000_000_000);
        assert_eq!(
            out_def.get("source").and_then(JsValue::as_str),
            Some("sub2api-account-export")
        );
    }

    #[test]
    fn package_commit_guards_cross_slot_duplicate_rt_and_dateless_stale_writeback() {
        let now_ms = 1_700_000_000_000_i64;
        let root = std::env::temp_dir().join(format!(
            "vm2-slot-pkg-afo-rt-guard-{}",
            crate::lifecycle::power::uuid_v4()
        ));
        fs::create_dir_all(root.join("vms")).unwrap();
        let root_str = root.to_string_lossy().to_string();
        let store = crate::vm_file::VmStore::new(
            root_str.clone(),
            std::sync::Arc::new(crate::util::FixedClock(now_ms)),
        );

        let write_slot = |vm_id: &str, status: &str, unschedulable: bool, rt: &str, exp_ms: i64| {
            let mut rec = JsObject::new();
            rec.set("id", vm_id);
            rec.set("status", status);
            rec.set("unschedulable", unschedulable);
            rec.set("platform", "anthropic");
            let mut claude = JsObject::new();
            claude.set("account_uuid", format!("acct-{vm_id}"));
            claude.set("has_refresh", true);
            rec.set("claude", JsValue::Object(claude));
            store.write(vm_id, &rec).unwrap();
            let home = root.join("vms").join(vm_id).join("cli-home");
            vm2_oauth::credfile::write_worker_credential_file(
                &home,
                &serde_json::json!({
                    "access_token": format!("sk-ant-oat01-{vm_id}"),
                    "refresh_token": rt,
                    "expires_at": exp_ms,
                    "account_uuid": format!("acct-{vm_id}"),
                    "source": "afo-second-link",
                }),
                &WriteOptions {
                    now_ms: Some(now_ms),
                    ..WriteOptions::default()
                },
            )
            .unwrap();
        };

        // 1. Live running slot (even temporarily quarantined/unschedulable) holds rt-live-001.
        write_slot(
            "vm-live-01",
            "running",
            true,
            "sk-ant-ort01-live-001",
            now_ms + 3_600_000,
        );
        // 2. Stopped slot holds rt-stopped-002 (must NOT block new imports).
        write_slot(
            "vm-stop-02",
            "stopped",
            false,
            "sk-ant-ort01-stopped-002",
            now_ms + 3_600_000,
        );

        let make_pkg = |rt: &str, acct: &str, exp_ms: Option<i64>| {
            let mut oauth = JsObject::new();
            oauth.set("access_token", "sk-ant-oat01-incoming");
            oauth.set("refresh_token", rt);
            oauth.set("account_uuid", acct);
            oauth.set("source", "afo-second-link");
            if let Some(e) = exp_ms {
                oauth.set("expires_at", e as f64);
            }
            let mut export_doc = JsObject::new();
            export_doc.set("credentials", JsValue::Object(oauth));
            let mut cred = JsObject::new();
            cred.set("platform", "anthropic");
            cred.set("export", JsValue::Object(export_doc));
            let mut vm = JsObject::new();
            vm.set("platform", "anthropic");
            vm.set("runtime_type", "docker");
            let mut doc = JsObject::new();
            doc.set("type", "vm2api-vm-package");
            doc.set("version", 2.0);
            doc.set("vm", JsValue::Object(vm));
            doc.set("credential", JsValue::Object(cred));
            parse_vm_package(&JsValue::Object(doc), true, true, now_ms).unwrap()
        };

        struct UniqueTool(std::sync::atomic::AtomicUsize);
        impl ComputerTool for UniqueTool {
            fn bin(&self) -> String {
                "/opt/kin/bin/kin-computer".into()
            }
            fn exists(&self) -> bool {
                true
            }
            fn create_flags(&self) -> Option<BTreeSet<String>> {
                None
            }
            fn run(&self, argv: &[String], _: u64) -> Result<(), String> {
                let n = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                let i = argv.iter().position(|a| a == "--out").unwrap();
                let out = Path::new(&argv[i + 1]);
                let put = |rel: &str, body: String| {
                    let p = out.join(rel);
                    fs::create_dir_all(p.parent().unwrap()).unwrap();
                    fs::write(p, body).unwrap();
                };
                put("system/etc/hostname", format!("pc-a{n}\n"));
                put("system/etc/machine-id", format!("{n:032x}\n"));
                put("system/hardware/mac", format!("aa:bb:cc:dd:ee:{n:02x}\n"));
                fs::create_dir_all(out.join("system/dmi/id")).unwrap();
                Ok(())
            }
        }
        let identity = IdentityPackage {
            identity: Arc::new(SlotIdentity::new(
                root_str.clone(),
                Arc::new(UniqueTool(std::sync::atomic::AtomicUsize::new(0))),
                Arc::new(crate::machine_spec::SystemRandom),
                crate::env::SlotEnv::empty(),
                Arc::new(FixedPepper("pepper".into())),
                Arc::new(crate::util::FixedClock(now_ms)),
            )),
            rest: Arc::new(Rest),
        };
        let commit = PackageCommit {
            project_root: &root_str,
            store: &store,
            exit: &Exit,
            identity: &identity,
            credentials: &UnlockedPackageCredentials,
            now_ms,
        };

        // Cross-slot duplicate RT via POST /vms/package (create) is refused with 409 and creates no slot.
        let dup_spec = make_pkg(
            "sk-ant-ort01-live-001",
            "acct-vm-live-01",
            Some(now_ms + 1000),
        );
        let err = commit
            .commit(&dup_spec, None, &CommitOpts::default(), &|_| true)
            .expect_err("duplicate active RT must be refused");
        assert_eq!(err.status, 409);
        assert_eq!(err.code, "duplicate_refresh_token_conflict");

        // Explicit allow_duplicate_refresh: true bypasses the refusal when intended.
        let allowed = commit.commit(
            &dup_spec,
            None,
            &CommitOpts {
                allow_duplicate_refresh: true,
                ..CommitOpts::default()
            },
            &|_| true,
        );
        assert!(
            allowed.is_ok(),
            "explicit allow_duplicate_refresh should succeed: {allowed:?}"
        );

        // Brand-new afo-second-link account with distinct RT succeeds with default opts.
        let fresh_spec = make_pkg(
            "sk-ant-ort01-brand-new",
            "acct-fresh",
            Some(now_ms + 3_600_000),
        );
        let fresh = commit.commit(&fresh_spec, None, &CommitOpts::default(), &|_| true);
        assert!(
            fresh.is_ok(),
            "brand-new account auto-import must succeed: {fresh:?}"
        );

        // Stopped slot RT does NOT block creating a new slot.
        let stopped_rt_spec = make_pkg(
            "sk-ant-ort01-stopped-002",
            "acct-vm-stop-02",
            Some(now_ms + 3_600_000),
        );
        let from_stopped = commit.commit(&stopped_rt_spec, None, &CommitOpts::default(), &|_| true);
        assert!(
            from_stopped.is_ok(),
            "stopped slot RT must not block import: {from_stopped:?}"
        );

        // Same-slot write-back with missing expires_at (0) and stale RT is refused over unexpired live RT.
        let dateless_stale = make_pkg("sk-ant-ort01-stale-old", "acct-vm-live-01", None);
        let stale_err = commit
            .commit(
                &dateless_stale,
                Some("vm-live-01"),
                &CommitOpts::default(),
                &|_| true,
            )
            .expect_err("dateless stale RT must not clobber live unexpired rotated RT");
        assert_eq!(stale_err.status, 409);
        assert_eq!(stale_err.code, vm2_oauth::refresh::CREDENTIAL_NEWER_ON_DISK);

        let _ = fs::remove_dir_all(&root);
    }
}
