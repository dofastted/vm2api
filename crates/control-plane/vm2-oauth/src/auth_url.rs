//! Browser OAuth link (PKCE paste-code), CAI and Setup Token flavors.
//!
//! Ports oauth/oauth-auth-url.mjs: `normalizeOauthFlavor` (:85), `buildAuthorizationURL` (:113),
//! `generateAuthUrl` (:120), `parseAuthCode` (:166), `linkCredentialFromToken` (:239) and the session checks of
//! `exchangeAuthCode` (:269). The exchange itself is `kin-oauth-auth exchange_code` ([`crate::oauth_auth`]).
//! Sessions live in memory only (30 min, at most 1000), like Node.

use std::collections::VecDeque;
use std::sync::{LazyLock, Mutex};

use base64::Engine;
use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::contract::{BROWSER_OAUTH_SCOPE, CAI_AUTHORIZE_URL, CLIENT_ID, REDIRECT_URI};
use crate::js::{self, or, truthy};
use crate::mode::{CodedError, flatten_oauth_identity};

pub const SESSION_TTL_MS: i64 = 30 * 60 * 1000;
pub const MAX_OAUTH_SESSIONS: usize = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flavor {
    Cai,
    SetupToken,
}

impl Flavor {
    pub fn as_str(self) -> &'static str {
        match self {
            Flavor::Cai => "cai",
            Flavor::SetupToken => "setup_token",
        }
    }
    fn source(self) -> &'static str {
        match self {
            Flavor::Cai => "oauth-auth-url",
            Flavor::SetupToken => "oauth-setup-token",
        }
    }
}

/// `oauthFlavorSpec(normalizeOauthFlavor(raw))`; Claude Code flavor must use the native terminal.
pub fn flavor_spec(raw: Option<&str>) -> Result<Flavor, CodedError> {
    let key = raw.unwrap_or("cai").trim().to_lowercase().replace('-', "_");
    let key = if key.is_empty() {
        "cai".to_string()
    } else {
        key
    };
    match key.as_str() {
        "claude_code" | "cc" | "official" => Err(CodedError::new(
            "native_login_required",
            "Claude Code 授权须在槽位原生终端完成",
        )),
        "setup_token" | "inference" => Ok(Flavor::SetupToken),
        _ => Ok(Flavor::Cai),
    }
}

/// `encodeURIComponent`.
pub fn encode_uri_component(s: &str) -> String {
    const SET: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'_')
        .remove(b'.')
        .remove(b'!')
        .remove(b'~')
        .remove(b'*')
        .remove(b'\'')
        .remove(b'(')
        .remove(b')');
    percent_encoding::utf8_percent_encode(s, SET).to_string()
}

/// `buildAuthorizationURL(state, codeChallenge, scope, flavor)` (both flavors share the CAI consent page).
pub fn build_authorization_url(state: &str, code_challenge: &str, scope: &str) -> String {
    let redirect = encode_uri_component(REDIRECT_URI);
    let scope = encode_uri_component(if scope.is_empty() {
        BROWSER_OAUTH_SCOPE
    } else {
        scope
    })
    .replace("%20", "+");
    format!(
        "{CAI_AUTHORIZE_URL}?code=true&client_id={CLIENT_ID}&response_type=code&redirect_uri={redirect}&scope={scope}&code_challenge={code_challenge}&code_challenge_method=S256&state={state}"
    )
}

fn b64url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// S256 challenge of a verifier.
pub fn code_challenge(verifier: &str) -> String {
    b64url(&Sha256::digest(verifier.as_bytes()))
}

fn random_bytes(n: usize) -> Vec<u8> {
    use std::io::Read;
    let mut buf = vec![0u8; n];
    if std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .is_err()
    {
        // /dev/urandom always exists on the supported hosts; uuid v4 (getrandom) as a fallback.
        for chunk in buf.chunks_mut(16) {
            let u = uuid::Uuid::new_v4();
            chunk.copy_from_slice(&u.as_bytes()[..chunk.len()]);
        }
    }
    buf
}

#[derive(Debug, Clone)]
pub struct AuthSession {
    pub session_id: String,
    pub state: String,
    pub code_verifier: String,
    pub flavor: Flavor,
    pub scope: String,
    pub redirect_uri: String,
    pub source: String,
    /// Exit at authorize time (audit only; the exchange resolves its own exit).
    pub proxy_url: String,
    pub vm_id: String,
    pub created_at: i64,
}

/// `generateAuthUrl` result.
#[derive(Debug, Clone, PartialEq)]
pub struct AuthLink {
    pub auth_url: String,
    pub session_id: String,
    pub expires_at: i64,
    pub vm_id: String,
    pub flavor: &'static str,
}

/// The in-memory PKCE session table.
#[derive(Default)]
pub struct AuthUrlSessions {
    sessions: Mutex<VecDeque<AuthSession>>,
}

impl AuthUrlSessions {
    pub fn new() -> Self {
        Self::default()
    }

    fn sweep(list: &mut VecDeque<AuthSession>, now: i64) {
        list.retain(|s| now - s.created_at <= SESSION_TTL_MS);
    }

    /// `generateAuthUrl({ vmId, proxyUrl, flavor })`; `proxy_url: None` = no bound exit (refused).
    pub fn generate(
        &self,
        vm_id: &str,
        proxy_url: Option<&str>,
        flavor: Option<&str>,
        now_ms: i64,
    ) -> Result<AuthLink, CodedError> {
        let state = b64url(&random_bytes(32));
        let verifier = b64url(&random_bytes(32));
        let session_id = hex::encode(random_bytes(16));
        self.generate_with(
            vm_id, proxy_url, flavor, now_ms, state, verifier, session_id,
        )
    }

    /// `generate` with fixed randomness (golden tests).
    #[allow(clippy::too_many_arguments)]
    pub fn generate_with(
        &self,
        vm_id: &str,
        proxy_url: Option<&str>,
        flavor: Option<&str>,
        now_ms: i64,
        state: String,
        code_verifier: String,
        session_id: String,
    ) -> Result<AuthLink, CodedError> {
        let mut list = self.sessions.lock().unwrap_or_else(|p| p.into_inner());
        Self::sweep(&mut list, now_ms);
        if vm_id.is_empty() {
            return Err(CodedError::new(
                "vm_required",
                "vm_id required (先创建虚拟机)",
            ));
        }
        // `''` is local egress (bound, direct); only "no exit at all" is refused.
        let Some(proxy) = proxy_url.filter(|p| p.is_empty() || !p.trim().is_empty()) else {
            return Err(CodedError::new(
                "proxy_required",
                "虚拟机未绑定 SOCKS5，请先分配代理再生成授权链接",
            ));
        };
        let flavor = flavor_spec(flavor)?;
        let challenge = code_challenge(&code_verifier);
        while list.len() >= MAX_OAUTH_SESSIONS {
            list.pop_front();
        }
        list.push_back(AuthSession {
            session_id: session_id.clone(),
            state: state.clone(),
            code_verifier,
            flavor,
            scope: BROWSER_OAUTH_SCOPE.into(),
            redirect_uri: REDIRECT_URI.into(),
            source: flavor.source().into(),
            proxy_url: proxy.to_string(),
            vm_id: vm_id.to_string(),
            created_at: now_ms,
        });
        Ok(AuthLink {
            auth_url: build_authorization_url(&state, &challenge, BROWSER_OAUTH_SCOPE),
            session_id,
            expires_at: now_ms + SESSION_TTL_MS,
            vm_id: vm_id.to_string(),
            flavor: flavor.as_str(),
        })
    }

    pub fn peek(&self, session_id: &str, now_ms: i64) -> Option<AuthSession> {
        let mut list = self.sessions.lock().unwrap_or_else(|p| p.into_inner());
        Self::sweep(&mut list, now_ms);
        list.iter().find(|s| s.session_id == session_id).cloned()
    }

    /// The checks of `exchangeAuthCode` before the helper runs. Returns the session (still stored) and the
    /// `exchange_code` inputs `(code, code_verifier, state, redirect_uri, runtime_mode)`.
    pub fn begin_exchange(
        &self,
        session_id: &str,
        code: &str,
        vm_id: Option<&str>,
        exec_vm_id: Option<&str>,
        now_ms: i64,
    ) -> Result<(AuthSession, ExchangeInput), CodedError> {
        let list = {
            let mut l = self.sessions.lock().unwrap_or_else(|p| p.into_inner());
            Self::sweep(&mut l, now_ms);
            l.iter().find(|s| s.session_id == session_id).cloned()
        };
        let Some(session) = list else {
            return Err(CodedError::new(
                "session_expired",
                "授权会话不存在或已过期，请重新生成授权链接",
            ));
        };
        if let Some(v) = vm_id.filter(|v| !v.is_empty())
            && !session.vm_id.is_empty()
            && session.vm_id != v
        {
            return Err(CodedError::new(
                "session_vm_mismatch",
                "授权会话与当前虚拟机不匹配",
            ));
        }
        if let Some(e) = exec_vm_id
            && e != session.vm_id
        {
            return Err(CodedError::new(
                "session_vm_mismatch",
                "授权会话与目标执行虚拟机不匹配",
            ));
        }
        let parsed = parse_auth_code(code);
        if parsed.code.is_empty() {
            return Err(match parsed.reason {
                Some("authorize_url") => CodedError::new(
                    "code_required",
                    "请粘贴授权完成后的回调链接或授权码，不要粘贴授权链接本身",
                ),
                Some("missing_code_param") | Some("invalid_url") => CodedError::new(
                    "code_required",
                    "回调链接无效或缺少 code 参数，请粘贴完整回调链接或 code#state",
                ),
                _ => CodedError::new("code_required", "请粘贴授权码或回调链接"),
            });
        }
        if session.flavor == Flavor::SetupToken
            && !parsed.state.is_empty()
            && parsed.state != session.state
        {
            return Err(CodedError::new(
                "state_mismatch",
                "授权 state 不匹配，请重新生成授权链接",
            ));
        }
        // Full OAuth paste codes carry the provider's exchange state; PKCE binds the code to this session.
        let state = if session.flavor == Flavor::SetupToken {
            if parsed.state.is_empty() {
                session.state.clone()
            } else {
                parsed.state.clone()
            }
        } else {
            parsed.state.clone()
        };
        let input = ExchangeInput {
            code: parsed.code,
            code_verifier: session.code_verifier.clone(),
            state,
            redirect_uri: session.redirect_uri.clone(),
            runtime_mode: if session.flavor == Flavor::SetupToken {
                "setup-token"
            } else {
                "oauth"
            },
        };
        Ok((session, input))
    }

    /// The exchange finished (either way Node deletes the session only after a successful helper run).
    pub fn finish(&self, session_id: &str) {
        let mut list = self.sessions.lock().unwrap_or_else(|p| p.into_inner());
        list.retain(|s| s.session_id != session_id);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExchangeInput {
    pub code: String,
    pub code_verifier: String,
    pub state: String,
    pub redirect_uri: String,
    pub runtime_mode: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCode {
    pub code: String,
    pub state: String,
    pub reason: Option<&'static str>,
}

static PASTE_KEYS: LazyLock<Regex> = LazyLock::new(|| Regex::new("\x1b\\[20[01]~").expect("regex"));
static HTTP_URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^https?://").expect("regex"));
static AUTHORIZE_PATH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)/oauth/authorize(?:/|$)").expect("regex"));
static CODE_PARAM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|[?&])code=").expect("regex"));

fn search_param(query: &str, key: &str) -> Option<String> {
    url::form_urlencoded::parse(query.as_bytes())
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
}

fn safe_decode(part: &str) -> String {
    percent_encoding::percent_decode_str(part)
        .decode_utf8()
        .map(|c| c.into_owned())
        .unwrap_or_else(|_| part.to_string())
}

/// `parseAuthCode(fullCode)`.
pub fn parse_auth_code(full: &str) -> ParsedCode {
    let raw = PASTE_KEYS.replace_all(full, "").trim().to_string();
    let none = |reason| ParsedCode {
        code: String::new(),
        state: String::new(),
        reason: Some(reason),
    };
    if raw.is_empty() {
        return ParsedCode {
            code: String::new(),
            state: String::new(),
            reason: None,
        };
    }
    if HTTP_URL.is_match(&raw) {
        let Ok(u) = url::Url::parse(&raw) else {
            return none("invalid_url");
        };
        if AUTHORIZE_PATH.is_match(u.path()) {
            return none("authorize_url");
        }
        let q = u.query().unwrap_or("");
        if let Some(code) = search_param(q, "code")
            .map(|c| c.trim().to_string())
            .filter(|c| !c.is_empty())
        {
            return ParsedCode {
                code,
                state: search_param(q, "state")
                    .unwrap_or_default()
                    .trim()
                    .to_string(),
                reason: None,
            };
        }
        if let Some(frag) = u.fragment().filter(|f| !f.is_empty())
            && let Some(code) = search_param(frag, "code")
                .map(|c| c.trim().to_string())
                .filter(|c| !c.is_empty())
        {
            return ParsedCode {
                code,
                state: search_param(frag, "state")
                    .unwrap_or_default()
                    .trim()
                    .to_string(),
                reason: None,
            };
        }
        return none("missing_code_param");
    }
    let hash = raw.find('#');
    if let Some(h) = hash
        && !CODE_PARAM.is_match(&raw)
    {
        return ParsedCode {
            code: safe_decode(&raw[..h]).trim().to_string(),
            state: safe_decode(&raw[h + 1..]).trim().to_string(),
            reason: None,
        };
    }
    if CODE_PARAM.is_match(&raw) {
        let query = raw.strip_prefix('?').unwrap_or(&raw);
        let (search, frag) = match query.split_once('#') {
            Some((a, b)) => (a, b.split('#').next().unwrap_or("")),
            None => (query, ""),
        };
        let code = search_param(search, "code")
            .filter(|c| !c.is_empty())
            .or_else(|| {
                (!frag.is_empty())
                    .then(|| search_param(frag, "code"))
                    .flatten()
            })
            .unwrap_or_default()
            .trim()
            .to_string();
        let state = search_param(search, "state")
            .filter(|c| !c.is_empty())
            .or_else(|| {
                (!frag.is_empty())
                    .then(|| search_param(frag, "state"))
                    .flatten()
            })
            .unwrap_or_default()
            .trim()
            .to_string();
        if !code.is_empty() {
            return ParsedCode {
                code,
                state,
                reason: None,
            };
        }
    }
    if let Some(h) = hash {
        return ParsedCode {
            code: safe_decode(&raw[..h]).trim().to_string(),
            state: safe_decode(&raw[h + 1..]).trim().to_string(),
            reason: None,
        };
    }
    ParsedCode {
        code: raw,
        state: String::new(),
        reason: None,
    }
}

/// `linkCredentialFromToken(token, session)`: the credential handed to the import commit.
pub fn link_credential_from_token(
    token: &Value,
    flavor: Flavor,
    scope: &str,
    now_ms: i64,
) -> Value {
    let identity = flatten_oauth_identity(token);
    let expires_in = js::num_or_zero(token.get("expires_in"));
    let now = (now_ms as f64 / 1000.0).floor();
    let mut out = token.as_object().cloned().unwrap_or_default();
    let pick = |id: Option<String>, k: &str| -> Value {
        match id {
            Some(v) => Value::String(v),
            None => token.get(k).cloned().unwrap_or(Value::Null),
        }
    };
    let set = |m: &mut serde_json::Map<String, Value>, k: &str, v: Value| {
        // `undefined` values vanish from JSON.
        if token.get(k).is_none() && v.is_null() && !matches!(k, "access_token") {
            m.shift_remove(k);
        } else {
            m.insert(k.to_string(), v);
        }
    };
    set(
        &mut out,
        "access_token",
        token.get("access_token").cloned().unwrap_or(Value::Null),
    );
    if token.get("access_token").is_none() {
        out.shift_remove("access_token");
    }
    out.insert(
        "refresh_token".into(),
        or(&[token.get("refresh_token"), Some(&json!(""))])
            .cloned()
            .unwrap_or(json!("")),
    );
    out.insert(
        "token_type".into(),
        or(&[token.get("token_type"), Some(&json!("Bearer"))])
            .cloned()
            .unwrap_or(json!("Bearer")),
    );
    out.insert("expires_in".into(), js::num(expires_in));
    let expires_at = if truthy(token.get("expires_at")) {
        token["expires_at"].clone()
    } else {
        js::num(now + expires_in)
    };
    out.insert("expires_at".into(), expires_at);
    out.insert(
        "scope".into(),
        if truthy(token.get("scope")) {
            token["scope"].clone()
        } else {
            json!(scope)
        },
    );
    set(&mut out, "email", pick(identity.email.clone(), "email"));
    set(
        &mut out,
        "email_address",
        pick(identity.email.clone(), "email_address"),
    );
    set(
        &mut out,
        "account_uuid",
        pick(identity.account_uuid.clone(), "account_uuid"),
    );
    set(
        &mut out,
        "org_uuid",
        pick(identity.org_uuid.clone(), "org_uuid"),
    );
    set(
        &mut out,
        "subscription_type",
        identity
            .subscription_type
            .map(|t| json!(t))
            .unwrap_or_else(|| {
                token
                    .get("subscription_type")
                    .cloned()
                    .unwrap_or(Value::Null)
            }),
    );
    set(
        &mut out,
        "rate_limit_tier",
        pick(identity.rate_limit_tier.clone(), "rate_limit_tier"),
    );
    set(
        &mut out,
        "organization_role",
        pick(identity.organization_role.clone(), "organization_role"),
    );
    set(
        &mut out,
        "subscription_created_at",
        pick(
            identity.subscription_created_at.clone(),
            "subscription_created_at",
        ),
    );
    out.insert("source".into(), json!(flavor.source()));
    out.insert("flavor".into(), json!(flavor.as_str()));
    Value::Object(out)
}
