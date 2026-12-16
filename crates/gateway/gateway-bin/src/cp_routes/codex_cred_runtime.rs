//! Codex OAuth credential runtime (`SlotCredRuntime`), slot PATCH runtime (`SlotPatchRuntime`),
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
use super::vm_codex::{
    CODEX_DEFAULT_USER_AGENT, CODEX_OAUTH_CLIENT_ID, CODEX_OAUTH_ORIGINATOR, CODEX_OAUTH_SCOPE,
    CODEX_OAUTH_TOKEN_URL, RefreshOutcome, codex_user_agent_override, decode_openai_jwt_claims,
    host_proxy_url_for_vm, is_local_egress_proxy, read_codex_accounts, write_codex_accounts,
};
use crate::codex_supervisor::{CodexKernelMode, CodexKernelSupervisor};
use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use parking_lot::Mutex;
use scheduler_core::SchedulerEngine;
use scheduler_proto::{NodeKey, UnrestRequest};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use uuid::Uuid;
use vm2_catalog::PolicyStore;
use vm2_hostports::stores::{AfoBackendModeStore, ApplyOpts, SupplierTagStore};
use vm2_oauth::lifecycle::TrackerCall;
use vm2_oauth::worker::EgressView;
use vm2_panel::handlers::slots::credw::port::{
    CodexCredError, Grant, HelperError, ProfileEnsured, ProxyRefusal, ServiceOutcome,
    SlotCredRuntime,
};
use vm2_panel::handlers::slots::patch::SlotPatchRuntime;
use vm2_panel::handlers::slots::summary::summarize_vm_with_routing;
use vm2_panel::routing::RoutingRuntime;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::to_serde;
use vm2_slot::vm_file::{Patch, VmStore};
use vm2_store::Store as Vm2Store;

const CODEX_OAUTH_AUTHORIZE_URL: &str = "https://auth.openai.com/oauth/authorize";
const CODEX_OAUTH_DESKTOP_AUTH_URL: &str = "https://chatgpt.com/codex/desktop-auth";
const CODEX_OAUTH_REDIRECT_URI: &str = "http://localhost:1455/auth/callback";
const CODEX_APP_VERSION: &str = "0.180.0";
const CODEX_OAUTH_SESSION_TTL_MS: i64 = 10 * 60 * 1000;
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
}

fn random_b64url_32() -> String {
    let mut bytes = [0u8; 32];
    bytes[..16].copy_from_slice(Uuid::new_v4().as_bytes());
    bytes[16..].copy_from_slice(Uuid::new_v4().as_bytes());
    URL_SAFE_NO_PAD.encode(bytes)
}

fn sha256_b64url(input: &str) -> String {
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

struct ParsedCodexTokens {
    access_token: String,
    refresh_token: String,
    id_token: String,
    expires_at: Option<i64>,
    email: Option<String>,
    account_id: Option<String>,
}

fn parse_codex_import_tokens(body: &Value) -> Result<ParsedCodexTokens, CodexCredError> {
    let parsed_auth_json: Option<Value> = match body
        .get("auth_json")
        .or_else(|| body.get("credentials_json"))
    {
        Some(Value::String(s)) => serde_json::from_str::<Value>(s.trim()).ok(),
        Some(v) if v.is_object() => Some(v.clone()),
        _ => None,
    };
    let root = parsed_auth_json.as_ref().unwrap_or(body);
    let container = root
        .get("tokens")
        .filter(|v| v.is_object())
        .or_else(|| {
            root.get("accounts")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .filter(|v| v.is_object())
        })
        .or_else(|| root.get("codex").filter(|v| v.is_object()))
        .unwrap_or(root);

    let pick_str = |keys: &[&str]| -> String {
        for src in [container, root, body] {
            for k in keys {
                if let Some(s) = src.get(*k).and_then(Value::as_str).map(str::trim) {
                    if !s.is_empty() {
                        return s.to_owned();
                    }
                }
            }
        }
        String::new()
    };

    let access_token = pick_str(&["access_token", "accessToken"]);
    let refresh_token = pick_str(&["refresh_token", "refreshToken"]);
    let id_token = pick_str(&["id_token", "idToken"]);
    if access_token.is_empty() && refresh_token.is_empty() {
        return Err(CodexCredError::new(
            400,
            "codex_credential_required",
            "请提供有效的 Codex OAuth access_token 或 refresh_token",
        ));
    }
    let expires_at = container
        .get("expires_at")
        .or_else(|| root.get("expires_at"))
        .or_else(|| body.get("expires_at"))
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite() && *n > 0.0)
        .map(|n| {
            if n < 1e12 {
                (n * 1000.0) as i64
            } else {
                n as i64
            }
        });
    let email = {
        let s = pick_str(&["email"]);
        (!s.is_empty()).then_some(s)
    };
    let account_id = {
        let s = pick_str(&["chatgpt_account_id", "account_id", "accountId"]);
        (!s.is_empty()).then_some(s)
    };
    Ok(ParsedCodexTokens {
        access_token,
        refresh_token,
        id_token,
        expires_at,
        email,
        account_id,
    })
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
    pkce_sessions: Mutex<HashMap<String, CodexPkceSession>>,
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
            gateway_store,
            resync_wake,
            supplier_tags,
            pkce_sessions: Mutex::new(HashMap::new()),
        }
    }

    fn trigger_resync(&self, reason: &str) {
        if let Some(ref wake) = self.resync_wake {
            wake.notify_one();
        }
        let store = Arc::clone(&self.gateway_store);
        let reason_s = reason.to_owned();
        tokio::spawn(async move {
            let prefixes = vm2_store::cache::topology_prefixes(&["vms", "codex_slot_runtime"]);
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

    fn build_http_client(
        &self,
        proxy_url: Option<&str>,
        timeout: Duration,
    ) -> Result<reqwest::Client, String> {
        let px = proxy_url.map(str::trim).filter(|s| !s.is_empty()).map(|s| {
            if let Some(rest) = s.strip_prefix("socks5://") {
                format!("socks5h://{rest}")
            } else if let Some(rest) = s.strip_prefix("SOCKS5://") {
                format!("socks5h://{rest}")
            } else {
                s.to_owned()
            }
        });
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

    /// Node panel `oauth/refresh` shared branch: `ops/refresh` on the host kernel, then mirror
    /// the new expiry into `vm.json` (`codex.expires_at` / `refreshed_at`) and resync topology.
    async fn refresh_via_shared_kernel(
        &self,
        vm_id: &str,
        vm: &Value,
    ) -> Result<Value, CodexCredError> {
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
        let ack = match self
            .codex_supervisor
            .refresh_shared_account(vm, &routing_cur)
            .await
        {
            Ok(ack) => ack,
            Err(e) => {
                tracing::warn!(vm_id = %vm_id, error = %e, "codex shared kernel refresh failed");
                let revoked = e.code == "reauth_required";
                return Err(if revoked {
                    CodexCredError::new(
                        502,
                        "oauth_revoked",
                        "GPT OAuth 凭证已被吊销，需重新授权导入",
                    )
                } else {
                    CodexCredError::new(
                        if e.status == 503 { 503 } else { 502 },
                        e.code,
                        format!("GPT OAuth 刷新失败: {}", e.message),
                    )
                });
            }
        };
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
                codex.remove("refresh_error");
                codex.remove("refresh_error_at");
                rec.remove("refresh_error");
                rec.set("codex", JsValue::Object(codex));
                let now_ms = CpRoutesState::now_ms();
                if !vm2_slot::schedule_state::keeps_exit_released_marker(rec) {
                    let _ = vm2_slot::schedule_state::apply_clear_unschedulable(
                        rec,
                        "credential_import",
                        now_ms,
                    );
                }
                vm2_slot::schedule_state::derive_schedule_fields(rec, true);
                rec.set("updated_at", JsValue::String(now_iso.clone()));
                Patch::Mutated
            })
            .map_err(|e| {
                CodexCredError::new(500, "vm_patch_failed", format!("更新槽位记录失败: {e}"))
            })?
            .ok_or_else(|| CodexCredError::new(404, "vm_not_found", "VM not found"))?;
        let _ = self.engine.unrest(UnrestRequest {
            node_key: NodeKey::from(format!("codex_vm:{vm_id}")),
            model_scope: None,
            permanent_only: false,
            clear_ban: true,
            credential_replaced: true,
        });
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

    async fn commit_codex_tokens(
        &self,
        vm_id: &str,
        tokens: &ParsedCodexTokens,
        source: &str,
    ) -> Result<Value, CodexCredError> {
        let access_token = tokens.access_token.as_str();
        let refresh_token = tokens.refresh_token.as_str();
        let id_token = tokens.id_token.as_str();
        let expires_at = tokens.expires_at;
        let explicit_email = tokens.email.as_deref();
        let explicit_account_id = tokens.account_id.as_deref();
        let (jwt_acct, jwt_email, jwt_plan, jwt_until) = decode_openai_jwt_claims(access_token);
        let (id_acct, id_email, id_plan, id_until) = if id_token.is_empty() {
            (None, None, None, None)
        } else {
            decode_openai_jwt_claims(id_token)
        };
        let account_id = jwt_acct
            .or(id_acct)
            .or_else(|| explicit_account_id.map(str::to_owned));
        let email = jwt_email
            .or(id_email)
            .or_else(|| explicit_email.map(str::to_owned));
        let plan_type = jwt_plan.or(id_plan);
        let active_until = jwt_until.or(id_until);

        let mut accounts = read_codex_accounts(&self.project_root, vm_id);
        let mut first = accounts
            .first()
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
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
            first.insert("id".into(), json!(e));
        }
        if let Some(ref p) = plan_type {
            first.insert("chatgpt_plan_type".into(), json!(p));
        }
        if let Some(ref u) = active_until {
            first.insert("chatgpt_subscription_active_until".into(), json!(u));
        }
        let now_iso = CpRoutesState::now_iso();
        first.insert("updated_at".into(), json!(now_iso));
        first.insert("source".into(), json!(source));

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
            let routing_cur = self.routing.current();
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
        let updated = self
            .vm_store
            .patch(vm_id, |rec| {
                let mut codex = match rec.get("codex") {
                    Some(JsValue::Object(o)) => o.clone(),
                    _ => JsObject::new(),
                };
                codex.set("has_access", JsValue::Bool(has_access));
                codex.set("has_refresh", JsValue::Bool(has_refresh));
                codex.set("source", JsValue::String(source.to_owned()));
                codex.set("refreshed_at", JsValue::String(now_iso.clone()));
                if let Some(exp) = expires_at.filter(|e| *e > 0) {
                    codex.set("expires_at", JsValue::Number(exp as f64));
                }
                if let Some(ref e) = email {
                    codex.set("email", JsValue::String(e.clone()));
                    rec.set("email", JsValue::String(e.clone()));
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
                codex.remove("refresh_error");
                codex.remove("refresh_error_at");
                rec.remove("refresh_error");
                rec.set("codex", JsValue::Object(codex));
                let now_ms = CpRoutesState::now_ms();
                if !vm2_slot::schedule_state::keeps_exit_released_marker(rec) {
                    let _ = vm2_slot::schedule_state::apply_clear_unschedulable(
                        rec,
                        "credential_import",
                        now_ms,
                    );
                }
                vm2_slot::schedule_state::derive_schedule_fields(rec, true);
                rec.set("updated_at", JsValue::String(now_iso.clone()));
                Patch::Mutated
            })
            .map_err(|e| {
                CodexCredError::new(500, "vm_patch_failed", format!("更新槽位记录失败: {e}"))
            })?
            .ok_or_else(|| CodexCredError::new(404, "vm_not_found", "VM not found"))?;

        let updated_val = to_serde(&JsValue::Object(updated));

        // Unrest `codex_vm:<id>` in SchedulerEngine after credential replacement.
        let _ = self.engine.unrest(UnrestRequest {
            node_key: NodeKey::from(format!("codex_vm:{vm_id}")),
            model_scope: None,
            permanent_only: false,
            clear_ban: true,
            credential_replaced: true,
        });
        self.trigger_resync("codex_credential_updated");

        let routing_cur = self.routing.current();
        let vm_summary = summarize_vm_with_routing(
            &updated_val,
            CpRoutesState::now_ms() as f64,
            Some(&routing_cur),
        );
        Ok(json!({
            "ok": true,
            "vm": vm_summary,
            "platform": "openai",
            "source": source,
        }))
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
        if is_local_egress_proxy(vm.get("proxy")) {
            return Ok(String::new());
        }
        if let Some(url) = host_proxy_url_for_vm(vm) {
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

    fn sync_slot_metadata(&self, _vm_id: &str, _email: Option<&str>, _clear_email: bool) {}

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
        {
            let mut guard = self.pkce_sessions.lock();
            guard.retain(|_, s| now_ms - s.created_at_ms <= CODEX_OAUTH_SESSION_TTL_MS);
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
                    state,
                    code_verifier,
                    vm_id: vm_id.to_owned(),
                    created_at_ms: now_ms,
                },
            );
        }

        Ok(json!({
            "auth_url": auth_url,
            "session_id": session_id,
            "expires_at": now_ms + CODEX_OAUTH_SESSION_TTL_MS,
            "vm_id": vm_id,
            "flavor": "codex",
        }))
    }

    async fn codex_exchange_auth_code(
        &self,
        vm: &Value,
        session_id: &str,
        code: &str,
        proxy_url: &str,
        _body: &Value,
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
        let now_ms = CpRoutesState::now_ms();
        let session = {
            let mut guard = self.pkce_sessions.lock();
            guard.retain(|_, s| now_ms - s.created_at_ms <= CODEX_OAUTH_SESSION_TTL_MS);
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
            host_proxy_url_for_vm(vm)
        };
        let routing_cur = self.routing.current();
        let ua = codex_user_agent_override(&routing_cur);
        let client = self
            .build_http_client(effective_px.as_deref(), Duration::from_secs(20))
            .map_err(|e| CodexCredError::new(502, "exchange_failed", e))?;
        let token_url = std::env::var("KIN_CODEX_OAUTH_TOKEN_URL")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| CODEX_OAUTH_TOKEN_URL.to_owned());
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
            email: None,
            account_id: None,
        };
        self.commit_codex_tokens(vm_id, &tokens, "codex-oauth")
            .await
    }

    async fn codex_import_credential(
        &self,
        vm: &Value,
        body: &Value,
        _proxy_url: &str,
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
        let tokens = parse_codex_import_tokens(body)?;
        self.commit_codex_tokens(vm_id, &tokens, "codex-import")
            .await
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
        let tokens = parse_codex_import_tokens(body)?;
        self.commit_codex_tokens(vm_id, &tokens, "codex-edit").await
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

        // ABI 2 shared mode: the host kernel is the single writer of the credential and runs the
        // OAuth refresh itself (`ops/refresh`); no local refresh and no fallback to one.
        if self.codex_supervisor.mode() == CodexKernelMode::Shared {
            return self.refresh_via_shared_kernel(vm_id, vm).await;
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

        let proxy_url = host_proxy_url_for_vm(vm);
        let direct = is_local_egress_proxy(vm.get("proxy"));
        if proxy_url.is_none() && !direct {
            return Err(CodexCredError::new(
                400,
                "proxy_required",
                "GPT 槽未绑定 SOCKS5",
            ));
        }
        let routing_cur = self.routing.current();
        let ua = codex_user_agent_override(&routing_cur);
        let client = self
            .build_http_client(proxy_url.as_deref(), Duration::from_secs(20))
            .map_err(|e| CodexCredError::new(502, "refresh_failed", e))?;
        let token_url = std::env::var("KIN_CODEX_OAUTH_TOKEN_URL")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| CODEX_OAUTH_TOKEN_URL.to_owned());
        let form = [
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_tok.as_str()),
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
            .map_err(|_| CodexCredError::new(502, "refresh_failed", "GPT OAuth 刷新失败"))?;
        let status = resp.status().as_u16();
        let payload: Value = resp.json().await.unwrap_or(Value::Null);
        if status >= 400 {
            return Err(CodexCredError::new(
                502,
                if status == 401 || status == 403 {
                    "refresh_rejected"
                } else {
                    "refresh_failed"
                },
                "GPT OAuth 刷新失败，请重新导入",
            ));
        }
        let access = payload
            .get("access_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if access.is_empty() {
            return Err(CodexCredError::new(
                502,
                "refresh_empty",
                "GPT OAuth 刷新返回空 token",
            ));
        }
        let next_refresh = payload
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&refresh_tok);
        let id_tok = payload
            .get("id_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let expires_at = payload
            .get("expires_in")
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite() && *n > 0.0)
            .map(|s| CpRoutesState::now_ms() + (s * 1000.0) as i64);
        let outcome = RefreshOutcome {
            access_token: access.to_owned(),
            refresh_token: next_refresh.to_owned(),
            id_token: id_tok.to_owned(),
            expires_at: expires_at.unwrap_or(0),
        };
        let tokens = ParsedCodexTokens {
            access_token: outcome.access_token,
            refresh_token: outcome.refresh_token,
            id_token: outcome.id_token,
            expires_at: (outcome.expires_at > 0).then_some(outcome.expires_at),
            email: None,
            account_id: None,
        };
        let mut out = self
            .commit_codex_tokens(vm_id, &tokens, "codex-refresh")
            .await?;
        if let Some(m) = out.as_object_mut() {
            m.insert("refreshed".into(), json!(true));
        }
        Ok(out)
    }
}

// ============================================================================
// GatewaySlotPatchRuntime (`impl SlotPatchRuntime`)
// ============================================================================

pub struct GatewaySlotPatchRuntime {
    pub routing: Arc<RoutingRuntime>,
    pub policy_store: Arc<PolicyStore>,
    pub gpt_policy: Arc<GptPolicyCache>,
    pub afo: Arc<AfoBackendModeStore>,
    pub supplier_tags: Arc<SupplierTagStore>,
    pub gateway_store: Arc<gateway_store::GatewayStore>,
    pub resync_wake: Option<Arc<Notify>>,
}

impl GatewaySlotPatchRuntime {
    fn trigger_resync(&self, reason: &str) {
        if let Some(ref wake) = self.resync_wake {
            wake.notify_one();
        }
        let store = Arc::clone(&self.gateway_store);
        let reason_s = reason.to_owned();
        tokio::spawn(async move {
            let prefixes = vm2_store::cache::topology_prefixes(&["vms", "scheduler_pools"]);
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

#[async_trait]
impl SlotPatchRuntime for GatewaySlotPatchRuntime {
    fn routing(&self) -> Value {
        (*self.routing.current()).clone()
    }

    fn account_limits_changed(&self, _vm: &Value) {
        self.trigger_resync("slot_limits_changed");
    }

    fn resolve_model(&self, model: &str) -> Option<String> {
        let needle = model.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return None;
        }
        for id in self.policy_store.claude_catalog_ids() {
            if id.eq_ignore_ascii_case(&needle) {
                return Some(id);
            }
        }
        for id in self.policy_store.gemini_catalog_ids() {
            if id.eq_ignore_ascii_case(&needle) {
                return Some(id);
            }
        }
        self.gpt_policy
            .catalog_ids()
            .into_iter()
            .find(|id| id.eq_ignore_ascii_case(&needle))
    }

    async fn sync_auth_scheme(&self, _vm: &Value, _scheme: &str) -> Result<(), String> {
        Ok(())
    }

    async fn project_kernel_config(&self, _vm: &Value) -> bool {
        false
    }

    async fn push_live_timezone(&self, _vm: &Value) {}

    async fn timezone_from_exit(
        &self,
        _vm_id: &str,
        _persist: bool,
    ) -> Result<(String, bool), String> {
        Err("proxy_timezone_unknown".to_owned())
    }

    async fn raise_memory(&self, _vm: &Value, _memory: &Value) -> Value {
        json!({
            "ok": false,
            "code": "memory_raise_unavailable",
            "message": "memory raise not configured",
        })
    }

    fn proxy_row(&self, _proxy_id: &str) -> Option<Value> {
        None
    }

    async fn rebind_exit(&self, _vm_id: &str, _proxy_id: Option<&str>) -> Result<(), String> {
        Err("exit_rebind_unavailable".to_owned())
    }

    fn user_exists(&self, _id: &str) -> bool {
        true
    }

    fn afo_config(&self) -> Value {
        self.afo.get_config()
    }

    fn apply_supplier(&self, vm_id: &str, body: &Value, owner: Option<&str>) {
        let opts = ApplyOpts {
            fallback_owner: owner,
            afo_mode: false,
            default_source: None,
        };
        let _ = self.supplier_tags.apply_from_body("vm", vm_id, body, &opts);
    }

    fn scheduler_changed(&self) {
        self.trigger_resync("slot_patch_scheduler_changed");
    }
}

pub(crate) fn egress_view_for_vm(vm: &Value) -> EgressView {
    if is_local_egress_proxy(vm.get("proxy")) {
        return EgressView::Local(Ok(String::new()));
    }
    match host_proxy_url_for_vm(vm) {
        Some(url) => EgressView::Bound(url),
        None => EgressView::Unbound,
    }
}

#[cfg(test)]
mod tests {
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
}
