//! Claude Code native login terminal (`claude auth login` in the slot PTY).
//!
//! Ports oauth/claude-auth-login.mjs: `nativeLoginLaunch` (:207), the read-back script of
//! `readNativeLoginOauth` (:236) and `officialLoginCredentialToOauth` (:261). The PTY, container checks and
//! CRAG package staging belong to the slot package.

use serde_json::{Map, Value, json};

use crate::js::{self, or};
use crate::mode::{CodedError, flatten_oauth_identity};

pub const AUTH_LOGIN_SOURCE: &str = "claude-auth-login";
pub const AUTH_LOGIN_FLAVOR: &str = "claude_code";

/// `nativeLoginLaunch(bin, configDir)`: `{ cmd, env }`. A private config dir keeps a cancelled login off the
/// live grant; the login has no wall clock (the 180 s commit deadline covers the write).
pub fn native_login_launch(bin: &str, config_dir: &str) -> (Vec<String>, Vec<String>) {
    let cmd = vec![
        "/bin/sh".to_string(),
        "-c".into(),
        "umask 077; mkdir -- \"$CLAUDE_CONFIG_DIR\" || exit; \"$1\" auth login && : > \"$CLAUDE_CONFIG_DIR/complete\"".into(),
        "auth-login".into(),
        bin.into(),
    ];
    let env = [
        format!("CLAUDE_CONFIG_DIR={config_dir}"),
        "KIN_AUTH_LOGIN=1".into(),
        "BROWSER=true".into(),
        "CLAUDE_CODE_FULL_SIGN_IN_LINK=1".into(),
        "CLAUDE_CODE_USE_BEDROCK=0".into(),
        "CLAUDE_CODE_USE_VERTEX=0".into(),
        "CLAUDE_CODE_USE_FOUNDRY=0".into(),
        "ANTHROPIC_BASE_URL=".into(),
        "ANTHROPIC_API_KEY=".into(),
        "ANTHROPIC_AUTH_TOKEN=".into(),
        "CLAUDE_CODE_OAUTH_TOKEN=".into(),
        "CLAUDE_CODE_OAUTH_REFRESH_TOKEN=".into(),
    ]
    .to_vec();
    (cmd, env)
}

/// The argv `readNativeLoginOauth` runs in the slot to read the finished login back.
pub fn native_login_read_argv(config_dir: &str) -> Vec<String> {
    vec![
        "/bin/sh".into(),
        "-c".into(),
        "read_json() { [ -f \"$1\" ] && dd if=\"$1\" iflag=nofollow,nonblock bs=65537 count=1 status=none; }; [ ! -L \"$1\" ] && [ -f \"$1/complete\" ] && read_json \"$1/.credentials.json\" || exit 1; printf \"\\n\\036\\n\"; if [ -f \"$1/.claude.json\" ]; then read_json \"$1/.claude.json\"; fi".into(),
        "native-oauth-result".into(),
        config_dir.into(),
    ]
}

/// Parse the read-back output (`exitCode`, `stdout`) into the import credential.
pub fn read_native_login_result(
    exit_code: i32,
    stdout: &str,
    now_ms: i64,
) -> Result<Value, CodedError> {
    let mut doc = Value::Null;
    let mut profile = Value::Null;
    if exit_code == 0 {
        let mut parts = stdout.splitn(2, '\u{1e}');
        let credential = parts.next().unwrap_or("");
        let settings = parts.next();
        let incomplete = || {
            CodedError::new(
                "auth_login_incomplete",
                "无法读取原生 Claude Code 写入的授权凭证",
            )
        };
        doc = serde_json::from_str(credential.trim()).map_err(|_| incomplete())?;
        if let Some(s) = settings.filter(|s| !s.trim().is_empty()) {
            let parsed: Value = serde_json::from_str(s.trim()).map_err(|_| incomplete())?;
            profile = parsed.get("oauthAccount").cloned().unwrap_or(Value::Null);
        }
    }
    official_login_credential_to_oauth(&doc, &profile, now_ms)
}

/// `officialLoginCredentialToOauth(doc, profile)`: full OAuth written by the official login.
pub fn official_login_credential_to_oauth(
    doc: &Value,
    profile: &Value,
    now_ms: i64,
) -> Result<Value, CodedError> {
    let empty = json!({});
    let oauth = match doc.get("claudeAiOauth") {
        Some(o) if !o.is_null() => o,
        _ if !doc.is_null() => doc,
        _ => &empty,
    };
    let access = js::str_or_empty(or(&[oauth.get("accessToken"), oauth.get("access_token")]))
        .trim()
        .to_string();
    let refresh = js::str_or_empty(or(&[oauth.get("refreshToken"), oauth.get("refresh_token")]))
        .trim()
        .to_string();
    if access.is_empty() || refresh.is_empty() {
        return Err(CodedError::new(
            "auth_login_incomplete",
            "官方登录未写入完整 OAuth 凭证",
        ));
    }
    let scopes: Vec<Value> = match oauth.get("scopes") {
        Some(Value::Array(a)) => a.clone(),
        _ => {
            let text = js::str_or_empty(oauth.get("scope"));
            let t = text.trim();
            // `''.split(/\s+/)` is `['']`.
            if t.is_empty() {
                vec![json!("")]
            } else {
                t.split_whitespace().map(|s| json!(s)).collect()
            }
        }
    };
    if !scopes.contains(&json!("user:profile")) || !scopes.contains(&json!("user:inference")) {
        return Err(CodedError::new(
            "auth_login_scope",
            "官方登录没有拿到完整 OAuth 权限",
        ));
    }
    let expires_at = js::to_number(Some(
        or(&[
            oauth.get("expiresAt"),
            oauth.get("expires_at"),
            Some(&json!(0)),
        ])
        .unwrap_or(&json!(0)),
    ));
    let expiry_ms = if expires_at < 10_000_000_000.0 {
        expires_at * 1000.0
    } else {
        expires_at
    };
    if !expiry_ms.is_finite() || expiry_ms <= now_ms as f64 {
        return Err(CodedError::new(
            "auth_login_expired",
            "官方登录未写入有效期内的 OAuth 凭证",
        ));
    }
    let mut probe = oauth.as_object().cloned().unwrap_or_default();
    let mut put = |k: &str, v: Option<&Value>| {
        match v {
            Some(v) => probe.insert(k.into(), v.clone()),
            None => probe.shift_remove(k),
        };
    };
    put(
        "email",
        or(&[
            js::get(Some(profile), "emailAddress"),
            oauth.get("email"),
            oauth.get("emailAddress"),
            oauth.get("email_address"),
        ]),
    );
    put(
        "account_uuid",
        or(&[
            js::get(Some(profile), "accountUuid"),
            oauth.get("accountUuid"),
            oauth.get("account_uuid"),
        ]),
    );
    put(
        "org_uuid",
        or(&[
            js::get(Some(profile), "organizationUuid"),
            oauth.get("orgUuid"),
            oauth.get("org_uuid"),
        ]),
    );
    put(
        "subscription_type",
        or(&[
            oauth.get("subscriptionType"),
            oauth.get("subscription_type"),
        ]),
    );
    put(
        "rate_limit_tier",
        or(&[oauth.get("rateLimitTier"), oauth.get("rate_limit_tier")]),
    );
    let identity = flatten_oauth_identity(&Value::Object(probe));
    let mut out = Map::new();
    out.insert("access_token".into(), json!(access));
    out.insert("refresh_token".into(), json!(refresh));
    out.insert("token_type".into(), json!("Bearer"));
    out.insert("expires_at".into(), js::num((expiry_ms / 1000.0).floor()));
    out.insert(
        "scope".into(),
        json!(
            scopes
                .iter()
                .map(|s| if s.is_null() {
                    String::new()
                } else {
                    js::to_string(Some(s))
                })
                .collect::<Vec<_>>()
                .join(" ")
        ),
    );
    if let Value::Object(id) = identity.to_value() {
        for (k, v) in id {
            out.insert(k, v);
        }
    }
    out.insert("type".into(), json!("oauth"));
    out.insert("mode".into(), json!("oauth"));
    out.insert("source".into(), json!(AUTH_LOGIN_SOURCE));
    out.insert("flavor".into(), json!(AUTH_LOGIN_FLAVOR));
    Ok(Value::Object(out))
}
