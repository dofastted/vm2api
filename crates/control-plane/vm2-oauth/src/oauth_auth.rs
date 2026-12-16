//! `kin-oauth-auth` (Go, Chrome TLS): the code exchange and the cookie (sessionKey) import.
//!
//! Ports oauth/cookie-auth.mjs (`runNativeOAuthAuthService` :37, `exchangeTokenViaCookieAuth` :334,
//! `sessionKeyToOAuth` :412, `extractOAuthCodeFromRedirect` :140, `parseFullCode` :318,
//! `classifyImportHelperOutput` :217, `publicImportError` :241, `panelImportErrorPayload` :285) and
//! oauth/guest-oauth-helper.mjs `runGuestOAuthAuthService` (:142: in-slot env, stdin, output checks).
//!
//! The token endpoint is reached only by the Go helper; vm2d builds the stdin payload and reads the answer.
//! Where it runs (controller vs in the slot) is the slot package's decision (`prepareSlotOAuth`), passed in
//! as [`AuthContext`].

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::contract::{FULL_OAUTH_SCOPE, OAUTH_REQUEST_TIMEOUT_MS, REDIRECT_URI};
use crate::js::{self, or, truthy};
use crate::mode::CodedError;
use crate::process::{self, Captured};
use crate::worker::{AttemptEvent, AttemptTelemetry};

/// `max(timeout_ms * 9, 120 s)`: token + six follow-up hops + browser stage + startup.
pub fn helper_timeout_ms(timeout_ms: Option<f64>) -> u64 {
    match timeout_ms {
        Some(t) if t.is_finite() && t > 0.0 => (t * 9.0).max(120_000.0) as u64,
        _ => (OAUTH_REQUEST_TIMEOUT_MS as f64 * 9.0).max(120_000.0) as u64,
    }
}

/// `redact(s, 12)` (cookie-auth.mjs).
fn redact(s: &str) -> String {
    let n = s.encode_utf16().count();
    if n <= 24 {
        return format!("{}...", js::slice_utf16(s, 4));
    }
    let units: Vec<u16> = s.encode_utf16().collect();
    format!(
        "{}...{}",
        String::from_utf16_lossy(&units[..12]),
        String::from_utf16_lossy(&units[units.len() - 8..])
    )
}

/// The `session_key` payload (`sessionKeyToOAuth`). `captcha` = `routing.oauth.captcha_solver` (setup-token only).
pub fn session_key_payload(
    session_key: &str,
    inference: bool,
    captcha: Option<(&str, &str)>,
    timeout_ms: u64,
) -> Result<Value, CodedError> {
    let sk = session_key.trim();
    let sk = sk.strip_prefix(['\'', '"']).unwrap_or(sk);
    let sk = sk.strip_suffix(['\'', '"']).unwrap_or(sk);
    if !sk.starts_with("sk-ant-sid") {
        // Node throws a plain Error here; the route classifies it as cookie_auth_failed.
        return Err(CodedError::new(
            "cookie_auth_failed",
            &format!("expected sk-ant-sid* sessionKey, got: {}", redact(sk)),
        ));
    }
    let mut p = Map::new();
    p.insert("operation".into(), json!("session_key"));
    p.insert("session_key".into(), json!(sk));
    p.insert("scope".into(), json!(FULL_OAUTH_SCOPE));
    p.insert(
        "runtime_mode".into(),
        json!(if inference { "setup-token" } else { "oauth" }),
    );
    p.insert("timeout_ms".into(), json!(timeout_ms));
    if inference && let Some((base_url, client_key)) = captcha {
        let (b, k) = (base_url.trim(), client_key.trim());
        if !b.is_empty() || !k.is_empty() {
            p.insert(
                "captcha_solver".into(),
                json!({ "base_url": b, "client_key": k }),
            );
        }
    }
    Ok(Value::Object(p))
}

/// `extractOAuthCodeFromRedirect` for a string (`new URL(value, REDIRECT_URI)`).
pub fn extract_oauth_code_from_redirect(raw: &str) -> Option<(String, String)> {
    if raw.is_empty() {
        return None;
    }
    let base = url::Url::parse(REDIRECT_URI).ok()?;
    match base.join(raw) {
        Ok(u) => {
            let q = |u: &url::Url, k: &str| {
                u.query_pairs()
                    .find(|(n, _)| n == k)
                    .map(|(_, v)| v.into_owned())
            };
            if let Some(code) = q(&u, "code").filter(|c| !c.is_empty()) {
                return Some((code, q(&u, "state").unwrap_or_default()));
            }
            if let Some(frag) = u.fragment().filter(|f| !f.is_empty()) {
                let pairs: Vec<(String, String)> = url::form_urlencoded::parse(frag.as_bytes())
                    .into_owned()
                    .collect();
                let get = |k: &str| pairs.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
                if let Some(code) = get("code").filter(|c| !c.is_empty()) {
                    return Some((code, get("state").unwrap_or_default()));
                }
            }
            None
        }
        Err(_) => {
            static CODE: LazyLock<Regex> =
                LazyLock::new(|| Regex::new(r"[?&#]code=([^&#\s]+)").expect("regex"));
            let m = CODE.captures(raw)?.get(1)?.as_str();
            let decoded = percent_encoding::percent_decode_str(m)
                .decode_utf8()
                .ok()?
                .into_owned();
            Some((decoded, String::new()))
        }
    }
}

static PASTE_KEYS: LazyLock<Regex> = LazyLock::new(|| Regex::new("\x1b\\[20[01]~").expect("regex"));
static AUTHORIZE_PATH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)/oauth/authorize(?:/|$)").expect("regex"));
static AUTHORIZE_RAW: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)/oauth/authorize(?:[/?#]|$)").expect("regex"));
static HTTP_URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^https?://").expect("regex"));

/// `parseFullCode(code, state)` (cookie-auth.mjs:318): what reaches the helper's `code`/`state`.
pub fn parse_full_code(code: &str, state: &str) -> (String, String) {
    let raw = PASTE_KEYS.replace_all(code, "").trim().to_string();
    if HTTP_URL.is_match(&raw) {
        match url::Url::parse(&raw) {
            Ok(u) => {
                if AUTHORIZE_PATH.is_match(u.path()) {
                    return (String::new(), state.to_string());
                }
            }
            Err(_) => {
                if AUTHORIZE_RAW.is_match(&raw) {
                    return (String::new(), state.to_string());
                }
            }
        }
        return match extract_oauth_code_from_redirect(&raw) {
            Some((c, s)) => (c, if s.is_empty() { state.to_string() } else { s }),
            None => (String::new(), state.to_string()),
        };
    }
    match raw.find('#') {
        None => (raw, state.to_string()),
        Some(i) => (raw[..i].to_string(), raw[i + 1..].to_string()),
    }
}

/// The `exchange_code` payload (`exchangeTokenViaCookieAuth`).
pub fn exchange_code_payload(
    code: &str,
    code_verifier: &str,
    state: &str,
    redirect_uri: Option<&str>,
    runtime_mode: &str,
    timeout_ms: u64,
) -> Value {
    let (code, state) = parse_full_code(code, state);
    json!({
        "operation": "exchange_code",
        "code": code,
        "code_verifier": code_verifier,
        "state": state,
        "redirect_uri": redirect_uri.filter(|r| !r.is_empty()).unwrap_or(REDIRECT_URI),
        "runtime_mode": runtime_mode,
        "timeout_ms": timeout_ms,
    })
}

/// `sessionKeyToOAuth`'s relabel of the helper credential.
pub fn session_key_result(cred: &Value, inference: bool) -> Value {
    let mut out = cred.as_object().cloned().unwrap_or_default();
    let typed = if inference {
        json!("setup-token")
    } else {
        or(&[cred.get("type"), Some(&json!("oauth"))])
            .cloned()
            .unwrap_or(json!("oauth"))
    };
    let mode = if inference {
        json!("setup-token")
    } else {
        or(&[cred.get("mode"), Some(&json!("oauth"))])
            .cloned()
            .unwrap_or(json!("oauth"))
    };
    out.insert("type".into(), typed);
    out.insert("mode".into(), mode);
    out.insert(
        "scope".into(),
        or(&[cred.get("scope"), Some(&json!(FULL_OAUTH_SCOPE))])
            .cloned()
            .unwrap_or(json!(FULL_OAUTH_SCOPE)),
    );
    out.insert(
        "source".into(),
        or(&[cred.get("source"), Some(&json!("sessionKey-cookie-auth"))])
            .cloned()
            .unwrap_or(json!("sessionKey-cookie-auth")),
    );
    Value::Object(out)
}

/// Where the helper runs (`prepareSlotOAuth`'s answer).
#[derive(Debug, Clone)]
pub enum AuthContext {
    /// Native node or legacy kernel: on the controller, through this exit (`''` = local egress).
    Controller { proxy_url: String },
    /// In the slot (kernel declares telemetry_ready): `CLAUDE_CONFIG_DIR` and its HOME inside the guest.
    Guest {
        vm_id: String,
        config_dir: String,
        home: String,
        user: String,
        exec_user: Option<String>,
        bin: String,
        claude_version: String,
    },
}

/// The `bin/kin-oauth-auth` path on the controller (`KIN_OAUTH_AUTH_BIN`, must exist).
pub fn resolve_oauth_auth_bin(project_root: &Path) -> Option<PathBuf> {
    if let Ok(v) = std::env::var("KIN_OAUTH_AUTH_BIN")
        && !v.trim().is_empty()
        && Path::new(v.trim()).exists()
    {
        return Some(PathBuf::from(v.trim()));
    }
    [
        project_root.join("bin").join("kin-oauth-auth"),
        PathBuf::from("/opt/vm2api/bin/kin-oauth-auth"),
        PathBuf::from("/opt/kin-gateway/bin/kin-oauth-auth"),
    ]
    .into_iter()
    .find(|p| p.exists())
}

fn last_line_object(stdout: &str) -> Option<Value> {
    match process::last_json_line(stdout) {
        Some(v @ Value::Object(_)) => Some(v),
        _ => None,
    }
}

/// Controller run (`runNativeOAuthAuthService`): no argv, stdin = payload + `proxy_url`, one JSON line back.
/// `env: None` inherits the environment (Node passes `process.env`).
pub async fn run_native(
    bin: &Path,
    payload: &Value,
    proxy_url: &str,
    env: Option<&[(std::ffi::OsString, std::ffi::OsString)]>,
) -> Result<Value, CodedError> {
    let mut p = payload.as_object().cloned().unwrap_or_default();
    p.insert("proxy_url".into(), json!(proxy_url));
    let timeout = helper_timeout_ms(payload.get("timeout_ms").map(|v| js::to_number(Some(v))));
    let stdin = format!("{}\n", js::stringify(&Value::Object(p)));
    let raw = process::run_captured(
        bin,
        &[],
        stdin.as_bytes(),
        Duration::from_millis(timeout),
        env,
        |_| {},
    )
    .await;
    native_result(&raw)
}

/// Answer of a controller run.
pub fn native_result(raw: &Captured) -> Result<Value, CodedError> {
    if let Some(e) = &raw.spawn_error {
        return Err(CodedError::new("oauth_auth_spawn_failed", e));
    }
    if raw.timed_out {
        return Err(CodedError::new(
            "oauth_auth_timeout",
            "Native OAuth helper timed out",
        ));
    }
    if raw.output_limit {
        return Err(CodedError::new(
            "oauth_auth_output_invalid",
            "Native OAuth helper exceeded its output limit",
        ));
    }
    let Some(result) = last_line_object(&raw.stdout) else {
        let err = js::slice_utf16(raw.stderr.trim(), 300);
        let msg = if err.is_empty() {
            format!(
                "service exited {}",
                raw.code
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "null".into())
            )
        } else {
            err
        };
        return Err(CodedError::new("oauth_auth_output_invalid", &msg));
    };
    if result.get("ok") != Some(&json!(true)) {
        let code = js::str_or_empty(js::get(result.get("error"), "code"));
        let message = js::str_or_empty(js::get(result.get("error"), "message"));
        return Err(CodedError::new(
            if code.is_empty() {
                "oauth_auth_failed"
            } else {
                &code
            },
            if message.is_empty() {
                "OAuth service failed"
            } else {
                &message
            },
        ));
    }
    let credential = result.get("credential").cloned().unwrap_or(Value::Null);
    if !truthy(js::get(Some(&credential), "access_token")) {
        return Err(CodedError::new(
            "oauth_auth_output_invalid",
            "Controller OAuth helper did not return a credential",
        ));
    }
    Ok(credential)
}

/// One in-slot helper run as the slot package executes it (`slotExecArgv(vm, [bin], {interactive, user,
/// workdir, env})` + `runSlotProcess`).
#[derive(Debug, Clone, PartialEq)]
pub struct GuestExecRequest {
    pub bin: String,
    pub user: Option<String>,
    pub workdir: String,
    pub env: Vec<(String, String)>,
    pub stdin: String,
    pub timeout_ms: u64,
}

#[async_trait::async_trait]
pub trait GuestExec: Send + Sync {
    async fn run(&self, vm_id: &str, req: &GuestExecRequest) -> Captured;
}

/// The in-slot env and stdin (`runGuestOAuthAuthService`, the guest branch). `call_timeout_ms` is the
/// service's `timeoutMs` option (the flows pass the same value as `payload.timeout_ms`).
pub fn guest_exec_request(
    ctx: &AuthContext,
    payload: &Value,
    call_timeout_ms: u64,
) -> Option<GuestExecRequest> {
    let AuthContext::Guest {
        config_dir,
        home,
        user,
        exec_user,
        bin,
        claude_version,
        ..
    } = ctx
    else {
        return None;
    };
    let fallback = std::env::var("KIN_OAUTH_PROXY_FALLBACK").unwrap_or_default();
    let env: Vec<(String, String)> = [
        ("HOME", home.as_str()),
        ("USER", user.as_str()),
        ("LOGNAME", user.as_str()),
        ("CLAUDE_CONFIG_DIR", config_dir.as_str()),
        ("KIN_WORKER_CONFIG", "/run/kin/worker.json"),
        ("KIN_OAUTH_PROXY_FALLBACK", fallback.as_str()),
        ("KERNEL_CONFIG", "/run/kin/kernel.json"),
        ("HTTP_PROXY", ""),
        ("HTTPS_PROXY", ""),
        ("ALL_PROXY", ""),
        ("NO_PROXY", ""),
        ("http_proxy", ""),
        ("https_proxy", ""),
        ("all_proxy", ""),
        ("no_proxy", ""),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let mut p = payload.as_object().cloned().unwrap_or_default();
    // The slot's transparent network picks the exit; a controller-side URL is unreachable from the guest.
    p.insert("proxy_url".into(), json!(""));
    p.insert("claude_version".into(), json!(claude_version));
    Some(GuestExecRequest {
        bin: bin.clone(),
        user: exec_user.clone(),
        workdir: home.clone(),
        env,
        stdin: format!("{}\n", js::stringify(&Value::Object(p))),
        timeout_ms: helper_timeout_ms(Some(call_timeout_ms as f64)),
    })
}

static SAFE_CODE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9_]{0,63}$").expect("regex"));

fn safe_code(v: Option<&Value>, fallback: &str) -> String {
    match v {
        Some(Value::String(s)) if SAFE_CODE.is_match(s) => s.clone(),
        _ => fallback.to_string(),
    }
}

/// Answer of an in-slot run.
pub fn guest_result(raw: &Captured) -> Result<Value, CodedError> {
    if raw.timed_out {
        return Err(CodedError::new(
            "oauth_auth_timeout",
            "Target VM OAuth helper timed out",
        ));
    }
    if raw.output_limit {
        return Err(CodedError::new(
            "oauth_auth_output_invalid",
            "Target VM OAuth helper exceeded its output limit",
        ));
    }
    let last = raw
        .stdout
        .trim()
        .split('\n')
        .next_back()
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .unwrap_or("");
    let output = match serde_json::from_str::<Value>(last) {
        Ok(v @ Value::Object(_)) => v,
        _ => {
            return Err(CodedError::new(
                "oauth_auth_output_invalid",
                "Target VM OAuth helper returned invalid output",
            ));
        }
    };
    if output.get("ok") != Some(&json!(true)) {
        let message = js::str_or_empty(js::get(output.get("error"), "message"));
        return Err(CodedError::new(
            &safe_code(js::get(output.get("error"), "code"), "oauth_auth_failed"),
            if message.is_empty() {
                "OAuth helper failed"
            } else {
                &message
            },
        ));
    }
    let credential = output.get("credential").cloned().unwrap_or(Value::Null);
    if raw.code != Some(0) || !truthy(js::get(Some(&credential), "access_token")) {
        return Err(CodedError::new(
            "oauth_auth_output_invalid",
            "Target VM OAuth helper did not return a credential",
        ));
    }
    Ok(credential)
}

/// Runs the helper where the context says, with the in-slot attempt telemetry (`start` before, `failure` on
/// error; `success` is recorded by the caller after the credential is committed).
pub struct OauthAuthRunner {
    pub controller_bin: Option<PathBuf>,
    pub guest: Option<Arc<dyn GuestExec>>,
    pub telemetry: Arc<dyn AttemptTelemetry>,
}

impl OauthAuthRunner {
    pub async fn run(
        &self,
        ctx: &AuthContext,
        payload: &Value,
    ) -> Result<(Value, Option<AttemptEvent>), CodedError> {
        match ctx {
            AuthContext::Controller { proxy_url } => {
                let bin = self.controller_bin.as_ref().ok_or_else(|| {
                    CodedError::new("oauth_auth_bin_missing", "kin-oauth-auth not found")
                })?;
                Ok((run_native(bin, payload, proxy_url, None).await?, None))
            }
            AuthContext::Guest { vm_id, bin, .. } => {
                if bin.is_empty() {
                    return Err(CodedError::new(
                        "oauth_auth_bin_missing",
                        "Target VM OAuth helper is not installed",
                    ));
                }
                let guest = self.guest.as_ref().ok_or_else(|| {
                    CodedError::new(
                        "oauth_auth_bin_missing",
                        "Target VM OAuth helper is not installed",
                    )
                })?;
                let call_timeout = js::to_number(payload.get("timeout_ms"));
                let call_timeout = if call_timeout.is_finite() && call_timeout > 0.0 {
                    call_timeout as u64
                } else {
                    OAUTH_REQUEST_TIMEOUT_MS
                };
                let req = guest_exec_request(ctx, payload, call_timeout).ok_or_else(|| {
                    CodedError::new(
                        "oauth_vm_required",
                        "OAuth requires a target VM execution context",
                    )
                })?;
                let operation = if payload.get("operation") == Some(&json!("session_key")) {
                    "session_key"
                } else {
                    "authorization_code"
                };
                let attempt_id = uuid::Uuid::new_v4().to_string();
                let ev = |phase: &str, code: Option<String>| AttemptEvent {
                    event_id: uuid::Uuid::new_v4().to_string(),
                    attempt_id: attempt_id.clone(),
                    operation: operation.into(),
                    phase: phase.into(),
                    error_code: code,
                };
                self.telemetry.post(vm_id, &ev("start", None)).await;
                let raw = guest.run(vm_id, &req).await;
                match guest_result(&raw) {
                    Ok(c) => Ok((c, Some(ev("success", None)))),
                    Err(e) => {
                        self.telemetry
                            .post(
                                vm_id,
                                &ev(
                                    "failure",
                                    Some(safe_code(Some(&json!(e.code)), "oauth_auth_failed")),
                                ),
                            )
                            .await;
                        Err(e)
                    }
                }
            }
        }
    }
}

static CF: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)just a moment|cloudflare_challenge|cf-mitigated|cdn-cgi/challenge|<!doctype html",
    )
    .expect("regex")
});
static STALE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)session_stale|not fresh enough|session is not fresh|不够新").expect("regex")
});
static ORIGIN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)origin not allowed").expect("regex"));
static RATE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)_rate_limited|rate_limit_error|\b429\b").expect("regex"));
static FORBID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)token_exchange_forbidden|request not allowed").expect("regex")
});
static ATTEST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)missing_client_attestation|client_attestation").expect("regex")
});
static STATE_MM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)state_mismatch").expect("regex"));
static NO_CODE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)authorize_no_code").expect("regex"));
static PROXY_AUTH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)proxy_auth_rejected|user was rejected by the socks5 server").expect("regex")
});
static SC_UNSUP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)worker_session_code_unsupported").expect("regex"));
static SC_CONF: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)worker_session_code_config").expect("regex"));
static BOOT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)bootstrap").expect("regex"));
static GROVE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)grove_settings|grove").expect("regex"));
static TOKEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"sk-ant-[A-Za-z0-9._~+/-]+").expect("regex"));
static HTML: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)<!doctype|<html[\s>]").expect("regex"));
static STATUS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b([45]\d\d)\b").expect("regex"));
static CF_RAW: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)just a moment|cloudflare|doctype html").expect("regex"));

/// `classifyImportHelperOutput`.
pub fn classify_import_helper_output(text: &str) -> &'static str {
    if STALE.is_match(text) {
        return "session_stale_relogin";
    }
    if STATE_MM.is_match(text) {
        return "state_mismatch";
    }
    if NO_CODE.is_match(text) {
        return "authorize_no_code";
    }
    if PROXY_AUTH.is_match(text) {
        return "proxy_auth_rejected";
    }
    if ATTEST.is_match(text) {
        return "client_attestation_required";
    }
    if ORIGIN.is_match(text) {
        return "origin_rejected";
    }
    if SC_UNSUP.is_match(text) {
        return "worker_session_code_unsupported";
    }
    if SC_CONF.is_match(text) {
        return "worker_session_code_config";
    }
    if RATE.is_match(text) {
        return "token_exchange_rate_limited";
    }
    if FORBID.is_match(text) {
        return "token_exchange_forbidden";
    }
    if BOOT.is_match(text) {
        return "bootstrap_failed";
    }
    if GROVE.is_match(text) {
        return "grove_settings_failed";
    }
    if CF.is_match(text) {
        return "cloudflare_challenge";
    }
    "cookie_auth_failed"
}

/// `publicImportError(raw, code)`.
pub fn public_import_error(raw: &str, code: &str) -> String {
    let s = if raw.is_empty() {
        "session import failed"
    } else {
        raw
    };
    match code {
        "proxy_unavailable" => {
            return "槽位 SOCKS5 当前不可用（已停用或探测失败）。请更换代理或重新探测后再导入。"
                .into();
        }
        "ipv6_disabled" => return "IPv6 已关闭，请在设置 → SOCKS5 开启 IPv6 代理出口".into(),
        "proxy_required" => return "虚拟机未绑定 SOCKS5，请先分配代理再导入。".into(),
        _ => {}
    }
    if STALE.is_match(s) {
        return "sessionKey 不够新，Anthropic 拒绝授权（Session is not fresh enough）。请重新登录 claude.ai 后立刻复制最新 sessionKey，不要用旧 cookie。".into();
    }
    if STATE_MM.is_match(s) {
        return "OAuth state 校验失败，请重新生成授权链接后再导入。".into();
    }
    if ATTEST.is_match(s) {
        return "上游 authorize 要求 hCaptcha client_attestation。Setup Token 换票请在「设置 → 协议」配置 YesCaptcha 兼容服务 URL 和 client key 后重试；未配置时不会自动解码。也可使用「授权链接」在浏览器完成授权。".into();
    }
    if SC_UNSUP.is_match(s) {
        return "槽位里的 kin-worker 太旧，没有 oauth session-code 操作（cookie 段要靠它的 Chrome TLS 指纹才能过 authorize）。请把 kin-worker 更新到本次构建后重试。".into();
    }
    if SC_CONF.is_match(s) {
        return "槽位里的 worker.json 读不到或字段不全（需要 vm_id、绝对的 socket/credential 路径），cookie 段没法用它选出口。请检查槽位 /run/kin/worker.json，或改用「授权链接」。".into();
    }
    if ORIGIN.is_match(s) {
        return "授权端点拒绝了来源头（Origin not allowed）：claude.ai 与 claude.com 两套来源都被拒。上游前端域名可能再次变更，请更新 src/lib/oauth/oauth-contract.mjs 里的授权来源常量。".into();
    }
    if RATE.is_match(s) {
        return "Anthropic 换票接口限流（429 Ratelimited）。这不是授权码的问题：等 1 分钟后再提交同一个码，连续点击只会继续被拒；持续出现说明该槽位出口 IP 被上游限速，换一条出口再试。".into();
    }
    if FORBID.is_match(s) {
        return "Anthropic 拒绝了该出口的换票请求（403 Request not allowed）：通常是出口 IP 所在地区不被支持，请更换槽位出口后再导入。".into();
    }
    if NO_CODE.is_match(s) {
        return "官方 CAI 授权页没有返回 code。sessionKey 可能未完成 claude.ai SSO，请重新登录 claude.ai 后立刻复制最新 sessionKey。".into();
    }
    if PROXY_AUTH.is_match(s) {
        return "槽位 SOCKS5 拒绝了用户名或密码（curl 97）。sessionKey 还没发出去。请核对这条代理的账密，或换一条能登录的 SOCKS5 后再导入。".into();
    }
    if CF.is_match(s) {
        return "Cloudflare 拦截了该槽位 SOCKS5 出口。请换住宅代理或稍后重试。".into();
    }
    let redacted = TOKEN_RE.replace_all(s, "[redacted-token]");
    let compact = redacted.split_whitespace().collect::<Vec<_>>().join(" ");
    if HTML.is_match(&compact) {
        let status = STATUS
            .captures(&compact)
            .and_then(|c| c.get(1))
            .map(|m| format!(": {}", m.as_str()))
            .unwrap_or_default();
        return format!("导入失败{status} 上游返回了网页而不是 JSON");
    }
    js::slice_utf16(&compact, 240)
}

/// `panelImportErrorPayload(err)`: `(http status, {code, message})`.
pub fn panel_import_error_payload(message: &str, code: Option<&str>) -> (u16, Value) {
    // `String(err?.message || err)`: an Error with an empty message stringifies to "Error".
    let message = if message.is_empty() { "Error" } else { message };
    let classified = classify_import_helper_output(message);
    let code = code.filter(|c| !c.is_empty()).unwrap_or(classified);
    let stale = matches!(
        code,
        "session_stale_relogin" | "authorize_no_code" | "state_mismatch"
    );
    let proxy_auth = code == "proxy_auth_rejected";
    let exit_policy = matches!(
        code,
        "proxy_unavailable" | "ipv6_disabled" | "proxy_required"
    );
    let settled = stale || proxy_auth || exit_policy;
    let cf = !settled && (code == "cloudflare_challenge" || CF_RAW.is_match(message));
    let upstream = !settled
        && matches!(
            code,
            "origin_rejected" | "token_exchange_forbidden" | "client_attestation_required"
        );
    let throttled = !settled && (code == "token_exchange_rate_limited" || RATE.is_match(message));
    let reported = if stale {
        if code == "authorize_no_code" || code == "state_mismatch" {
            code
        } else {
            "session_stale_relogin"
        }
    } else if proxy_auth {
        "proxy_auth_rejected"
    } else if cf {
        "cloudflare_challenge"
    } else if upstream {
        code
    } else if throttled {
        "token_exchange_rate_limited"
    } else if code.is_empty() {
        "import_failed"
    } else {
        code
    };
    let status = if settled {
        400
    } else if throttled {
        429
    } else if cf || upstream {
        502
    } else {
        500
    };
    (
        status,
        json!({ "code": reported, "message": public_import_error(message, code) }),
    )
}

/// `sessionKeyToOAuth`'s error rewrite: helper failures become a classified code and the public message.
pub fn session_key_error(e: &CodedError) -> CodedError {
    let classified = classify_import_helper_output(&e.message);
    let code = if classified == "cookie_auth_failed" {
        e.code.as_str()
    } else {
        classified
    };
    let code = if code.is_empty() { classified } else { code };
    CodedError::new(code, &public_import_error(&e.message, code))
}
