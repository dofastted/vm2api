//! Setup Token: the official one-year `claude setup-token` (inference only, no refresh) and the pasted token.
//!
//! Ports oauth/claude-setup-token.mjs: `extractSetupTokenAuthUrl` (:41), `extractSetupTokenValue` (:55),
//! `pickPreferredSetupToken` (:63), `looksLikeOfficialSetupToken` (:77), `officialSetupTokenToOauth` (:101),
//! the env of `buildClaudeSetupTokenLaunch` (:245) and `setupTokenSessionDir` (:37). The PTY session itself is
//! the slot package's. The panel's 「转为 Setup Token」 is [`crate::mode::live_oauth_to_setup_token`].

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};

use crate::mode::{AUTH_SCHEME_BEARER, CodedError};

pub const SETUP_TOKEN_SESSION_TTL_MS: i64 = 30 * 60 * 1000;
pub const SETUP_TOKEN_SOURCE: &str = "claude-setup-token";
pub const SETUP_TOKEN_FLAVOR: &str = "claude_setup_token";

pub fn setup_token_session_dir(project_root: &Path, vm_id: &str) -> PathBuf {
    project_root
        .join("vms")
        .join(vm_id)
        .join("run")
        .join("setup-token")
}

static OSC_LINK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new("\x1b\\]8;[^;\x07\x1b]*;(https://(?:claude\\.com/cai|claude\\.ai|platform\\.claude\\.com)/oauth/authorize\\?[^\x07\x1b]+)(?:\x07|\x1b\\\\)").expect("regex")
});
static ANSI: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new("\x1b(?:\\[[0-9;]*[A-Za-z]|\\][^\x07\x1b]*(?:\x07|\x1b\\\\))").expect("regex")
});
static AUTH_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"https://(?:claude\.com/cai|claude\.ai|platform\.claude\.com)/oauth/authorize\?[A-Za-z0-9_\-.=&%+]+").expect("regex")
});
static ANSI_LAZY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new("\x1b(?:\\[[0-9;]*[A-Za-z]|].*?(?:\x07|\x1b\\\\))").expect("regex")
});
static OAT_VALUE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)sk-ant-oat01-[A-Za-z0-9._~+/-]{80,}=*").expect("regex"));
static TRAIL_PUNCT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[.,;:]+$").expect("regex"));
static OAT_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^sk-ant-oat01-").expect("regex"));

pub fn extract_setup_token_auth_url(raw: &str) -> String {
    if let Some(c) = OSC_LINK.captures(raw).and_then(|c| c.get(1)) {
        return c.as_str().trim().to_string();
    }
    let stripped = ANSI.replace_all(raw, "").replace('\r', "");
    let compact: String = stripped.chars().filter(|c| !c.is_whitespace()).collect();
    AUTH_URL
        .find(&compact)
        .map(|m| m.as_str().to_string())
        .unwrap_or_default()
}

pub fn extract_setup_token_value(raw: &str) -> String {
    let stripped = ANSI_LAZY.replace_all(raw, "");
    let compact: String = stripped.chars().filter(|c| !c.is_whitespace()).collect();
    OAT_VALUE
        .find(&compact)
        .map(|m| TRAIL_PUNCT.replace(m.as_str(), "").into_owned())
        .unwrap_or_default()
}

fn compact(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .trim()
        .to_string()
}

/// `looksLikeOfficialSetupToken`: `sk-ant-oat01-` and at least 100 chars.
pub fn looks_like_official_setup_token(value: &str) -> bool {
    let s = compact(value);
    OAT_PREFIX.is_match(&s) && s.encode_utf16().count() >= 100
}

pub fn pick_preferred_setup_token(from_disk: &str, rest: &[&str]) -> String {
    let disk = compact(from_disk);
    if looks_like_official_setup_token(&disk) {
        return disk;
    }
    rest.iter()
        .map(|v| compact(v))
        .find(|t| looks_like_official_setup_token(t))
        .unwrap_or_default()
}

/// `officialSetupTokenToOauth(token, extra)`.
pub fn official_setup_token_to_oauth(
    token: &str,
    extra: Option<&Value>,
    now_ms: i64,
) -> Result<Value, CodedError> {
    let access = compact(token);
    if !looks_like_official_setup_token(&access) {
        return Err(CodedError::new(
            "setup_token_invalid",
            "需要官方 claude setup-token 打印的一年期 sk-ant-oat01-…",
        ));
    }
    let mut out = json!({
        "type": "official-setup-token",
        "mode": "official-setup-token",
        "access_token": access,
        "refresh_token": "",
        "expires_at": now_ms + 365 * 24 * 60 * 60 * 1000,
        "scope": "user:inference",
        "scopes": ["user:inference"],
        "source": SETUP_TOKEN_SOURCE,
        "flavor": SETUP_TOKEN_FLAVOR,
        "auth_scheme": AUTH_SCHEME_BEARER,
    });
    if let (Some(Value::Object(e)), Some(m)) = (extra, out.as_object_mut()) {
        for (k, v) in e {
            m.insert(k.clone(), v.clone());
        }
    }
    Ok(out)
}

/// Inputs of `buildClaudeSetupTokenLaunch` the slot package resolves (`slotHome`, `slotUser`, timezone, locale).
pub struct SetupTokenLaunch<'a> {
    pub user_home: &'a str,
    pub user_name: &'a str,
    pub timezone: Option<&'a str>,
    pub locale: Option<&'a str>,
    pub official_cli_version: &'a str,
}

/// The env of the in-slot `claude setup-token` (the CLI only re-reads the projected credential:
/// `CLAUDE_CODE_HOST_REFRESH=1`, it never refreshes).
pub fn setup_token_launch_env(l: &SetupTokenLaunch<'_>) -> Vec<String> {
    let home = l.user_home;
    let locale = l.locale.filter(|s| !s.is_empty()).unwrap_or("en_US.UTF-8");
    vec![
        format!("HOME={home}"),
        format!("USER={}", l.user_name),
        format!("LOGNAME={}", l.user_name),
        format!("TMPDIR={home}/.cache/tmp"),
        format!(
            "TZ={}",
            l.timezone.filter(|s| !s.is_empty()).unwrap_or("UTC")
        ),
        format!("LANG={locale}"),
        format!("LC_ALL={locale}"),
        format!("PATH={home}/.local/bin:/usr/bin:/bin"),
        "CLAUDE_CODE_HOST_REFRESH=1".into(),
        format!("CLAUDE_CODE_VERSION={}", l.official_cli_version),
        "USER_TYPE=external".into(),
        "KIN_SETUP_TOKEN=1".into(),
        "CLAUDE_CODE_FULL_SIGN_IN_LINK=1".into(),
        "CLAUDE_CODE_USE_BEDROCK=0".into(),
        "CLAUDE_CODE_USE_VERTEX=0".into(),
        "DISABLE_TELEMETRY=1".into(),
        "DO_NOT_TRACK=1".into(),
        "ANTHROPIC_BASE_URL=".into(),
        "ANTHROPIC_API_KEY=".into(),
        "ANTHROPIC_AUTH_TOKEN=".into(),
        "CLAUDE_CODE_OAUTH_TOKEN=".into(),
        "TERM=xterm-256color".into(),
        "COLUMNS=220".into(),
        "LINES=40".into(),
    ]
}
