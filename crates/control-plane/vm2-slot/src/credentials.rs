//! `cli-home/.claude/credentials.json` (compat point 2) — port of
//! `writeWorkerCredentialFile` (`oauth/oauth-credentials.mjs:1055-1164`) with
//! `normalizeOauth` (:328), `flattenOauthIdentity` / `subscriptionTypeFromOauthRaw`
//! (`oauth/oauth-identity.mjs`), `credentialModeFromOauth` /
//! `isOfficialSetupTokenGrant` (`oauth/credential-mode.mjs`), `resolveAuthScheme`
//! (`oauth/auth-scheme.mjs`), `sealSlotCredentialFile` and the
//! `.credentials.json -> credentials.json` relative link of
//! `ensureOfficialCredentialLink` (:547, `adoptOfficial: false`).
//!
//! Byte contract: `JSON.stringify(doc, null, 2)` **without** trailing newline
//! (written through `atomicWriteJson`), keys
//! `type, authScheme, kinGeneration, claudeAiOauth{accessToken, refreshToken?,
//! expiresAt?, accountUuid?, orgUuid?, scopes?, type?, subscriptionType?,
//! rateLimitTier?, kinGeneration}, machineProfile?` — never an email; then
//! chown to the slot uid, mode 0444, and a relative symlink for the official CLI.
//!
//! Only the control plane writes this file; refreshes stay with
//! `kin-worker oauth refresh --attempt-guard` (design D4).

use std::fs;
use std::os::unix::fs::PermissionsExt as _;

use crate::jscompat_local::json::{self as jsjson, JsObject, JsValue, js_trim};
use crate::jscompat_local::path as jspath;
use crate::kind::str_or_empty;

const SUBSCRIPTION_TYPES: [&str; 5] = ["free", "pro", "max", "team", "enterprise"];

fn first_text(values: &[Option<&JsValue>]) -> Option<String> {
    values
        .iter()
        .flatten()
        .map(|v| js_trim(&str_or_empty(Some(v))).to_string())
        .find(|s| !s.is_empty())
}

fn obj_of(v: Option<&JsValue>) -> Option<&JsValue> {
    v.filter(|x| matches!(x, JsValue::Object(_)))
}

/// `normalizeSubscriptionType`.
pub fn normalize_subscription_type(v: Option<&JsValue>) -> Option<String> {
    let k = js_trim(&str_or_empty(v)).to_lowercase();
    SUBSCRIPTION_TYPES.contains(&k.as_str()).then_some(k)
}

fn plan_from_profile(p: &JsValue) -> Option<String> {
    let account = p.get("account");
    let org = p.get("organization");
    let org_type = str_or_empty(
        org.and_then(|o| o.get("organization_type"))
            .filter(|v| v.truthy())
            .or(p.get("organization_type")),
    )
    .to_lowercase();
    let stripped = org_type
        .strip_prefix("claude_")
        .unwrap_or(&org_type)
        .to_string();
    let org_plan = normalize_subscription_type(Some(&JsValue::from(stripped)));
    if matches!(org_plan.as_deref(), Some("team" | "enterprise")) {
        return org_plan;
    }
    if account.and_then(|a| a.get("has_claude_max")) == Some(&JsValue::Bool(true))
        || org_plan.as_deref() == Some("max")
    {
        return Some("max".into());
    }
    let tier_src = org
        .and_then(|o| o.get("rate_limit_tier"))
        .filter(|v| v.truthy())
        .or_else(|| p.get("rate_limit_tier").filter(|v| v.truthy()))
        .or_else(|| p.get("rateLimitTier"));
    let tier = str_or_empty(tier_src).to_lowercase();
    for t in SUBSCRIPTION_TYPES {
        let needle = format!("claude_{t}");
        let hit = tier.match_indices(&needle).any(|(i, _)| {
            let before_ok = i == 0 || tier.as_bytes()[i - 1] == b'_';
            let end = i + needle.len();
            let after_ok = end == tier.len() || tier.as_bytes()[end] == b'_';
            before_ok && after_ok
        });
        if hit {
            return Some(t.into());
        }
    }
    if org_plan.is_some() {
        return org_plan;
    }
    (account.and_then(|a| a.get("has_claude_pro")) == Some(&JsValue::Bool(true)))
        .then(|| "pro".into())
}

fn subscription_from_text(text: &str) -> Option<String> {
    let blob = text.to_lowercase();
    if blob.is_empty() {
        return None;
    }
    // JS `\b` is ASCII-only and JS `\s` is its own set; spell both out.
    const S: &str = r"[\t\n\x0B\x0C\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}]";
    let re = |p: String| {
        regex::Regex::new(&p)
            .map(|r| r.is_match(&blob))
            .unwrap_or(false)
    };
    let b = r"(?-u:\b)";
    if re(format!("{b}(claude(?:_|-|{S})*max|max{S}*20x){b}")) {
        return Some("max".into());
    }
    for plan in ["enterprise", "team", "pro"] {
        if re(format!("{b}claude(?:_|-|{S})*{plan}{b}")) {
            return Some(plan.into());
        }
    }
    None
}

/// `subscriptionTypeFromOauthRaw(raw)`.
pub fn subscription_type_from_oauth_raw(raw: &JsValue) -> Option<String> {
    match raw {
        JsValue::Null => None,
        JsValue::String(s) => subscription_from_text(s),
        JsValue::Object(_) => {
            let explicit_src = raw
                .get("subscriptionType")
                .filter(|v| v.truthy())
                .or_else(|| raw.get("subscription_type").filter(|v| v.truthy()))
                .or_else(|| {
                    raw.get("claudeAiOauth")
                        .and_then(|c| c.get("subscriptionType"))
                });
            if let Some(e) = normalize_subscription_type(explicit_src) {
                return Some(e);
            }
            for p in [
                Some(raw),
                obj_of(raw.get("profile")),
                obj_of(raw.get("oauth_profile")),
            ]
            .into_iter()
            .flatten()
            {
                if let Some(t) = plan_from_profile(p) {
                    return Some(t);
                }
            }
            subscription_from_text(&str_or_empty(raw.get("text")))
        }
        _ => None,
    }
}

/// Identity fields of `flattenOauthIdentity(raw)` used by the credential file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OauthIdentity {
    pub account_uuid: Option<String>,
    pub org_uuid: Option<String>,
    pub subscription_type: Option<String>,
    pub rate_limit_tier: Option<String>,
}

fn field<'a>(o: Option<&'a JsValue>, k: &str) -> Option<&'a JsValue> {
    obj_of(o).and_then(|x| x.get(k))
}

pub fn flatten_oauth_identity(raw: &JsValue) -> OauthIdentity {
    let g = field;
    let account = raw.get("account");
    let org = raw.get("organization");
    let oa = raw.get("oauth_account");
    let profile = raw.get("profile");
    OauthIdentity {
        account_uuid: first_text(&[
            raw.get("account_uuid"),
            raw.get("accountUuid"),
            g(account, "uuid"),
            g(account, "account_uuid"),
            g(oa, "account_uuid"),
            g(profile, "account_uuid"),
        ]),
        org_uuid: first_text(&[
            raw.get("org_uuid"),
            raw.get("orgUuid"),
            raw.get("organization_uuid"),
            g(org, "uuid"),
            g(org, "org_uuid"),
            g(org, "organization_uuid"),
            g(oa, "organization_uuid"),
            g(profile, "organization_uuid"),
        ]),
        subscription_type: subscription_type_from_oauth_raw(raw),
        rate_limit_tier: first_text(&[
            raw.get("rate_limit_tier"),
            raw.get("rateLimitTier"),
            raw.get("claudeAiOauth")
                .and_then(|c| c.get("rateLimitTier")),
            g(org, "rate_limit_tier"),
            profile
                .and_then(|p| p.get("organization"))
                .and_then(|o| o.get("rate_limit_tier")),
            raw.get("oauth_profile")
                .and_then(|p| p.get("organization"))
                .and_then(|o| o.get("rate_limit_tier")),
        ]),
    }
}

/// `normalizeCredentialMode(raw)`.
pub fn normalize_credential_mode(raw: &str) -> &'static str {
    let s = js_trim(raw).to_lowercase().replace('_', "-");
    match s.as_str() {
        "official-setup-token" | "office-setup-token" | "claude-setup-token" | "inference" => {
            "official-setup-token"
        }
        "setup-token" => "setup-token",
        "apikey" | "api-key" | "console" | "console-key" => "apikey",
        _ => "oauth",
    }
}

fn scope_text(o: &JsValue) -> String {
    match o.get("scopes") {
        Some(JsValue::Array(a)) if !a.is_empty() => a
            .iter()
            .filter(|x| x.truthy())
            .map(|x| x.to_js_string())
            .collect::<Vec<_>>()
            .join(" "),
        _ => str_or_empty(o.get("scope")),
    }
}

fn first_truthy<'a>(o: &'a JsValue, keys: &[&str]) -> Option<&'a JsValue> {
    keys.iter().filter_map(|k| o.get(k)).find(|v| v.truthy())
}

/// `isOfficialSetupTokenGrant(oauth)`.
pub fn is_official_setup_token_grant(o: &JsValue) -> bool {
    let labeled = normalize_credential_mode(&str_or_empty(first_truthy(
        o,
        &["type", "mode", "credential_mode"],
    )));
    if labeled == "official-setup-token" {
        return true;
    }
    let source = str_or_empty(o.get("source"));
    let flavor = str_or_empty(o.get("flavor")).replace('_', "-");
    if source == "claude-setup-token" || flavor == "claude-setup-token" {
        return true;
    }
    if !js_trim(&str_or_empty(first_truthy(
        o,
        &["refresh_token", "refreshToken"],
    )))
    .is_empty()
    {
        return false;
    }
    let scopes: Vec<String> = scope_text(o)
        .split(jsjson::is_js_whitespace)
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s == "inference" {
                "user:inference".to_string()
            } else {
                s.to_string()
            }
        })
        .collect();
    !scopes.is_empty() && scopes.iter().all(|s| s == "user:inference")
}

/// `credentialModeFromOauth(oauth)`.
pub fn credential_mode_from_oauth(o: &JsValue) -> &'static str {
    let typed = first_truthy(o, &["type", "mode", "credential_mode"]);
    let labeled = typed.map(|t| normalize_credential_mode(&t.to_js_string()));
    if labeled == Some("apikey") {
        return "apikey";
    }
    let key = str_or_empty(first_truthy(
        o,
        &["api_key", "apiKey", "access_token", "accessToken"],
    ));
    if js_trim(&key).to_lowercase().starts_with("sk-ant-api03-") {
        return "apikey";
    }
    if is_official_setup_token_grant(o) {
        return "official-setup-token";
    }
    if labeled == Some("setup-token") {
        return "setup-token";
    }
    let scope = scope_text(o);
    let flavor = str_or_empty(o.get("flavor"));
    if flavor == "setup_token" || flavor == "setup-token" {
        return "setup-token";
    }
    if scope.contains("user:profile") || scope.contains("user:sessions:claude_code") {
        return "oauth";
    }
    if !scope.is_empty() && scope.contains("user:inference") {
        return "setup-token";
    }
    labeled.unwrap_or("oauth")
}

/// `resolveAuthScheme({ mode, auth_scheme })`.
pub fn resolve_auth_scheme(mode: &str, explicit: &str) -> &'static str {
    let s = js_trim(explicit).to_lowercase().replace('-', "_");
    match s.as_str() {
        "authorization_bearer" | "bearer" | "authorization" | "oauth" => "authorization_bearer",
        "x_goog_api_key" | "goog_api_key" | "gemini_api_key" => "x_goog_api_key",
        "x_api_key" | "apikey" | "api_key" => "x_api_key",
        _ => {
            if normalize_credential_mode(mode) == "apikey" {
                "x_api_key"
            } else {
                "authorization_bearer"
            }
        }
    }
}

fn number_of(v: Option<&JsValue>) -> f64 {
    match v {
        Some(JsValue::Number(n)) => *n,
        Some(JsValue::String(s)) => jsjson::js_string_to_number(s),
        Some(JsValue::Bool(b)) => f64::from(u8::from(*b)),
        Some(JsValue::Null) | None => 0.0,
        _ => f64::NAN,
    }
}

/// Inputs of one credential write besides the grant.
#[derive(Clone, Debug, Default)]
pub struct CredentialWrite {
    /// `Date.now()` (generation fallback and `expires_in`).
    pub now_ms: i64,
    /// The current file text (for `inheritSubscriptionType`), if any.
    pub previous: Option<String>,
    pub inherit_subscription_type: bool,
    /// Resolved public machine profile (`resolveCredentialPublicMachineProfile`).
    pub machine_profile: Option<JsObject>,
}

/// Build the credentials.json document for an OAuth / setup-token grant.
/// `None` = nothing to write (no access and no refresh token).
pub fn build_oauth_credentials_doc(cred: &JsValue, w: &CredentialWrite) -> Option<JsObject> {
    let mode = credential_mode_from_oauth(cred);
    if mode == "apikey" {
        return None;
    }
    let auth = resolve_auth_scheme(
        mode,
        &str_or_empty(first_truthy(cred, &["auth_scheme", "authScheme"])),
    );
    let access = str_or_empty(first_truthy(cred, &["access_token", "accessToken"]));
    let refresh = str_or_empty(first_truthy(cred, &["refresh_token", "refreshToken"]));
    if access.is_empty() && refresh.is_empty() {
        return None;
    }
    // normalizeOauth: `expires_at || expiresAt`, ms values divided down; `expires_in` only
    // when no expiry was given at all. A non-numeric expiry yields no expiresAt.
    let exp = match first_truthy(cred, &["expires_at", "expiresAt"]) {
        Some(raw) => {
            let n = number_of(Some(raw));
            if n > 10_000_000_000.0 {
                (n / 1000.0).floor()
            } else {
                n
            }
        }
        None => match cred.get("expires_in").filter(|v| v.truthy()) {
            Some(ei) => (w.now_ms as f64 / 1000.0).floor() + number_of(Some(ei)),
            None => 0.0,
        },
    };
    let id = flatten_oauth_identity(cred);
    let mut scopes: Vec<String> = match cred.get("scopes") {
        Some(JsValue::Array(a)) => a
            .iter()
            .filter(|x| x.truthy())
            .map(|x| x.to_js_string())
            .collect(),
        _ => {
            let scope = match cred.get("scope").filter(|v| v.truthy()) {
                Some(s) => s.to_js_string(),
                None => String::new(),
            };
            scope
                .split(jsjson::is_js_whitespace)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        }
    };
    if mode == "official-setup-token" {
        scopes = vec!["user:inference".into()];
    } else if mode == "setup-token" {
        scopes = scopes
            .into_iter()
            .map(|s| {
                if s == "inference" {
                    "user:inference".into()
                } else {
                    s
                }
            })
            .collect();
        if !scopes.iter().any(|s| s == "user:inference") {
            scopes = vec!["user:inference".into()];
        }
    }
    // expiresAtToMs(n.expires_at): `Number(x) || 0`, seconds become ms.
    let expires_ms = if exp == 0.0 || exp.is_nan() {
        0.0
    } else if exp < 10_000_000_000.0 {
        exp * 1000.0
    } else {
        exp
    };
    let mut previous_type = None;
    if w.inherit_subscription_type {
        if let Some(prev) = w.previous.as_deref().and_then(|t| jsjson::parse(t).ok()) {
            let po = prev.get("claudeAiOauth");
            let pick = |a: &str, b: &str| {
                js_trim(&str_or_empty(
                    po.and_then(|o| o.get(a))
                        .filter(|v| v.truthy())
                        .or_else(|| po.and_then(|o| o.get(b))),
                ))
                .to_lowercase()
            };
            let (pu, nu) = (
                pick("accountUuid", "account_uuid"),
                id.account_uuid.clone().unwrap_or_default().to_lowercase(),
            );
            let (pg, ng) = (
                pick("orgUuid", "org_uuid"),
                id.org_uuid.clone().unwrap_or_default().to_lowercase(),
            );
            if (pu.is_empty() || nu.is_empty() || pu == nu)
                && (pg.is_empty() || ng.is_empty() || pg == ng)
            {
                previous_type =
                    normalize_subscription_type(po.and_then(|o| o.get("subscriptionType")));
            }
        }
    }
    let sub = normalize_subscription_type(first_truthy(
        cred,
        &["subscription_type", "subscriptionType"],
    ))
    .or_else(|| normalize_subscription_type(cred.get("account_tier")))
    .or(previous_type);
    let mut oauth = JsObject::new();
    oauth.set("accessToken", access);
    if !refresh.is_empty() && mode != "official-setup-token" {
        oauth.set("refreshToken", refresh);
    }
    if expires_ms != 0.0 {
        oauth.set("expiresAt", expires_ms);
    }
    if let Some(u) = id.account_uuid {
        oauth.set("accountUuid", u);
    }
    if let Some(o) = id.org_uuid {
        oauth.set("orgUuid", o);
    }
    if !scopes.is_empty() {
        oauth.set(
            "scopes",
            JsValue::Array(scopes.into_iter().map(JsValue::from).collect()),
        );
    }
    if mode == "setup-token" || mode == "official-setup-token" {
        oauth.set("type", mode);
    }
    if let Some(s) = sub {
        oauth.set("subscriptionType", s);
    }
    if let Some(t) = id.rate_limit_tier {
        oauth.set("rateLimitTier", t);
    }
    // `Number(n._token_version || cred.kinGeneration || cred.kin_generation) || Date.now()`.
    let token_version = first_truthy(
        cred,
        &[
            "_token_version",
            "token_version",
            "kinGeneration",
            "kin_generation",
        ],
    );
    let mut generation = number_of(token_version);
    if generation == 0.0 || generation.is_nan() {
        generation = w.now_ms as f64;
    }
    oauth.set("kinGeneration", generation);
    let mut doc = JsObject::new();
    doc.set("type", mode);
    doc.set("authScheme", auth);
    doc.set("kinGeneration", generation);
    doc.set("claudeAiOauth", oauth);
    if let Some(mp) = &w.machine_profile {
        doc.set("machineProfile", mp.clone());
    }
    // stripSlotCredentialEmail: the document never carries an email.
    for k in ["email", "emailAddress", "email_address"] {
        doc.remove(k);
        if let Some(JsValue::Object(o)) = doc.get_mut("claudeAiOauth") {
            o.remove(k);
        }
    }
    Some(doc)
}

/// Write the document like Node: 0600 temp + rename, chown, chmod 0444, then
/// the relative `.credentials.json -> credentials.json` link (temp + rename).
pub fn write_credentials_file(
    home_dir: &str,
    doc: &JsObject,
    owner: Option<(u32, u32)>,
) -> std::io::Result<String> {
    let claude_dir = jspath::join(&[home_dir, ".claude"]);
    {
        use std::os::unix::fs::DirBuilderExt as _;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&claude_dir)?;
    }
    let file = jspath::join(&[&claude_dir, "credentials.json"]);
    if fs::symlink_metadata(&file).is_ok() {
        let _ = fs::set_permissions(&file, fs::Permissions::from_mode(0o600));
    }
    crate::vm_file::write_atomic_text(
        &file,
        &jsjson::stringify_pretty(&JsValue::Object(doc.clone())),
        Some(0o600),
    )?;
    if let Some((u, g)) = owner {
        let _ = std::os::unix::fs::chown(&file, Some(u), Some(g));
    }
    let _ = fs::set_permissions(&file, fs::Permissions::from_mode(0o444));
    let link = jspath::join(&[&claude_dir, ".credentials.json"]);
    let already = fs::read_link(&link).is_ok_and(|t| t.as_os_str() == "credentials.json");
    if !already {
        let tmp = format!("{link}.{}.tmp", crate::util::random_hex(16)?);
        std::os::unix::fs::symlink("credentials.json", &tmp)?;
        if let Some((u, g)) = owner {
            let _ = std::os::unix::fs::lchown(&tmp, Some(u), Some(g));
        }
        if let Err(e) = fs::rename(&tmp, &link) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
    }
    Ok(file)
}
