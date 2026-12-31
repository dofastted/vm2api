//! Codex OAuth credential runtime (`SlotCredRuntime`),
//! and persistent GPT model policy cache (`GptPolicyCache`) wired into the in-process Rust
//! control plane.
//!
//! 1:1 port of:
//! - `src/lib/oauth/codex-oauth.mjs` (`generateCodexAuthUrl`, `exchangeCodexAuthCode`,
//!   `deriveCodexSurfaceStableId`, `parseCodexOAuthCallback`)
//! - `src/lib/admin/panel-routes.mjs` Codex OAuth import / edit / refresh flows

use super::CpRoutesState;
use super::codex_catalog::{
    is_gpt_series_id, list_gpt_policy_models, list_image_tool_models,
    normalize_gpt_policy_image_tools, normalize_image_tools, seed_gpt_policy,
};
use super::codex_siwc::{self, SiwcRuntime};
use super::vm_codex::{
    CODEX_DEFAULT_USER_AGENT, CODEX_OAUTH_CLIENT_ID, CODEX_OAUTH_ORIGINATOR, CODEX_OAUTH_SCOPE,
    CODEX_OAUTH_TOKEN_URL, codex_user_agent_override, host_proxy_url_for_vm, is_local_egress_proxy,
    read_codex_accounts, write_codex_accounts,
};
use super::vm_codex::{record_grant, refresh_grant};
use crate::codex_supervisor::{CodexKernelMode, CodexKernelSupervisor};
use crate::cp_wire::refresh_record::local_egress_url;
use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use parking_lot::Mutex;
use scheduler_core::SchedulerEngine;
use scheduler_proto::{
    HealthCredentialReplacedRequest, HealthObserveRequest, NodeKey, UnrestRequest,
};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use uuid::Uuid;
use vm2_hostports::stores::SupplierTagStore;
use vm2_oauth::lifecycle::TrackerCall;
use vm2_oauth::worker::EgressView;
use vm2_panel::handlers::slots::credw::port::{
    CodexCredError, Grant, HelperError, ProfileEnsured, ProxyRefusal, ServiceOutcome,
    SlotCredRuntime,
};
use vm2_panel::handlers::slots::summary::{
    normalize_openai_quota_policy, summarize_vm_with_routing,
};
use vm2_panel::routing::RoutingRuntime;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::{from_serde, to_serde};
use vm2_slot::vm_file::{Patch, VmStore};
use vm2_store::Store as Vm2Store;

mod auto_refresh;
use auto_refresh::AutomaticRefresh;

const CODEX_OAUTH_AUTHORIZE_URL: &str = "https://auth.openai.com/oauth/authorize";
const CODEX_OAUTH_DESKTOP_AUTH_URL: &str = "https://chatgpt.com/codex/desktop-auth";
const CODEX_OAUTH_REDIRECT_URI: &str = "http://localhost:1455/auth/callback";
const CODEX_APP_VERSION: &str = "0.180.0";
const CODEX_OAUTH_SESSION_TTL_MS: i64 = 10 * 60 * 1000;
/// `batch: true`: one operator signs in to many accounts before pasting the callbacks back.
const CODEX_OAUTH_BATCH_SESSION_TTL_MS: i64 = 60 * 60 * 1000;
const MAX_CODEX_OAUTH_SESSIONS: usize = 1000;
const SURFACE_STABLE_ID_DOMAIN: &[u8] = b"openai/codex-desktop/surface-stable-id/v1\0";
const GPT_POLICY_SETTINGS_KEY: &str = "gpt_model_policy";

// ============================================================================
// Persistent GPT Model Policy Cache (`Platform::OpenAi` in `CatalogPort`)
// ============================================================================

pub struct GptPolicyCache {
    doc: parking_lot::RwLock<Value>,
    store: Vm2Store,
    handle: tokio::runtime::Handle,
}

pub fn normalize_loaded_gpt_policy(stored: Option<Value>) -> (Value, bool) {
    match stored {
        Some(mut v) if v.get("models").is_some_and(Value::is_object) => {
            let changed = normalize_gpt_policy_image_tools(&mut v);
            (v, changed)
        }
        _ => (seed_gpt_policy(), false),
    }
}

impl GptPolicyCache {
    pub fn from_stored(
        stored: Option<Value>,
        store: Vm2Store,
        handle: tokio::runtime::Handle,
    ) -> (Arc<Self>, bool) {
        let (initial, needs_persist) = normalize_loaded_gpt_policy(stored);
        let cache = Arc::new(Self {
            doc: parking_lot::RwLock::new(initial),
            store,
            handle,
        });
        (cache, needs_persist)
    }

    pub async fn load(store: Vm2Store, handle: tokio::runtime::Handle) -> Arc<Self> {
        let stored = store
            .settings()
            .get(GPT_POLICY_SETTINGS_KEY)
            .await
            .ok()
            .flatten();
        let (cache, needs_persist) = Self::from_stored(stored, store.clone(), handle);
        if needs_persist {
            let snapshot = cache.policy();
            let _ = store
                .settings()
                .set(GPT_POLICY_SETTINGS_KEY, &snapshot)
                .await;
        }
        cache
    }

    pub fn replace_in_memory(&self, mut next: Value) {
        normalize_gpt_policy_image_tools(&mut next);
        *self.doc.write() = next;
    }

    pub(super) async fn persist_synced_policy(&self, next: &Value) -> vm2_store::Result<()> {
        let stored = self
            .store
            .settings()
            .set(GPT_POLICY_SETTINGS_KEY, next)
            .await?;
        self.replace_in_memory(stored);
        Ok(())
    }

    pub fn policy(&self) -> Value {
        self.doc.read().clone()
    }

    pub fn models(&self) -> Value {
        let p = self.doc.read();
        Value::Array(list_gpt_policy_models(&p))
    }

    pub fn image_tools(&self) -> Value {
        let p = self.doc.read();
        Value::Array(list_image_tool_models(&p))
    }

    pub fn catalog_ids(&self) -> Vec<String> {
        let p = self.doc.read();
        p.get("models")
            .and_then(Value::as_object)
            .map(|m| {
                m.keys()
                    .filter(|id| is_gpt_series_id(id))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn save_policy(&self, next: &Value) -> Value {
        let mut merged = self.doc.read().clone();
        let Some(merged_obj) = merged.as_object_mut() else {
            return self.reset_policy();
        };
        if let Some(in_obj) = next.as_object() {
            if let Some(models) = in_obj.get("models").and_then(Value::as_object) {
                let cur_models = merged_obj
                    .entry("models".to_owned())
                    .or_insert_with(|| json!({}));
                if let Some(cm) = cur_models.as_object_mut() {
                    for (id, row) in models {
                        if !is_gpt_series_id(id) {
                            continue;
                        }
                        if row.is_null() {
                            cm.remove(id);
                            continue;
                        }
                        if let Some(row_obj) = row.as_object() {
                            let mut entry = cm
                                .get(id)
                                .and_then(Value::as_object)
                                .cloned()
                                .unwrap_or_default();
                            for (k, v) in row_obj {
                                entry.insert(k.clone(), v.clone());
                            }
                            entry.insert("id".into(), json!(id));
                            entry.insert("family".into(), json!("codex"));
                            cm.insert(id.clone(), Value::Object(entry));
                        }
                    }
                }
            }
        }
        let prev_image_tools = merged_obj.get("image_tools").cloned();
        let next_image_tools = next.as_object().and_then(|o| o.get("image_tools"));
        merged_obj.insert(
            "image_tools".into(),
            normalize_image_tools(next_image_tools, prev_image_tools.as_ref()),
        );
        merged_obj.insert("platform".into(), json!("openai"));
        merged_obj.insert("source".into(), json!("panel"));
        merged_obj.insert("updated_at".into(), json!(CpRoutesState::now_iso()));
        *self.doc.write() = merged.clone();
        self.persist_async(merged.clone());
        merged
    }

    pub fn reset_policy(&self) -> Value {
        let seed = seed_gpt_policy();
        *self.doc.write() = seed.clone();
        self.persist_async(seed.clone());
        seed
    }

    fn persist_async(&self, value: Value) {
        let store = self.store.clone();
        self.handle.spawn(async move {
            let _ = store.settings().set(GPT_POLICY_SETTINGS_KEY, &value).await;
        });
    }
}

// ============================================================================
// Codex PKCE Helpers (`src/lib/oauth/codex-oauth.mjs`)
// ============================================================================

#[derive(Clone, Debug)]
struct CodexPkceSession {
    state: String,
    code_verifier: String,
    vm_id: String,
    created_at_ms: i64,
    expires_at_ms: i64,
}

pub(super) fn random_b64url_32() -> String {
    let mut bytes = [0u8; 32];
    bytes[..16].copy_from_slice(Uuid::new_v4().as_bytes());
    bytes[16..].copy_from_slice(Uuid::new_v4().as_bytes());
    URL_SAFE_NO_PAD.encode(bytes)
}

pub(super) fn sha256_b64url(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

fn derive_codex_surface_stable_id(installation_id: &str) -> String {
    let hex_clean: String = installation_id
        .trim()
        .chars()
        .filter(|c| *c != '-')
        .collect();
    let id_bytes: [u8; 16] =
        if hex_clean.len() == 32 && hex_clean.chars().all(|c| c.is_ascii_hexdigit()) {
            let mut buf = [0u8; 16];
            for i in 0..16 {
                buf[i] = u8::from_str_radix(&hex_clean[i * 2..i * 2 + 2], 16).unwrap_or(0);
            }
            buf
        } else {
            let d = Sha256::digest(
                if installation_id.trim().is_empty() {
                    "codex"
                } else {
                    installation_id.trim()
                }
                .as_bytes(),
            );
            let mut buf = [0u8; 16];
            buf.copy_from_slice(&d[..16]);
            buf
        };
    let mut hasher = Sha256::new();
    hasher.update(SURFACE_STABLE_ID_DOMAIN);
    hasher.update(id_bytes);
    let out = hasher.finalize();
    let mut b = [0u8; 16];
    b.copy_from_slice(&out[..16]);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    Uuid::from_bytes(b).to_string()
}

fn build_codex_desktop_auth_url(
    state: &str,
    code_challenge: &str,
    installation_id: &str,
) -> String {
    let stable_id = derive_codex_surface_stable_id(installation_id);
    let mut inner = url::Url::parse(CODEX_OAUTH_AUTHORIZE_URL).expect("authorize url");
    inner
        .query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", CODEX_OAUTH_CLIENT_ID)
        .append_pair("redirect_uri", CODEX_OAUTH_REDIRECT_URI)
        .append_pair("scope", CODEX_OAUTH_SCOPE)
        .append_pair("code_challenge", code_challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("id_token_add_organizations", "true")
        .append_pair("codex_cli_simplified_flow", "true")
        .append_pair("state", state)
        .append_pair("originator", CODEX_OAUTH_ORIGINATOR)
        .append_pair("codex_app_version", CODEX_APP_VERSION)
        .append_pair("source_surface_stable_id", &stable_id)
        .append_pair("codex_origin_stable_id", &stable_id)
        .append_pair("codex_streamlined_login", "true");
    let mut outer = url::Url::parse(CODEX_OAUTH_DESKTOP_AUTH_URL).expect("desktop auth url");
    outer
        .query_pairs_mut()
        .append_pair("authorize_url", inner.as_str())
        .append_pair("codex_streamlined_login", "true")
        .append_pair("no_universal_links", "1");
    outer.to_string()
}

fn parse_codex_oauth_callback(raw: &str) -> (String, String) {
    let text = raw.trim();
    if text.is_empty() {
        return (String::new(), String::new());
    }
    if let Ok(parsed) = url::Url::parse(text) {
        let mut code = String::new();
        let mut state = String::new();
        for (k, v) in parsed.query_pairs() {
            if k == "code" {
                code = v.trim().to_owned();
            } else if k == "state" {
                state = v.trim().to_owned();
            }
        }
        return (code, state);
    }
    if let Some((left, right)) = text.split_once('#') {
        return (left.trim().to_owned(), right.trim().to_owned());
    }
    let query_part = text.split_once('?').map_or(text, |(_, q)| q);
    if query_part.contains("code=") {
        let mut code = String::new();
        let mut state = String::new();
        for (k, v) in url::form_urlencoded::parse(query_part.as_bytes()) {
            if k == "code" {
                code = v.trim().to_owned();
            } else if k == "state" {
                state = v.trim().to_owned();
            }
        }
        return (code, state);
    }
    (text.to_owned(), String::new())
}

enum TokenCommit<'a> {
    Replace,
    Refresh(&'a scheduler_proto::CodexGrant),
}

#[derive(Clone, Debug, Default)]
pub(super) struct ParsedCodexTokens {
    pub(super) access_token: String,
    pub(super) refresh_token: String,
    pub(super) id_token: String,
    pub(super) expires_at: Option<i64>,
    pub(super) email: Option<String>,
    pub(super) account_id: Option<String>,
    plan_type: Option<String>,
    active_until: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub(super) struct OpenAiJwtClaims {
    pub(super) email: Option<String>,
    pub(super) chatgpt_account_id: Option<String>,
    has_plan_type: bool,
    chatgpt_plan_type: Option<String>,
    has_active_until: bool,
    chatgpt_subscription_active_until: Option<String>,
    pub(super) expires_at_ms: Option<i64>,
}

pub(super) fn normalize_proxy_url(proxy_url: Option<&str>) -> Option<String> {
    proxy_url.map(str::trim).filter(|s| !s.is_empty()).map(|s| {
        if s.as_bytes()
            .get(..9)
            .is_some_and(|p| p.eq_ignore_ascii_case(b"socks5://"))
        {
            format!("socks5h://{}", &s[9..])
        } else {
            s.to_owned()
        }
    })
}

fn clean_opt_str(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn flag(body: &Value, key: &str) -> bool {
    body.get(key) == Some(&Value::Bool(true))
}

fn normalize_epoch_ms(v: Option<&Value>) -> Option<i64> {
    crate::codex_supervisor::normalize_credential_expires_at_ms(v).map(|ms| ms as i64)
}

fn first_string_or_epoch(values: &[Option<&Value>]) -> Option<String> {
    for value in values {
        let Some(v) = value else {
            continue;
        };
        match v {
            Value::Null => continue,
            Value::Number(n) => {
                if let Some(f) = n.as_f64().filter(|f| f.is_finite()) {
                    let ms = if f < 1e12 {
                        (f * 1000.0) as i64
                    } else {
                        f as i64
                    };
                    return Some(vm2_store::jscompat_local::iso_from_ms(ms));
                }
            }
            Value::String(s) => {
                let text = s.trim();
                if text.is_empty() {
                    continue;
                }
                if text
                    .strip_prefix('-')
                    .unwrap_or(text)
                    .chars()
                    .all(|c| c.is_ascii_digit() || c == '.')
                    && text.chars().any(|c| c.is_ascii_digit())
                {
                    if let Ok(f) = text.parse::<f64>() {
                        if f.is_finite() {
                            let ms = if f < 1e12 {
                                (f * 1000.0) as i64
                            } else {
                                f as i64
                            };
                            return Some(vm2_store::jscompat_local::iso_from_ms(ms));
                        }
                    }
                }
                return Some(text.to_owned());
            }
            _ => continue,
        }
    }
    None
}

fn decode_jwt_payload(token: &str) -> Option<Value> {
    let mut parts = token.trim().split('.');
    let _hdr = parts.next()?;
    let payload_b64 = parts.next()?;
    if payload_b64.is_empty() {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD
        .decode(payload_b64)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload_b64))
        .ok()?;
    let val: Value = serde_json::from_slice(&bytes).ok()?;
    val.is_object().then_some(val)
}

pub(super) fn decode_openai_jwt_full(token: &str) -> OpenAiJwtClaims {
    let Some(payload) = decode_jwt_payload(token) else {
        return OpenAiJwtClaims::default();
    };
    let Some(payload_obj) = payload.as_object() else {
        return OpenAiJwtClaims::default();
    };
    let auth_obj = payload_obj
        .get("https://api.openai.com/auth")
        .and_then(Value::as_object);
    let profile_obj = payload_obj
        .get("https://api.openai.com/profile")
        .and_then(Value::as_object);

    let email = [
        payload_obj.get("email"),
        payload_obj.get("email_address"),
        payload_obj.get("preferred_username"),
        auth_obj.and_then(|a| a.get("email")),
        auth_obj.and_then(|a| a.get("user_email")),
        auth_obj.and_then(|a| a.get("account_email")),
        profile_obj.and_then(|p| p.get("email")),
    ]
    .into_iter()
    .find_map(clean_opt_str);

    let chatgpt_account_id = [
        auth_obj.and_then(|a| a.get("chatgpt_account_id")),
        auth_obj.and_then(|a| a.get("account_id")),
        auth_obj.and_then(|a| a.get("user_id")),
    ]
    .into_iter()
    .find_map(clean_opt_str);

    let has_plan_type = payload_obj.contains_key("chatgpt_plan_type")
        || auth_obj.is_some_and(|a| a.contains_key("chatgpt_plan_type"));
    let chatgpt_plan_type = if has_plan_type {
        [
            payload_obj.get("chatgpt_plan_type"),
            auth_obj.and_then(|a| a.get("chatgpt_plan_type")),
        ]
        .into_iter()
        .find_map(clean_opt_str)
    } else {
        None
    };

    let has_active_until = payload_obj.contains_key("chatgpt_subscription_active_until")
        || auth_obj.is_some_and(|a| a.contains_key("chatgpt_subscription_active_until"));
    let chatgpt_subscription_active_until = if has_active_until {
        first_string_or_epoch(&[
            payload_obj.get("chatgpt_subscription_active_until"),
            auth_obj.and_then(|a| a.get("chatgpt_subscription_active_until")),
        ])
    } else {
        None
    };

    let expires_at_ms = normalize_epoch_ms(payload_obj.get("exp"));

    OpenAiJwtClaims {
        email,
        chatgpt_account_id,
        has_plan_type,
        chatgpt_plan_type,
        has_active_until,
        chatgpt_subscription_active_until,
        expires_at_ms,
    }
}

fn looks_like_claude_secret(text: &str) -> bool {
    let t = text.trim();
    t.as_bytes()
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"sk-ant-"))
}

fn looks_like_openai_api_key_line(text: &str) -> bool {
    let t = text.trim();
    if let Some((lhs, rhs)) = t.split_once('=') {
        let key = lhs.trim();
        return (key.eq_ignore_ascii_case("OPENAI_API_KEY") || key.eq_ignore_ascii_case("api_key"))
            && !rhs.trim().is_empty();
    }
    false
}

fn looks_like_email(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() || t.chars().any(char::is_whitespace) {
        return false;
    }
    let Some((local, domain)) = t.split_once('@') else {
        return false;
    };
    !local.is_empty() && !domain.is_empty() && !domain.contains('@')
}

fn extract_oauth_tokens(value: &Value) -> (String, String, String) {
    let mut access = String::new();
    let mut refresh = String::new();
    let mut id_token = String::new();
    let mut stack: Vec<&Value> = vec![value];
    let mut steps = 0usize;
    while let Some(cur) = stack.pop() {
        steps += 1;
        if steps > 4096 {
            break;
        }
        match cur {
            Value::Array(arr) => {
                for item in arr.iter().rev() {
                    if item.is_object() || item.is_array() {
                        stack.push(item);
                    }
                }
            }
            Value::Object(map) => {
                for (k, v) in map {
                    match k.as_str() {
                        "access_token" | "accessToken" => {
                            if access.is_empty() {
                                if let Some(s) = clean_opt_str(Some(v)) {
                                    access = s;
                                }
                            }
                        }
                        "refresh_token" | "refreshToken" => {
                            if refresh.is_empty() {
                                if let Some(s) = clean_opt_str(Some(v)) {
                                    refresh = s;
                                }
                            }
                        }
                        "id_token" | "idToken" => {
                            if id_token.is_empty() {
                                if let Some(s) = clean_opt_str(Some(v)) {
                                    id_token = s;
                                }
                            }
                        }
                        _ => {
                            if v.is_object() || v.is_array() {
                                stack.push(v);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    (access, refresh, id_token)
}

fn is_openai_api_key_only(doc: &Value) -> bool {
    let Some(obj) = doc.as_object() else {
        return false;
    };
    let has_api_key = ["OPENAI_API_KEY", "openai_api_key", "api_key", "apiKey"]
        .iter()
        .any(|k| clean_opt_str(obj.get(*k)).is_some());
    if !has_api_key {
        return false;
    }
    let (access, refresh, _) = extract_oauth_tokens(doc);
    access.is_empty() && refresh.is_empty()
}

fn contains_claude_secret_field(doc: &Value) -> bool {
    let Some(obj) = doc.as_object() else {
        return false;
    };
    [
        "session_key",
        "sessionKey",
        "sid",
        "api_key",
        "apiKey",
        "OPENAI_API_KEY",
        "openai_api_key",
        "access_token",
        "accessToken",
        "refresh_token",
        "refreshToken",
        "token",
    ]
    .iter()
    .filter_map(|k| clean_opt_str(obj.get(*k)))
    .any(|s| looks_like_claude_secret(&s))
}

/// Account documents inside an import, each with its JSON pointer from the document root.
pub(super) fn collect_import_candidates<'a>(
    doc: &'a Value,
    at: &str,
    out: &mut Vec<(String, &'a Value)>,
    depth: usize,
) {
    if depth > 8 {
        return;
    }
    match doc {
        Value::Array(arr) => {
            for (i, item) in arr.iter().enumerate() {
                if item.is_object() {
                    out.push((format!("{at}/{i}"), item));
                }
            }
        }
        Value::Object(obj) => {
            if let Some(Value::Array(docs)) = obj.get("documents") {
                for (i, entry) in docs.iter().enumerate() {
                    let Some(eobj) = entry.as_object() else {
                        continue;
                    };
                    let provider = eobj
                        .get("provider")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_ascii_lowercase())
                        .unwrap_or_default();
                    if !provider.is_empty()
                        && provider != "openai"
                        && provider != "codex"
                        && provider != "chatgpt"
                    {
                        continue;
                    }
                    if let Some(nested_doc) = eobj
                        .get("document")
                        .filter(|v| v.is_object() || v.is_array())
                    {
                        let at = format!("{at}/documents/{i}/document");
                        collect_import_candidates(nested_doc, &at, out, depth + 1);
                    }
                }
                return;
            }
            if let Some(Value::Array(accounts)) = obj.get("accounts") {
                for (i, item) in accounts.iter().enumerate() {
                    if item.is_object() {
                        out.push((format!("{at}/accounts/{i}"), item));
                    }
                }
                return;
            }
            out.push((at.to_owned(), doc));
        }
        _ => {}
    }
}

fn siwc_document_error() -> CodexCredError {
    CodexCredError::new(
        400,
        "siwc_document",
        "这是 SIWC 账号文件，不能作为 Codex 凭证导入，请改用 SIWC 上号。",
    )
}

fn account_from_tokens(
    source: &Value,
    access: String,
    refresh: String,
    id_token: String,
) -> ParsedCodexTokens {
    let nested = source
        .get("credentials")
        .filter(|v| v.is_object())
        .or_else(|| source.get("tokens").filter(|v| v.is_object()))
        .or_else(|| source.get("codex").filter(|v| v.is_object()))
        .unwrap_or(source);

    let pick = |keys: &[&str]| -> Option<String> {
        for src in [source, nested] {
            for k in keys {
                if let Some(s) = clean_opt_str(src.get(*k)) {
                    return Some(s);
                }
            }
        }
        None
    };

    let mut email = pick(&["email"]);
    if email.is_none() {
        if let Some(legacy_id) =
            clean_opt_str(nested.get("id")).or_else(|| clean_opt_str(source.get("id")))
        {
            if looks_like_email(&legacy_id) {
                email = Some(legacy_id);
            }
        }
    }
    let account_id = pick(&["chatgpt_account_id", "account_id", "accountId"]);
    let expires_at = normalize_epoch_ms(source.get("expires_at"))
        .or_else(|| normalize_epoch_ms(nested.get("expires_at")));
    let plan_type = pick(&["chatgpt_plan_type", "plan_type"]);
    let active_until = first_string_or_epoch(&[
        source.get("chatgpt_subscription_active_until"),
        nested.get("chatgpt_subscription_active_until"),
    ]);

    ParsedCodexTokens {
        access_token: access,
        refresh_token: refresh,
        id_token,
        expires_at,
        email,
        account_id,
        plan_type,
        active_until,
    }
}

fn parse_token_list(text: &str, mode: &str) -> Result<ParsedCodexTokens, CodexCredError> {
    let first = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    if first.is_empty() {
        return Err(CodexCredError::new(400, "empty", "凭证不能为空"));
    }
    if looks_like_claude_secret(first) {
        return Err(CodexCredError::new(
            400,
            "credential_kind_mismatch",
            "不能导入 Claude 凭证。GPT 槽需要 ChatGPT/Codex OAuth。",
        ));
    }
    if looks_like_openai_api_key_line(first) {
        return Err(CodexCredError::new(
            400,
            "not_oauth_account",
            "OPENAI_API_KEY 客户端配置不是 OAuth 账号。请导入 auth.json / AT / RT。",
        ));
    }
    if first.starts_with('{') {
        if let Ok(parsed_json) = serde_json::from_str::<Value>(text.trim()) {
            if codex_siwc::is_siwc_document(&parsed_json) {
                return Err(siwc_document_error());
            }
            if is_openai_api_key_only(&parsed_json) {
                return Err(CodexCredError::new(
                    400,
                    "not_oauth_account",
                    "OPENAI_API_KEY 客户端配置不是 OAuth 账号。请导入 auth.json / AT / RT。",
                ));
            }
            if contains_claude_secret_field(&parsed_json) {
                return Err(CodexCredError::new(
                    400,
                    "credential_kind_mismatch",
                    "不能导入 Claude 凭证。GPT 槽需要 ChatGPT/Codex OAuth。",
                ));
            }
        }
    }
    let access = if mode == "refresh_token" {
        String::new()
    } else {
        first.to_owned()
    };
    let refresh = if mode == "refresh_token" {
        first.to_owned()
    } else {
        String::new()
    };
    Ok(ParsedCodexTokens {
        access_token: access,
        refresh_token: refresh,
        ..Default::default()
    })
}

pub(super) fn parse_codex_credential_input(
    input: &Value,
    mode: &str,
) -> Result<ParsedCodexTokens, CodexCredError> {
    if mode == "access_token" || mode == "refresh_token" {
        if let Some(s) = input.as_str() {
            return parse_token_list(s, mode);
        }
        if codex_siwc::is_siwc_document(input) {
            return Err(siwc_document_error());
        }
        if contains_claude_secret_field(input) {
            return Err(CodexCredError::new(
                400,
                "credential_kind_mismatch",
                "不能导入 Claude 凭证。GPT 槽需要 ChatGPT/Codex OAuth。",
            ));
        }
        if is_openai_api_key_only(input) {
            return Err(CodexCredError::new(
                400,
                "not_oauth_account",
                "OPENAI_API_KEY 客户端配置不是 OAuth 账号。请导入 auth.json / AT / RT。",
            ));
        }
        let (access, refresh, id_token) = extract_oauth_tokens(input);
        if looks_like_claude_secret(&access) || looks_like_claude_secret(&refresh) {
            return Err(CodexCredError::new(
                400,
                "credential_kind_mismatch",
                "不能导入 Claude 凭证。GPT 槽需要 ChatGPT/Codex OAuth。",
            ));
        }
        if mode == "access_token" && access.is_empty() {
            return Err(CodexCredError::new(
                400,
                "missing_token",
                "请粘贴 Access Token",
            ));
        }
        if mode == "refresh_token" && refresh.is_empty() {
            return Err(CodexCredError::new(
                400,
                "missing_token",
                "请粘贴 Refresh Token",
            ));
        }
        return Ok(account_from_tokens(input, access, refresh, id_token));
    }

    let owned_doc: Option<Value> = if let Some(s) = input.as_str() {
        let text = s.trim();
        if text.is_empty() {
            return Err(CodexCredError::new(400, "empty", "凭证不能为空"));
        }
        if looks_like_claude_secret(text) {
            return Err(CodexCredError::new(
                400,
                "credential_kind_mismatch",
                "不能导入 Claude 凭证。GPT 槽需要 ChatGPT/Codex OAuth。",
            ));
        }
        if looks_like_openai_api_key_line(text) {
            return Err(CodexCredError::new(
                400,
                "not_oauth_account",
                "OPENAI_API_KEY 客户端配置不是 OAuth 账号。请导入 auth.json / AT / RT。",
            ));
        }
        let parsed = serde_json::from_str::<Value>(text).map_err(|_| {
            CodexCredError::new(
                400,
                "invalid_json",
                "不是合法 JSON。请上传 auth.json / 账号文件，或改用 AT/RT 粘贴。",
            )
        })?;
        Some(parsed)
    } else {
        None
    };

    let doc = owned_doc.as_ref().unwrap_or(input);
    if !doc.is_object() && !doc.is_array() {
        return Err(CodexCredError::new(
            400,
            "invalid_json",
            "需要 ChatGPT/Codex OAuth JSON",
        ));
    }
    if contains_claude_secret_field(doc) {
        return Err(CodexCredError::new(
            400,
            "credential_kind_mismatch",
            "不能导入 Claude 凭证。GPT 槽需要 ChatGPT/Codex OAuth。",
        ));
    }
    if is_openai_api_key_only(doc) {
        return Err(CodexCredError::new(
            400,
            "not_oauth_account",
            "OPENAI_API_KEY 客户端配置不是 OAuth 账号。请导入 auth.json / AT / RT。",
        ));
    }

    let mut candidates = Vec::new();
    collect_import_candidates(doc, "", &mut candidates, 0);
    for (_, candidate) in candidates {
        if codex_siwc::is_siwc_document(candidate) {
            return Err(siwc_document_error());
        }
        if is_openai_api_key_only(candidate) {
            return Err(CodexCredError::new(
                400,
                "not_oauth_account",
                "OPENAI_API_KEY 客户端配置不是 OAuth 账号。请导入 auth.json / AT / RT。",
            ));
        }
        let (access, refresh, id_token) = extract_oauth_tokens(candidate);
        if access.is_empty() && refresh.is_empty() {
            if contains_claude_secret_field(candidate) {
                return Err(CodexCredError::new(
                    400,
                    "credential_kind_mismatch",
                    "不能导入 Claude 凭证。GPT 槽需要 ChatGPT/Codex OAuth。",
                ));
            }
            continue;
        }
        if looks_like_claude_secret(&access) || looks_like_claude_secret(&refresh) {
            return Err(CodexCredError::new(
                400,
                "credential_kind_mismatch",
                "不能导入 Claude 凭证。GPT 槽需要 ChatGPT/Codex OAuth。",
            ));
        }
        return Ok(account_from_tokens(candidate, access, refresh, id_token));
    }

    Err(CodexCredError::new(
        400,
        "missing_token",
        "需要 ChatGPT/Codex OAuth（access_token 或 refresh_token）。不能导入 Claude 凭证。",
    ))
}

fn parse_codex_import_tokens(body: &Value) -> Result<ParsedCodexTokens, CodexCredError> {
    let mode = body
        .get("mode")
        .or_else(|| body.get("import_mode"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let raw = ["auth_json", "credentials_json", "raw", "text", "data"]
        .iter()
        .find_map(|k| {
            body.get(*k)
                .filter(|v| !v.is_null() && v.as_str() != Some(""))
        });
    if let Some(r) = raw {
        return parse_codex_credential_input(r, &mode);
    }
    parse_codex_credential_input(body, &mode)
}

#[derive(Debug)]
struct CodexRefreshFailure {
    status: u16,
    code: &'static str,
    message: String,
    description: Option<String>,
    revoked: bool,
    retry_after_ms: Option<i64>,
}

pub(crate) const CODEX_REFRESH_BACKOFF_BASE_429_MS: i64 = 5_000;
pub(crate) const CODEX_REFRESH_BACKOFF_BASE_403_408_MS: i64 = 5_000;
pub(crate) const CODEX_REFRESH_BACKOFF_BASE_5XX_MS: i64 = 2_000;
pub(crate) const CODEX_REFRESH_BACKOFF_MAX_MS: i64 = 60_000;
const CODEX_REFRESH_BACKOFF_MIN_MS: i64 = 1_000;
const CODEX_REFRESH_BACKOFF_MAX_ENTRIES: usize = 2_048;

#[derive(Clone, Debug)]
struct SlotBackoffState {
    consecutive_failures: u32,
    backoff_until_ms: i64,
    last_status: u16,
}

/// Per-slot negative-cache / exponential backoff guarding Codex OAuth token refresh
/// against request storms on transient 429 / 5xx / transport failures.
#[derive(Default)]
pub(crate) struct CodexRefreshBackoff {
    slots: Mutex<HashMap<String, SlotBackoffState>>,
}

impl CodexRefreshBackoff {
    /// Returns remaining backoff milliseconds if `vm_id` is still cooling down at `now_ms`.
    pub(crate) fn remaining_ms(&self, vm_id: &str, now_ms: i64) -> Option<i64> {
        let key = vm_id.trim();
        if key.is_empty() {
            return None;
        }
        let mut guard = self.slots.lock();
        let entry = guard.get(key)?;
        let rem = entry.backoff_until_ms.saturating_sub(now_ms);
        if rem > 0 {
            Some(rem)
        } else {
            // Expired cooldown: keep streak cleared lazily once a fresh call succeeds, or evict if stale.
            if now_ms.saturating_sub(entry.backoff_until_ms) > CODEX_REFRESH_BACKOFF_MAX_MS {
                guard.remove(key);
            }
            None
        }
    }

    /// Record a transient refresh failure (`status == 403 || status == 408 || status == 429 ||
    /// status >= 500 || status == 0`) and return the applied backoff duration in milliseconds.
    /// Non-transient statuses (e.g. 400 / 401) return 0. Callers must exclude permanent grant-dead
    /// revocations before invoking this method.
    pub(crate) fn record_transient_failure(
        &self,
        vm_id: &str,
        status: u16,
        retry_after_ms: Option<i64>,
        now_ms: i64,
    ) -> i64 {
        let key = vm_id.trim();
        if key.is_empty() || !(matches!(status, 0 | 403 | 408 | 429) || status >= 500) {
            return 0;
        }
        let mut guard = self.slots.lock();
        if !guard.contains_key(key) && guard.len() >= CODEX_REFRESH_BACKOFF_MAX_ENTRIES {
            guard.retain(|_, v| v.backoff_until_ms > now_ms);
            if guard.len() >= CODEX_REFRESH_BACKOFF_MAX_ENTRIES {
                if let Some(oldest) = guard
                    .iter()
                    .min_by_key(|(_, v)| v.backoff_until_ms)
                    .map(|(k, _)| k.clone())
                {
                    guard.remove(&oldest);
                }
            }
        }
        let entry = guard.entry(key.to_owned()).or_insert(SlotBackoffState {
            consecutive_failures: 0,
            backoff_until_ms: 0,
            last_status: status,
        });
        // Reset streak if previous backoff expired long ago.
        if entry.backoff_until_ms > 0
            && now_ms.saturating_sub(entry.backoff_until_ms) > CODEX_REFRESH_BACKOFF_MAX_MS
        {
            entry.consecutive_failures = 0;
        }
        entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
        entry.last_status = status;
        let base = match status {
            429 => CODEX_REFRESH_BACKOFF_BASE_429_MS,
            403 | 408 => CODEX_REFRESH_BACKOFF_BASE_403_408_MS,
            _ => CODEX_REFRESH_BACKOFF_BASE_5XX_MS,
        };
        let shift = entry.consecutive_failures.saturating_sub(1).min(5);
        let exp_delay = base.saturating_mul(1_i64 << shift);
        let delay = retry_after_ms
            .filter(|&ms| ms > 0)
            .map(|ms| exp_delay.max(ms))
            .unwrap_or(exp_delay)
            .clamp(CODEX_REFRESH_BACKOFF_MIN_MS, CODEX_REFRESH_BACKOFF_MAX_MS);
        entry.backoff_until_ms = now_ms.saturating_add(delay);
        delay
    }

    pub(crate) fn clear(&self, vm_id: &str) {
        let key = vm_id.trim();
        if !key.is_empty() {
            self.slots.lock().remove(key);
        }
    }
}

/// Parse an HTTP `Retry-After` header (delta-seconds or IMF-fixdate HTTP-date) into bounded ms.
pub(crate) fn parse_retry_after_ms(header_val: Option<&str>, now_ms: i64) -> Option<i64> {
    let raw = header_val?.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(secs) = raw.parse::<i64>() {
        if secs <= 0 {
            return None;
        }
        return Some(
            secs.saturating_mul(1_000)
                .clamp(CODEX_REFRESH_BACKOFF_MIN_MS, CODEX_REFRESH_BACKOFF_MAX_MS),
        );
    }
    if let Some(target_ms) = parse_http_date_ms(raw) {
        let delta = target_ms.saturating_sub(now_ms);
        if delta > 0 {
            return Some(delta.clamp(CODEX_REFRESH_BACKOFF_MIN_MS, CODEX_REFRESH_BACKOFF_MAX_MS));
        }
    }
    None
}

/// Minimal RFC 7231 IMF-fixdate parser (`Day, DD Mon YYYY HH:MM:SS GMT`) -> epoch ms.
fn parse_http_date_ms(raw: &str) -> Option<i64> {
    let (_, rest) = raw.split_once(',')?;
    let parts: Vec<&str> = rest.split_whitespace().collect();
    if parts.len() != 5 || !parts[4].eq_ignore_ascii_case("gmt") {
        return None;
    }
    let day: i64 = parts[0].parse().ok()?;
    let month: i64 = match parts[1].to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    };
    let year: i64 = parts[2].parse().ok()?;
    let mut hms = parts[3].split(':');
    let hour: i64 = hms.next()?.parse().ok()?;
    let min: i64 = hms.next()?.parse().ok()?;
    let sec: i64 = hms.next()?.parse().ok()?;
    if hms.next().is_some()
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&min)
        || !(0..=60).contains(&sec)
    {
        return None;
    }
    // Howard Hinnant civil-from-days inverse.
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(((days * 24 + hour) * 60 + min) * 60_000 + sec * 1_000)
}

fn extract_oauth_error_details(payload: &Value, raw_text: &str) -> (String, Option<String>) {
    let mut parts: Vec<String> = Vec::new();
    let mut description: Option<String> = None;
    if let Some(obj) = payload.as_object() {
        if let Some(err_val) = obj.get("error") {
            match err_val {
                Value::String(s) if !s.trim().is_empty() => {
                    parts.push(s.trim().to_owned());
                }
                Value::Object(eo) => {
                    for k in ["code", "type", "error", "message"] {
                        if let Some(s) = clean_opt_str(eo.get(k)) {
                            parts.push(s);
                        }
                    }
                    description =
                        clean_opt_str(eo.get("message")).or_else(|| clean_opt_str(eo.get("code")));
                }
                _ => {}
            }
        }
        if let Some(s) = clean_opt_str(obj.get("error_description")) {
            if description.is_none() {
                description = Some(s.clone());
            }
            parts.push(s);
        }
        if let Some(s) = clean_opt_str(obj.get("code")) {
            parts.push(s);
        }
        if let Some(s) = clean_opt_str(obj.get("message")) {
            if description.is_none() {
                description = Some(s.clone());
            }
            parts.push(s);
        }
        if description.is_none() {
            description = clean_opt_str(obj.get("error"));
        }
    }
    if parts.is_empty() && !raw_text.trim().is_empty() {
        let trimmed = raw_text.trim();
        parts.push(trimmed.to_owned());
        if description.is_none() {
            description = Some(trimmed.chars().take(300).collect());
        }
    }
    (parts.join(" "), description)
}

fn is_permanent_revocation_error(status: u16, blob: &str) -> bool {
    if !matches!(status, 400 | 401 | 403) {
        return false;
    }
    let lower = blob.to_ascii_lowercase();
    [
        "token_revoked",
        "invalidated oauth token",
        "token has been revoked",
        "oauth_revoked",
        "invalid_grant",
        "refresh_token_reused",
        "refresh_token_expired",
        "reauth_required",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn is_shared_kernel_revocation(code: &str, status: u16, message: &str) -> bool {
    let lower_code = code.trim().to_ascii_lowercase();
    if matches!(
        lower_code.as_str(),
        "reauth_required"
            | "oauth_revoked"
            | "token_revoked"
            | "invalid_grant"
            | "refresh_token_reused"
            | "refresh_token_expired"
    ) {
        return true;
    }
    is_permanent_revocation_error(status, message)
}

// ============================================================================
// GatewaySlotCredRuntime (`impl SlotCredRuntime`)
// ============================================================================

pub struct GatewaySlotCredRuntime {
    pub project_root: PathBuf,
    pub vm_store: Arc<VmStore>,
    pub routing: Arc<RoutingRuntime>,
    pub engine: Arc<SchedulerEngine>,
    pub codex_supervisor: Arc<CodexKernelSupervisor>,
    pub gateway_store: Arc<gateway_store::GatewayStore>,
    pub resync_wake: Option<Arc<Notify>>,
    pub supplier_tags: Arc<SupplierTagStore>,
    codex_per_slot_refresher: Option<Arc<crate::wiring::CodexPerSlotRefresher>>,
    refresh_backoff: Arc<CodexRefreshBackoff>,
    // Only file-only fixtures run without a grant repository.
    grant_store: Option<Vm2Store>,
    pkce_sessions: Mutex<HashMap<String, CodexPkceSession>>,
    /// Held from the duplicate check to the commit of a `skip_existing` import.
    new_account: tokio::sync::Mutex<()>,
    siwc_sessions: codex_siwc::Sessions,
    siwc_endpoints: codex_siwc::Endpoints,
    #[cfg(test)]
    token_url_override: Mutex<Option<String>>,
}

// A successful refresh only supersedes older refresh diagnostics. It is
// neither proof of inference success nor authority to lift a restriction.
fn clear_old_refresh_error(record: &mut JsObject, refreshed_at: &str) {
    let newer = record
        .get("refresh_error_at")
        .and_then(JsValue::as_str)
        .and_then(vm2_store::jscompat_local::parse_date_ms)
        .zip(vm2_store::jscompat_local::parse_date_ms(refreshed_at))
        .is_some_and(|(error, refresh)| error > refresh);
    if !newer {
        record.remove("refresh_error");
        record.remove("refresh_error_at");
    }
}

pub(super) fn topology_resync(
    wake: Option<&Arc<Notify>>,
    store: &Arc<gateway_store::GatewayStore>,
    reason: &str,
) {
    if let Some(wake) = wake {
        wake.notify_one();
    }
    let store = Arc::clone(store);
    let reason_s = reason.to_owned();
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            let prefixes = vm2_store::cache::topology_prefixes(&[
                "vms",
                "codex_slot_runtime",
                "scheduler_pools",
            ]);
            let _ = store
                .cache
                .invalidate_prefixes_async(&prefixes, Some(&reason_s))
                .await;
            store
                .cache
                .publish_invalidation(&prefixes, Some(&store.db))
                .await;
        });
    }
}

impl GatewaySlotCredRuntime {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        project_root: PathBuf,
        vm_store: Arc<VmStore>,
        routing: Arc<RoutingRuntime>,
        engine: Arc<SchedulerEngine>,
        codex_supervisor: Arc<CodexKernelSupervisor>,
        gateway_store: Arc<gateway_store::GatewayStore>,
        resync_wake: Option<Arc<Notify>>,
        supplier_tags: Arc<SupplierTagStore>,
    ) -> Self {
        Self {
            project_root,
            vm_store,
            routing,
            engine,
            codex_supervisor,
            grant_store: Some(Vm2Store::from_gateway(&gateway_store)),
            gateway_store,
            resync_wake,
            supplier_tags,
            codex_per_slot_refresher: None,
            refresh_backoff: Arc::new(CodexRefreshBackoff::default()),
            pkce_sessions: Mutex::new(HashMap::new()),
            new_account: tokio::sync::Mutex::new(()),
            siwc_sessions: Default::default(),
            siwc_endpoints: Default::default(),
            #[cfg(test)]
            token_url_override: Mutex::new(None),
        }
    }

    pub(crate) fn with_codex_per_slot_refresher(
        mut self,
        refresher: Arc<crate::wiring::CodexPerSlotRefresher>,
    ) -> Self {
        self.refresh_backoff = refresher.refresh_backoff();
        self.codex_per_slot_refresher = Some(refresher);
        self
    }

    #[cfg(test)]
    fn set_token_url_override(&self, url: impl Into<String>) {
        *self.token_url_override.lock() = Some(url.into());
    }

    fn resolved_token_url(&self) -> String {
        #[cfg(test)]
        if let Some(ref url) = *self.token_url_override.lock() {
            return url.clone();
        }
        std::env::var("KIN_CODEX_OAUTH_TOKEN_URL")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| CODEX_OAUTH_TOKEN_URL.to_owned())
    }

    fn trigger_resync(&self, reason: &str) {
        topology_resync(self.resync_wake.as_ref(), &self.gateway_store, reason);
    }

    pub(crate) fn siwc(&self) -> SiwcRuntime {
        SiwcRuntime {
            project_root: self.project_root.clone(),
            vm_store: Arc::clone(&self.vm_store),
            engine: Arc::clone(&self.engine),
            routing: Arc::clone(&self.routing),
            gateway_store: Arc::clone(&self.gateway_store),
            resync_wake: self.resync_wake.clone(),
            locks: self.codex_per_slot_refresher.clone(),
            sessions: self.siwc_sessions.clone(),
            endpoints: self.siwc_endpoints.clone(),
        }
    }

    /// One pass of the `siwc-keepalive` job: `(refreshed, failed)`.
    pub(crate) async fn siwc_keepalive(
        &self,
        now_ms: i64,
        should_stop: impl Fn() -> bool,
    ) -> (usize, usize) {
        self.siwc().keepalive(now_ms, should_stop).await
    }

    fn build_http_client(
        &self,
        proxy_url: Option<&str>,
        timeout: Duration,
    ) -> Result<reqwest::Client, String> {
        let px = normalize_proxy_url(proxy_url);
        let mut builder = reqwest::Client::builder()
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none());
        if let Some(proxy_str) = px {
            let proxy =
                reqwest::Proxy::all(&proxy_str).map_err(|e| format!("invalid proxy url: {e}"))?;
            builder = builder.proxy(proxy);
        }
        builder
            .build()
            .map_err(|e| format!("http client build failed: {e}"))
    }

    async fn exchange_codex_refresh_token(
        &self,
        vm: &Value,
        refresh_token: &str,
        proxy_url: Option<&str>,
    ) -> Result<ParsedCodexTokens, CodexRefreshFailure> {
        let rt = refresh_token.trim();
        if rt.is_empty() {
            return Err(CodexRefreshFailure {
                status: 400,
                code: "missing_refresh_token",
                message: "GPT 槽没有 refresh_token，请重新导入 OAuth".to_owned(),
                description: None,
                revoked: false,
                retry_after_ms: None,
            });
        }
        let routing_cur = self.routing.current();
        let ua = codex_user_agent_override(&routing_cur);
        let client = self
            .build_http_client(proxy_url, Duration::from_secs(20))
            .map_err(|e| CodexRefreshFailure {
                status: 502,
                code: "refresh_failed",
                message: e,
                description: None,
                revoked: false,
                retry_after_ms: None,
            })?;
        let token_url = self.resolved_token_url();
        let form = [
            ("grant_type", "refresh_token"),
            ("refresh_token", rt),
            ("client_id", CODEX_OAUTH_CLIENT_ID),
            ("scope", CODEX_OAUTH_SCOPE),
        ];
        let resp = client
            .post(&token_url)
            .header("accept", "application/json")
            .header(
                "user-agent",
                ua.as_deref().unwrap_or(CODEX_DEFAULT_USER_AGENT),
            )
            .form(&form)
            .send()
            .await
            .map_err(|e| {
                let (code, message) = if e.is_connect()
                    && is_local_egress_proxy(vm.get("proxy"))
                    && vm2_hostports::host::node_id(vm).is_some()
                {
                    (
                        "node_egress_unavailable",
                        "节点 SOCKS5 出口连接失败".to_owned(),
                    )
                } else {
                    ("refresh_failed", format!("GPT OAuth 刷新失败: {e}"))
                };
                CodexRefreshFailure {
                    status: 502,
                    code,
                    message,
                    description: None,
                    revoked: false,
                    retry_after_ms: None,
                }
            })?;
        let status = resp.status().as_u16();
        let retry_after_ms = parse_retry_after_ms(
            resp.headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok()),
            CpRoutesState::now_ms(),
        );
        let raw_text = resp.text().await.unwrap_or_default();
        let payload: Value = serde_json::from_str(&raw_text).unwrap_or(Value::Null);
        if status >= 400 {
            let (blob, description) = extract_oauth_error_details(&payload, &raw_text);
            if is_permanent_revocation_error(status, &blob) {
                return Err(CodexRefreshFailure {
                    status,
                    code: "oauth_revoked",
                    message: "GPT OAuth 凭证已被吊销，需重新授权导入".to_owned(),
                    description: description.or_else(|| Some("oauth_revoked".to_owned())),
                    revoked: true,
                    retry_after_ms: None,
                });
            }
            if status == 401 || status == 403 {
                return Err(CodexRefreshFailure {
                    status,
                    code: "refresh_rejected",
                    message: "GPT OAuth 刷新失败，请重新导入".to_owned(),
                    description,
                    revoked: false,
                    retry_after_ms: if status == 403 { retry_after_ms } else { None },
                });
            }
            return Err(CodexRefreshFailure {
                status,
                code: "refresh_failed",
                message: "GPT OAuth 刷新失败，请重新导入".to_owned(),
                description,
                revoked: false,
                retry_after_ms,
            });
        }
        let access = payload
            .get("access_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if access.is_empty() {
            return Err(CodexRefreshFailure {
                status: 502,
                code: "refresh_empty",
                message: "GPT OAuth 刷新返回空 token".to_owned(),
                description: None,
                revoked: false,
                retry_after_ms: None,
            });
        }
        let next_refresh = payload
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(rt);
        let id_tok = payload
            .get("id_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let expires_at = payload
            .get("expires_in")
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite() && *n > 0.0)
            .map(|s| CpRoutesState::now_ms() + (s * 1000.0) as i64)
            .or_else(|| decode_openai_jwt_full(access).expires_at_ms)
            .or_else(|| {
                (!id_tok.is_empty())
                    .then(|| decode_openai_jwt_full(id_tok).expires_at_ms)
                    .flatten()
            });
        Ok(ParsedCodexTokens {
            access_token: access.to_owned(),
            refresh_token: next_refresh.to_owned(),
            id_token: id_tok.to_owned(),
            expires_at,
            ..Default::default()
        })
    }

    /// Persist Codex OAuth revocation onto `vm.json` (`persistCodexCredentialState` +
    /// `markCodexGrantDead`), report `grant_dead` to `SchedulerEngine`, and trigger topology
    /// resync so the revoked slot is removed from scheduling immediately.
    async fn mark_codex_grant_dead(
        &self,
        vm_id: &str,
        grant: scheduler_proto::CodexGrant,
        detail_msg: &str,
        upstream_status: Option<u16>,
    ) {
        let now_ms = CpRoutesState::now_ms();
        let now_iso = vm2_store::jscompat_local::iso_from_ms(now_ms);
        let truncated = vm2_slot::schedule_state::js_slice_prefix(
            if detail_msg.trim().is_empty() {
                "oauth_revoked"
            } else {
                detail_msg.trim()
            },
            300,
        );
        let routing_cur = self.routing.current();
        let reap_cfg = vm2_oauth::revocation::normalize_dead_slot_reap_config(
            routing_cur.get("dead_slot_reap"),
        );
        if !crate::cp_routes::vm_codex::patch_refresh_for_owner(
            &self.vm_store,
            vm_id,
            &grant,
            |rec| {
                rec.set("refresh_error", JsValue::String("oauth_revoked".into()));
                let mut codex = match rec.get("codex") {
                    Some(JsValue::Object(o)) => o.clone(),
                    _ => JsObject::new(),
                };
                codex.set("refresh_error", JsValue::String("oauth_revoked".into()));
                codex.set("refresh_error_at", JsValue::String(now_iso.clone()));
                rec.set("codex", JsValue::Object(codex));

                let already_unschedulable = rec
                    .get("unschedulable")
                    .and_then(|u| u.get("reason"))
                    .is_some_and(JsValue::truthy);
                if !already_unschedulable {
                    let mut detail = JsObject::new();
                    detail.set("message", JsValue::String(truncated.clone()));
                    detail.set(
                        "upstream",
                        upstream_status
                            .map(|s| JsValue::Number(s as f64))
                            .unwrap_or(JsValue::Null),
                    );
                    let _ = vm2_slot::schedule_state::apply_unschedulable(
                        rec,
                        "oauth_revoked",
                        Some(JsValue::Object(detail)),
                        now_ms,
                    );
                    let status_lower = rec
                        .get("status")
                        .and_then(JsValue::as_str)
                        .map(|s| s.trim().to_ascii_lowercase())
                        .unwrap_or_default();
                    if status_lower == "running" {
                        rec.set("status", JsValue::String("paused".into()));
                    }
                    let final_status = rec
                        .get("status")
                        .and_then(JsValue::as_str)
                        .map(|s| s.trim().to_ascii_lowercase())
                        .unwrap_or_default();
                    let is_hard_down = matches!(
                        final_status.as_str(),
                        "stopped" | "dead" | "error" | "disabled"
                    );
                    if reap_cfg.enabled && !is_hard_down {
                        let existing_stop = rec.get("auto_stop").map(to_serde);
                        let unsched_at = rec
                            .get("unschedulable")
                            .and_then(|u| u.get("at"))
                            .map(to_serde);
                        let detail_v = json!(truncated);
                        if let Ok(next_stop) = vm2_oauth::revocation::apply_auto_stop_pending(
                            existing_stop.as_ref(),
                            "oauth_revoked",
                            Some(&detail_v),
                            reap_cfg.delay_sec,
                            unsched_at.as_ref(),
                            now_ms,
                        ) {
                            rec.set("auto_stop", from_serde(&next_stop));
                        }
                    }
                }
                rec.set("updated_at", JsValue::String(now_iso.clone()));
            },
        ) {
            return;
        }

        let store = Vm2Store::from_gateway(&self.gateway_store);
        match store
            .codex_slot_runtime()
            .set_refresh_error(vm_id, "oauth_revoked", &now_iso, &grant)
            .await
        {
            Ok(c) => {
                let _ = c.publish(store.cache().as_ref());
            }
            Err(e) => {
                tracing::warn!(vm_id, error = %e, "codex_slot_runtime.set_refresh_error failed after grant revocation")
            }
        }

        let _ = self.engine.observe_health(HealthObserveRequest {
            codex_grant: grant,
            node_key: NodeKey::from(format!("codex_vm:{vm_id}")),
            channel: None,
            source: "refresh".into(),
            observed_at_ms: Some(now_ms as u64),
            http_status: Some(upstream_status.unwrap_or(401)),
            error_code: Some("oauth_revoked".into()),
            grant_dead: true,
            message: Some(truncated),
            ..Default::default()
        });
        self.trigger_resync("codex_credential_revoked");
    }

    async fn handle_shared_refresh_error(
        &self,
        vm_id: &str,
        grant: scheduler_proto::CodexGrant,
        code: &str,
        status: u16,
        message: &str,
    ) -> CodexCredError {
        if is_shared_kernel_revocation(code, status, message) {
            self.mark_codex_grant_dead(vm_id, grant, message, Some(status))
                .await;
            CodexCredError::new(
                502,
                "oauth_revoked",
                "GPT OAuth 凭证已被吊销，需重新授权导入",
            )
        } else {
            CodexCredError::new(
                if status == 503 { 503 } else { 502 },
                code.to_owned(),
                format!("GPT OAuth 刷新失败: {message}"),
            )
        }
    }

    /// Node panel `oauth/refresh` shared branch: `ops/refresh` on the host kernel, then mirror
    /// the new expiry into `vm.json` (`codex.expires_at` / `refreshed_at`) and resync topology.
    async fn refresh_via_shared_kernel(
        &self,
        vm_id: &str,
        vm: &Value,
    ) -> Result<Value, CodexCredError> {
        self.refresh_via_shared_kernel_when(vm_id, vm, None).await
    }

    async fn refresh_via_shared_kernel_when(
        &self,
        vm_id: &str,
        vm: &Value,
        automatic: Option<AutomaticRefresh<'_>>,
    ) -> Result<Value, CodexCredError> {
        let _guard = self.lock_grant(vm_id).await;
        self.check_grant(vm_id, &refresh_grant(vm))?;
        if let Some(check) = automatic
            && let Some(out) = self.skip_automatic_refresh(vm_id, check)?
        {
            return Ok(out);
        }
        // Automatic renewal is already paced by its own interval; it records failures below but
        // is not held back by them.
        if automatic.is_none()
            && let Some(rem_ms) = self
                .refresh_backoff
                .remaining_ms(vm_id, CpRoutesState::now_ms())
        {
            return Err(CodexCredError::new(
                429,
                "refresh_backoff",
                format!(
                    "GPT OAuth 刷新处于短期退避中，请 {} 秒后重试",
                    (rem_ms + 999) / 1000
                ),
            ));
        }
        let first = read_codex_accounts(&self.project_root, vm_id)
            .into_iter()
            .next()
            .unwrap_or(Value::Null);
        let has_refresh = first
            .get("refresh_token")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
            || vm
                .get("codex")
                .and_then(|c| c.get("has_refresh"))
                .and_then(Value::as_bool)
                == Some(true);
        if !has_refresh {
            return Err(CodexCredError::new(
                400,
                "credential_mode_unsupported",
                "GPT 槽没有 refresh_token，请重新导入 OAuth",
            ));
        }
        let routing_cur = self.routing.current();
        let account = refresh_grant(vm);
        let ack = match self
            .codex_supervisor
            .refresh_shared_account(vm, &routing_cur)
            .await
        {
            Ok(ack) => ack,
            Err(e) => {
                tracing::warn!(vm_id = %vm_id, error = %e, "codex shared kernel refresh failed");
                if !is_shared_kernel_revocation(&e.code, e.status, &e.message) {
                    self.refresh_backoff.record_transient_failure(
                        vm_id,
                        e.status,
                        None,
                        CpRoutesState::now_ms(),
                    );
                }
                return Err(self
                    .handle_shared_refresh_error(vm_id, account, &e.code, e.status, &e.message)
                    .await);
            }
        };
        self.refresh_backoff.clear(vm_id);
        self.check_grant(vm_id, &account)?;
        let latest = read_codex_accounts(&self.project_root, vm_id)
            .into_iter()
            .next()
            .unwrap_or(Value::Null);
        let expires_at = ack.expires_at.or_else(|| {
            crate::codex_supervisor::normalize_credential_expires_at_ms(latest.get("expires_at"))
        });
        let text = |k: &str| {
            latest
                .get(k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        let (email, account_id) = (text("email"), text("chatgpt_account_id"));
        let resolved = self
            .bind_account(vm_id, &account, account_id.as_deref())
            .await?;
        let (plan, until) = (
            text("chatgpt_plan_type"),
            text("chatgpt_subscription_active_until"),
        );
        let now_iso = CpRoutesState::now_iso();
        let updated = self
            .vm_store
            .patch(vm_id, |rec| {
                let mut codex = match rec.get("codex") {
                    Some(JsValue::Object(o)) => o.clone(),
                    _ => JsObject::new(),
                };
                if let Some(exp) = expires_at {
                    codex.set("expires_at", JsValue::Number(exp as f64));
                }
                if let Some(ref e) = email {
                    codex.set("email", JsValue::String(e.clone()));
                }
                if resolved.completes(&account) {
                    super::vm_codex::bind_disk_quota(rec, &mut codex, &resolved);
                }
                if let Some(ref a) = account_id {
                    codex.set("chatgpt_account_id", JsValue::String(a.clone()));
                }
                if let Some(ref p) = plan {
                    codex.set("chatgpt_plan_type", JsValue::String(p.clone()));
                }
                if let Some(ref u) = until {
                    codex.set(
                        "chatgpt_subscription_active_until",
                        JsValue::String(u.clone()),
                    );
                }
                codex.set("refreshed_at", JsValue::String(now_iso.clone()));
                clear_old_refresh_error(&mut codex, &now_iso);
                clear_old_refresh_error(rec, &now_iso);
                rec.set("codex", JsValue::Object(codex));
                vm2_slot::schedule_state::derive_schedule_fields(rec, true);
                rec.set("updated_at", JsValue::String(now_iso.clone()));
                Patch::Mutated
            })
            .map_err(|e| {
                CodexCredError::new(500, "vm_patch_failed", format!("更新槽位记录失败: {e}"))
            })?
            .ok_or_else(|| CodexCredError::new(404, "vm_not_found", "VM not found"))?;
        self.sync_codex_slot_runtime_after_commit(vm_id, false, &now_iso, &resolved)
            .await?;
        self.trigger_resync("codex_credential_refreshed");
        let updated_val = to_serde(&JsValue::Object(updated));
        Ok(json!({
            "ok": true,
            "refreshed": true,
            "source": "codex-shared-kernel",
            "credential_generation": ack.credential_generation,
            "vm": summarize_vm_with_routing(&updated_val, CpRoutesState::now_ms() as f64, Some(&routing_cur)),
        }))
    }

    async fn bind_account(
        &self,
        id: &str,
        grant: &scheduler_proto::CodexGrant,
        account: Option<&str>,
    ) -> Result<scheduler_proto::CodexGrant, CodexCredError> {
        super::vm_codex::bind_refresh_identity(
            Some(&Vm2Store::from_gateway(&self.gateway_store)),
            id,
            grant,
            account,
        )
        .await
        .map_err(|(code, status)| CodexCredError::new(status, &code, "无法绑定刷新授权"))
    }

    async fn sync_codex_slot_runtime_after_commit(
        &self,
        vm_id: &str,
        replace_credentials: bool,
        at_iso: &str,
        grant: &scheduler_proto::CodexGrant,
    ) -> Result<(), CodexCredError> {
        let Some(store) = &self.grant_store else {
            return Ok(());
        };
        let repo = store.codex_slot_runtime();
        let res = if replace_credentials {
            repo.replace_grant(vm_id, grant).await
        } else {
            repo.clear_refresh_error(vm_id, at_iso, grant).await
        };
        Self::publish_grant(store, vm_id, replace_credentials, res)
    }

    fn publish_grant(
        store: &Vm2Store,
        vm_id: &str,
        replace_credentials: bool,
        res: vm2_store::Result<vm2_core::Committed<bool>>,
    ) -> Result<(), CodexCredError> {
        match res {
            Ok(committed) => {
                // A refresh may have no error to clear. Only replacement returns
                // acceptance of the grant itself.
                if !committed.publish(store.cache().as_ref()) && replace_credentials {
                    return Err(CodexCredError::new(
                        409,
                        "codex_grant_conflict",
                        "槽位授权已变更",
                    ));
                }
            }
            Err(_) if replace_credentials => {
                return Err(CodexCredError::new(
                    503,
                    "codex_grant_failed",
                    "提交槽位授权失败",
                ));
            }
            Err(e) => {
                tracing::warn!(
                    vm_id = %vm_id,
                    replace_credentials,
                    error = %e,
                    "failed to clear stale codex_slot_runtime after credential update"
                );
            }
        }
        Ok(())
    }

    /// With `skip_existing`, refuse an account another slot holds; the returned guard keeps a
    /// concurrent import of the same account out until this one is committed.
    async fn claim_new_account(
        &self,
        vm_id: &str,
        tokens: &ParsedCodexTokens,
        body: &Value,
    ) -> Result<Option<tokio::sync::MutexGuard<'_, ()>>, CodexCredError> {
        if !flag(body, "skip_existing") {
            return Ok(None);
        }
        let guard = self.new_account.lock().await;
        self.refuse_existing_account(vm_id, tokens)?;
        Ok(Some(guard))
    }

    async fn commit_codex_tokens(
        &self,
        vm_id: &str,
        tokens: &ParsedCodexTokens,
        source: &str,
        commit: TokenCommit<'_>,
    ) -> Result<Value, CodexCredError> {
        self.commit_codex_tokens_with_vm(vm_id, tokens, source, commit)
            .await
            .map(|(out, _vm)| out)
    }

    async fn commit_codex_tokens_with_vm(
        &self,
        vm_id: &str,
        tokens: &ParsedCodexTokens,
        source: &str,
        commit: TokenCommit<'_>,
    ) -> Result<(Value, Value), CodexCredError> {
        let replace_credentials = matches!(commit, TokenCommit::Replace);
        if let TokenCommit::Refresh(request) = commit {
            self.check_grant(vm_id, request)?;
        }
        // A refresh already holds this mutex across the exchange. Replacement
        // takes it here through the file, VM and runtime-row commit.
        let _guard = if replace_credentials {
            self.lock_grant(vm_id).await
        } else {
            None
        };
        if replace_credentials {
            self.siwc().refuse_codex(vm_id)?;
        }
        let mut connection;
        let mut replacement = None;
        let replacement_version = if replace_credentials {
            let record = self
                .vm_store
                .read(vm_id)
                .map_err(|_| CodexCredError::new(500, "vm_read_failed", "读取槽位记录失败"))?
                .ok_or_else(|| CodexCredError::new(404, "vm_not_found", "VM not found"))?;
            let candidate = vm2_slot::package_import::next_codex_version(&record);
            if let Some(store) = &self.grant_store {
                use vm2_store::repos::codex_slot_runtime::CodexReplacement;
                let failed =
                    |_| CodexCredError::new(503, "codex_grant_failed", "读取槽位授权代次失败");
                connection = store.db().write().await.map_err(failed)?;
                let pending = CodexReplacement::begin(&mut connection, vm_id, candidate)
                    .await
                    .map_err(failed)?;
                let version = pending.version();
                replacement = Some((store, pending));
                Some(version)
            } else {
                Some(candidate)
            }
        } else {
            None
        };
        let access_token = tokens.access_token.as_str();
        let refresh_token = tokens.refresh_token.as_str();
        let id_token = tokens.id_token.as_str();

        // Prefer id_token claims and fill gaps from access_token (`openaiIdentityFromOauthTokens`).
        let id_claims = if id_token.is_empty() {
            OpenAiJwtClaims::default()
        } else {
            decode_openai_jwt_full(id_token)
        };
        let access_claims = if access_token.is_empty() {
            OpenAiJwtClaims::default()
        } else {
            decode_openai_jwt_full(access_token)
        };

        let email = tokens
            .email
            .clone()
            .or(id_claims.email)
            .or(access_claims.email);
        let account_id = tokens
            .account_id
            .clone()
            .or(id_claims.chatgpt_account_id)
            .or(access_claims.chatgpt_account_id);
        let binding = if let TokenCommit::Refresh(request) = commit {
            let owner = self
                .bind_account(vm_id, request, account_id.as_deref())
                .await?;
            owner.completes(request).then_some(owner)
        } else {
            None
        };
        let plan_type = if id_claims.has_plan_type {
            id_claims.chatgpt_plan_type
        } else {
            tokens.plan_type.clone().or(access_claims.chatgpt_plan_type)
        };
        let active_until = if id_claims.has_active_until {
            id_claims.chatgpt_subscription_active_until
        } else {
            tokens
                .active_until
                .clone()
                .or(access_claims.chatgpt_subscription_active_until)
        };
        let expires_at = tokens
            .expires_at
            .filter(|e| *e > 0)
            .or(access_claims.expires_at_ms)
            .or(id_claims.expires_at_ms);

        let mut accounts = read_codex_accounts(&self.project_root, vm_id);
        let mut first = accounts
            .first()
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if replace_credentials {
            for stale_key in [
                "id",
                "email",
                "chatgpt_account_id",
                "account_id",
                "chatgpt_subscription_active_until",
                "chatgpt_plan_type",
                "plan_type",
                "workspace_id",
                "organization_id",
                "access_token",
                "refresh_token",
                "id_token",
                "expires_at",
            ] {
                first.remove(stale_key);
            }
        }
        if !access_token.is_empty() {
            first.insert("access_token".into(), json!(access_token));
        }
        if !refresh_token.is_empty() {
            first.insert("refresh_token".into(), json!(refresh_token));
        }
        if !id_token.is_empty() {
            first.insert("id_token".into(), json!(id_token));
        }
        if let Some(exp) = expires_at.filter(|e| *e > 0) {
            first.insert("expires_at".into(), json!(exp));
        }
        if let Some(ref a) = account_id {
            first.insert("chatgpt_account_id".into(), json!(a));
        }
        if let Some(ref e) = email {
            first.insert("email".into(), json!(e));
        }
        if let Some(ref p) = plan_type {
            first.insert("chatgpt_plan_type".into(), json!(p));
        }
        if let Some(ref u) = active_until {
            first.insert("chatgpt_subscription_active_until".into(), json!(u));
        }
        if replace_credentials || clean_opt_str(first.get("id")).is_none() {
            let entry_id = email
                .as_deref()
                .or(account_id.as_deref())
                .unwrap_or("codex");
            first.insert("id".into(), json!(entry_id));
        }
        let now_iso = CpRoutesState::now_iso();
        first.insert("updated_at".into(), json!(now_iso));
        first.insert("source".into(), json!(source));

        let routing_cur = self.routing.current();

        // ABI 2 single-writer red line: in shared mode the host kernel owns
        // `codex-credentials.json`; hand it the credential (`CredentialPut`) and only record
        // the slot as credentialed once the kernel acknowledged the write. Without a reachable
        // shared kernel (per-slot mode, kernel down) nothing else writes the file.
        let kernel_ack = if self.codex_supervisor.mode() == CodexKernelMode::Shared {
            let vm_val = self
                .vm_store
                .read(vm_id)
                .map_err(|e| {
                    CodexCredError::new(500, "vm_read_failed", format!("读取槽位记录失败: {e}"))
                })?
                .map(|o| to_serde(&JsValue::Object(o)))
                .ok_or_else(|| CodexCredError::new(404, "vm_not_found", "VM not found"))?;
            match self
                .codex_supervisor
                .push_shared_credential(&vm_val, &routing_cur, &first)
                .await
            {
                Ok(ack) => Some(ack),
                Err(e)
                    if matches!(
                        e.code.as_str(),
                        "codex_kernel_unavailable" | "codex_account_upsert_failed"
                    ) =>
                {
                    // Node `tryUpsertSharedCodex` → `available: false`: the kernel does not
                    // serve this account, so the file has no concurrent writer.
                    tracing::warn!(vm_id = %vm_id, error = %e, "codex shared kernel unavailable; writing codex-credentials.json directly");
                    None
                }
                Err(e) => {
                    tracing::error!(vm_id = %vm_id, error = %e, "codex shared kernel credential import failed");
                    let status = if (400..600).contains(&e.status) {
                        e.status
                    } else {
                        502
                    };
                    return Err(CodexCredError::new(status, e.code, e.message));
                }
            }
        } else {
            None
        };
        if kernel_ack.is_none() {
            let first_val = Value::Object(first);
            if accounts.is_empty() {
                accounts.push(first_val);
            } else {
                accounts[0] = first_val;
            }
            write_codex_accounts(&self.project_root, vm_id, &accounts).map_err(|e| {
                CodexCredError::new(
                    500,
                    "credential_write_failed",
                    format!("写入 GPT 凭证失败: {e}"),
                )
            })?;
        }

        let has_access = !access_token.is_empty();
        let has_refresh = !refresh_token.is_empty();
        let global_quota =
            normalize_openai_quota_policy(routing_cur.get("codex").and_then(|c| c.get("quota")));
        let global_max_concurrency = vm2_core::routing::capacity::row(&routing_cur, "openai_plus")
            ["max_concurrency"]
            .as_f64()
            .unwrap_or(3.0);
        let global_max_rpm = global_quota
            .get("max_rpm")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let global_max_sessions = global_quota
            .get("max_sessions")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);

        let commit_iso = CpRoutesState::now_iso();
        let updated = self
            .vm_store
            .patch(vm_id, |rec| {
                let was_codex = vm2_slot::kind::is_codex_vm(&JsValue::Object(rec.clone()));
                rec.set("platform", JsValue::String("openai".into()));
                rec.set("family", JsValue::String("codex".into()));
                rec.set("codex_kernel", JsValue::Bool(true));

                let mut codex = match rec.get("codex") {
                    Some(JsValue::Object(o)) => o.clone(),
                    _ => JsObject::new(),
                };
                codex.set("has_access", JsValue::Bool(has_access));
                codex.set("has_refresh", JsValue::Bool(has_refresh));
                codex.set("source", JsValue::String(source.to_owned()));
                codex.set("refreshed_at", JsValue::String(now_iso.clone()));

                if let Some(version) = replacement_version {
                    // Clear stale identity, token, and quota fields from any previous account.
                    for stale_key in [
                        "account_id",
                        "id_token",
                        "plan_type",
                        "workspace_id",
                        "organization_id",
                        "extra",
                        "usage",
                        "credits",
                        "reset_credits",
                    ] {
                        codex.remove(stale_key);
                    }
                    for stale_top in [
                        "workspace_id",
                        "organization_id",
                        "codex_extra",
                        "codex_usage",
                    ] {
                        rec.remove(stale_top);
                    }
                    match expires_at.filter(|e| *e > 0) {
                        Some(exp) => codex.set("expires_at", JsValue::Number(exp as f64)),
                        None => codex.set("expires_at", JsValue::Null),
                    };
                    match email {
                        Some(ref e) => {
                            codex.set("email", JsValue::String(e.clone()));
                            rec.set("email", JsValue::String(e.clone()));
                        }
                        None => {
                            codex.set("email", JsValue::Null);
                            rec.remove("email");
                        }
                    };
                    match account_id {
                        Some(ref a) => codex.set("chatgpt_account_id", JsValue::String(a.clone())),
                        None => codex.set("chatgpt_account_id", JsValue::Null),
                    };
                    match plan_type {
                        Some(ref p) => codex.set("chatgpt_plan_type", JsValue::String(p.clone())),
                        None => {
                            codex.remove("chatgpt_plan_type");
                        }
                    };
                    match active_until {
                        Some(ref u) => codex.set(
                            "chatgpt_subscription_active_until",
                            JsValue::String(u.clone()),
                        ),
                        None => {
                            codex.remove("chatgpt_subscription_active_until");
                        }
                    };
                    codex.set("_token_version", JsValue::Number(version));
                } else {
                    if let Some(exp) = expires_at.filter(|e| *e > 0) {
                        codex.set("expires_at", JsValue::Number(exp as f64));
                    }
                    if let Some(ref e) = email {
                        codex.set("email", JsValue::String(e.clone()));
                        rec.set("email", JsValue::String(e.clone()));
                    }
                    if let Some(owner) = &binding {
                        super::vm_codex::bind_disk_quota(rec, &mut codex, owner);
                    }
                    if let Some(ref a) = account_id {
                        codex.set("chatgpt_account_id", JsValue::String(a.clone()));
                    }
                    if let Some(ref p) = plan_type {
                        codex.set("chatgpt_plan_type", JsValue::String(p.clone()));
                    }
                    if let Some(ref u) = active_until {
                        codex.set(
                            "chatgpt_subscription_active_until",
                            JsValue::String(u.clone()),
                        );
                    }
                }
                if replace_credentials {
                    codex.remove("refresh_error");
                    codex.remove("refresh_error_at");
                    rec.remove("refresh_error");
                    rec.remove("refresh_error_at");
                } else {
                    clear_old_refresh_error(&mut codex, &commit_iso);
                    clear_old_refresh_error(rec, &commit_iso);
                }
                rec.set("codex", JsValue::Object(codex));

                if replace_credentials {
                    let prev_policy = match rec.get("policy") {
                        Some(JsValue::Object(o)) => o.clone(),
                        _ => JsObject::new(),
                    };
                    let preserve_pin = |val_key: &str, ov_key: &str| -> Option<f64> {
                        if !was_codex {
                            return None;
                        }
                        if prev_policy.get(ov_key) != Some(&JsValue::Bool(true)) {
                            return None;
                        }
                        match prev_policy.get(val_key) {
                            Some(JsValue::Number(n))
                                if n.is_finite() && n.fract() == 0.0 && *n >= 0.0 =>
                            {
                                Some(*n)
                            }
                            _ => None,
                        }
                    };
                    let mut next_policy = prev_policy.clone();
                    match preserve_pin("maxConcurrency", "concurrencyOverride") {
                        Some(v) => {
                            next_policy.set("maxConcurrency", JsValue::Number(v));
                            next_policy.set("concurrencyOverride", JsValue::Bool(true));
                        }
                        None => {
                            next_policy
                                .set("maxConcurrency", JsValue::Number(global_max_concurrency));
                            next_policy.set("concurrencyOverride", JsValue::Bool(false));
                        }
                    }
                    match preserve_pin("maxRpm", "rpmOverride") {
                        Some(v) => {
                            next_policy.set("maxRpm", JsValue::Number(v));
                            next_policy.set("rpmOverride", JsValue::Bool(true));
                        }
                        None => {
                            next_policy.set("maxRpm", JsValue::Number(global_max_rpm));
                            next_policy.set("rpmOverride", JsValue::Bool(false));
                        }
                    }
                    match preserve_pin("maxSessions", "sessionsOverride") {
                        Some(v) => {
                            next_policy.set("maxSessions", JsValue::Number(v));
                            next_policy.set("sessionsOverride", JsValue::Bool(true));
                        }
                        None => {
                            next_policy.set("maxSessions", JsValue::Number(global_max_sessions));
                            next_policy.set("sessionsOverride", JsValue::Bool(false));
                        }
                    }
                    rec.set("policy", JsValue::Object(next_policy));
                }

                let snap = JsValue::Object(rec.clone());
                vm2_slot::kind::stamp_vm_kind(rec, &snap);

                let now_ms = CpRoutesState::now_ms();
                if replace_credentials && !vm2_slot::schedule_state::keeps_exit_released_marker(rec)
                {
                    let _ = vm2_slot::schedule_state::apply_clear_unschedulable(
                        rec,
                        "credential_import",
                        now_ms,
                    );
                }
                vm2_slot::schedule_state::derive_schedule_fields(rec, true);
                rec.set("updated_at", JsValue::String(commit_iso.clone()));
                Patch::Mutated
            })
            .map_err(|e| {
                CodexCredError::new(500, "vm_patch_failed", format!("更新槽位记录失败: {e}"))
            })?
            .ok_or_else(|| CodexCredError::new(404, "vm_not_found", "VM not found"))?;

        let updated_val = to_serde(&JsValue::Object(updated));
        let committed_grant = refresh_grant(&updated_val);
        if let Some((store, pending)) = replacement {
            let result = pending.commit(&committed_grant).await;
            Self::publish_grant(store, vm_id, true, result)?;
        } else {
            self.sync_codex_slot_runtime_after_commit(
                vm_id,
                replace_credentials,
                &commit_iso,
                &committed_grant,
            )
            .await?;
        }

        if replace_credentials {
            let node_key = NodeKey::from(format!("codex_vm:{vm_id}"));
            let _ = self.engine.unrest(UnrestRequest {
                node_key: node_key.clone(),
                model_scope: None,
                permanent_only: false,
                clear_ban: true,
                credential_replaced: true,
            });
            let _ = self
                .engine
                .credential_replaced(HealthCredentialReplacedRequest {
                    node_key,
                    channel: None,
                    source: Some(source.into()),
                    observed_at_ms: Some(CpRoutesState::now_ms() as u64),
                });
            if let Some(store) = &self.grant_store {
                match store
                    .remediation()
                    .finish_manual_enable("codex_vm", vm_id, None)
                    .await
                {
                    Ok(c) => {
                        c.publish(store.cache().as_ref());
                    }
                    Err(e) => tracing::warn!(vm_id, error = %e, "manual enable was not recorded"),
                }
            }
        }
        self.trigger_resync("codex_credential_updated");

        let vm_summary = summarize_vm_with_routing(
            &updated_val,
            CpRoutesState::now_ms() as f64,
            Some(&routing_cur),
        );
        Ok((
            json!({
                "ok": true,
                "vm": vm_summary,
                "platform": "openai",
                "source": source,
            }),
            updated_val,
        ))
    }
}

#[async_trait]
impl SlotCredRuntime for GatewaySlotCredRuntime {
    fn routing(&self) -> Value {
        (*self.routing.current()).clone()
    }

    fn require_slot_proxy(&self, vm: &Value, body: &Value) -> Result<String, ProxyRefusal> {
        if let Some(raw) = body
            .get("proxy_url")
            .or_else(|| body.get("proxyUrl"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Ok(raw.to_owned());
        }
        if let Some(url) = credential_proxy(vm).map_err(|e| ProxyRefusal {
            status: e.status,
            message: e.message,
            reason: Some(e.code),
        })? {
            return Ok(url);
        }
        Err(ProxyRefusal {
            status: 400,
            message: "虚拟机未绑定 SOCKS5，请先分配代理再生成授权链接".to_owned(),
            reason: Some("proxy_required".to_owned()),
        })
    }

    fn proxy_label(&self, _proxy_id: Option<&str>) -> Option<String> {
        None
    }

    fn supplier_tag(&self, vm_id: &str) -> Option<Value> {
        self.supplier_tags.get("vm", vm_id)
    }

    fn egress_view(&self, vm: &Value) -> EgressView {
        egress_view_for_vm(vm)
    }

    fn invalidate_live_credentials(&self) {
        self.trigger_resync("live_credentials_invalidated");
    }

    async fn generate_auth_url(
        &self,
        _vm_id: &str,
        _proxy_url: &str,
        _flavor: &Value,
    ) -> Result<Value, HelperError> {
        Err(HelperError::new(
            "claude_oauth_helper_unavailable",
            "Claude OAuth helper not configured on this gateway",
        ))
    }

    async fn exchange_auth_code(
        &self,
        _vm: &Value,
        _session_id: &str,
        _code: &str,
    ) -> Result<Grant, HelperError> {
        Err(HelperError::new(
            "claude_oauth_helper_unavailable",
            "Claude OAuth exchange not configured on this gateway",
        ))
    }

    async fn complete_setup_token(
        &self,
        _vm_id: &str,
        _session_id: &str,
        _code: &str,
    ) -> Result<Grant, HelperError> {
        Err(HelperError::new(
            "claude_oauth_helper_unavailable",
            "Claude setup-token not configured on this gateway",
        ))
    }

    async fn session_key_to_oauth(
        &self,
        _vm: &Value,
        _session_key: &str,
        _inference: bool,
    ) -> Result<Grant, HelperError> {
        Err(HelperError::new(
            "claude_oauth_helper_unavailable",
            "Claude sessionKey exchange not configured on this gateway",
        ))
    }

    async fn enrich_identity(&self, oauth: Value, _proxy_url: &str) -> Value {
        oauth
    }

    async fn finish_oauth_import(&self, _attempt: &str, _ok: bool) -> Option<Value> {
        None
    }

    fn ensure_machine_profile(
        &self,
        _vm: &mut Value,
        _account_uuid: Option<&str>,
        _email: Option<&str>,
        _org_uuid: Option<&str>,
        _timezone_hint: Option<&str>,
        _force_reseed: bool,
    ) -> ProfileEnsured {
        ProfileEnsured::default()
    }

    fn sync_claude_profile_json(&self, _vm: &Value, _wipe_account_state: bool) {}

    fn kernel_supports_machine_profile(&self, _vm: &Value, _health: Option<&Value>) -> bool {
        false
    }

    fn write_guest_machine_id(&self, _vm_id: &str, _machine_id: &str) {}

    fn apply_official_fingerprint(&self, _vm_id: &str) {}

    async fn sync_identity_timezone(&self, _vm: &Value, _telemetry: Option<bool>) {}

    fn host_native(&self, _vm: &Value) -> bool {
        true
    }

    fn host_supports_official_cc(&self, _vm: &Value) -> bool {
        false
    }

    async fn host_wipe_credentials(&self, _vm: &Value) {}

    async fn host_sync_credentials(&self, _vm: &Value) -> Result<(), String> {
        Ok(())
    }

    async fn host_sync_claude_profile(&self, _vm: &Value) {}

    fn custom_kvm_slot(&self, _vm: &Value) -> bool {
        false
    }

    async fn sync_custom_kvm(&self, _vm: &Value, _targets: &[&str]) {}

    fn proxy_desynced(&self, _vm: &Value) -> bool {
        false
    }

    fn adopt_pool_proxy(&self, _vm_id: &str, _existing: &mut Value) {}

    async fn kernel_health(&self, _vm: &Value, _timeout_ms: Option<u64>) -> Option<Value> {
        None
    }

    fn kernel_reachable(&self, _health: Option<&Value>) -> bool {
        false
    }

    fn kernel_busy(&self, _health: Option<&Value>) -> bool {
        false
    }

    async fn prepare_slot(&self, _vm: &Value, _reload: bool) -> Result<Value, String> {
        Ok(json!({ "type": "host" }))
    }

    fn write_kernel_config(&self, _vm: &Value, _publish: bool, _capabilities: Option<&Value>) {}

    async fn kernel_slot_reset(&self, _vm: &Value, _health: Option<&Value>) {}

    fn trigger_kernel_slot_reset(&self, _vm: &Value) {}

    async fn restart_kernel(&self, _vm: &Value) -> Value {
        json!({ "ok": true })
    }

    fn wrap_hop_inflight(&self, _vm: &Value) -> f64 {
        0.0
    }

    fn reload_kernel_when_idle(&self, _vm: &Value) {}

    async fn client_credentials_sync(&self, _vm: &Value) -> Value {
        json!({ "ok": true })
    }

    fn write_seed_files(
        &self,
        _vm: &Value,
        _existing_settings: Option<&Value>,
        _replace_env: Option<bool>,
    ) -> Value {
        json!({ "wrote": false })
    }

    fn host_kind(&self, _vm: &Value) -> String {
        "host".to_owned()
    }

    async fn host_seed_files(&self, _vm: &Value) -> Result<Value, String> {
        Ok(json!({ "files": {} }))
    }

    async fn host_sync_seed(&self, _vm: &Value) -> Result<Value, String> {
        Ok(json!({ "published": false }))
    }

    async fn telemetry_runtime(&self, _vm: &Value) -> Option<Value> {
        None
    }

    async fn telemetry_log(&self, _vm: &Value) -> Result<Value, String> {
        Ok(json!({ "entries": [], "status": "unavailable" }))
    }

    async fn timezone_from_proxy(&self, _vm_id: &str) -> Value {
        json!({ "ok": false })
    }

    async fn apply_native_telemetry(&self, _vm: &Value, _replace_env: bool) -> ServiceOutcome {
        json!({ "ok": true })
    }

    fn clear_auth_cooldowns(&self, _vm_id: &str, _account_id: &str) {}

    fn rebind_account(&self, _account_uuid: &str, _vm_id: &str, _email: Option<&str>) {}

    fn set_max_rpm(&self, _account_uuid: &str, _rpm: f64) {}

    fn ensure_slot(
        &self,
        _vm_id: &str,
        _email: Option<&str>,
        _display_name: Option<&str>,
    ) -> Option<Value> {
        None
    }

    fn sync_slot_metadata(&self, vm_id: &str, email: Option<&str>, clear_email: bool) {
        let mut patch = Map::new();
        if clear_email {
            patch.insert("email".into(), Value::Null);
        } else if let Some(e) = email.map(str::trim).filter(|s| !s.is_empty()) {
            patch.insert("email".into(), json!(e));
        } else {
            return;
        }
        let provider = self
            .vm_store
            .read(vm_id)
            .ok()
            .flatten()
            .map(|v| {
                if vm2_slot::kind::is_codex_vm(&JsValue::Object(v)) {
                    "openai"
                } else {
                    "anthropic"
                }
            })
            .unwrap_or("openai");
        let slot_id = vm2_slot::slot_code::canonical_slot_id(vm_id, provider);
        let store = Vm2Store::from_gateway(&self.gateway_store);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if let Ok(c) = store
                    .slot_identities()
                    .update_metadata(&slot_id, &patch)
                    .await
                {
                    c.publish(store.cache().as_ref());
                }
            });
        }
    }

    fn lifecycle(&self, _call: TrackerCall) {}

    async fn delete_sticky(&self, _vm_id: &str) {}

    fn reset_session_state(&self, _vm_id: &str, _account_id: Option<&str>, _epoch: f64) {}

    async fn sync_config_now(&self, reason: &str) {
        self.trigger_resync(reason);
    }

    async fn unrest_node(&self, vm_id: &str) {
        let is_codex = self
            .vm_store
            .read(vm_id)
            .ok()
            .flatten()
            .is_some_and(|v| vm2_slot::kind::is_codex_vm(&JsValue::Object(v)));
        let node_key = if is_codex {
            format!("codex_vm:{vm_id}")
        } else {
            format!("claude_vm:{vm_id}")
        };
        let _ = self.engine.unrest(UnrestRequest {
            node_key: NodeKey::from(node_key),
            model_scope: None,
            permanent_only: false,
            clear_ban: false,
            credential_replaced: true,
        });
    }

    fn account_repo_clear_email(&self, _vm_id: &str) {}

    fn schedule_official_cc(
        &self,
        _vm_id: &str,
        _mode: &str,
        _account_uuid: Option<&str>,
        _email: Option<&str>,
    ) -> Value {
        json!({ "scheduled": false })
    }

    fn probe_usage(&self, _vm_id: &str) {}

    // ------------------------------------------------------------------ Codex OAuth flows

    async fn codex_generate_auth_url(
        &self,
        vm_id: &str,
        _proxy_url: &str,
        body: &Value,
    ) -> Result<Value, CodexCredError> {
        if codex_siwc::is_siwc_flavor(body) {
            return self.siwc().generate(vm_id, body);
        }
        self.siwc().refuse_codex(vm_id)?;
        let now_ms = CpRoutesState::now_ms();
        let state = random_b64url_32();
        let code_verifier = random_b64url_32();
        let code_challenge = sha256_b64url(&code_verifier);
        let session_id = Uuid::new_v4().simple().to_string();

        let explicit_install = body
            .get("installation_id")
            .or_else(|| body.get("installationId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let install_id = explicit_install
            .or_else(|| {
                let comp_dir = self.project_root.join("data").join("computers").join(vm_id);
                let profile = vm2_slot::identity::unified::read_computer_profile(
                    &comp_dir.to_string_lossy(),
                )?;
                let profile_js = JsValue::Object(profile);
                let derived =
                    vm2_slot::identity::native::derive_codex_identity_from_computer_profile(
                        Some(&profile_js),
                        None,
                    );
                derived
                    .get("deviceId")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| Uuid::new_v4().to_string());

        let auth_url = build_codex_desktop_auth_url(&state, &code_challenge, &install_id);
        let ttl_ms = if flag(body, "batch") {
            CODEX_OAUTH_BATCH_SESSION_TTL_MS
        } else {
            CODEX_OAUTH_SESSION_TTL_MS
        };
        {
            let mut guard = self.pkce_sessions.lock();
            guard.retain(|_, s| now_ms <= s.expires_at_ms);
            if guard.len() >= MAX_CODEX_OAUTH_SESSIONS {
                if let Some(oldest_k) = guard
                    .iter()
                    .min_by_key(|(_, s)| s.created_at_ms)
                    .map(|(k, _)| k.clone())
                {
                    guard.remove(&oldest_k);
                }
            }
            guard.insert(
                session_id.clone(),
                CodexPkceSession {
                    state: state.clone(),
                    code_verifier,
                    vm_id: vm_id.to_owned(),
                    created_at_ms: now_ms,
                    expires_at_ms: now_ms + ttl_ms,
                },
            );
        }

        Ok(json!({
            "auth_url": auth_url,
            "session_id": session_id,
            "state": state,
            "expires_at": now_ms + ttl_ms,
            "vm_id": vm_id,
            "flavor": "codex",
        }))
    }

    async fn codex_batch_preview(&self, body: &Value) -> Result<Value, CodexCredError> {
        self.preview_accounts(body)
    }

    async fn codex_exchange_auth_code(
        &self,
        vm: &Value,
        session_id: &str,
        code: &str,
        proxy_url: &str,
        body: &Value,
        _actor: &str,
    ) -> Result<Value, CodexCredError> {
        let vm_id = vm
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if vm_id.is_empty() {
            return Err(CodexCredError::new(400, "vm_required", "vm_id required"));
        }
        if codex_siwc::is_siwc_flavor(body) {
            return self.siwc().exchange(vm_id, session_id, code).await;
        }
        self.siwc().refuse_codex(vm_id)?;
        let now_ms = CpRoutesState::now_ms();
        let session = {
            let mut guard = self.pkce_sessions.lock();
            guard.retain(|_, s| now_ms <= s.expires_at_ms);
            guard.get(session_id).cloned()
        }
        .ok_or_else(|| {
            CodexCredError::new(
                400,
                "session_expired",
                "授权会话不存在或已过期，请重新生成授权链接",
            )
        })?;
        if session.vm_id != vm_id {
            return Err(CodexCredError::new(
                400,
                "session_vm_mismatch",
                "授权会话与当前虚拟机不匹配",
            ));
        }
        let (parsed_code, parsed_state) = parse_codex_oauth_callback(code);
        if parsed_code.is_empty() {
            return Err(CodexCredError::new(
                400,
                "code_required",
                "请粘贴 Codex 回调 URL 或授权码",
            ));
        }
        if !parsed_state.is_empty() && parsed_state != session.state {
            return Err(CodexCredError::new(
                400,
                "state_mismatch",
                "回调 state 与授权会话不匹配",
            ));
        }

        let effective_px = if !proxy_url.trim().is_empty() {
            Some(proxy_url.trim().to_owned())
        } else {
            credential_proxy(vm)?
        };
        let routing_cur = self.routing.current();
        let ua = codex_user_agent_override(&routing_cur);
        let client = self
            .build_http_client(effective_px.as_deref(), Duration::from_secs(20))
            .map_err(|e| CodexCredError::new(502, "exchange_failed", e))?;
        let token_url = self.resolved_token_url();
        let form = [
            ("grant_type", "authorization_code"),
            ("client_id", CODEX_OAUTH_CLIENT_ID),
            ("code", parsed_code.as_str()),
            ("redirect_uri", CODEX_OAUTH_REDIRECT_URI),
            ("code_verifier", session.code_verifier.as_str()),
        ];
        let resp = client
            .post(&token_url)
            .header("accept", "application/json")
            .header(
                "user-agent",
                ua.as_deref().unwrap_or(CODEX_DEFAULT_USER_AGENT),
            )
            .form(&form)
            .send()
            .await
            .map_err(|_| {
                CodexCredError::new(
                    502,
                    "exchange_failed",
                    "Codex OAuth 换票失败，请重新生成授权链接",
                )
            })?;
        let status = resp.status().as_u16();
        let payload: Value = resp.json().await.unwrap_or(Value::Null);
        if status >= 400 {
            return Err(CodexCredError::new(
                502,
                "exchange_failed",
                "Codex OAuth 换票失败，请重新生成授权链接",
            ));
        }
        let access_token = payload
            .get("access_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if access_token.is_empty() {
            return Err(CodexCredError::new(
                502,
                "exchange_empty",
                "Codex OAuth 返回空 access_token",
            ));
        }
        let refresh_token = payload
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let id_token = payload
            .get("id_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let expires_at = payload
            .get("expires_in")
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite() && *n > 0.0)
            .map(|s| CpRoutesState::now_ms() + (s * 1000.0) as i64);

        self.pkce_sessions.lock().remove(session_id);
        let tokens = ParsedCodexTokens {
            access_token: access_token.to_owned(),
            refresh_token: refresh_token.to_owned(),
            id_token: id_token.to_owned(),
            expires_at,
            ..Default::default()
        };
        let _new_account = self.claim_new_account(vm_id, &tokens, body).await?;
        self.commit_codex_tokens(vm_id, &tokens, "codex-oauth", TokenCommit::Replace)
            .await
    }

    async fn codex_import_credential(
        &self,
        vm: &Value,
        body: &Value,
        proxy_url: &str,
        _actor: &str,
    ) -> Result<Value, CodexCredError> {
        let vm_id = vm
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if vm_id.is_empty() {
            return Err(CodexCredError::new(400, "vm_required", "vm_id required"));
        }
        // Before the exchange below: a refused import must not spend its refresh token.
        self.siwc().refuse_codex(vm_id)?;
        let mut tokens = parse_codex_import_tokens(body)?;
        if flag(body, "skip_existing") {
            // Before the exchange: spending a refresh token another slot holds logs it out.
            self.refuse_existing_account(vm_id, &tokens)?;
        }
        if tokens.access_token.is_empty() && !tokens.refresh_token.is_empty() {
            let effective_px = if !proxy_url.trim().is_empty() {
                Some(proxy_url.trim().to_owned())
            } else if let Some(raw) = body
                .get("proxy_url")
                .or_else(|| body.get("proxyUrl"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(raw.to_owned())
            } else {
                credential_proxy(vm)?
            };
            if effective_px.is_none() {
                return Err(CodexCredError::new(
                    400,
                    "proxy_required",
                    "虚拟机未绑定 SOCKS5，请先分配代理再换取 Access Token",
                ));
            }
            let exchanged = self
                .exchange_codex_refresh_token(vm, &tokens.refresh_token, effective_px.as_deref())
                .await
                .map_err(|fail| {
                    CodexCredError::new(
                        502,
                        fail.code,
                        "Refresh Token 换票失败，请检查 RT 或改用 OAuth / 账号文件。",
                    )
                })?;
            tokens.access_token = exchanged.access_token;
            tokens.refresh_token = exchanged.refresh_token;
            if !exchanged.id_token.is_empty() {
                tokens.id_token = exchanged.id_token;
            }
            if exchanged.expires_at.is_some() {
                tokens.expires_at = exchanged.expires_at;
            }
        }
        let load_source = body
            .get("mode")
            .or_else(|| body.get("import_mode"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("codex-import");
        let _new_account = self.claim_new_account(vm_id, &tokens, body).await?;
        self.commit_codex_import(vm_id, &tokens, load_source).await
    }

    async fn codex_edit_credential(
        &self,
        vm: &Value,
        body: &Value,
        _actor: &str,
    ) -> Result<Value, CodexCredError> {
        let vm_id = vm
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if vm_id.is_empty() {
            return Err(CodexCredError::new(400, "vm_required", "vm_id required"));
        }
        self.siwc().refuse_codex(vm_id)?;
        let tokens = parse_codex_import_tokens(body)?;
        self.commit_codex_import(vm_id, &tokens, "codex-edit").await
    }

    async fn codex_refresh_credential(&self, vm: &Value) -> Result<Value, CodexCredError> {
        let vm_id = vm
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if vm_id.is_empty() {
            return Err(CodexCredError::new(400, "vm_required", "vm_id required"));
        }

        // A SIWC credential is unknown to every Codex kernel mode.
        if self.siwc().holds(vm_id) {
            return self.siwc().refresh(vm_id).await;
        }

        // ABI 2 shared mode: the host kernel is the single writer of the credential and runs the
        // OAuth refresh itself (`ops/refresh`); no local refresh and no fallback to one.
        if self.codex_supervisor.mode() == CodexKernelMode::Shared {
            return self.refresh_via_shared_kernel(vm_id, vm).await;
        }

        self.refresh_per_slot(vm_id, vm).await
    }

    async fn draft_exchange_codex(
        &self,
        draft_scope_id: &str,
        session_id: &str,
        code: &str,
        proxy_url: &str,
    ) -> Result<Value, CodexCredError> {
        let now_ms = CpRoutesState::now_ms();
        let session = {
            let mut guard = self.pkce_sessions.lock();
            guard.retain(|_, s| now_ms <= s.expires_at_ms);
            guard.get(session_id).cloned()
        }
        .ok_or_else(|| {
            CodexCredError::new(
                400,
                "session_expired",
                "授权会话不存在或已过期，请重新生成授权链接",
            )
        })?;
        if session.vm_id != draft_scope_id {
            return Err(CodexCredError::new(
                400,
                "session_vm_mismatch",
                "授权会话与当前草稿不匹配",
            ));
        }
        let (parsed_code, parsed_state) = parse_codex_oauth_callback(code);
        if parsed_code.is_empty() {
            return Err(CodexCredError::new(
                400,
                "code_required",
                "请粘贴 Codex 回调 URL 或授权码",
            ));
        }
        if !parsed_state.is_empty() && parsed_state != session.state {
            return Err(CodexCredError::new(
                400,
                "state_mismatch",
                "回调 state 与授权会话不匹配",
            ));
        }
        let effective_px = (!proxy_url.trim().is_empty()).then(|| proxy_url.trim());
        let routing_cur = self.routing.current();
        let ua = codex_user_agent_override(&routing_cur);
        let client = self
            .build_http_client(effective_px, Duration::from_secs(20))
            .map_err(|e| CodexCredError::new(502, "exchange_failed", e))?;
        let token_url = self.resolved_token_url();
        let form = [
            ("grant_type", "authorization_code"),
            ("client_id", CODEX_OAUTH_CLIENT_ID),
            ("code", parsed_code.as_str()),
            ("redirect_uri", CODEX_OAUTH_REDIRECT_URI),
            ("code_verifier", session.code_verifier.as_str()),
        ];
        let resp = client
            .post(&token_url)
            .header("accept", "application/json")
            .header(
                "user-agent",
                ua.as_deref().unwrap_or(CODEX_DEFAULT_USER_AGENT),
            )
            .form(&form)
            .send()
            .await
            .map_err(|_| {
                CodexCredError::new(
                    502,
                    "exchange_failed",
                    "Codex OAuth 换票失败，请重新生成授权链接",
                )
            })?;
        let status = resp.status().as_u16();
        let payload: Value = resp.json().await.unwrap_or(Value::Null);
        if status >= 400 {
            return Err(CodexCredError::new(
                502,
                "exchange_failed",
                "Codex OAuth 换票失败，请重新生成授权链接",
            ));
        }
        let access_token = payload
            .get("access_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if access_token.is_empty() {
            return Err(CodexCredError::new(
                502,
                "exchange_empty",
                "Codex OAuth 返回空 access_token",
            ));
        }
        let refresh_token = payload
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let id_token = payload
            .get("id_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let expires_at = payload
            .get("expires_in")
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite() && *n > 0.0)
            .map(|s| CpRoutesState::now_ms() + (s * 1000.0) as i64);

        self.pkce_sessions.lock().remove(session_id);
        let id_claims = decode_openai_jwt_full(id_token);
        let access_claims = decode_openai_jwt_full(access_token);
        let email = id_claims.email.or(access_claims.email);
        let chatgpt_account_id = id_claims
            .chatgpt_account_id
            .or(access_claims.chatgpt_account_id);
        let plan_type = if id_claims.has_plan_type {
            id_claims.chatgpt_plan_type
        } else {
            access_claims.chatgpt_plan_type
        };
        let sub_until = if id_claims.has_active_until {
            id_claims.chatgpt_subscription_active_until
        } else {
            access_claims.chatgpt_subscription_active_until
        };
        let token_expires_at = expires_at
            .or(access_claims.expires_at_ms)
            .or(id_claims.expires_at_ms);

        Ok(json!({
            "tokens_json": {
                "tokens": {
                    "access_token": access_token,
                    "refresh_token": refresh_token,
                    "id_token": id_token,
                },
                "expires_at": token_expires_at,
            },
            "profile": {
                "email": email,
                "chatgpt_account_id": chatgpt_account_id,
                "chatgpt_plan_type": plan_type,
                "plan_type": plan_type,
                "chatgpt_subscription_active_until": sub_until,
                "has_refresh": !refresh_token.is_empty(),
                "token_expires_at": token_expires_at,
            }
        }))
    }
}

#[async_trait]
impl gateway_upstream::CodexIdentitySync for GatewaySlotCredRuntime {
    async fn sync_identity(&self, vm_id: &str, generation: u64) -> Option<u64> {
        if self.codex_supervisor.mode() != CodexKernelMode::Shared
            || !vm2_slot::vm_file::is_valid_vm_id(vm_id)
        {
            return None;
        }
        let _guard = self.lock_grant(vm_id).await?;
        let vm = JsValue::Object(self.vm_store.read(vm_id).ok()??);
        if !vm2_slot::kind::is_codex_vm(&vm)
            || vm.get("id").and_then(JsValue::as_str) != Some(vm_id)
            || self
                .engine
                .identity_drift_locked(&format!("codex_vm:{vm_id}"))
            || self.codex_supervisor.live_shared_generation(vm_id).await? != generation
        {
            return None;
        }
        self.codex_supervisor
            .upsert_shared_codex_account(&to_serde(&vm), &self.routing.current())
            .await
            .inspect_err(|_| tracing::warn!(vm_id, "shared codex identity sync failed"))
            .ok()
    }
}

impl GatewaySlotCredRuntime {
    pub(crate) async fn lock_grant(&self, vm_id: &str) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        Some(
            self.codex_per_slot_refresher
                .as_ref()?
                .slot_lock(vm_id)
                .lock_owned()
                .await,
        )
    }

    fn check_grant(
        &self,
        vm_id: &str,
        grant: &scheduler_proto::CodexGrant,
    ) -> Result<(), CodexCredError> {
        let current = self
            .vm_store
            .read(vm_id)
            .map_err(|_| CodexCredError::new(500, "vm_read_failed", "读取槽位记录失败"))?
            .ok_or_else(|| CodexCredError::new(404, "vm_not_found", "VM not found"))?;
        if record_grant(&current) != *grant {
            return Err(CodexCredError::new(
                409,
                "account_changed",
                "槽位授权已更换",
            ));
        }
        Ok(())
    }

    async fn refresh_per_slot(&self, vm_id: &str, vm: &Value) -> Result<Value, CodexCredError> {
        self.refresh_per_slot_when(vm_id, vm, None).await
    }

    async fn refresh_per_slot_when(
        &self,
        vm_id: &str,
        vm: &Value,
        automatic: Option<AutomaticRefresh<'_>>,
    ) -> Result<Value, CodexCredError> {
        let _guard = self.lock_grant(vm_id).await;
        self.check_grant(vm_id, &refresh_grant(vm))?;
        if let Some(check) = automatic
            && let Some(out) = self.skip_automatic_refresh(vm_id, check)?
        {
            return Ok(out);
        }
        // Automatic renewal is already paced by its own interval; it records failures below but
        // is not held back by them.
        if automatic.is_none()
            && let Some(rem_ms) = self
                .refresh_backoff
                .remaining_ms(vm_id, CpRoutesState::now_ms())
        {
            return Err(CodexCredError::new(
                429,
                "refresh_backoff",
                format!(
                    "GPT OAuth 刷新处于短期退避中，请 {} 秒后重试",
                    (rem_ms + 999) / 1000
                ),
            ));
        }
        let accounts = read_codex_accounts(&self.project_root, vm_id);
        let refresh_tok = accounts
            .first()
            .and_then(|a| a.get("refresh_token"))
            .or_else(|| vm.get("codex").and_then(|c| c.get("refresh_token")))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        if refresh_tok.is_empty() {
            return Err(CodexCredError::new(
                400,
                "credential_mode_unsupported",
                "GPT 槽没有 refresh_token，请重新导入 OAuth",
            ));
        }

        let Some(proxy_url) = credential_proxy(vm)? else {
            return Err(CodexCredError::new(
                400,
                "proxy_required",
                "GPT 槽未绑定 SOCKS5",
            ));
        };

        let account = refresh_grant(vm);
        let tokens = match self
            .exchange_codex_refresh_token(vm, &refresh_tok, Some(&proxy_url))
            .await
        {
            Ok(t) => {
                self.refresh_backoff.clear(vm_id);
                t
            }
            Err(fail) => {
                if fail.revoked {
                    self.refresh_backoff.clear(vm_id);
                    self.mark_codex_grant_dead(
                        vm_id,
                        account,
                        fail.description.as_deref().unwrap_or("oauth_revoked"),
                        Some(fail.status),
                    )
                    .await;
                } else if fail.code != "node_egress_unavailable" {
                    self.refresh_backoff.record_transient_failure(
                        vm_id,
                        fail.status,
                        fail.retry_after_ms,
                        CpRoutesState::now_ms(),
                    );
                }
                return Err(CodexCredError::new(502, fail.code, fail.message));
            }
        };

        let mut out = self
            .commit_codex_tokens(
                vm_id,
                &tokens,
                "codex-refresh",
                TokenCommit::Refresh(&account),
            )
            .await?;
        if let Some(ref refresher) = self.codex_per_slot_refresher {
            refresher.record_rotation(vm_id, &tokens.access_token);
        }
        if let Some(m) = out.as_object_mut() {
            m.insert("refreshed".into(), json!(true));
        }
        Ok(out)
    }
}

pub(super) fn credential_proxy(vm: &Value) -> Result<Option<String>, CodexCredError> {
    if is_local_egress_proxy(vm.get("proxy")) {
        return local_egress_url(vm).map(Some).map_err(|code| {
            CodexCredError::new(503, code, "节点 SOCKS5 出口不可用，请检查节点连接")
        });
    }
    Ok(host_proxy_url_for_vm(vm))
}

pub(crate) fn egress_view_for_vm(vm: &Value) -> EgressView {
    if is_local_egress_proxy(vm.get("proxy")) {
        return EgressView::Local(local_egress_url(vm).map_err(str::to_owned));
    }
    match host_proxy_url_for_vm(vm) {
        Some(url) => EgressView::Bound(url),
        None => EgressView::Unbound,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::cp_routes::codex_catalog::IMAGE_TOOL_MODELS;

    #[test]
    fn egress_view_for_vm_normalizes_socks5_and_respects_local_and_unbound() {
        assert_eq!(
            egress_view_for_vm(&json!({ "proxy": { "url": "socks5://1.2.3.4:1080" } })),
            EgressView::Bound("socks5h://1.2.3.4:1080".to_owned())
        );
        assert_eq!(
            egress_view_for_vm(
                &json!({ "proxy": { "id": "px-local", "host": "local", "port": 0 } })
            ),
            EgressView::Local(Ok(String::new()))
        );
        assert_eq!(egress_view_for_vm(&json!({})), EgressView::Unbound);
    }

    fn dummy_vm2_store() -> Vm2Store {
        let pool = gateway_store::build_pg_pool("postgres://127.0.0.1:1/nonexistent", 1)
            .expect("lazy deadpool");
        Vm2Store::new(
            vm2_store::pool::Db::from_pool(pool),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        )
    }

    #[tokio::test]
    async fn gpt_policy_catalog_sync_keeps_cached_policy_if_pg_write_fails() {
        let store = dummy_vm2_store();
        store.db().pool(vm2_store::pool::PoolRole::Write).close();
        let (cache, _) =
            GptPolicyCache::from_stored(None, store, tokio::runtime::Handle::current());
        let before = cache.policy();
        let mut discovered = before.clone();
        discovered["models"]["gpt-catalog-sync-test"] = json!({ "enabled": true });
        let result = cache.persist_synced_policy(&discovered).await;
        assert!(result.is_err(), "closed PG pool must fail to write");
        assert_eq!(
            cache.policy(),
            before,
            "failed write must not replace cache"
        );
    }

    #[tokio::test]
    async fn gpt_policy_cache_upgrades_legacy_gpt_image_1_and_preserves_gpt_image_2_toggles() {
        let legacy_only = json!({
            "version": 1,
            "seed_version": 3,
            "source": "codex",
            "platform": "openai",
            "models": {
                "gpt-5.4": { "id": "gpt-5.4", "enabled": true }
            },
            "image_tools": {
                "gpt-image-1.5": { "enabled": false },
                "gpt-image-1": { "enabled": true },
                "gpt-image-1-mini": { "enabled": false }
            }
        });
        let (cache, changed) = GptPolicyCache::from_stored(
            Some(legacy_only),
            dummy_vm2_store(),
            tokio::runtime::Handle::current(),
        );
        assert!(
            changed,
            "legacy gpt-image-1* policy must trigger normalization"
        );
        let policy = cache.policy();
        let tools_obj = policy["image_tools"].as_object().unwrap();
        assert_eq!(tools_obj.len(), IMAGE_TOOL_MODELS.len());
        assert!(!tools_obj.contains_key("gpt-image-1.5"));
        assert!(!tools_obj.contains_key("gpt-image-1"));
        assert!(!tools_obj.contains_key("gpt-image-1-mini"));
        for spec in IMAGE_TOOL_MODELS {
            assert_eq!(tools_obj[spec.id]["enabled"], json!(true));
        }
        let listed = cache.image_tools();
        let listed_arr = listed.as_array().unwrap();
        assert_eq!(listed_arr.len(), 5);
        assert_eq!(listed_arr[0]["id"], "gpt-image-2.6-flare");
        assert_eq!(listed_arr[4]["id"], "gpt-image-2");

        // Partial upgrade: legacy key dropped, existing gpt-image-2 toggle preserved, missing ones default true.
        let partial = json!({
            "version": 1,
            "models": { "gpt-5.4": { "id": "gpt-5.4", "enabled": true } },
            "image_tools": {
                "gpt-image-1.5": { "enabled": false },
                "gpt-image-2": { "enabled": false }
            }
        });
        let (cache2, changed2) = GptPolicyCache::from_stored(
            Some(partial),
            dummy_vm2_store(),
            tokio::runtime::Handle::current(),
        );
        assert!(changed2);
        let tools2 = cache2.policy()["image_tools"].as_object().unwrap().clone();
        assert_eq!(tools2.len(), 5);
        assert_eq!(tools2["gpt-image-2"]["enabled"], json!(false));
        assert_eq!(tools2["gpt-image-2.6-flare"]["enabled"], json!(true));

        // Already normalized doc does not report changed.
        let (_, changed3) = GptPolicyCache::from_stored(
            Some(cache2.policy()),
            dummy_vm2_store(),
            tokio::runtime::Handle::current(),
        );
        assert!(!changed3);
    }

    #[tokio::test]
    async fn gpt_policy_cache_save_policy_preserves_toggles_and_canonicalizes() {
        let (cache, _) =
            GptPolicyCache::from_stored(None, dummy_vm2_store(), tokio::runtime::Handle::current());

        // Toggle gpt-image-2 off while passing a legacy key; legacy key must be ignored.
        let saved1 = cache.save_policy(&json!({
            "image_tools": {
                "gpt-image-2": { "enabled": false },
                "gpt-image-1.5": { "enabled": false }
            }
        }));
        let t1 = saved1["image_tools"].as_object().unwrap();
        assert_eq!(t1.len(), 5);
        assert_eq!(t1["gpt-image-2"]["enabled"], json!(false));
        assert_eq!(t1["gpt-image-2.6-flare"]["enabled"], json!(true));
        assert!(!t1.contains_key("gpt-image-1.5"));

        // Save another toggle without repeating gpt-image-2; existing gpt-image-2=false must be preserved.
        let saved2 = cache.save_policy(&json!({
            "image_tools": {
                "gpt-image-2.5-flare": { "enabled": false }
            }
        }));
        let t2 = saved2["image_tools"].as_object().unwrap();
        assert_eq!(t2["gpt-image-2"]["enabled"], json!(false));
        assert_eq!(t2["gpt-image-2.5-flare"]["enabled"], json!(false));
        assert_eq!(t2["gpt-image-2.6-flare"]["enabled"], json!(true));

        // Save using only models (no image_tools field): toggles must persist.
        let saved3 = cache.save_policy(&json!({
            "models": { "gpt-5.4": { "enabled": true } }
        }));
        assert_eq!(
            saved3["image_tools"]["gpt-image-2"]["enabled"],
            json!(false)
        );
        assert_eq!(
            saved3["image_tools"]["gpt-image-2.5-flare"]["enabled"],
            json!(false)
        );

        // Save via snapshot id re-enables canonical gpt-image-2 without adding snapshot key.
        let saved4 = cache.save_policy(&json!({
            "image_tools": {
                "gpt-image-2-2026-04-21": { "enabled": true }
            }
        }));
        let t4 = saved4["image_tools"].as_object().unwrap();
        assert_eq!(t4.len(), 5);
        assert_eq!(t4["gpt-image-2"]["enabled"], json!(true));
        assert!(!t4.contains_key("gpt-image-2-2026-04-21"));

        // replace_in_memory normalizes stale payloads synced from PG.
        cache.replace_in_memory(json!({
            "version": 1,
            "source": "codex",
            "models": { "gpt-6.3-astra": { "id": "gpt-6.3-astra", "enabled": true } },
            "image_tools": { "gpt-image-1": { "enabled": false } }
        }));
        let listed = cache.image_tools();
        let arr = listed.as_array().unwrap();
        assert_eq!(arr.len(), 5);
        assert!(arr.iter().all(|item| item["enabled"] == json!(true)));
    }

    struct NoopRoutingHooks;

    impl vm2_panel::routing::RoutingHooks for NoopRoutingHooks {}

    pub(super) fn make_jwt(claims: &Value) -> String {
        let hdr = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
        let body = URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims).unwrap());
        format!("{hdr}.{body}.sig")
    }

    pub(super) async fn build_test_runtime(
        routing_doc: Value,
    ) -> (PathBuf, Arc<GatewaySlotCredRuntime>, Arc<Notify>) {
        let (dir, mut rt, wake) = build_runtime_with_database(
            routing_doc,
            "postgres://127.0.0.1:1/nonexistent".to_owned(),
        )
        .await;
        Arc::get_mut(&mut rt).unwrap().grant_store = None;
        (dir, rt, wake)
    }

    async fn build_runtime_with_database(
        routing_doc: Value,
        url: String,
    ) -> (PathBuf, Arc<GatewaySlotCredRuntime>, Arc<Notify>) {
        let dir = std::env::temp_dir().join(format!("vm2api-codex-cred-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("vms")).unwrap();
        let vm_store = Arc::new(VmStore::new(
            dir.to_string_lossy().to_string(),
            Arc::new(vm2_slot::util::SystemClock),
        ));
        let routing = Arc::new(RoutingRuntime::new(
            dir.join("routing.json"),
            routing_doc,
            Arc::new(NoopRoutingHooks),
        ));
        let engine = Arc::new(SchedulerEngine::new(
            scheduler_core::EngineOptions::default(),
        ));
        let codex_supervisor = Arc::new(CodexKernelSupervisor::new(dir.clone()));
        let store_cfg = gateway_store::StoreConfig {
            project_root: dir.clone(),
            data_dir: dir.clone(),
            db_driver: gateway_store::DbBackend::Postgres,
            database_url: Some(url),
            redis_url: None,
            pg_pool_max: 1,
            routing_file: dir.join("routing.json"),
            ..gateway_store::StoreConfig::default()
        };
        let gateway_store = Arc::new(
            gateway_store::GatewayStore::open(&store_cfg)
                .await
                .expect("lazy gateway store"),
        );
        let resync_wake = Arc::new(Notify::new());
        let supplier_tags = Arc::new(SupplierTagStore::new(
            None,
            None,
            Arc::new(CpRoutesState::now_ms),
        ));
        let rt = Arc::new(GatewaySlotCredRuntime::new(
            dir.clone(),
            vm_store,
            routing,
            engine,
            codex_supervisor,
            gateway_store,
            Some(Arc::clone(&resync_wake)),
            supplier_tags,
        ));
        (dir, rt, resync_wake)
    }

    pub(crate) fn seed_codex_vm(rt: &GatewaySlotCredRuntime, vm_id: &str, vm_json: Value) {
        let JsValue::Object(obj) = from_serde(&vm_json) else {
            panic!("vm_json must be object");
        };
        rt.vm_store.write(vm_id, &obj).expect("write vm.json");
    }

    pub(super) async fn spawn_mock_oauth_server(
        responses: Vec<(u16, Value)>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use axum::Router;
        use axum::routing::post;
        use std::collections::VecDeque;

        let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
        let q = Arc::clone(&queue);
        let app = Router::new().route(
            "/oauth/token",
            post(move || {
                let q = Arc::clone(&q);
                async move {
                    let (status, body) = q
                        .lock()
                        .pop_front()
                        .unwrap_or((500, json!({ "error": "queue_exhausted" })));
                    (
                        axum::http::StatusCode::from_u16(status)
                            .unwrap_or(axum::http::StatusCode::INTERNAL_SERVER_ERROR),
                        axum::Json(body),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock oauth");
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}/oauth/token"), handle)
    }

    #[test]
    fn parse_codex_import_tokens_supports_raw_text_data_and_paste_modes() {
        // Plain text AT paste via `raw`
        let at_only = parse_codex_import_tokens(&json!({
            "mode": "access_token",
            "raw": "  eyJ_at_first  \neyJ_at_ignored\n"
        }))
        .expect("AT paste");
        assert_eq!(at_only.access_token, "eyJ_at_first");
        assert!(at_only.refresh_token.is_empty());

        // Plain text RT paste via `text`
        let rt_only = parse_codex_import_tokens(&json!({
            "mode": "refresh_token",
            "text": "\nrt-line-1\nrt-line-2"
        }))
        .expect("RT paste");
        assert!(rt_only.access_token.is_empty());
        assert_eq!(rt_only.refresh_token, "rt-line-1");

        // JSON string inside `data` with nested tokens + legacy email id
        let from_data = parse_codex_import_tokens(&json!({
            "data": serde_json::to_string(&json!({
                "id": "legacy@example.com",
                "tokens": {
                    "access_token": "at-from-data",
                    "refresh_token": "rt-from-data",
                    "id_token": "id-from-data"
                }
            })).unwrap()
        }))
        .expect("data JSON");
        assert_eq!(from_data.access_token, "at-from-data");
        assert_eq!(from_data.refresh_token, "rt-from-data");
        assert_eq!(from_data.id_token, "id-from-data");
        assert_eq!(from_data.email.as_deref(), Some("legacy@example.com"));

        // CPR openai document format
        let cpr = parse_codex_import_tokens(&json!({
            "documents": [
                { "provider": "anthropic", "document": { "access_token": "sk-ant-oat01-ignore" } },
                { "provider": "openai", "document": { "credentials": { "accessToken": "at-cpr", "refreshToken": "rt-cpr" } } }
            ]
        }))
        .expect("CPR openai doc");
        assert_eq!(cpr.access_token, "at-cpr");
        assert_eq!(cpr.refresh_token, "rt-cpr");
    }

    #[test]
    fn parse_codex_import_tokens_rejects_openai_api_key_and_claude_secrets() {
        // OPENAI_API_KEY JSON object
        let err_api = parse_codex_import_tokens(&json!({
            "OPENAI_API_KEY": "sk-proj-not-oauth"
        }))
        .unwrap_err();
        assert_eq!(err_api.status, 400);
        assert_eq!(err_api.code, "not_oauth_account");

        // OPENAI_API_KEY JSON string in `raw`
        let err_api_raw = parse_codex_import_tokens(&json!({
            "raw": "{\"OPENAI_API_KEY\":\"sk-proj-raw\"}"
        }))
        .unwrap_err();
        assert_eq!(err_api_raw.status, 400);
        assert_eq!(err_api_raw.code, "not_oauth_account");

        // OPENAI_API_KEY env line in text paste
        let err_api_line = parse_codex_import_tokens(&json!({
            "mode": "access_token",
            "text": "OPENAI_API_KEY=sk-proj-line"
        }))
        .unwrap_err();
        assert_eq!(err_api_line.status, 400);
        assert_eq!(err_api_line.code, "not_oauth_account");

        // Claude key in paste mode
        let err_claude_paste = parse_codex_import_tokens(&json!({
            "mode": "access_token",
            "raw": "sk-ant-oat01-claude-secret"
        }))
        .unwrap_err();
        assert_eq!(err_claude_paste.status, 400);
        assert_eq!(err_claude_paste.code, "credential_kind_mismatch");

        // Claude key in JSON object
        let err_claude_json = parse_codex_import_tokens(&json!({
            "tokens": { "access_token": "sk-ant-api03-secret" }
        }))
        .unwrap_err();
        assert_eq!(err_claude_json.status, 400);
        assert_eq!(err_claude_json.code, "credential_kind_mismatch");

        // Claude session_key JSON
        let err_claude_sid = parse_codex_import_tokens(&json!({
            "session_key": "sk-ant-sid01-secret"
        }))
        .unwrap_err();
        assert_eq!(err_claude_sid.status, 400);
        assert_eq!(err_claude_sid.code, "credential_kind_mismatch");
    }

    #[test]
    fn normalize_proxy_url_converts_socks5_case_insensitively() {
        assert_eq!(
            normalize_proxy_url(Some("socks5://1.2.3.4:1080")).as_deref(),
            Some("socks5h://1.2.3.4:1080")
        );
        assert_eq!(
            normalize_proxy_url(Some("SOCKS5://user:pass@1.2.3.4:1080")).as_deref(),
            Some("socks5h://user:pass@1.2.3.4:1080")
        );
        assert_eq!(
            normalize_proxy_url(Some("Socks5://1.2.3.4:1080")).as_deref(),
            Some("socks5h://1.2.3.4:1080")
        );
        assert_eq!(
            normalize_proxy_url(Some("http://1.2.3.4:8080")).as_deref(),
            Some("http://1.2.3.4:8080")
        );
        assert_eq!(normalize_proxy_url(Some("   ")), None);
    }

    #[test]
    fn codex_cred_runtime_utf8_multibyte_does_not_panic() {
        assert_eq!(
            normalize_proxy_url(Some("a中文代理")).as_deref(),
            Some("a中文代理")
        );
        assert!(!looks_like_claude_secret("中文密钥测试"));
        assert!(looks_like_claude_secret("SK-ANT-api03-test"));
    }

    #[tokio::test]
    async fn codex_import_pure_rt_exchanges_token_and_fails_without_polluting_existing_credentials()
    {
        let (dir, rt, _wake) = build_test_runtime(json!({
            "codex": { "quota": { "max_concurrency": 4, "max_rpm": 60, "max_sessions": 8 } }
        }))
        .await;
        let vm_id = "vm-rt-import";

        // 1. Unbound VM without proxy must refuse pure RT import with 400 proxy_required.
        let unbound_vm = json!({
            "id": vm_id,
            "platform": "openai",
            "family": "codex",
            "codex_kernel": true,
            "status": "running",
        });
        seed_codex_vm(&rt, vm_id, unbound_vm.clone());
        let err_no_proxy = rt
            .codex_import_credential(
                &unbound_vm,
                &json!({ "mode": "refresh_token", "raw": "rt-only-unbound" }),
                "",
                "admin",
            )
            .await
            .unwrap_err();
        assert_eq!(err_no_proxy.status, 400);
        assert_eq!(err_no_proxy.code, "proxy_required");
        assert!(read_codex_accounts(&dir, vm_id).is_empty());

        // 2. Local-egress VM exchanges pure RT via mock HTTP token endpoint.
        let new_id_jwt = make_jwt(&json!({
            "email": "exchanged@example.com",
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acct-exchanged-1",
                "chatgpt_plan_type": "plus",
                "chatgpt_subscription_active_until": "2027-01-01T00:00:00Z"
            }
        }));
        let new_at_jwt = make_jwt(&json!({
            "exp": 1_900_000_000i64,
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acct-exchanged-1"
            }
        }));
        let (token_url, server) = spawn_mock_oauth_server(vec![
            (
                200,
                json!({
                    "access_token": new_at_jwt,
                    "refresh_token": "rt-rotated-1",
                    "id_token": new_id_jwt,
                    "expires_in": 3600
                }),
            ),
            (
                401,
                json!({ "error": "invalid_grant", "error_description": "bad rt" }),
            ),
        ])
        .await;
        rt.set_token_url_override(token_url);

        let local_vm = json!({
            "id": vm_id,
            "platform": "openai",
            "family": "codex",
            "codex_kernel": true,
            "status": "running",
            "proxy": { "id": "px-local", "host": "local", "port": 0 },
        });
        seed_codex_vm(&rt, vm_id, local_vm.clone());

        let ok_res = rt
            .codex_import_credential(
                &local_vm,
                &json!({ "mode": "refresh_token", "raw": "rt-initial-1" }),
                "",
                "admin",
            )
            .await
            .expect("pure RT exchange succeeds");
        assert_eq!(ok_res["ok"], json!(true));
        let accounts = read_codex_accounts(&dir, vm_id);
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0]["access_token"], json!(new_at_jwt));
        assert_eq!(accounts[0]["refresh_token"], json!("rt-rotated-1"));
        assert_eq!(accounts[0]["id_token"], json!(new_id_jwt));
        assert_eq!(accounts[0]["email"], json!("exchanged@example.com"));
        assert_eq!(accounts[0]["chatgpt_account_id"], json!("acct-exchanged-1"));
        assert!(accounts[0]["expires_at"].as_i64().unwrap_or(0) > 0);

        // 3. Subsequent failed RT exchange must return 502 and MUST NOT pollute existing credentials.
        let fail_res = rt
            .codex_import_credential(
                &local_vm,
                &json!({ "mode": "refresh_token", "text": "rt-broken-2" }),
                "",
                "admin",
            )
            .await
            .unwrap_err();
        assert_eq!(fail_res.status, 502);
        let accounts_after = read_codex_accounts(&dir, vm_id);
        assert_eq!(accounts_after[0]["access_token"], json!(new_at_jwt));
        assert_eq!(accounts_after[0]["refresh_token"], json!("rt-rotated-1"));
        assert_eq!(accounts_after[0]["email"], json!("exchanged@example.com"));

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn codex_import_expired_access_refreshes_without_reauthorization() {
        let (dir, mut rt, _) = build_test_runtime(json!({})).await;
        Arc::get_mut(&mut Arc::get_mut(&mut rt).unwrap().codex_supervisor)
            .unwrap()
            .use_per_slot_fixture();
        let id = "vm-auto-refresh-import";
        let vm = json!({
            "id": id, "platform": "openai", "status": "running",
            "proxy": { "id": "px-local" }
        });
        seed_codex_vm(&rt, id, vm.clone());
        let fresh = make_jwt(&json!({"exp": 4_102_444_800i64}));
        let (url, server) = spawn_mock_oauth_server(vec![(
            200,
            json!({
                "access_token": fresh, "refresh_token": "rt-rotated", "expires_in": 3600
            }),
        )])
        .await;
        rt.set_token_url_override(url);
        let result = rt
            .codex_import_credential(
                &vm,
                &json!({
                    "mode": "json", "auth_json": {"tokens": {
                        "access_token": make_jwt(&json!({"exp": 1_000})),
                        "refresh_token": "rt-still-valid"
                    }}
                }),
                "",
                "admin",
            )
            .await
            .unwrap();
        let accounts = read_codex_accounts(&dir, id);
        assert_eq!(
            accounts[0]["access_token"], fresh,
            "an expired imported access token must be refreshed using its valid RT"
        );
        assert_eq!(accounts[0]["refresh_token"], "rt-rotated");
        assert_eq!(result["refreshed"], true);
        let saved = to_serde(&JsValue::Object(rt.vm_store.read(id).unwrap().unwrap()));
        assert_eq!(saved["status"], "running");
        assert_eq!(saved["schedulable"], true);
        assert_eq!(saved["codex"]["_token_version"], 1);
        assert!(saved.get("refresh_error").is_none());
        server.abort();
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn batch_slot(rt: &GatewaySlotCredRuntime, id: &str) -> Value {
        let vm = json!({
            "id": id,
            "name": id.to_uppercase(),
            "platform": "openai",
            "family": "codex",
            "codex_kernel": true,
            "status": "stopped",
            "proxy": { "id": "px-local", "host": "local", "port": 0 },
        });
        seed_codex_vm(rt, id, vm.clone());
        vm
    }

    fn batch_account(email: &str, account_id: &str, exp: i64, refresh: &str) -> Value {
        json!({ "tokens": {
            "access_token": make_jwt(&json!({
                "exp": exp,
                "email": email,
                "https://api.openai.com/auth": { "chatgpt_account_id": account_id }
            })),
            "refresh_token": refresh,
        }})
    }

    #[tokio::test]
    async fn codex_batch_preview_lists_every_account_and_flags_bad_and_repeated_ones() {
        let (dir, rt, _wake) = build_test_runtime(json!({})).await;
        let held = batch_slot(&rt, "vm-held");
        let far = 1_900_000_000i64;
        rt.codex_import_credential(
            &held,
            &json!({ "mode": "json", "auth_json": batch_account("held@x.io", "acct-held", far, "rt-held") }),
            "",
            "admin",
        )
        .await
        .unwrap();

        let bundle = json!({ "accounts": [
            batch_account("a@x.io", "acct-a", far, "rt-a"),
            batch_account("HELD@x.io", "acct-held", far, "rt-other"),
            batch_account("teammate@x.io", "acct-held", far, "rt-mate"),
            { "platform": "gemini", "credentials": { "access_token": "ya29.x" } },
            { "tokens": { "refresh_token": "rt-held" } },
        ]});
        let documents = json!({ "documents": [
            { "provider": "claude", "document": { "access_token": "at-claude" } },
            { "provider": "codex", "document": batch_account("a@x.io", "acct-a", far, "rt-a2") },
            { "provider": "openai", "document": batch_account("old@x.io", "acct-old", 1_000, "") },
        ]});
        let out = rt
            .codex_batch_preview(&json!({ "files": [
                { "name": "bundle.json", "text": bundle.to_string() },
                { "name": "bad.json", "text": "{ rt-secret-in-a-bad-file" },
                { "name": "docs.json", "text": documents.to_string() },
            ]}))
            .await
            .unwrap();
        let rows: Vec<(u64, &str, &str)> = out["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| {
                (
                    i["source"].as_u64().unwrap(),
                    i["pointer"].as_str().unwrap(),
                    i["code"].as_str().or(i["status"].as_str()).unwrap(),
                )
            })
            .collect();
        assert_eq!(
            rows,
            vec![
                (0, "/accounts/0", "ready"),
                (0, "/accounts/1", "exists"),
                (0, "/accounts/2", "ready"),
                (0, "/accounts/3", "not_codex_account"),
                (0, "/accounts/4", "exists"),
                (1, "", "invalid_json"),
                (2, "/documents/1/document", "duplicate"),
                (2, "/documents/2/document", "token_expired"),
            ]
        );
        assert_eq!(out["items"][1]["existing"]["id"], json!("vm-held"));
        let text = out.to_string();
        for secret in ["rt-", "eyJ", "ya29", "at-claude"] {
            assert!(!text.contains(secret), "preview leaks {secret}: {text}");
        }

        let many = json!(vec![batch_account("a@x.io", "acct-a", far, "rt-a"); 201]);
        let err = rt
            .codex_batch_preview(&json!({ "files": [{ "name": "m", "text": many.to_string() }] }))
            .await
            .unwrap_err();
        assert_eq!(err.code, "too_many_accounts");

        // Multi-document paste (NDJSON) and provider="chatgpt" exports are recognized cleanly.
        let mut chatgpt_acct = batch_account("cgpt@x.io", "acct-cgpt", far, "rt-cgpt");
        chatgpt_acct["provider"] = json!("chatgpt");
        let ndjson = format!(
            "{}\n{}",
            batch_account("nd1@x.io", "acct-nd1", far, "rt-nd1"),
            chatgpt_acct
        );
        let nd_out = rt
            .codex_batch_preview(&json!({ "files": [{ "name": "粘贴内容", "text": ndjson }] }))
            .await
            .unwrap();
        let nd_rows: Vec<(&str, &str, Option<&str>)> = nd_out["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| {
                (
                    i["pointer"].as_str().unwrap(),
                    i["status"].as_str().unwrap(),
                    i["email"].as_str(),
                )
            })
            .collect();
        assert_eq!(
            nd_rows,
            vec![
                ("/__ndjson/0", "ready", Some("nd1@x.io")),
                ("/__ndjson/1", "ready", Some("cgpt@x.io")),
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn skip_existing_refuses_an_account_another_slot_holds_before_spending_its_token() {
        let (dir, rt, _wake) = build_test_runtime(json!({})).await;
        let far = 1_900_000_000i64;
        let first = batch_slot(&rt, "vm-first");
        let second = batch_slot(&rt, "vm-second");
        let doc = batch_account("same@x.io", "acct-same", far, "rt-same");
        let body =
            |auth: &Value| json!({ "mode": "json", "auth_json": auth, "skip_existing": true });
        rt.codex_import_credential(&first, &body(&doc), "", "admin")
            .await
            .unwrap();
        // Re-importing into the slot that already holds the account is not a duplicate.
        rt.codex_import_credential(&first, &body(&doc), "", "admin")
            .await
            .unwrap();

        // Any exchange would answer 200 here, so a 409 proves the token was not spent.
        let (url, server) = spawn_mock_oauth_server(vec![(
            200,
            json!({ "access_token": "at-spent", "refresh_token": "rt-spent" }),
        )])
        .await;
        rt.set_token_url_override(url);
        for auth in [doc.clone(), json!({ "refresh_token": "rt-same" })] {
            let err = rt
                .codex_import_credential(&second, &body(&auth), "", "admin")
                .await
                .unwrap_err();
            assert_eq!((err.status, err.code.as_str()), (409, "account_exists"));
            assert_eq!(
                err.data,
                Some(json!({ "existing": { "id": "vm-first", "name": "VM-FIRST" } }))
            );
            assert!(!err.message.contains("rt-same"));
        }
        assert!(read_codex_accounts(&dir, "vm-second").is_empty());

        // Without the flag the single-slot flow keeps accepting it.
        rt.codex_import_credential(
            &second,
            &json!({ "mode": "json", "auth_json": doc }),
            "",
            "admin",
        )
        .await
        .unwrap();
        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn codex_batch_oauth_callbacks_match_their_own_slot_by_state() {
        let (dir, rt, _wake) = build_test_runtime(json!({})).await;
        let mut links = Vec::new();
        for id in ["vm-a", "vm-b", "vm-c", "vm-d"] {
            let vm = batch_slot(&rt, id);
            let before = CpRoutesState::now_ms();
            let link = rt
                .codex_generate_auth_url(id, "", &json!({ "batch": true }))
                .await
                .unwrap();
            assert!(link["expires_at"].as_i64().unwrap() - before > CODEX_OAUTH_SESSION_TTL_MS);
            let state = link["state"].as_str().unwrap().to_owned();
            assert!(link["auth_url"].as_str().unwrap().contains(&state));
            links.push((
                vm,
                link["session_id"].as_str().unwrap().to_owned(),
                format!("http://localhost:1455/auth/callback?code=code-{id}&state={state}"),
            ));
        }
        let grant = |who: &str| {
            let mut tokens = batch_account(
                &format!("{who}@x.io"),
                &format!("acct-{who}"),
                1_900_000_000,
                &format!("rt-{who}"),
            )["tokens"]
                .take();
            tokens["expires_in"] = json!(3600);
            (200, tokens)
        };
        let (url, server) =
            spawn_mock_oauth_server(vec![grant("c"), grant("a"), grant("b"), grant("a")]).await;
        rt.set_token_url_override(url);

        // vm-a's session with vm-b's callback never reaches the token endpoint.
        let crossed = rt
            .codex_exchange_auth_code(
                &links[0].0,
                &links[0].1,
                &links[1].2,
                "",
                &json!({}),
                "admin",
            )
            .await
            .unwrap_err();
        assert_eq!(crossed.code, "state_mismatch");

        for i in [2, 0, 1] {
            let (vm, session, callback) = &links[i];
            rt.codex_exchange_auth_code(
                vm,
                session,
                callback,
                "",
                &json!({ "skip_existing": true }),
                "admin",
            )
            .await
            .unwrap();
        }
        for who in ["a", "b", "c"] {
            let stored = read_codex_accounts(&dir, &format!("vm-{who}"));
            assert_eq!(stored[0]["email"], json!(format!("{who}@x.io")));
        }

        // The fourth link was signed in with an account that is already onboarded.
        let (vm, session, callback) = &links[3];
        let repeated = rt
            .codex_exchange_auth_code(
                vm,
                session,
                callback,
                "",
                &json!({ "skip_existing": true }),
                "admin",
            )
            .await
            .unwrap_err();
        assert_eq!(repeated.code, "account_exists");
        assert_eq!(repeated.data.unwrap()["existing"]["id"], json!("vm-a"));
        assert!(read_codex_accounts(&dir, "vm-d").is_empty());
        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn commit_codex_tokens_account_switch_clears_stale_identity_and_derives_policy() {
        let (dir, rt, _wake) = build_test_runtime(json!({
            "codex": { "quota": { "max_concurrency": 5, "max_rpm": 120, "max_sessions": 12 } }
        }))
        .await;
        let vm_id = "vm-switch-clean";

        // Seed previous account with rich identity + stale quota/errors + unschedulable.
        write_codex_accounts(
            &dir,
            vm_id,
            &[json!({
                "id": "old@example.com",
                "email": "old@example.com",
                "chatgpt_account_id": "acct-old",
                "account_id": "acct-old",
                "id_token": "old-id-token",
                "access_token": "old-at",
                "refresh_token": "old-rt",
                "expires_at": 1_700_000_000_000i64,
                "chatgpt_plan_type": "pro",
                "plan_type": "pro",
                "chatgpt_subscription_active_until": "2026-12-31T00:00:00Z",
                "workspace_id": "ws-old",
                "organization_id": "org-old"
            })],
        )
        .unwrap();
        let old_vm = json!({
            "id": vm_id,
            "platform": "openai",
            "family": "codex",
            "codex_kernel": true,
            "status": "paused",
            "schedulable": false,
            "email": "old@example.com",
            "refresh_error": "oauth_revoked",
            "workspace_id": "ws-old",
            "organization_id": "org-old",
            "unschedulable": { "reason": "oauth_revoked", "at": "2026-01-01T00:00:00Z" },
            "codex": {
                "has_access": true,
                "has_refresh": true,
                "email": "old@example.com",
                "chatgpt_account_id": "acct-old",
                "account_id": "acct-old",
                "id_token": "old-id-token",
                "expires_at": 1_700_000_000_000i64,
                "chatgpt_plan_type": "pro",
                "plan_type": "pro",
                "chatgpt_subscription_active_until": "2026-12-31T00:00:00Z",
                "workspace_id": "ws-old",
                "organization_id": "org-old",
                "refresh_error": "oauth_revoked",
                "refresh_error_at": "2026-01-01T00:00:00Z",
                "extra": { "used": 99 },
                "usage": { "quota": { "utilization_5h": 0.99 } }
            },
            "policy": {
                "maxConcurrency": 9,
                "concurrencyOverride": true,
                "maxRpm": 10,
                "rpmOverride": false
            }
        });
        seed_codex_vm(&rt, vm_id, old_vm.clone());

        // Import minimal new AT-only credential (no email, no plan, no id_token, no workspace/org).
        let new_at = make_jwt(&json!({
            "https://api.openai.com/auth": { "chatgpt_account_id": "acct-new" }
        }));
        rt.codex_import_credential(
            &old_vm,
            &json!({ "mode": "access_token", "raw": new_at }),
            "",
            "admin",
        )
        .await
        .expect("switch account import");

        // Verify codex-credentials.json has zero stale Account A fields.
        let accounts = read_codex_accounts(&dir, vm_id);
        assert_eq!(accounts.len(), 1);
        let acct = accounts[0].as_object().unwrap();
        assert_eq!(acct.get("access_token"), Some(&json!(new_at)));
        assert_eq!(acct.get("chatgpt_account_id"), Some(&json!("acct-new")));
        assert_eq!(acct.get("id"), Some(&json!("acct-new")));
        for forbidden in [
            "email",
            "account_id",
            "id_token",
            "refresh_token",
            "expires_at",
            "chatgpt_plan_type",
            "plan_type",
            "chatgpt_subscription_active_until",
            "workspace_id",
            "organization_id",
        ] {
            assert!(
                !acct.contains_key(forbidden),
                "stale field `{forbidden}` leaked into codex-credentials.json: {acct:?}"
            );
        }

        // Verify vm.json cleared stale identity, quota, errors, and synced policy.
        let saved_obj = rt.vm_store.read(vm_id).unwrap().unwrap();
        let saved = to_serde(&JsValue::Object(saved_obj));
        assert_eq!(saved["schedulable"], json!(true));
        assert_eq!(saved["status"], json!("running"));
        assert!(saved.get("email").is_none());
        assert!(saved.get("refresh_error").is_none());
        assert!(saved.get("unschedulable").is_none());
        assert!(saved.get("workspace_id").is_none());
        assert!(saved.get("organization_id").is_none());
        let codex = saved["codex"].as_object().unwrap();
        assert_eq!(codex.get("email"), Some(&Value::Null));
        assert_eq!(codex.get("chatgpt_account_id"), Some(&json!("acct-new")));
        assert_eq!(codex.get("expires_at"), Some(&Value::Null));
        assert_eq!(codex.get("has_access"), Some(&json!(true)));
        assert_eq!(codex.get("has_refresh"), Some(&json!(false)));
        for stale in [
            "account_id",
            "id_token",
            "chatgpt_plan_type",
            "plan_type",
            "chatgpt_subscription_active_until",
            "workspace_id",
            "organization_id",
            "refresh_error",
            "refresh_error_at",
            "extra",
            "usage",
        ] {
            assert!(
                !codex.contains_key(stale),
                "stale field `codex.{stale}` leaked into vm.json: {codex:?}"
            );
        }
        // Policy: concurrency pin preserved (wasCodex && concurrencyOverride: true),
        // rpm/sessions inherited from routing.codex.quota.
        assert_eq!(saved["policy"]["maxConcurrency"], json!(9));
        assert_eq!(saved["policy"]["concurrencyOverride"], json!(true));
        assert_eq!(saved["policy"]["maxRpm"], json!(120));
        assert_eq!(saved["policy"]["rpmOverride"], json!(false));
        assert_eq!(saved["policy"]["maxSessions"], json!(12));
        assert_eq!(saved["policy"]["sessionsOverride"], json!(false));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn extra4680_grant_switch() {
        let (dir, rt) = grant_fixture().await;
        grant_switch_schedule(&rt, 1, "extra4680").await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    pub(crate) async fn late_grant(id: &str, owner: Option<&str>, success: bool) -> Value {
        let (dir, runtime) = late_grant_fixture().await;
        let vm = late_grant_on(&dir, &runtime, id, owner, success).await;
        std::fs::remove_dir_all(dir).unwrap();
        vm
    }

    pub(crate) async fn late_grant_fixture() -> (PathBuf, Arc<GatewaySlotCredRuntime>) {
        let (dir, mut runtime) = grant_fixture().await;
        let rt = Arc::get_mut(&mut runtime).unwrap();
        Arc::get_mut(&mut rt.codex_supervisor)
            .unwrap()
            .use_per_slot_fixture();
        (dir, runtime)
    }

    pub(crate) async fn replace_identity(
        rt: &GatewaySlotCredRuntime,
        id: &str,
        account: Option<&str>,
    ) -> Result<(), u16> {
        let tokens = ParsedCodexTokens {
            account_id: account.map(str::to_owned),
            ..Default::default()
        };
        rt.commit_codex_tokens(id, &tokens, "fake-recreate", TokenCommit::Replace)
            .await
            .map(|_| ())
            .map_err(|e| e.status)
    }

    #[tokio::test]
    #[ignore = "isolated PG18"]
    async fn review4729_rejected_replacement_is_conflict() {
        let store = crate::wiring::quota_pg_tests::isolated_store().await;
        let (root, rt) = late_grant_fixture().await;
        let id = "fake-rejected-replacement";
        let grant = |v| {
            refresh_grant(
                &json!({"id":id,"codex":{"_token_version":v,"chatgpt_account_id":"fake-a"}}),
            )
        };
        let accepted = store
            .codex_slot_runtime()
            .replace_grant(id, &grant(2))
            .await
            .unwrap();
        assert!(*accepted.value());
        let err = rt
            .sync_codex_slot_runtime_after_commit(id, true, "2027-01-15T08:00:00Z", &grant(1))
            .await
            .unwrap_err();
        assert_eq!(err.status, 409);
        std::fs::remove_dir_all(root).unwrap();
    }

    pub(crate) async fn refresh_identity(
        rt: &GatewaySlotCredRuntime,
        id: &str,
        vm: &Value,
        account: &str,
    ) -> Result<Value, u16> {
        seed_codex_vm(rt, id, vm.clone());
        let tokens = ParsedCodexTokens {
            account_id: Some(account.to_owned()),
            ..Default::default()
        };
        rt.commit_codex_tokens(
            id,
            &tokens,
            "fake-refresh",
            TokenCommit::Refresh(&refresh_grant(vm)),
        )
        .await
        .map_err(|e| e.status)?;
        Ok(to_serde(&JsValue::Object(
            rt.vm_store.read(id).unwrap().unwrap(),
        )))
    }

    pub(crate) async fn late_grant_on(
        dir: &std::path::Path,
        rt: &GatewaySlotCredRuntime,
        id: &str,
        owner: Option<&str>,
        success: bool,
    ) -> Value {
        let initial = if success { Some("fake-a") } else { owner };
        let vm = json!({"id":id,"platform":"openai","status":"running","schedulable":true,
            "codex":{"_token_version":1,"chatgpt_account_id":initial}});
        seed_codex_vm(rt, id, vm.clone());
        let request = refresh_grant(&vm);
        let tokens = |account: Option<&str>| ParsedCodexTokens {
            account_id: account.map(str::to_owned),
            ..Default::default()
        };
        if !success {
            rt.commit_codex_tokens(
                id,
                &tokens(Some("fake-a")),
                "codex-import",
                TokenCommit::Replace,
            )
            .await
            .unwrap();
        }
        rt.commit_codex_tokens(id, &tokens(owner), "codex-edit", TokenCommit::Replace)
            .await
            .unwrap();
        let store = Vm2Store::from_gateway(&rt.gateway_store);
        let pg = std::env::var_os("QUOTA_TEST_DATABASE_URL").is_some();
        let before = read_codex_accounts(dir, id);
        if success {
            if pg {
                let _ = store
                    .codex_slot_runtime()
                    .set_refresh_error(
                        id,
                        "oauth_revoked",
                        "2026-01-01T00:00:00.000Z",
                        &refresh_grant(
                            &json!({"codex":{"_token_version":2,"chatgpt_account_id":owner}}),
                        ),
                    )
                    .await
                    .unwrap()
                    .into_parts();
            }
            let _ = rt
                .commit_codex_tokens(
                    id,
                    &tokens(initial),
                    "codex-refresh",
                    TokenCommit::Refresh(&request),
                )
                .await;
            // A refresh response without account claims cannot rely on the ID binder
            // for protection. Its original grant must still guard the credential file.
            let opaque = ParsedCodexTokens {
                access_token: "fake-late-opaque-token".into(),
                ..Default::default()
            };
            let stale = rt
                .commit_codex_tokens(id, &opaque, "codex-refresh", TokenCommit::Refresh(&request))
                .await;
            assert!(matches!(stale,Err(e) if e.status==409));
        } else {
            rt.handle_shared_refresh_error(id, request, "reauth_required", 401, "fake revoked")
                .await;
        }
        let mut after = to_serde(&JsValue::Object(rt.vm_store.read(id).unwrap().unwrap()));
        let unchanged = before == read_codex_accounts(dir, id);
        let error = if pg {
            store
                .codex_slot_runtime()
                .get(id)
                .await
                .unwrap()
                .and_then(|row| row.refresh_error)
        } else {
            None
        };
        assert_eq!(after["codex"]["chatgpt_account_id"], json!(owner));
        assert_eq!(
            after["codex"]["_token_version"].as_f64(),
            Some(if success { 2.0 } else { 3.0 })
        );
        assert_eq!(after["status"], "running");
        assert_eq!(after["schedulable"], true);
        assert!(unchanged);
        if pg {
            assert_eq!(error.as_deref(), success.then_some("oauth_revoked"));
        }
        after["id"] = json!("vm-test");
        after
    }

    pub(crate) async fn grant_fixture() -> (PathBuf, Arc<GatewaySlotCredRuntime>) {
        let pg = std::env::var("QUOTA_TEST_DATABASE_URL").ok();
        let (dir, rt, _) = match pg {
            Some(url) => build_runtime_with_database(json!({}), url).await,
            None => build_test_runtime(json!({})).await,
        };
        (dir, rt)
    }

    pub(crate) async fn grant_switch_schedule(
        rt: &GatewaySlotCredRuntime,
        seed: u64,
        context: &str,
    ) {
        let id = &format!("fake-grant-switch-{seed}");
        let vm = |account| {
            json!({"id":id,"platform":"openai","status":"running",
            "schedulable":true,"codex":{"chatgpt_account_id":account}})
        };
        let (a, b) = if seed % 2 == 1 {
            ("fake-a", "fake-b")
        } else {
            ("fake-b", "fake-a")
        };
        seed_codex_vm(rt, id, vm(a));
        let request = rt.vm_store.read(id).unwrap().unwrap();
        let account = record_grant(&request);
        assert!(!account.account_key.is_empty());
        seed_codex_vm(rt, id, vm(b));
        let err = rt
            .handle_shared_refresh_error(id, account, "reauth_required", 401, "fake grant revoked")
            .await;
        assert_eq!(err.code, "oauth_revoked");
        let after = to_serde(&JsValue::Object(rt.vm_store.read(id).unwrap().unwrap()));
        assert_eq!(after["status"], "running", "{context} grant switch");
        assert_eq!(after["schedulable"], true);
        assert!(after.get("refresh_error").is_none());
        assert!(after.get("unschedulable").is_none());
        if std::env::var_os("QUOTA_TEST_DATABASE_URL").is_some() {
            let store = Vm2Store::from_gateway(&rt.gateway_store);
            assert!(store.codex_slot_runtime().get(id).await.unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn codex_refresh_shared_reauth_required_marks_dead_and_transient_does_not() {
        let (dir, rt, wake) = build_test_runtime(json!({})).await;
        let vm_id = "vm-shared-revoked";
        let vm = json!({
            "id": vm_id,
            "platform": "openai",
            "family": "codex",
            "codex_kernel": true,
            "status": "running",
            "schedulable": true,
            "codex": { "has_access": true, "has_refresh": true }
        });
        seed_codex_vm(&rt, vm_id, vm.clone());

        // 1. Transient 503 error must NOT mark slot dead.
        let transient_err = rt
            .handle_shared_refresh_error(
                vm_id,
                refresh_grant(&vm),
                "codex_kernel_unavailable",
                503,
                "shared kernel restarting",
            )
            .await;
        assert_eq!(transient_err.status, 503);
        assert_eq!(transient_err.code, "codex_kernel_unavailable");
        let after_transient = to_serde(&JsValue::Object(rt.vm_store.read(vm_id).unwrap().unwrap()));
        assert_eq!(after_transient["schedulable"], json!(true));
        assert_eq!(after_transient["status"], json!("running"));
        assert!(after_transient.get("unschedulable").is_none());
        assert!(after_transient.get("refresh_error").is_none());

        // 2. Shared kernel `reauth_required` maps to `oauth_revoked` and marks slot dead/paused.
        let notified = wake.notified();
        let revoked_err = rt
            .handle_shared_refresh_error(
                vm_id,
                refresh_grant(&vm),
                "reauth_required",
                401,
                "refresh token revoked by upstream",
            )
            .await;
        assert_eq!(revoked_err.status, 502);
        assert_eq!(revoked_err.code, "oauth_revoked");
        tokio::time::timeout(Duration::from_secs(1), notified)
            .await
            .expect("resync_wake should fire on revocation");

        let after_revoked = to_serde(&JsValue::Object(rt.vm_store.read(vm_id).unwrap().unwrap()));
        assert_eq!(after_revoked["refresh_error"], json!("oauth_revoked"));
        assert_eq!(
            after_revoked["codex"]["refresh_error"],
            json!("oauth_revoked")
        );
        assert!(after_revoked["codex"]["refresh_error_at"].is_string());
        assert_eq!(after_revoked["schedulable"], json!(false));
        assert_eq!(after_revoked["status"], json!("paused"));
        assert_eq!(
            after_revoked["unschedulable"]["reason"],
            json!("oauth_revoked")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn node_local_refresh_uses_the_slots_ssh_channel() {
        use vm2_cluster::error::SshError;
        use vm2_cluster::manager::{ClusterManager, ManagerConfig, NoHooks};
        use vm2_cluster::ssh::session::{BoxFut, BoxIo, ExecChannel, SshSession};
        use vm2_cluster::ssh::sftp::Sftp;

        struct Node(std::net::SocketAddr);
        impl SshSession for Node {
            fn conn_id(&self) -> u64 {
                1
            }
            fn exec(&self, _: &str) -> BoxFut<'_, Result<ExecChannel, SshError>> {
                unreachable!()
            }
            fn streamlocal(&self, _: &str) -> BoxFut<'_, Result<BoxIo, SshError>> {
                unreachable!()
            }
            fn sftp(&self) -> BoxFut<'_, Result<Arc<dyn Sftp>, SshError>> {
                unreachable!()
            }
            fn is_closed(&self) -> bool {
                false
            }
            fn closed(&self) -> BoxFut<'_, ()> {
                Box::pin(std::future::pending())
            }
            fn close(&self) {}
            fn direct_tcpip(&self, host: &str, port: u16) -> BoxFut<'_, Result<BoxIo, SshError>> {
                if host == "127.0.0.1" {
                    return Box::pin(async { Err(SshError::new("channel refused")) });
                }
                assert_eq!((host, port), ("oauth.invalid", 80));
                Box::pin(async move {
                    Ok(Box::new(tokio::net::TcpStream::connect(self.0).await.unwrap()) as BoxIo)
                })
            }
        }

        let (dir, rt, _) = build_test_runtime(json!({})).await;
        let (url, server) = spawn_mock_oauth_server(vec![(
            200,
            json!({
                "access_token": make_jwt(&json!({"exp": 4_102_444_800i64})), "expires_in": 3600
            }),
        )])
        .await;
        let addr = url::Url::parse(&url)
            .unwrap()
            .socket_addrs(|| None)
            .unwrap()[0];
        let cluster = ClusterManager::new(
            vm2_cluster::repo::MemoryRepo::new(),
            ManagerConfig {
                socket_dir: dir.clone(),
                public_ip: String::new(),
            },
            Arc::new(NoHooks),
        );
        cluster.install_test_link("east", Arc::new(Node(addr)), Arc::default());
        let _egress = crate::cp_wire::refresh_record::NodeEgress::start(&cluster, None)
            .await
            .unwrap();
        let id = "vm-node-ssh";
        let vm = json!({
            "id": id, "node_id": "east", "proxy": {"id": "px-local-east"},
            "codex": {"refresh_token": Uuid::new_v4().to_string()}
        });
        seed_codex_vm(&rt, id, vm.clone());
        let slot = crate::cp_wire::refresh_record::refresh_slot_ref(&dir, id, &vm, || false);
        let egress = vm2_oauth::worker::resolve_panel_oauth_egress(&slot.egress).unwrap();
        assert_eq!(egress.egress_mode, "socks");
        assert!(egress.proxy_required);
        assert!(rt.require_slot_proxy(&vm, &json!({})).unwrap() == egress.proxy_url);
        assert!(rt.egress_view(&vm) == slot.egress);
        let spec = rt
            .codex_supervisor
            .build_shared_account_spec(&vm, &json!({}))
            .unwrap();
        assert_eq!(spec["proxy_required"], true);
        assert!(spec["proxy_url"] == egress.proxy_url);

        // The endpoint is directly reachable, but SSH rejects this CONNECT. The single
        // success response must still be available for the subsequent node-routed POST.
        rt.set_token_url_override(url);
        let error = rt.refresh_per_slot(id, &vm).await.unwrap_err();
        assert_eq!(error.code, "node_egress_unavailable");
        rt.set_token_url_override("http://oauth.invalid/oauth/token");
        let result = rt.refresh_per_slot(id, &vm).await.unwrap();
        assert_eq!(result["refreshed"], true);
        server.abort();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn node_local_refresh_never_falls_back_to_the_controller() {
        let (dir, rt, _) = build_test_runtime(json!({})).await;
        let (token_url, server) = spawn_mock_oauth_server(vec![(401, json!({}))]).await;
        rt.set_token_url_override(token_url);
        let id = "vm-node-refresh";
        let mut vm = json!({
            "id": id, "node_id": "offline", "proxy": {"id": "px-local-offline"},
            "codex": {"refresh_token": Uuid::new_v4().to_string()}
        });
        seed_codex_vm(&rt, id, vm.clone());
        let error = rt.refresh_per_slot(id, &vm).await.unwrap_err();
        assert_eq!(error.code, "node_egress_unavailable");
        let slot = crate::cp_wire::refresh_record::refresh_slot_ref(&dir, id, &vm, || false);
        assert!(vm2_oauth::worker::resolve_panel_oauth_egress(&slot.egress).is_err());
        assert!(matches!(rt.egress_view(&vm), EgressView::Local(Err(_))));
        let error = rt
            .codex_supervisor
            .refresh_shared_account(&vm, &json!({}))
            .await
            .unwrap_err();
        assert_eq!(error.status, 503);
        assert_eq!(error.code, "node_egress_unavailable");

        // An access-token import skips the OAuth exchange. Even with no kernel
        // binary, a disconnected node must not authorize a controller-side write.
        let token = make_jwt(&json!({"exp": 4_102_444_800i64}));
        let error = rt
            .codex_import_credential(
                &vm,
                &json!({"mode":"json", "auth_json":{"tokens":{"access_token":token}}}),
                "",
                "admin",
            )
            .await
            .unwrap_err();
        assert_eq!(error.status, 503);
        assert_eq!(error.code, "node_egress_unavailable");
        assert!(!rt.codex_supervisor.per_slot_paths(id).cred_path.exists());

        // Only the controller-local slot may consume the mock endpoint's single response.
        vm["node_id"] = Value::Null;
        vm["proxy"]["id"] = json!("px-local");
        seed_codex_vm(&rt, id, vm.clone());
        assert_eq!(
            rt.refresh_per_slot(id, &vm).await.unwrap_err().code,
            "refresh_rejected"
        );
        assert_eq!(rt.egress_view(&vm), EgressView::Local(Ok(String::new())));
        vm["node_id"] = json!("offline");
        vm["proxy"] = json!({"url":"socks5://127.0.0.1:1080"});
        assert_eq!(
            rt.egress_view(&vm),
            EgressView::Bound("socks5h://127.0.0.1:1080".into())
        );
        server.abort();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn codex_refresh_per_slot_revocation_marks_dead_and_transient_keeps_alive() {
        let (dir, rt, wake) = build_test_runtime(json!({})).await;
        let (token_url, server) = spawn_mock_oauth_server(vec![
            (500, json!({ "error": "server_error" })),
            (401, json!({ "error": "unauthorized", "error_description": "temporary" })),
            (401, json!({ "error": "token_revoked", "error_description": "Token has been revoked" })),
            (401, json!({ "error": "invalid_grant", "error_description": "grant invalid" })),
            (403, json!({ "error": { "code": "refresh_token_reused", "message": "Refresh token already used" } })),
        ])
        .await;
        rt.set_token_url_override(token_url);

        let make_slot = |vm_id: &str| {
            write_codex_accounts(
                &dir,
                vm_id,
                &[json!({
                    "access_token": "at-live",
                    "refresh_token": "rt-live",
                    "email": "live@example.com"
                })],
            )
            .unwrap();
            let vm = json!({
                "id": vm_id,
                "platform": "openai",
                "family": "codex",
                "codex_kernel": true,
                "status": "running",
                "schedulable": true,
                "proxy": { "id": "px-local", "host": "local", "port": 0 },
                "codex": { "has_access": true, "has_refresh": true, "email": "live@example.com" }
            });
            seed_codex_vm(&rt, vm_id, vm.clone());
            vm
        };

        // 1. Transient 500 -> refresh_failed, stays schedulable & running.
        let vm_500 = make_slot("vm-ps-500");
        let e500 = rt.refresh_per_slot("vm-ps-500", &vm_500).await.unwrap_err();
        assert_eq!(e500.code, "refresh_failed");
        let rec_500 = to_serde(&JsValue::Object(
            rt.vm_store.read("vm-ps-500").unwrap().unwrap(),
        ));
        assert_eq!(rec_500["schedulable"], json!(true));
        assert_eq!(rec_500["status"], json!("running"));
        assert!(rec_500.get("unschedulable").is_none());
        assert!(rec_500.get("refresh_error").is_none());

        // 2. Ambiguous 401 without revocation wording -> refresh_rejected, does NOT mark dead.
        let vm_401 = make_slot("vm-ps-ambiguous");
        let e401 = rt
            .refresh_per_slot("vm-ps-ambiguous", &vm_401)
            .await
            .unwrap_err();
        assert_eq!(e401.code, "refresh_rejected");
        let rec_401 = to_serde(&JsValue::Object(
            rt.vm_store.read("vm-ps-ambiguous").unwrap().unwrap(),
        ));
        assert_eq!(rec_401["schedulable"], json!(true));
        assert_eq!(rec_401["status"], json!("running"));
        assert!(rec_401.get("unschedulable").is_none());

        // 3. Permanent revocation errors (token_revoked, invalid_grant, refresh_token_reused) -> oauth_revoked + dead/paused.
        for vm_id in ["vm-ps-revoked", "vm-ps-invalid-grant", "vm-ps-reused"] {
            let vm = make_slot(vm_id);
            let notified = wake.notified();
            let err = rt.refresh_per_slot(vm_id, &vm).await.unwrap_err();
            assert_eq!(err.status, 502, "{vm_id}");
            assert_eq!(err.code, "oauth_revoked", "{vm_id}");
            tokio::time::timeout(Duration::from_secs(1), notified)
                .await
                .expect("resync_wake should fire");
            let rec = to_serde(&JsValue::Object(rt.vm_store.read(vm_id).unwrap().unwrap()));
            assert_eq!(rec["refresh_error"], json!("oauth_revoked"), "{vm_id}");
            assert_eq!(
                rec["codex"]["refresh_error"],
                json!("oauth_revoked"),
                "{vm_id}"
            );
            assert_eq!(rec["schedulable"], json!(false), "{vm_id}");
            assert_eq!(rec["status"], json!("paused"), "{vm_id}");
            assert_eq!(
                rec["unschedulable"]["reason"],
                json!("oauth_revoked"),
                "{vm_id}"
            );
        }

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    pub(super) struct EmptyFleet;
    impl gateway_store::FleetSnapshotStore for EmptyFleet {
        fn routing(&self) -> Arc<gateway_store::RoutingSnapshot> {
            Arc::new(gateway_store::RoutingSnapshot::default())
        }
        fn get_vm(&self, _vm_id: &str) -> Option<Arc<gateway_store::VmRuntimeRecord>> {
            None
        }
        fn list_vms(&self) -> Vec<Arc<gateway_store::VmRuntimeRecord>> {
            Vec::new()
        }
        fn get_api_endpoint(&self, _id: &str) -> Option<Arc<gateway_store::ApiEndpointRecord>> {
            None
        }
        fn list_api_endpoints(&self) -> Vec<Arc<gateway_store::ApiEndpointRecord>> {
            Vec::new()
        }
        fn read_token_cached(
            &self,
            _path: &std::path::Path,
        ) -> Result<Arc<str>, gateway_store::StoreError> {
            Err(gateway_store::StoreError::NotFound("none".into()))
        }
    }

    /// A runtime with the per-slot credential lock whose SIWC endpoints are a local mock.
    pub(crate) async fn siwc_runtime(
        jwks: String,
        token: String,
    ) -> (PathBuf, GatewaySlotCredRuntime) {
        let (dir, base, _wake) = build_test_runtime(json!({})).await;
        let mut rt = GatewaySlotCredRuntime::new(
            base.project_root.clone(),
            Arc::clone(&base.vm_store),
            Arc::clone(&base.routing),
            Arc::clone(&base.engine),
            Arc::clone(&base.codex_supervisor),
            Arc::clone(&base.gateway_store),
            base.resync_wake.clone(),
            Arc::clone(&base.supplier_tags),
        )
        .with_codex_per_slot_refresher(Arc::new(
            crate::wiring::CodexPerSlotRefresher::new(dir.clone(), Arc::new(EmptyFleet), None),
        ));
        rt.siwc_endpoints = codex_siwc::Endpoints { jwks, token };
        (dir, rt)
    }

    #[tokio::test]
    async fn manual_per_slot_refresh_serializes_with_dataplane_refresher_on_shared_lock() {
        use axum::{Router, routing::post};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (dir, base_rt, _wake) = build_test_runtime(json!({})).await;

        // Single-use rotating OAuth mock: each refresh token may only be redeemed once.
        let spent = Arc::new(Mutex::new(std::collections::HashSet::<String>::new()));
        let seq = Arc::new(AtomicUsize::new(1));
        let spent_srv = Arc::clone(&spent);
        let seq_srv = Arc::clone(&seq);
        let app = Router::new().route(
            "/oauth/token",
            post(move |body: String| {
                let spent = Arc::clone(&spent_srv);
                let seq = Arc::clone(&seq_srv);
                async move {
                    let rt = body
                        .split('&')
                        .find_map(|kv| kv.strip_prefix("refresh_token="))
                        .unwrap_or("")
                        .to_owned();
                    let already_spent = !spent.lock().insert(rt);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    if already_spent {
                        return (
                            axum::http::StatusCode::UNAUTHORIZED,
                            axum::Json(json!({
                                "error": "invalid_grant",
                                "error_description": "refresh_token_reused",
                            })),
                        );
                    }
                    let n = seq.fetch_add(1, Ordering::SeqCst) + 1;
                    let access = make_jwt(&json!({
                        "https://api.openai.com/auth": {
                            "chatgpt_account_id": "acct-manual-race",
                            "chatgpt_plan_type": "pro"
                        },
                        "https://api.openai.com/profile": {
                            "email": "race@example.invalid"
                        },
                        "exp": 4_102_444_800i64,
                    }));
                    (
                        axum::http::StatusCode::OK,
                        axum::Json(json!({
                            "access_token": format!("{access}.{n}"),
                            "refresh_token": format!("rt-v{n}"),
                            "expires_in": 3600,
                        })),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let token_url = format!("http://{addr}/oauth/token");
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let refresher = Arc::new(
            crate::wiring::CodexPerSlotRefresher::new(dir.clone(), Arc::new(EmptyFleet), None)
                .with_token_url(token_url.clone()),
        );
        let rt = Arc::new(
            GatewaySlotCredRuntime::new(
                base_rt.project_root.clone(),
                Arc::clone(&base_rt.vm_store),
                Arc::clone(&base_rt.routing),
                Arc::clone(&base_rt.engine),
                Arc::clone(&base_rt.codex_supervisor),
                Arc::clone(&base_rt.gateway_store),
                base_rt.resync_wake.clone(),
                Arc::clone(&base_rt.supplier_tags),
            )
            .with_codex_per_slot_refresher(Arc::clone(&refresher)),
        );
        rt.set_token_url_override(token_url);

        let vm = json!({
            "id": "vm-manual-race",
            "platform": "openai",
            "status": "running",
            "schedulable": true,
            "proxy": { "id": "local" },
            "codex": { "chatgpt_account_id": "acct-manual-race" },
        });
        seed_codex_vm(&rt, "vm-manual-race", vm.clone());
        write_codex_accounts(
            &dir,
            "vm-manual-race",
            &[json!({
                "access_token": "at-v1",
                "refresh_token": "rt-v1",
                "chatgpt_account_id": "acct-manual-race",
            })],
        )
        .unwrap();

        let (dp_res, manual_res) = tokio::join!(
            refresher.refresh_per_slot("vm-manual-race"),
            rt.refresh_per_slot("vm-manual-race", &vm),
        );
        assert_eq!(
            dp_res,
            gateway_upstream::CodexAccessRefreshOutcome::Rotated,
            "data-plane refresh must not observe refresh_token_reused"
        );
        let manual_out = manual_res.expect("manual per-slot refresh must succeed");
        assert_eq!(manual_out["refreshed"], json!(true));

        let persisted = read_codex_accounts(&dir, "vm-manual-race");
        assert_ne!(
            persisted[0]["refresh_token"],
            json!("rt-v1"),
            "refresh token must have rotated cleanly"
        );

        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn codex_refresh_backoff_scales_respects_retry_after_and_isolates_slots() {
        let backoff = CodexRefreshBackoff::default();
        let t0 = 1_766_577_600_000_i64; // 2025-12-24T12:00:00Z

        // Non-transient 400/401 does not trigger backoff.
        assert_eq!(backoff.record_transient_failure("vm-a", 400, None, t0), 0);
        assert_eq!(backoff.record_transient_failure("vm-a", 401, None, t0), 0);
        assert!(backoff.remaining_ms("vm-a", t0).is_none());

        // Non-revoked transient 403 (e.g. WAF block) and 408 timeout trigger 5s backoff and scale.
        assert_eq!(
            backoff.record_transient_failure("vm-waf", 403, None, t0),
            CODEX_REFRESH_BACKOFF_BASE_403_408_MS
        );
        assert_eq!(backoff.remaining_ms("vm-waf", t0 + 1_000), Some(4_000));
        assert_eq!(
            backoff.record_transient_failure("vm-waf", 403, None, t0 + 5_000),
            CODEX_REFRESH_BACKOFF_BASE_403_408_MS * 2
        );
        assert_eq!(
            backoff.record_transient_failure("vm-timeout", 408, None, t0),
            CODEX_REFRESH_BACKOFF_BASE_403_408_MS
        );

        // First 429 triggers 5s base backoff.
        assert_eq!(
            backoff.record_transient_failure("vm-a", 429, None, t0),
            CODEX_REFRESH_BACKOFF_BASE_429_MS
        );
        assert_eq!(backoff.remaining_ms("vm-a", t0 + 1_000), Some(4_000));
        // Unrelated slot is unaffected.
        assert!(backoff.remaining_ms("vm-b", t0 + 1_000).is_none());

        // Second 429 doubles to 10s, unless Retry-After requests more (e.g. 15s).
        let retry_after = parse_retry_after_ms(Some("15"), t0 + 5_000);
        assert_eq!(retry_after, Some(15_000));
        assert_eq!(
            backoff.record_transient_failure("vm-a", 429, retry_after, t0 + 5_000),
            15_000
        );
        assert_eq!(backoff.remaining_ms("vm-a", t0 + 10_000), Some(10_000));

        // Excessively large Retry-After is clamped to CODEX_REFRESH_BACKOFF_MAX_MS (60s).
        assert_eq!(
            parse_retry_after_ms(Some("3600"), t0),
            Some(CODEX_REFRESH_BACKOFF_MAX_MS)
        );
        // HTTP-date Retry-After is parsed accurately (12s ahead of 2026-12-24 12:00:00 GMT).
        let base_2026 = parse_http_date_ms("Thu, 24 Dec 2026 12:00:00 GMT").unwrap();
        assert_eq!(
            parse_retry_after_ms(Some("Thu, 24 Dec 2026 12:00:12 GMT"), base_2026),
            Some(12_000)
        );

        // 5xx backoff starts at 2s and clears on success.
        assert_eq!(
            backoff.record_transient_failure("vm-b", 503, None, t0),
            CODEX_REFRESH_BACKOFF_BASE_5XX_MS
        );
        backoff.clear("vm-b");
        assert!(backoff.remaining_ms("vm-b", t0 + 100).is_none());
    }

    #[tokio::test]
    async fn codex_refresh_429_arms_per_slot_backoff_and_blocks_immediate_storm() {
        use gateway_store::{FleetSnapshotStore, StoreError};

        struct EmptyFleet;
        impl FleetSnapshotStore for EmptyFleet {
            fn routing(&self) -> Arc<gateway_store::RoutingSnapshot> {
                Arc::new(gateway_store::RoutingSnapshot::default())
            }
            fn get_vm(&self, _vm_id: &str) -> Option<Arc<gateway_store::VmRuntimeRecord>> {
                None
            }
            fn list_vms(&self) -> Vec<Arc<gateway_store::VmRuntimeRecord>> {
                Vec::new()
            }
            fn get_api_endpoint(&self, _id: &str) -> Option<Arc<gateway_store::ApiEndpointRecord>> {
                None
            }
            fn list_api_endpoints(&self) -> Vec<Arc<gateway_store::ApiEndpointRecord>> {
                Vec::new()
            }
            fn read_token_cached(&self, _path: &std::path::Path) -> Result<Arc<str>, StoreError> {
                Err(StoreError::NotFound("none".into()))
            }
        }

        let (dir, base_rt, _wake) = build_test_runtime(json!({})).await;

        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        let app = axum::Router::new().route(
            "/oauth/token",
            axum::routing::post(move || {
                let hits_srv = Arc::clone(&hits_srv);
                async move {
                    hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    (
                        axum::http::StatusCode::TOO_MANY_REQUESTS,
                        [("retry-after", "10")],
                        axum::Json(json!({ "error": "rate_limit_exceeded", "error_description": "slow down" })),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let token_url = format!("http://{addr}/oauth/token");
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let refresher = Arc::new(
            crate::wiring::CodexPerSlotRefresher::new(dir.clone(), Arc::new(EmptyFleet), None)
                .with_token_url(token_url.clone()),
        );
        let rt = Arc::new(
            GatewaySlotCredRuntime::new(
                base_rt.project_root.clone(),
                Arc::clone(&base_rt.vm_store),
                Arc::clone(&base_rt.routing),
                Arc::clone(&base_rt.engine),
                Arc::clone(&base_rt.codex_supervisor),
                Arc::clone(&base_rt.gateway_store),
                base_rt.resync_wake.clone(),
                Arc::clone(&base_rt.supplier_tags),
            )
            .with_codex_per_slot_refresher(Arc::clone(&refresher)),
        );
        rt.set_token_url_override(token_url);

        let vm = json!({
            "id": "vm-backoff-429",
            "platform": "openai",
            "status": "running",
            "schedulable": true,
            "proxy": { "id": "local" },
            "codex": { "chatgpt_account_id": "acct-backoff-429" },
        });
        seed_codex_vm(&rt, "vm-backoff-429", vm.clone());
        write_codex_accounts(
            &dir,
            "vm-backoff-429",
            &[json!({
                "access_token": "at-v1",
                "refresh_token": "rt-v1",
                "chatgpt_account_id": "acct-backoff-429",
            })],
        )
        .unwrap();

        // 1st manual refresh hits upstream 429 and arms shared per-slot backoff.
        let first = rt.refresh_per_slot("vm-backoff-429", &vm).await;
        assert!(first.is_err(), "429 must fail first refresh");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);

        // 2nd immediate manual refresh is short-circuited by backoff (zero extra upstream calls).
        let second = rt
            .refresh_per_slot("vm-backoff-429", &vm)
            .await
            .expect_err("second refresh within backoff must be blocked");
        assert_eq!(second.status, 429);
        assert_eq!(second.code, "refresh_backoff");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Data-plane refresher shares the same backoff state and skips without hitting upstream.
        let dp = refresher.refresh_per_slot("vm-backoff-429").await;
        assert_eq!(
            dp,
            gateway_upstream::CodexAccessRefreshOutcome::Skipped {
                reason: compact_str::CompactString::const_new("refresh_backoff"),
            }
        );
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);

        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
