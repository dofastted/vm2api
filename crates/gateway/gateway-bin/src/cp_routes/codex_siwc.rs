//! Sign in with ChatGPT (SIWC) onboarding for GPT slots: authorization code + PKCE with dynamic
//! client registration, token rotation and the 7-day keep-alive.
//!
//! The protocol part ([`authorization_url`], [`parse_callback`], [`Keys`], [`Tokens`],
//! [`Failure::from_token_response`]) is adapted from codex-proxy-rs
//! (<https://github.com/zyycn/codex-proxy-rs>, `backend/crates/providers/openai/src/credential/siwc/`,
//! added in commit `2bc2aab4c`, taken from the parent of `f287348ed`), licensed under the Apache
//! License 2.0; see `THIRD_PARTY_NOTICES.txt`. Modified for vm2api: `ring` instead of
//! `jsonwebtoken`, one credential file per slot, slot exits and explicit pool admission.
//!
//! A SIWC token is issued for `https://api.openai.com/v1`, not for the Codex backend. It lives only
//! in `vms/<id>/siwc-credentials.json`; `vm.codex.siwc` carries metadata without tokens. An
//! administrator explicitly enables the slot before it enters the OpenAI pool.

use super::CpRoutesState;
use super::codex_cred_runtime::{
    credential_proxy, normalize_proxy_url, random_b64url_32, sha256_b64url, topology_resync,
};
use super::vm_codex::has_codex_credential;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use gateway_upstream::{SiwcCredentialError, SiwcCredentialProvider, SiwcRequestCredential};
use http::StatusCode;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use subtle::ConstantTimeEq as _;
use tokio::sync::Notify;
use url::Url;
use uuid::Uuid;
use vm2_panel::handlers::slots::credw::port::CodexCredError;
use vm2_panel::handlers::slots::summary::summarize_vm_with_routing;
use vm2_panel::routing::RoutingRuntime;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::{from_serde, to_serde};
use vm2_slot::siwc::{CREDENTIAL_FILE, holds_credential};
use vm2_slot::vm_file::{Patch, VmStore};

const ISSUER: &str = "https://auth.openai.com";
const AUTHORIZE_URL: &str = "https://auth.openai.com/api/accounts/authorize";
const JWKS_URL: &str = "https://auth.openai.com/.well-known/jwks.json";
const TOKEN_URL: &str = "https://auth.openai.com/api/accounts/oauth/token";
const REDIRECT_URI: &str = "http://127.0.0.1:1455/auth/callback";
const RESOURCE: &str = "https://api.openai.com/v1";
const SHARING_SCOPE: &str = "chatgpt.tokens.use.direct";
const SCOPE: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
/// Client id of the first sign-in; the callback returns the one issued to this installation.
const BOOTSTRAP_CLIENT: &str = "dynamic_agent_client";
const DEFAULT_AGENT_NAME: &str = "vm2api";
const MAX_AGENT_NAME_BYTES: usize = 512;
const HOST_ID_FILE: &str = "siwc-host-id";
const SCHEMA_VERSION: u32 = 1;
const SESSION_TTL_MS: i64 = 10 * 60 * 1000;
const MAX_SESSIONS: usize = 1000;
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const CLOCK_LEEWAY_SEC: i64 = 5;
/// The refresh token dies 30 days after its last rotation.
const KEEPALIVE_AFTER_MS: i64 = 7 * 24 * 3600 * 1000;

/// `codex.siwc.refresh_error`: the grant is gone, the user has to sign in again.
const REAUTH_REQUIRED: &str = "reauth_required";
/// `codex.siwc.refresh_error`: the last refresh did not get through; the credential is kept.
const UNAVAILABLE: &str = "unavailable";

pub(super) fn is_siwc_flavor(body: &Value) -> bool {
    ["flavor", "type"]
        .iter()
        .find_map(|k| body.get(*k).and_then(Value::as_str))
        .is_some_and(|f| f.trim().eq_ignore_ascii_case("siwc"))
}

/// An account document of a SIWC sign-in (codex-proxy-rs export or this module's own file).
pub(super) fn is_siwc_document(doc: &Value) -> bool {
    match doc {
        Value::Object(map) => map.iter().any(|(k, v)| match k.as_str() {
            "authenticationKind" | "authentication_kind" => v
                .as_str()
                .is_some_and(|s| s.trim().eq_ignore_ascii_case("siwc")),
            "ext_agent_host_id" => true,
            _ => is_siwc_document(v),
        }),
        Value::Array(items) => items.iter().any(is_siwc_document),
        _ => false,
    }
}

// ---------------------------------------------------------------------------- protocol

/// Why a token request did not produce a grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Failure {
    /// Network, 5xx or an answer that says nothing about the grant.
    Unavailable,
    /// OpenAI refused the grant, or its identity does not verify.
    Rejected,
    /// Signed in, but the use of ChatGPT tokens was not granted.
    SharingDisabled,
}

impl Failure {
    /// Only a structured OAuth error code ends a grant; never a status or free text.
    fn from_token_response(body: &[u8]) -> Self {
        let Ok(value) = serde_json::from_slice::<Value>(body) else {
            return Self::Unavailable;
        };
        let code = value
            .get("error")
            .and_then(|e| e.as_str().or_else(|| e.get("code")?.as_str()))
            .or_else(|| value.get("code")?.as_str());
        match code {
            Some(
                "invalid_grant"
                | "invalid_refresh_token"
                | "token_expired"
                | "refresh_token_expired"
                | "refresh_token_invalidated"
                | "refresh_token_reused"
                | "invalid_client"
                | "access_denied"
                | "invalid_scope",
            ) => Self::Rejected,
            _ => Self::Unavailable,
        }
    }
}

fn valid_client_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 200
        && id != BOOTSTRAP_CLIENT
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn authorization_url(
    state: &str,
    nonce: &str,
    challenge: &str,
    host_id: Uuid,
    client_id: Option<&str>,
    agent_name: &str,
) -> String {
    let mut url = Url::parse(AUTHORIZE_URL).expect("authorize url");
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", client_id.unwrap_or(BOOTSTRAP_CLIENT))
        .append_pair("redirect_uri", REDIRECT_URI)
        .append_pair("resource", RESOURCE)
        .append_pair("scope", SCOPE)
        .append_pair("ext_agent_host_id", &host_id.urn().to_string())
        .append_pair("state", state)
        .append_pair("nonce", nonce)
        .append_pair("code_challenge", challenge)
        .append_pair("code_challenge_method", "S256");
    if client_id.is_none() {
        url.query_pairs_mut()
            .append_pair("agent_name_hint", agent_name);
    }
    url.into()
}

struct Callback {
    code: String,
    state: String,
    client_id: Option<String>,
}

fn parse_callback(raw: &str) -> Result<Callback, CodexCredError> {
    let invalid = || {
        CodexCredError::new(
            400,
            "siwc_callback_invalid",
            "请粘贴完整的回调地址（以 http://127.0.0.1:1455/auth/callback 开头）",
        )
    };
    let url = Url::parse(raw.trim()).map_err(|_| invalid())?;
    if &url[..url::Position::AfterPath] != REDIRECT_URI || url.fragment().is_some() {
        return Err(invalid());
    }
    let mut params: HashMap<String, String> = HashMap::new();
    for (k, v) in url.query_pairs() {
        if params.insert(k.into_owned(), v.into_owned()).is_some() {
            return Err(invalid());
        }
    }
    if params.contains_key("error") {
        return Err(CodexCredError::new(
            400,
            "siwc_authorization_denied",
            "ChatGPT 未通过授权，请重新生成授权链接",
        ));
    }
    let mut take = |k: &str| params.remove(k).filter(|v| !v.is_empty());
    Ok(Callback {
        code: take("code").ok_or_else(invalid)?,
        state: take("state").ok_or_else(invalid)?,
        client_id: take("client_id"),
    })
}

#[derive(Deserialize)]
struct Keys {
    keys: Vec<Key>,
}

#[derive(Deserialize)]
struct Key {
    kid: Option<String>,
    kty: String,
    alg: Option<String>,
    #[serde(rename = "use")]
    usage: Option<String>,
    key_ops: Option<Vec<String>>,
    n: Option<String>,
    e: Option<String>,
}

#[derive(Deserialize)]
struct Header {
    alg: String,
    kid: Option<String>,
    crit: Option<Value>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Audience {
    Single(String),
    Multiple(Vec<String>),
}

#[derive(Deserialize)]
struct Identity {
    iss: String,
    sub: String,
    aud: Audience,
    azp: Option<String>,
    nonce: Option<String>,
    email: Option<String>,
    exp: i64,
    iat: i64,
    nbf: Option<i64>,
}

impl Keys {
    fn parse(body: &[u8]) -> Result<Self, Failure> {
        let keys: Self = serde_json::from_slice(body).map_err(|_| Failure::Unavailable)?;
        keys.keys
            .iter()
            .any(|k| k.kty == "RSA" && k.kid.is_some() && k.n.is_some() && k.e.is_some())
            .then_some(keys)
            .ok_or(Failure::Unavailable)
    }

    /// Verify an ID token issued to `client_id`; `nonce` is known only at sign-in.
    fn verify(
        &self,
        token: &str,
        client_id: &str,
        nonce: Option<&str>,
        now_sec: i64,
    ) -> Result<Identity, Failure> {
        let decode = |part: &str| URL_SAFE_NO_PAD.decode(part).map_err(|_| Failure::Rejected);
        let (signed, signature) = token.rsplit_once('.').ok_or(Failure::Rejected)?;
        let (header, claims) = signed.split_once('.').ok_or(Failure::Rejected)?;
        let header: Header =
            serde_json::from_slice(&decode(header)?).map_err(|_| Failure::Rejected)?;
        if header.alg != "RS256" || header.crit.is_some() {
            return Err(Failure::Rejected);
        }
        let kid = header
            .kid
            .filter(|k| !k.is_empty())
            .ok_or(Failure::Rejected)?;
        let mut matching = self.keys.iter().filter(|k| {
            k.kid.as_ref() == Some(&kid)
                && k.kty == "RSA"
                && k.alg.as_deref().is_none_or(|a| a == "RS256")
                && k.usage.as_deref().is_none_or(|u| u == "sig")
                && k.key_ops
                    .as_ref()
                    .is_none_or(|ops| ops.iter().any(|op| op == "verify"))
        });
        let (Some(key), None) = (matching.next(), matching.next()) else {
            return Err(Failure::Rejected);
        };
        let component = |v: &Option<String>| -> Result<Vec<u8>, Failure> {
            let bytes = decode(v.as_deref().ok_or(Failure::Rejected)?)?;
            Ok(bytes.into_iter().skip_while(|b| *b == 0).collect())
        };
        ring::signature::RsaPublicKeyComponents {
            n: component(&key.n)?,
            e: component(&key.e)?,
        }
        .verify(
            &ring::signature::RSA_PKCS1_2048_8192_SHA256,
            signed.as_bytes(),
            &decode(signature)?,
        )
        .map_err(|_| Failure::Rejected)?;

        let id: Identity =
            serde_json::from_slice(&decode(claims)?).map_err(|_| Failure::Rejected)?;
        let audience = match &id.aud {
            Audience::Single(aud) => aud == client_id,
            Audience::Multiple(auds) => {
                auds.iter().any(|aud| aud == client_id) && (auds.len() == 1 || id.azp.is_some())
            }
        };
        let nonce_ok = nonce.is_none_or(|expected| {
            id.nonce
                .as_deref()
                .is_some_and(|actual| bool::from(actual.as_bytes().ct_eq(expected.as_bytes())))
        });
        let valid = id.iss == ISSUER
            && audience
            && id.azp.as_deref().is_none_or(|azp| azp == client_id)
            && !id.sub.trim().is_empty()
            && !id.sub.chars().any(char::is_control)
            && id.exp > now_sec - CLOCK_LEEWAY_SEC
            && id.iat <= now_sec + CLOCK_LEEWAY_SEC
            && id.nbf.is_none_or(|nbf| nbf <= now_sec + CLOCK_LEEWAY_SEC)
            && nonce_ok;
        valid.then_some(id).ok_or(Failure::Rejected)
    }
}

#[derive(Deserialize)]
struct Tokens {
    #[serde(default)]
    token_type: String,
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    refresh_token: String,
    #[serde(default)]
    expires_in: i64,
    scope: Option<String>,
    id_token: Option<String>,
    earliest_refresh_at: Option<Value>,
}

/// The checked token part of an answer.
struct Grant {
    token_type: String,
    access_token: String,
    refresh_token: String,
    scopes: Vec<String>,
    expires_at: i64,
    earliest_refresh_at: Option<i64>,
}

impl Tokens {
    fn into_grant(self, previous_scopes: Option<&[String]>, now_ms: i64) -> Result<Grant, Failure> {
        let scopes: Vec<String> = match (self.scope, previous_scopes) {
            (Some(s), _) => s.split_ascii_whitespace().map(str::to_owned).collect(),
            (None, Some(previous)) => previous.to_vec(),
            (None, None) => return Err(Failure::Rejected),
        };
        if !scopes.iter().any(|s| s == SHARING_SCOPE) {
            return Err(Failure::SharingDisabled);
        }
        let printable = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_graphic());
        if !self.token_type.eq_ignore_ascii_case("bearer")
            || self.expires_in <= 0
            || !printable(&self.access_token)
            || !printable(&self.refresh_token)
        {
            return Err(Failure::Rejected);
        }
        let expires_at = self
            .expires_in
            .checked_mul(1000)
            .and_then(|ms| now_ms.checked_add(ms))
            .ok_or(Failure::Rejected)?;
        let earliest_refresh_at = match self.earliest_refresh_at {
            None | Some(Value::Null) => None,
            Some(v) => Some(
                v.as_i64()
                    .and_then(|sec| sec.checked_mul(1000))
                    .or_else(|| vm2_store::jscompat_local::parse_date_ms(v.as_str()?))
                    .ok_or(Failure::Rejected)?,
            ),
        };
        Ok(Grant {
            token_type: self.token_type,
            access_token: self.access_token,
            refresh_token: self.refresh_token,
            scopes,
            expires_at,
            earliest_refresh_at,
        })
    }
}

// ---------------------------------------------------------------------------- storage

/// `siwc-credentials.json`. No `Debug`: the tokens must not reach a log line.
#[derive(Clone, Serialize, Deserialize)]
struct Credential {
    schema_version: u32,
    client_id: String,
    subject: String,
    issuer: String,
    email: Option<String>,
    ext_agent_host_id: String,
    token_type: String,
    access_token: String,
    refresh_token: String,
    id_token: Option<String>,
    scopes: Vec<String>,
    expires_at: i64,
    earliest_refresh_at: Option<i64>,
    refreshed_at: i64,
}

impl Credential {
    /// `vm.codex.siwc`. Never add a token here: the PG mirror turns any nested token key into
    /// `has_access` / `has_refresh`, which would make the slot look like a Codex account.
    fn metadata(&self) -> Value {
        json!({
            "client_id": self.client_id,
            "subject": self.subject,
            "email": self.email,
            "scopes": self.scopes,
            "enabled": false,
            "expires_at": self.expires_at,
            "refreshed_at": vm2_store::jscompat_local::iso_from_ms(self.refreshed_at),
            "earliest_refresh_at": self.earliest_refresh_at,
            "refresh_error": null,
        })
    }

    fn keepalive_due(&self, now_ms: i64) -> bool {
        now_ms - self.refreshed_at >= KEEPALIVE_AFTER_MS && self.refresh_allowed(now_ms)
    }

    fn refresh_allowed(&self, now_ms: i64) -> bool {
        self.earliest_refresh_at.is_none_or(|at| at <= now_ms)
    }
}

/// The persistent `ext_agent_host_id` of this installation, created on first use.
fn host_id(data_dir: &Path) -> std::io::Result<Uuid> {
    let path = data_dir.join(HOST_ID_FILE);
    let read = || -> std::io::Result<Uuid> {
        Uuid::parse_str(std::fs::read_to_string(&path)?.trim()).map_err(std::io::Error::other)
    };
    match read() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        found => return found,
    }
    std::fs::create_dir_all(data_dir)?;
    let id = Uuid::new_v4();
    let tmp = data_dir.join(format!(".{HOST_ID_FILE}.{id}"));
    vm2_core::routing::atomic_write(&tmp, id.to_string().as_bytes(), 0o600)?;
    // `hard_link` never replaces: concurrent first sign-ins all end up with the same id.
    let linked = std::fs::hard_link(&tmp, &path);
    let _ = std::fs::remove_file(&tmp);
    match linked {
        Ok(()) => Ok(id),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => read(),
        Err(e) => Err(e),
    }
}

// ---------------------------------------------------------------------------- runtime

#[derive(Clone)]
struct Session {
    vm_id: String,
    state: String,
    nonce: String,
    code_verifier: String,
    /// The saved client id of a re-authorization.
    client_id: Option<String>,
    host_id: Uuid,
    created_at_ms: i64,
}

/// Sign-ins waiting for their callback, by session id.
#[derive(Clone, Default)]
pub(super) struct Sessions(Arc<Mutex<HashMap<String, Session>>>);

impl Sessions {
    fn insert(&self, id: String, session: Session) {
        let mut map = self.0.lock();
        map.retain(|_, s| session.created_at_ms - s.created_at_ms <= SESSION_TTL_MS);
        if map.len() >= MAX_SESSIONS
            && let Some(oldest) = map
                .iter()
                .min_by_key(|(_, s)| s.created_at_ms)
                .map(|(k, _)| k.clone())
        {
            map.remove(&oldest);
        }
        map.insert(id, session);
    }

    fn get(&self, id: &str, now_ms: i64) -> Option<Session> {
        let mut map = self.0.lock();
        map.retain(|_, s| now_ms - s.created_at_ms <= SESSION_TTL_MS);
        map.get(id).cloned()
    }
}

#[derive(Clone)]
pub(super) struct Endpoints {
    pub(super) jwks: String,
    pub(super) token: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            jwks: JWKS_URL.to_owned(),
            token: TOKEN_URL.to_owned(),
        }
    }
}

/// The account already bound to the slot.
struct Account {
    client_id: String,
    subject: String,
}

/// A cheap handle over the shared state of `GatewaySlotCredRuntime`. Every call that spends an
/// authorization code or a refresh token runs in its own task ([`detached`]): a closed browser tab
/// must not drop a rotated refresh token between the answer and the file.
#[derive(Clone)]
pub(crate) struct SiwcRuntime {
    pub(super) project_root: PathBuf,
    pub(super) vm_store: Arc<VmStore>,
    pub(super) engine: Arc<scheduler_core::SchedulerEngine>,
    pub(super) routing: Arc<RoutingRuntime>,
    pub(super) gateway_store: Arc<gateway_store::GatewayStore>,
    pub(super) resync_wake: Option<Arc<Notify>>,
    pub(super) locks: Option<Arc<crate::wiring::CodexPerSlotRefresher>>,
    pub(super) sessions: Sessions,
    pub(super) endpoints: Endpoints,
}

async fn detached<T: Send + 'static>(
    work: impl Future<Output = Result<T, CodexCredError>> + Send + 'static,
) -> Result<T, CodexCredError> {
    tokio::spawn(work).await.unwrap_or_else(|_| {
        Err(CodexCredError::new(
            500,
            "siwc_failed",
            "SIWC 处理中断，请重试",
        ))
    })
}

fn conflict(message: &str) -> CodexCredError {
    CodexCredError::new(409, "siwc_account_conflict", message)
}

fn storage(message: &str) -> CodexCredError {
    CodexCredError::new(500, "siwc_storage_failed", message)
}

impl SiwcRuntime {
    fn slot_dir(&self, vm_id: &str) -> PathBuf {
        self.project_root.join("vms").join(vm_id)
    }

    fn read_vm(&self, vm_id: &str) -> Result<JsObject, CodexCredError> {
        self.vm_store
            .read(vm_id)
            .map_err(|_| CodexCredError::new(500, "vm_read_failed", "读取槽位记录失败"))?
            .ok_or_else(|| CodexCredError::new(404, "vm_not_found", "VM not found"))
    }

    /// The slot holds a SIWC account.
    pub(super) fn holds(&self, vm_id: &str) -> bool {
        self.read_vm(vm_id)
            .is_ok_and(|vm| holds_credential(&self.slot_dir(vm_id), &vm))
    }

    /// Codex and SIWC are separate credentials and may coexist on one GPT slot.
    pub(super) fn refuse_codex(&self, vm_id: &str) -> Result<(), CodexCredError> {
        let _ = vm_id;
        Ok(())
    }

    fn load(&self, vm_id: &str) -> Result<Option<Credential>, CodexCredError> {
        let raw = match std::fs::read(self.slot_dir(vm_id).join(CREDENTIAL_FILE)) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(storage("读取 SIWC 凭证失败")),
        };
        serde_json::from_slice::<Credential>(&raw)
            .ok()
            .filter(|c| c.schema_version == SCHEMA_VERSION)
            .map(Some)
            .ok_or_else(|| conflict("SIWC 凭证文件无法识别，请先清除凭证"))
    }

    fn global_enabled(&self) -> bool {
        self.routing
            .current()
            .pointer("/codex/siwc/enabled")
            .and_then(Value::as_bool)
            != Some(false)
    }

    /// Resolve one SIWC request credential without exposing the token to the runtime snapshot.
    pub(crate) async fn inference_credential(
        &self,
        vm_id: &str,
    ) -> Result<SiwcRequestCredential, SiwcCredentialError> {
        if !self.global_enabled() {
            return Err(SiwcCredentialError::Disabled);
        }
        let vm = self
            .read_vm(vm_id)
            .map_err(|_| SiwcCredentialError::Unavailable)?;
        if !vm2_slot::siwc::is_enabled(&vm) {
            return Err(SiwcCredentialError::Disabled);
        }
        let proxy = credential_proxy(&to_serde(&JsValue::Object(vm.clone())))
            .map_err(|_| SiwcCredentialError::ProxyRequired)?
            .and_then(|url| normalize_proxy_url(Some(&url)))
            .ok_or(SiwcCredentialError::ProxyRequired)?;
        let mut cred = self
            .load(vm_id)
            .map_err(|_| SiwcCredentialError::Unavailable)?
            .ok_or(SiwcCredentialError::Missing)?;
        let refresh_error = vm
            .get("codex")
            .and_then(|codex| codex.get("siwc"))
            .and_then(|siwc| siwc.get("refresh_error"))
            .and_then(JsValue::as_str);
        if refresh_error == Some(REAUTH_REQUIRED) {
            return Err(SiwcCredentialError::ReauthRequired);
        }
        let now = CpRoutesState::now_ms();
        if cred.expires_at <= now + 60_000 {
            if !cred.refresh_allowed(now) {
                return Err(SiwcCredentialError::Unavailable);
            }
            self.refresh(vm_id)
                .await
                .map_err(|error| match error.code.as_str() {
                    "siwc_reauth_required" => SiwcCredentialError::ReauthRequired,
                    _ => SiwcCredentialError::Unavailable,
                })?;
            cred = self
                .load(vm_id)
                .map_err(|_| SiwcCredentialError::Unavailable)?
                .ok_or(SiwcCredentialError::Missing)?;
        }
        if cred.expires_at <= CpRoutesState::now_ms() {
            return Err(SiwcCredentialError::Unavailable);
        }
        Ok(SiwcRequestCredential {
            access_token: cred.access_token,
            proxy_url: proxy,
        })
    }

    pub(crate) async fn force_refresh_inference_credential(
        &self,
        vm_id: &str,
    ) -> Result<SiwcRequestCredential, SiwcCredentialError> {
        if !self.global_enabled() {
            return Err(SiwcCredentialError::Disabled);
        }
        let vm = self
            .read_vm(vm_id)
            .map_err(|_| SiwcCredentialError::Unavailable)?;
        if !vm2_slot::siwc::is_enabled(&vm) {
            return Err(SiwcCredentialError::Disabled);
        }
        let proxy = credential_proxy(&to_serde(&JsValue::Object(vm)))
            .map_err(|_| SiwcCredentialError::ProxyRequired)?
            .and_then(|url| normalize_proxy_url(Some(&url)))
            .ok_or(SiwcCredentialError::ProxyRequired)?;
        self.load(vm_id)
            .map_err(|_| SiwcCredentialError::Unavailable)?
            .ok_or(SiwcCredentialError::Missing)?;
        self.force_refresh(vm_id)
            .await
            .map_err(|error| match error.code.as_str() {
                "siwc_reauth_required" => SiwcCredentialError::ReauthRequired,
                _ => SiwcCredentialError::Unavailable,
            })?;
        let cred = self
            .load(vm_id)
            .map_err(|_| SiwcCredentialError::Unavailable)?
            .ok_or(SiwcCredentialError::Missing)?;
        Ok(SiwcRequestCredential {
            access_token: cred.access_token,
            proxy_url: proxy,
        })
    }

    pub(crate) fn report_inference_status(&self, vm_id: &str, status: StatusCode) {
        if status == StatusCode::UNAUTHORIZED {
            self.report_inference_error(
                vm_id,
                status,
                Some("subscription_sharing_invalid_user"),
                None,
            );
        }
    }

    pub(crate) fn report_inference_error(
        &self,
        vm_id: &str,
        status: StatusCode,
        code: Option<&str>,
        detail: Option<&str>,
    ) {
        let reason = match (status, code) {
            (StatusCode::UNAUTHORIZED, Some("subscription_sharing_invalid_user")) => {
                Some((REAUTH_REQUIRED, "oauth_revoked"))
            }
            (StatusCode::FORBIDDEN, Some("subscription_sharing_user_not_eligible")) => Some((
                "subscription_sharing_user_not_eligible",
                "subscription_sharing_user_not_eligible",
            )),
            _ => None,
        };
        let Some((refresh_error, stop_reason)) = reason else {
            return;
        };
        let now = CpRoutesState::now_ms();
        let patched = self.vm_store.patch(vm_id, |record| {
            let mut codex = match record.get("codex") {
                Some(JsValue::Object(value)) => value.clone(),
                _ => JsObject::new(),
            };
            let mut siwc = match codex.get("siwc") {
                Some(JsValue::Object(value)) => value.clone(),
                _ => JsObject::new(),
            };
            let has_ordinary_codex_credential = has_codex_credential(
                &self.project_root,
                &to_serde(&JsValue::Object(record.clone())),
            );
            siwc.set("refresh_error", refresh_error);
            if let Some(detail) = detail.filter(|detail| !detail.trim().is_empty()) {
                siwc.set("eligibility_reason", detail);
            }
            codex.set("siwc", siwc);
            record.set("codex", codex);
            if !has_ordinary_codex_credential {
                let _ =
                    vm2_slot::schedule_state::apply_unschedulable(record, stop_reason, None, now);
            }
            record.set("updated_at", vm2_store::jscompat_local::iso_from_ms(now));
            Patch::Mutated
        });
        if patched.is_ok() {
            topology_resync(self.resync_wake.as_ref(), &self.gateway_store, stop_reason);
        } else {
            tracing::warn!(vm_id, code = ?code, "SIWC inference failure could not be persisted");
        }
    }

    /// The account a new sign-in has to match, or `None` for an empty slot.
    fn bound_account(&self, vm_id: &str, vm: &JsObject) -> Result<Option<Account>, CodexCredError> {
        if !vm2_slot::kind::is_codex_vm(&JsValue::Object(vm.clone())) {
            return Err(conflict("SIWC 只能用于 GPT 槽"));
        }
        let record = to_serde(&JsValue::Object(vm.clone()));
        if let Some(c) = self.load(vm_id)? {
            return Ok(Some(Account {
                client_id: c.client_id,
                subject: c.subject,
            }));
        }
        // The file is gone but the record still names the account: only that one may come back.
        let text = |k: &str| {
            record
                .pointer(&format!("/codex/siwc/{k}"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        Ok(text("client_id")
            .zip(text("subject"))
            .map(|(client_id, subject)| Account { client_id, subject }))
    }

    async fn lock(&self, vm_id: &str) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        Some(self.locks.as_ref()?.slot_lock(vm_id).lock_owned().await)
    }

    /// The slot's own exit; a slot without one never falls back to the host network.
    fn http(vm: &JsObject) -> Result<reqwest::Client, CodexCredError> {
        let proxy =
            credential_proxy(&to_serde(&JsValue::Object(vm.clone())))?.ok_or_else(|| {
                CodexCredError::new(400, "proxy_required", "虚拟机未绑定 SOCKS5，请先分配代理")
            })?;
        let failed = || CodexCredError::new(502, "siwc_unavailable", "槽位出口代理不可用");
        let mut builder = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(20))
            .user_agent(concat!("vm2api/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none());
        if let Some(url) = normalize_proxy_url(Some(&proxy)) {
            builder = builder.proxy(reqwest::Proxy::all(&url).map_err(|_| failed())?);
        }
        builder.build().map_err(|_| failed())
    }

    async fn fetch_keys(&self, http: &reqwest::Client) -> Result<Keys, Failure> {
        let (ok, body) = send(http.get(&self.endpoints.jwks)).await?;
        if !ok {
            return Err(Failure::Unavailable);
        }
        Keys::parse(&body)
    }

    async fn request_tokens(
        &self,
        http: &reqwest::Client,
        form: &[(&str, &str)],
    ) -> Result<Tokens, Failure> {
        let (ok, body) = send(
            http.post(&self.endpoints.token)
                .header("accept", "application/json")
                .form(form),
        )
        .await?;
        if !ok {
            return Err(Failure::from_token_response(&body));
        }
        let answer: Value = serde_json::from_slice(&body).map_err(|_| Failure::Unavailable)?;
        serde_json::from_value(answer).map_err(|_| Failure::Rejected)
    }

    pub(super) fn generate(&self, vm_id: &str, body: &Value) -> Result<Value, CodexCredError> {
        let bound = self.bound_account(vm_id, &self.read_vm(vm_id)?)?;
        let agent_name = body
            .get("agent_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_AGENT_NAME);
        if agent_name.len() > MAX_AGENT_NAME_BYTES || agent_name.chars().any(char::is_control) {
            return Err(CodexCredError::new(
                400,
                "agent_name_invalid",
                "应用名最长 512 字节，且不能包含控制字符",
            ));
        }
        let host_id = host_id(&self.project_root.join("data")).map_err(|e| {
            tracing::error!(error = %e, "SIWC host id unavailable");
            storage("保存 SIWC 主机标识失败")
        })?;
        let now_ms = CpRoutesState::now_ms();
        let session = Session {
            vm_id: vm_id.to_owned(),
            state: random_b64url_32(),
            nonce: random_b64url_32(),
            code_verifier: random_b64url_32(),
            client_id: bound.map(|a| a.client_id),
            host_id,
            created_at_ms: now_ms,
        };
        let auth_url = authorization_url(
            &session.state,
            &session.nonce,
            &sha256_b64url(&session.code_verifier),
            host_id,
            session.client_id.as_deref(),
            agent_name,
        );
        let session_id = Uuid::new_v4().simple().to_string();
        let out = json!({
            "auth_url": auth_url,
            "session_id": session_id,
            "state": session.state,
            "expires_at": now_ms + SESSION_TTL_MS,
            "vm_id": vm_id,
            "flavor": "siwc",
        });
        self.sessions.insert(session_id, session);
        Ok(out)
    }

    pub(super) async fn exchange(
        &self,
        vm_id: &str,
        session_id: &str,
        callback: &str,
    ) -> Result<Value, CodexCredError> {
        let session = self
            .sessions
            .get(session_id, CpRoutesState::now_ms())
            .ok_or_else(session_expired)?;
        if session.vm_id != vm_id {
            return Err(CodexCredError::new(
                400,
                "session_vm_mismatch",
                "授权会话与当前虚拟机不匹配",
            ));
        }
        let callback = parse_callback(callback)?;
        if !bool::from(callback.state.as_bytes().ct_eq(session.state.as_bytes())) {
            return Err(CodexCredError::new(
                400,
                "state_mismatch",
                "回调 state 与授权会话不匹配",
            ));
        }
        let client_id = match (&session.client_id, callback.client_id) {
            (Some(saved), Some(returned)) if *saved != returned => {
                return Err(conflict("回调返回的应用与该槽已保存的不一致"));
            }
            (Some(saved), _) => saved.clone(),
            (None, Some(issued)) if valid_client_id(&issued) => issued,
            _ => {
                return Err(CodexCredError::new(
                    400,
                    "siwc_callback_invalid",
                    "回调地址缺少有效的 client_id，请粘贴完整地址",
                ));
            }
        };
        let (rt, session_id) = (self.clone(), session_id.to_owned());
        detached(async move {
            rt.exchange_locked(&session_id, session, &client_id, &callback.code)
                .await
        })
        .await
    }

    async fn exchange_locked(
        &self,
        session_id: &str,
        session: Session,
        client_id: &str,
        code: &str,
    ) -> Result<Value, CodexCredError> {
        let vm_id = session.vm_id.as_str();
        let _guard = self.lock(vm_id).await;
        let vm = self.read_vm(vm_id)?;
        let bound = self.bound_account(vm_id, &vm)?;
        if bound.as_ref().map(|a| &a.client_id) != session.client_id.as_ref() {
            return Err(conflict("该槽的凭证已变化，请重新生成授权链接"));
        }
        let failed = |f: Failure| match f {
            Failure::Unavailable => CodexCredError::new(
                502,
                "siwc_unavailable",
                "暂时无法连接 ChatGPT 登录服务，请稍后重试",
            ),
            Failure::Rejected => CodexCredError::new(
                400,
                "siwc_rejected",
                "ChatGPT 拒绝了本次授权，请重新生成授权链接",
            ),
            Failure::SharingDisabled => CodexCredError::new(
                400,
                "siwc_sharing_disabled",
                "授权时未允许使用 ChatGPT 套餐，请重新授权并同意该权限",
            ),
        };
        let http = Self::http(&vm)?;
        // The keys come first: the code works once, so nothing that can still fail for an unrelated
        // reason may happen after it is spent.
        let keys = self.fetch_keys(&http).await.map_err(failed)?;
        if self.sessions.0.lock().remove(session_id).is_none() {
            return Err(session_expired());
        }
        let tokens = self
            .request_tokens(
                &http,
                &[
                    ("grant_type", "authorization_code"),
                    ("client_id", client_id),
                    ("code", code),
                    ("code_verifier", &session.code_verifier),
                    ("redirect_uri", REDIRECT_URI),
                    ("resource", RESOURCE),
                ],
            )
            .await
            .map_err(failed)?;
        let now_ms = CpRoutesState::now_ms();
        let id_token = tokens
            .id_token
            .clone()
            .ok_or_else(|| failed(Failure::Rejected))?;
        let identity = keys
            .verify(&id_token, client_id, Some(&session.nonce), now_ms / 1000)
            .map_err(failed)?;
        let grant = tokens.into_grant(None, now_ms).map_err(failed)?;
        if bound.is_some_and(|a| a.subject != identity.sub) {
            return Err(conflict(
                "登录的 ChatGPT 账号与该槽已有账号不一致，请先清除凭证",
            ));
        }
        let answer = self.save(
            vm_id,
            &Credential {
                schema_version: SCHEMA_VERSION,
                client_id: client_id.to_owned(),
                subject: identity.sub,
                issuer: identity.iss,
                email: identity.email,
                ext_agent_host_id: session.host_id.urn().to_string(),
                token_type: grant.token_type,
                access_token: grant.access_token,
                refresh_token: grant.refresh_token,
                id_token: Some(id_token),
                scopes: grant.scopes,
                expires_at: grant.expires_at,
                earliest_refresh_at: grant.earliest_refresh_at,
                refreshed_at: now_ms,
            },
            true,
        )?;
        self.engine
            .clear_identity_drift_after_reauth(format!("codex_vm:{vm_id}").into());
        Ok(answer)
    }

    pub(super) async fn refresh(&self, vm_id: &str) -> Result<Value, CodexCredError> {
        self.refresh_with_mode(vm_id, false).await
    }

    async fn force_refresh(&self, vm_id: &str) -> Result<Value, CodexCredError> {
        self.refresh_with_mode(vm_id, true).await
    }

    async fn refresh_with_mode(&self, vm_id: &str, force: bool) -> Result<Value, CodexCredError> {
        let seen = self.load(vm_id)?.ok_or_else(|| {
            CodexCredError::new(409, "siwc_reauth_required", "SIWC 凭证不存在，请重新授权")
        })?;
        let (rt, vm_id) = (self.clone(), vm_id.to_owned());
        detached(async move { rt.refresh_locked(&vm_id, &seen.refresh_token, force).await }).await
    }

    /// `seen` is the refresh token the caller decided on: a refresh that waited for another one of
    /// the same slot reports that result instead of rotating again.
    async fn refresh_locked(
        &self,
        vm_id: &str,
        seen: &str,
        force: bool,
    ) -> Result<Value, CodexCredError> {
        let _guard = self.lock(vm_id).await;
        let vm = self.read_vm(vm_id)?;
        let Some(cred) = self.load(vm_id)? else {
            return Err(CodexCredError::new(
                409,
                "account_changed",
                "槽位授权已更换",
            ));
        };
        if cred.refresh_token != seen {
            return Ok(self.answer(&to_serde(&JsValue::Object(vm)), true));
        }
        if !force && !cred.refresh_allowed(CpRoutesState::now_ms()) {
            return Err(CodexCredError::new(
                409,
                "siwc_refresh_too_early",
                "未到 OpenAI 允许的刷新时间，请稍后再试",
            ));
        }
        let http = Self::http(&vm)?;
        match self.rotate(&http, cred).await {
            Ok(next) => {
                let mut out = self.save(vm_id, &next, false)?;
                out["refreshed"] = json!(true);
                Ok(out)
            }
            Err(failure) => {
                let (mark, error) = match failure {
                    Failure::Unavailable => (
                        UNAVAILABLE,
                        CodexCredError::new(
                            502,
                            "siwc_unavailable",
                            "暂时无法刷新 SIWC 凭证，原凭证已保留，请稍后重试",
                        ),
                    ),
                    Failure::Rejected | Failure::SharingDisabled => (
                        REAUTH_REQUIRED,
                        CodexCredError::new(
                            409,
                            "siwc_reauth_required",
                            "SIWC 授权已失效，请重新授权",
                        ),
                    ),
                };
                tracing::warn!(vm_id, reason = mark, "SIWC refresh failed");
                self.mark_refresh_error(vm_id, mark);
                Err(error)
            }
        }
    }

    async fn rotate(
        &self,
        http: &reqwest::Client,
        cred: Credential,
    ) -> Result<Credential, Failure> {
        let keys = self.fetch_keys(http).await?;
        let tokens = self
            .request_tokens(
                http,
                &[
                    ("grant_type", "refresh_token"),
                    ("client_id", &cred.client_id),
                    ("refresh_token", &cred.refresh_token),
                    ("resource", RESOURCE),
                ],
            )
            .await?;
        let now_ms = CpRoutesState::now_ms();
        // From here on the old refresh token is spent: an answer that does not check out cannot be
        // retried, so every failure is `Rejected`.
        let (id_token, email) = match &tokens.id_token {
            Some(token) => {
                let id = keys.verify(token, &cred.client_id, None, now_ms / 1000)?;
                if id.sub != cred.subject {
                    return Err(Failure::Rejected);
                }
                (Some(token.clone()), id.email.or(cred.email))
            }
            None => (cred.id_token, cred.email),
        };
        let grant = tokens.into_grant(Some(&cred.scopes), now_ms)?;
        Ok(Credential {
            email,
            id_token,
            token_type: grant.token_type,
            access_token: grant.access_token,
            refresh_token: grant.refresh_token,
            scopes: grant.scopes,
            expires_at: grant.expires_at,
            earliest_refresh_at: grant.earliest_refresh_at,
            refreshed_at: now_ms,
            schema_version: cred.schema_version,
            client_id: cred.client_id,
            subject: cred.subject,
            issuer: cred.issuer,
            ext_agent_host_id: cred.ext_agent_host_id,
        })
    }

    /// Tokens to the file first, then the metadata: a crash in between leaves a slot that is still
    /// recognized as SIWC and signs in again with the same client.
    fn save(
        &self,
        vm_id: &str,
        cred: &Credential,
        reauthorized: bool,
    ) -> Result<Value, CodexCredError> {
        let write = || -> std::io::Result<()> {
            let dir = self.slot_dir(vm_id);
            std::fs::create_dir_all(&dir)?;
            vm2_core::routing::atomic_write(
                &dir.join(CREDENTIAL_FILE),
                &serde_json::to_vec_pretty(cred)?,
                0o600,
            )
        };
        write().map_err(|e| {
            tracing::error!(vm_id, error = %e, "SIWC credential write failed");
            storage("写入 SIWC 凭证失败")
        })?;
        let metadata = cred.metadata();
        self.patch_metadata(vm_id, |current| {
            let mut next = metadata.clone();
            if let Some(enabled) = current
                .as_ref()
                .and_then(|value| value.get("enabled"))
                .and_then(Value::as_bool)
            {
                next["enabled"] = json!(enabled);
            }
            Some(next)
        })?
        .ok_or_else(|| CodexCredError::new(404, "vm_not_found", "VM not found"))?;
        let vm = self
            .vm_store
            .patch(vm_id, |record| {
                let stop_reason = record
                    .get("unschedulable")
                    .and_then(|value| value.get("reason"))
                    .and_then(JsValue::as_str)
                    .filter(|reason| {
                        matches!(
                            *reason,
                            "oauth_revoked" | "subscription_sharing_user_not_eligible"
                        ) || (reauthorized && *reason == "identity_drift")
                    });
                if stop_reason.is_none() {
                    return Patch::Skip;
                }
                let _ = vm2_slot::schedule_state::apply_clear_unschedulable(
                    record,
                    "credential_import",
                    CpRoutesState::now_ms(),
                );
                Patch::Mutated
            })
            .map_err(|_| CodexCredError::new(500, "vm_patch_failed", "更新槽位记录失败"))?
            .ok_or_else(|| CodexCredError::new(404, "vm_not_found", "VM not found"))?;
        topology_resync(
            self.resync_wake.as_ref(),
            &self.gateway_store,
            "siwc_credential_updated",
        );
        Ok(self.answer(&to_serde(&JsValue::Object(vm)), false))
    }

    fn mark_refresh_error(&self, vm_id: &str, mark: &str) {
        let patched = self.patch_metadata(vm_id, |current| {
            let mut next = current.filter(|c| c.is_object())?;
            next["refresh_error"] = json!(mark);
            Some(next)
        });
        if let Err(e) = patched {
            tracing::warn!(vm_id, code = %e.code, "SIWC refresh error not recorded");
        }
    }

    fn patch_metadata(
        &self,
        vm_id: &str,
        f: impl FnOnce(Option<Value>) -> Option<Value>,
    ) -> Result<Option<JsObject>, CodexCredError> {
        self.vm_store
            .patch(vm_id, |rec| {
                let mut codex = match rec.get("codex") {
                    Some(JsValue::Object(o)) => o.clone(),
                    _ => JsObject::new(),
                };
                let Some(next) = f(codex.get("siwc").map(to_serde)) else {
                    return Patch::Skip;
                };
                codex.set("siwc", from_serde(&next));
                rec.set("codex", codex);
                rec.set(
                    "updated_at",
                    vm2_store::jscompat_local::iso_from_ms(CpRoutesState::now_ms()),
                );
                Patch::Mutated
            })
            .map_err(|_| CodexCredError::new(500, "vm_patch_failed", "更新槽位记录失败"))
    }

    fn answer(&self, vm: &Value, refreshed: bool) -> Value {
        json!({
            "ok": true,
            "refreshed": refreshed,
            "platform": "openai",
            "source": "siwc",
            "vm": summarize_vm_with_routing(
                vm,
                CpRoutesState::now_ms() as f64,
                Some(&self.routing.current()),
            ),
        })
    }

    /// One pass of `siwc-keepalive`: refresh, one slot at a time, every credential that has not
    /// rotated for 7 days. Returns `(refreshed, failed)`.
    pub(super) async fn keepalive(
        &self,
        now_ms: i64,
        should_stop: impl Fn() -> bool,
    ) -> (usize, usize) {
        let (records, _) = vm2_slot::vm_file::scan_vm_records(&self.vm_store.vms_dir());
        let (mut refreshed, mut failed) = (0, 0);
        for (vm_id, vm) in records {
            if should_stop() {
                break;
            }
            let ended = vm
                .get("codex")
                .and_then(|c| c.get("siwc"))
                .and_then(|s| s.get("refresh_error"))
                .and_then(JsValue::as_str)
                == Some(REAUTH_REQUIRED);
            let due = !ended && matches!(self.load(&vm_id), Ok(Some(c)) if c.keepalive_due(now_ms));
            if !due {
                continue;
            }
            match self.refresh(&vm_id).await {
                Ok(_) => refreshed += 1,
                Err(e) => {
                    failed += 1;
                    tracing::warn!(vm_id = %vm_id, code = %e.code, "SIWC keep-alive refresh failed");
                }
            }
        }
        (refreshed, failed)
    }
}

#[async_trait::async_trait]
impl SiwcCredentialProvider for SiwcRuntime {
    async fn credential(&self, vm_id: &str) -> Result<SiwcRequestCredential, SiwcCredentialError> {
        self.inference_credential(vm_id).await
    }

    async fn force_refresh(
        &self,
        vm_id: &str,
    ) -> Result<SiwcRequestCredential, SiwcCredentialError> {
        self.force_refresh_inference_credential(vm_id).await
    }

    fn report_status(&self, vm_id: &str, status: StatusCode) {
        self.report_inference_status(vm_id, status);
    }

    fn report_error(
        &self,
        vm_id: &str,
        status: StatusCode,
        code: Option<&str>,
        detail: Option<&str>,
    ) {
        self.report_inference_error(vm_id, status, code, detail);
    }
}

fn session_expired() -> CodexCredError {
    CodexCredError::new(
        400,
        "session_expired",
        "授权会话不存在或已过期，请重新生成授权链接",
    )
}

/// `(2xx, body)`; transport errors carry no detail, they can quote the proxy URL.
async fn send(request: reqwest::RequestBuilder) -> Result<(bool, Vec<u8>), Failure> {
    let mut response = request.send().await.map_err(|_| Failure::Unavailable)?;
    let ok = response.status().is_success();
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| Failure::Unavailable)? {
        if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err(Failure::Unavailable);
        }
        body.extend_from_slice(&chunk);
    }
    Ok((ok, body))
}

#[cfg(test)]
mod tests;
