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
mod input;
mod refresh;
mod slot_runtime;

use auto_refresh::AutomaticRefresh;
pub(super) use input::{
    collect_import_candidates, decode_openai_jwt_full, parse_codex_credential_input,
};
use input::{normalize_epoch_ms, parse_codex_import_tokens};
pub(crate) use refresh::*;

const GPT_POLICY_SETTINGS_KEY: &str = "gpt_model_policy";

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

    pub fn with_policy<R>(&self, f: impl FnOnce(&Value) -> R) -> R {
        f(&self.doc.read())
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

#[derive(Clone, Debug)]
struct CodexPkceSession {
    state: String,
    code_verifier: String,
    vm_id: String,
    proxy: LoginProxy,
    created_at_ms: i64,
    expires_at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct LoginProxy {
    id: Option<String>,
    endpoint: String,
}

impl LoginProxy {
    fn new(id: Option<String>, url: &str) -> Self {
        Self {
            id,
            endpoint: sha256_b64url(&normalize_proxy_url(Some(url)).unwrap_or_default()),
        }
    }

    pub(super) fn for_slot(vm: &Value) -> Result<Self, CodexCredError> {
        let url = credential_proxy(vm)?.ok_or_else(proxy_changed)?;
        Ok(Self::new(clean_opt_str(vm.pointer("/proxy/id")), &url))
    }

    pub(super) fn matches_url(&self, url: &str) -> bool {
        self.endpoint == Self::new(None, url).endpoint
    }
}

pub(super) fn proxy_changed() -> CodexCredError {
    CodexCredError::new(
        409,
        "session_proxy_mismatch",
        "槽位代理已更改或与登录代理不一致，请核对绑定后重新生成授权链接",
    )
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

#[derive(Debug)]
struct CodexRefreshFailure {
    status: u16,
    code: &'static str,
    message: String,
    description: Option<String>,
    revoked: bool,
    retry_after_ms: Option<i64>,
}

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
    grant_store: Option<Vm2Store>,
    pkce_sessions: Mutex<HashMap<String, CodexPkceSession>>,
    new_account: tokio::sync::Mutex<()>,
    siwc_sessions: codex_siwc::Sessions,
    siwc_endpoints: codex_siwc::Endpoints,
    #[cfg(test)]
    token_url_override: Mutex<Option<String>>,
}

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

    async fn refresh_per_slot(&self, vm_id: &str, vm: &Value) -> Result<Value, CodexCredError> {
        self.refresh_per_slot_when(vm_id, vm, None).await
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
pub(crate) mod tests;
