//! Setup Token: the official one-year `claude setup-token` (inference only, no refresh) and the pasted token.
//!
//! The slot package owns the PTY session. The panel's 「转为 Setup Token」 uses
//! [`crate::mode::live_oauth_to_setup_token`].

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};

use crate::mode::{AUTH_SCHEME_BEARER, CodedError};

pub const SETUP_TOKEN_SOURCE: &str = "claude-setup-token";
pub const SETUP_TOKEN_FLAVOR: &str = "claude_setup_token";

pub fn setup_token_session_dir(project_root: &Path, vm_id: &str) -> PathBuf {
    project_root
        .join("vms")
        .join(vm_id)
        .join("run")
        .join("setup-token")
}

static OAT_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^sk-ant-oat01-").expect("regex"));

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
