//! Credential kinds, upstream auth scheme and exchange-time identity.
//!
//! Ports `src/lib/oauth/credential-mode.mjs`, `auth-scheme.mjs` and the pure half of
//! `oauth-identity.mjs` (`flattenOauthIdentity`, `normalizeSubscriptionType`, `subscriptionTypeFromOauthRaw`).

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::js::{self, get, or, to_string, truthy};

pub const CREDENTIAL_OAUTH: &str = "oauth";
pub const CREDENTIAL_SETUP_TOKEN: &str = "setup-token";
pub const CREDENTIAL_OFFICIAL_SETUP_TOKEN: &str = "official-setup-token";
pub const CREDENTIAL_APIKEY: &str = "apikey";

pub const AUTH_SCHEME_X_API_KEY: &str = "x_api_key";
pub const AUTH_SCHEME_BEARER: &str = "authorization_bearer";
pub const AUTH_SCHEME_GOOG_API_KEY: &str = "x_goog_api_key";

/// credential-mode.mjs `normalizeCredentialMode`.
pub fn normalize_credential_mode(raw: &str) -> &'static str {
    let s = raw.trim().to_lowercase().replace('_', "-");
    match s.as_str() {
        "official-setup-token" | "office-setup-token" | "claude-setup-token" | "inference" => {
            CREDENTIAL_OFFICIAL_SETUP_TOKEN
        }
        "setup-token" => CREDENTIAL_SETUP_TOKEN,
        "apikey" | "api-key" | "console" | "console-key" => CREDENTIAL_APIKEY,
        _ => CREDENTIAL_OAUTH,
    }
}

/// `normalizeCredentialMode(v)` where `v` is any JS value (`String(raw || '')`).
pub fn normalize_mode_value(v: Option<&Value>) -> &'static str {
    normalize_credential_mode(&js::str_or_empty(v))
}

pub fn is_api_key_mode(raw: &str) -> bool {
    normalize_credential_mode(raw) == CREDENTIAL_APIKEY
}
pub fn is_setup_token_mode(raw: &str) -> bool {
    normalize_credential_mode(raw) == CREDENTIAL_SETUP_TOKEN
}
pub fn is_official_setup_token_mode(raw: &str) -> bool {
    normalize_credential_mode(raw) == CREDENTIAL_OFFICIAL_SETUP_TOKEN
}
pub fn is_any_setup_token_mode(raw: &str) -> bool {
    is_setup_token_mode(raw) || is_official_setup_token_mode(raw)
}
/// `canRefreshCredential`: only full OAuth and converted setup-token carry a refresh token.
pub fn can_refresh_credential(raw: &str) -> bool {
    !is_api_key_mode(raw) && !is_official_setup_token_mode(raw)
}
pub fn can_official_usage(raw: &str) -> bool {
    let m = normalize_credential_mode(raw);
    m == CREDENTIAL_OAUTH || m == CREDENTIAL_SETUP_TOKEN
}
pub fn can_count_tokens(raw: &str) -> bool {
    is_any_setup_token_mode(raw) || is_api_key_mode(raw)
}

static CONSOLE_KEY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^sk-ant-api03-").expect("regex"));
static SESSION_KEY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^sk-ant-sid").expect("regex"));
static OAT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^sk-ant-oat01-").expect("regex"));
static FULL_SCOPE_HINT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"user:profile|user:sessions:claude_code").expect("regex"));

pub fn looks_like_console_api_key(v: Option<&Value>) -> bool {
    CONSOLE_KEY.is_match(js::str_or_empty(v).trim())
}
pub fn looks_like_session_key(v: Option<&Value>) -> bool {
    SESSION_KEY.is_match(js::str_or_empty(v).trim())
}
pub fn looks_like_oauth_access_token(v: Option<&Value>) -> bool {
    OAT.is_match(js::str_or_empty(v).trim())
}

fn scope_text(oauth: &Value) -> String {
    if let Some(Value::Array(scopes)) = oauth.get("scopes")
        && !scopes.is_empty()
    {
        return scopes
            .iter()
            .filter(|s| truthy(Some(s)))
            .map(|s| to_string(Some(s)))
            .collect::<Vec<_>>()
            .join(" ");
    }
    js::str_or_empty(oauth.get("scope"))
}

/// `isOfficialSetupTokenGrant`.
pub fn is_official_setup_token_grant(oauth: &Value) -> bool {
    let labeled = normalize_mode_value(or(&[
        oauth.get("type"),
        oauth.get("mode"),
        oauth.get("credential_mode"),
    ]));
    if labeled == CREDENTIAL_OFFICIAL_SETUP_TOKEN {
        return true;
    }
    let source = js::str_or_empty(oauth.get("source"));
    let flavor = js::str_or_empty(oauth.get("flavor")).replace('_', "-");
    if source == "claude-setup-token" || flavor == "claude-setup-token" {
        return true;
    }
    let refresh = js::str_or_empty(or(&[oauth.get("refresh_token"), oauth.get("refreshToken")]));
    if !refresh.trim().is_empty() {
        return false;
    }
    let text = scope_text(oauth);
    let scopes: Vec<String> = text
        .split_whitespace()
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

/// `credentialModeFromOauth`.
pub fn credential_mode_from_oauth(oauth: &Value) -> &'static str {
    let typed = or(&[
        oauth.get("type"),
        oauth.get("mode"),
        oauth.get("credential_mode"),
    ]);
    let labeled = if truthy(typed) {
        Some(normalize_mode_value(typed))
    } else {
        None
    };
    if labeled == Some(CREDENTIAL_APIKEY) {
        return CREDENTIAL_APIKEY;
    }
    if looks_like_console_api_key(or(&[
        oauth.get("api_key"),
        oauth.get("apiKey"),
        oauth.get("access_token"),
        oauth.get("accessToken"),
    ])) {
        return CREDENTIAL_APIKEY;
    }
    if is_official_setup_token_grant(oauth) {
        return CREDENTIAL_OFFICIAL_SETUP_TOKEN;
    }
    if labeled == Some(CREDENTIAL_SETUP_TOKEN) {
        return CREDENTIAL_SETUP_TOKEN;
    }
    let scope = scope_text(oauth);
    let flavor = oauth.get("flavor");
    if flavor == Some(&json!("setup_token")) || flavor == Some(&json!("setup-token")) {
        return CREDENTIAL_SETUP_TOKEN;
    }
    if FULL_SCOPE_HINT.is_match(&scope) {
        return CREDENTIAL_OAUTH;
    }
    if !scope.is_empty() && scope.contains("user:inference") {
        return CREDENTIAL_SETUP_TOKEN;
    }
    labeled.unwrap_or(CREDENTIAL_OAUTH)
}

/// auth-scheme.mjs `normalizeAuthScheme`; `""` when unrecognised.
pub fn normalize_auth_scheme(raw: &str) -> &'static str {
    let s = raw.trim().to_lowercase().replace('-', "_");
    match s.as_str() {
        "authorization_bearer" | "bearer" | "authorization" | "oauth" => AUTH_SCHEME_BEARER,
        "x_goog_api_key" | "goog_api_key" | "gemini_api_key" => AUTH_SCHEME_GOOG_API_KEY,
        "x_api_key" | "apikey" | "api_key" => AUTH_SCHEME_X_API_KEY,
        _ => "",
    }
}

pub fn default_auth_scheme(mode: &str) -> &'static str {
    if normalize_credential_mode(mode) == CREDENTIAL_APIKEY {
        AUTH_SCHEME_X_API_KEY
    } else {
        AUTH_SCHEME_BEARER
    }
}

/// `resolveAuthScheme({ mode, auth_scheme })` — `explicit` is the already `||`-combined candidate.
pub fn resolve_auth_scheme(mode: &str, explicit: Option<&Value>) -> &'static str {
    let e = normalize_auth_scheme(&js::str_or_empty(explicit));
    if e.is_empty() {
        default_auth_scheme(mode)
    } else {
        e
    }
}

const SUBSCRIPTION_TYPES: [&str; 5] = ["free", "pro", "max", "team", "enterprise"];

/// oauth-identity.mjs `normalizeSubscriptionType`.
pub fn normalize_subscription_type(v: Option<&Value>) -> Option<&'static str> {
    let key = js::str_or_empty(v).trim().to_lowercase();
    SUBSCRIPTION_TYPES.iter().copied().find(|t| *t == key)
}

static SUB_MAX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(claude[_\s-]*max|max\s*20x)\b").expect("regex"));
static SUB_ENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bclaude[_\s-]*enterprise\b").expect("regex"));
static SUB_TEAM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bclaude[_\s-]*team\b").expect("regex"));
static SUB_PRO: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bclaude[_\s-]*pro\b").expect("regex"));

fn subscription_type_from_text(text: &str) -> Option<&'static str> {
    let blob = text.to_lowercase();
    if blob.is_empty() {
        return None;
    }
    if SUB_MAX.is_match(&blob) {
        return Some("max");
    }
    if SUB_ENT.is_match(&blob) {
        return Some("enterprise");
    }
    if SUB_TEAM.is_match(&blob) {
        return Some("team");
    }
    if SUB_PRO.is_match(&blob) {
        return Some("pro");
    }
    None
}

fn plan_from_profile(profile: &Value) -> Option<&'static str> {
    let empty = json!({});
    let account = profile
        .get("account")
        .filter(|v| truthy(Some(v)))
        .unwrap_or(&empty);
    let org = profile
        .get("organization")
        .filter(|v| truthy(Some(v)))
        .unwrap_or(&empty);
    let org_type = js::str_or_empty(or(&[
        org.get("organization_type"),
        profile.get("organization_type"),
    ]))
    .to_lowercase();
    let stripped = org_type
        .strip_prefix("claude_")
        .unwrap_or(&org_type)
        .to_string();
    let org_plan = normalize_subscription_type(Some(&Value::String(stripped)));
    if org_plan == Some("team") || org_plan == Some("enterprise") {
        return org_plan;
    }
    if account.get("has_claude_max") == Some(&Value::Bool(true)) || org_plan == Some("max") {
        return Some("max");
    }
    let rate_tier = js::str_or_empty(or(&[
        org.get("rate_limit_tier"),
        profile.get("rate_limit_tier"),
        profile.get("rateLimitTier"),
    ]))
    .to_lowercase();
    for tier in SUBSCRIPTION_TYPES {
        let pattern = format!("(?:^|_)claude_{tier}(?:_|$)");
        if Regex::new(&pattern).is_ok_and(|re| re.is_match(&rate_tier)) {
            return Some(tier);
        }
    }
    if org_plan.is_some() {
        return org_plan;
    }
    if account.get("has_claude_pro") == Some(&Value::Bool(true)) {
        return Some("pro");
    }
    None
}

/// `subscriptionTypeFromOauthRaw`.
pub fn subscription_type_from_oauth_raw(raw: Option<&Value>) -> Option<&'static str> {
    match raw {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => subscription_type_from_text(s),
        Some(v @ Value::Object(_)) | Some(v @ Value::Array(_)) => {
            let explicit = normalize_subscription_type(or(&[
                v.get("subscriptionType"),
                v.get("subscription_type"),
                get(v.get("claudeAiOauth"), "subscriptionType"),
            ]));
            if explicit.is_some() {
                return explicit;
            }
            for profile in [Some(v), v.get("profile"), v.get("oauth_profile")]
                .into_iter()
                .flatten()
            {
                if matches!(profile, Value::Object(_) | Value::Array(_))
                    && let Some(tier) = plan_from_profile(profile)
                {
                    return Some(tier);
                }
            }
            subscription_type_from_text(&js::str_or_empty(v.get("text")))
        }
        _ => None,
    }
}

fn first_text(values: &[Option<&Value>]) -> Option<String> {
    for v in values {
        let text = js::str_or_empty(*v);
        let t = text.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    None
}

/// Flattened identity (`flattenOauthIdentity`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OauthIdentity {
    pub email: Option<String>,
    pub account_uuid: Option<String>,
    pub org_uuid: Option<String>,
    pub subscription_type: Option<&'static str>,
    pub rate_limit_tier: Option<String>,
    pub organization_role: Option<String>,
    pub subscription_created_at: Option<String>,
}

impl OauthIdentity {
    pub fn to_value(&self) -> Value {
        let s = |v: &Option<String>| v.clone().map(Value::String).unwrap_or(Value::Null);
        json!({
            "email": s(&self.email),
            "account_uuid": s(&self.account_uuid),
            "org_uuid": s(&self.org_uuid),
            "subscription_type": self.subscription_type.map(|t| Value::String(t.into())).unwrap_or(Value::Null),
            "rate_limit_tier": s(&self.rate_limit_tier),
            "organization_role": s(&self.organization_role),
            "subscription_created_at": s(&self.subscription_created_at),
        })
    }
}

fn obj_or_empty(v: Option<&Value>) -> Value {
    match v {
        Some(o @ Value::Object(_)) => o.clone(),
        _ => Value::Object(Map::new()),
    }
}

/// oauth-identity.mjs `flattenOauthIdentity`.
pub fn flatten_oauth_identity(raw: &Value) -> OauthIdentity {
    let account = obj_or_empty(raw.get("account"));
    let organization = obj_or_empty(raw.get("organization"));
    let oauth_account = obj_or_empty(raw.get("oauth_account"));
    let profile = obj_or_empty(raw.get("profile"));
    OauthIdentity {
        email: first_text(&[
            raw.get("email"),
            raw.get("email_address"),
            raw.get("emailAddress"),
            account.get("email_address"),
            account.get("email"),
            oauth_account.get("account_email"),
            oauth_account.get("email"),
            profile.get("email"),
        ]),
        account_uuid: first_text(&[
            raw.get("account_uuid"),
            raw.get("accountUuid"),
            account.get("uuid"),
            account.get("account_uuid"),
            oauth_account.get("account_uuid"),
            profile.get("account_uuid"),
        ]),
        org_uuid: first_text(&[
            raw.get("org_uuid"),
            raw.get("orgUuid"),
            raw.get("organization_uuid"),
            organization.get("uuid"),
            organization.get("org_uuid"),
            organization.get("organization_uuid"),
            oauth_account.get("organization_uuid"),
            profile.get("organization_uuid"),
        ]),
        subscription_type: subscription_type_from_oauth_raw(Some(raw)),
        rate_limit_tier: first_text(&[
            raw.get("rate_limit_tier"),
            raw.get("rateLimitTier"),
            get(raw.get("claudeAiOauth"), "rateLimitTier"),
            organization.get("rate_limit_tier"),
            get(profile.get("organization"), "rate_limit_tier"),
            get(
                get(raw.get("oauth_profile"), "organization"),
                "rate_limit_tier",
            ),
        ]),
        organization_role: first_text(&[
            raw.get("organization_role"),
            raw.get("organizationRole"),
            get(raw.get("oauthAccount"), "organizationRole"),
        ]),
        subscription_created_at: first_text(&[
            raw.get("subscription_created_at"),
            raw.get("subscriptionCreatedAt"),
            organization.get("subscription_created_at"),
            get(profile.get("organization"), "subscription_created_at"),
        ]),
    }
}

/// Errors raised by the pure conversions (`err.code` + message in Node).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{code}: {message}")]
pub struct CodedError {
    pub code: String,
    pub message: String,
}

impl CodedError {
    pub fn new(code: &str, message: &str) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

/// credential-mode.mjs `liveOauthToSetupToken` (panel 「转为 Setup Token」: relabel only, keep refresh and expiry).
pub fn live_oauth_to_setup_token(oauth: &Value) -> Result<Value, CodedError> {
    let access = js::str_or_empty(or(&[oauth.get("access_token"), oauth.get("accessToken")]))
        .trim()
        .to_string();
    if access.is_empty() {
        return Err(CodedError::new(
            "credential_required",
            "当前槽没有可转换的 OAuth access token",
        ));
    }
    if is_api_key_mode(&js::str_or_empty(or(&[
        oauth.get("type"),
        oauth.get("mode"),
    ]))) || looks_like_console_api_key(Some(&Value::String(access.clone())))
        || looks_like_console_api_key(or(&[oauth.get("api_key"), oauth.get("apiKey")]))
    {
        return Err(CodedError::new(
            "credential_kind_mismatch",
            "Console API Key 不能转为 Setup Token",
        ));
    }
    let identity = flatten_oauth_identity(oauth);
    let scopes: Vec<Value> = match oauth.get("scopes") {
        Some(Value::Array(items)) => items.iter().filter(|s| truthy(Some(s))).cloned().collect(),
        _ => js::str_or_empty(oauth.get("scope"))
            .split_whitespace()
            .map(|s| Value::String(s.into()))
            .collect(),
    };
    let scope = if scopes.is_empty() {
        or(&[oauth.get("scope"), Some(&Value::Null)])
            .cloned()
            .unwrap_or(Value::Null)
    } else {
        Value::String(
            scopes
                .iter()
                .map(|s| to_string(Some(s)))
                .collect::<Vec<_>>()
                .join(" "),
        )
    };
    let s = |v: Option<String>| v.map(Value::String).unwrap_or(Value::Null);
    let mut out = json!({
        "type": CREDENTIAL_SETUP_TOKEN,
        "mode": CREDENTIAL_SETUP_TOKEN,
        "access_token": access,
        "refresh_token": js::str_or_empty(or(&[oauth.get("refresh_token"), oauth.get("refreshToken")])),
        "expires_at": or(&[oauth.get("expires_at"), oauth.get("expiresAt"), Some(&Value::Null)]).cloned().unwrap_or(Value::Null),
        "email": s(identity.email),
        "account_uuid": s(identity.account_uuid),
        "org_uuid": s(identity.org_uuid),
        "scope": scope,
        "scopes": scopes,
        "source": "oauth-to-setup-token",
    });
    // `auth_scheme: x || y || undefined` — undefined keys vanish from JSON.
    if let Some(v) =
        or(&[oauth.get("auth_scheme"), oauth.get("authScheme")]).filter(|v| truthy(Some(v)))
        && let Some(m) = out.as_object_mut()
    {
        m.insert("auth_scheme".into(), v.clone());
    }
    Ok(out)
}
