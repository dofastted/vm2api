//! `vm_cluster` Wave 4.1 remaining 4 routes (brings `vm_cluster` to 158/158 = 100% ported):
//! - `POST /api/panel/vms/:id/openai-quota/refresh`
//! - `POST /api/panel/vms/:id/openai-quota/reset`
//! - `POST /api/panel/vms/:id/fingerprint/reset`
//! - `POST /api/panel/vms/:id/migrate-host`
//!
//! 1:1 port of:
//! - `src/lib/admin/panel-routes.mjs:7203-7214, 8174-8335`
//! - `src/lib/admin/panel-api.mjs:1500-1545`
//! - `src/lib/oauth/openai-quota.mjs`
//! - `src/lib/vm/codex-slot.mjs` (`migrateCodexSlotToHost`, `persistCodexQuotaSnapshot`, `readCodexAccounts`)
//! - `src/lib/identity/unified-identity.mjs` (`createUnifiedComputerIdentity`, `sanitizeComputerProfileForApi`)

use super::CpRoutesState;
use crate::codex_supervisor::{
    CODEX_KERNEL_BIN, CodexKernelMode, CodexKernelSelectionState, bundled_codex_kernel_path,
    codex_maintenance_supported, installed_codex_path, is_codex_digest,
    selected_codex_kernel_state, sha256_file_hex, write_codex_selection,
};
use crate::handover::GatewayRole;
use axum::Extension;
use axum::body::Body;
use axum::response::Response;
use axum::routing::{MethodRouter, get, post};
use http::StatusCode;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use uuid::Uuid;
use vm2_crag::artifacts::{b64url_decode_lax, sha256_bytes, sha256_hex};
use vm2_panel::body::read_json_body_or_empty;
use vm2_panel::handlers::RequestMeta;
use vm2_panel::handlers::slots::summary::summarize_vm_with_routing;
use vm2_panel::response::{json as panel_json, ok as panel_ok};
use vm2_panel::routes::spec::Method;
use vm2_panel::state::PanelState;
use vm2_schedcfg::codex_quota_record::CLEARED_5H;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::{from_serde, to_serde};
use vm2_slot::vm_file::{Patch, is_valid_vm_id};
use vm2_store::repos::codex_slot_runtime::CodexSlotRuntimeRecord;

pub const CHATGPT_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
pub const CHATGPT_RESET_CREDITS_URL: &str =
    "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits";
pub const CHATGPT_RESET_CONSUME_URL: &str =
    "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits/consume";
pub const CODEX_OAUTH_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
pub const CODEX_OAUTH_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub const CODEX_OAUTH_SCOPE: &str =
    "openid profile email offline_access api.connectors.read api.connectors.invoke";
pub const CODEX_OAUTH_ORIGINATOR: &str = "Codex Desktop";
pub const CODEX_BETA: &str = "codex-1";
pub const CODEX_DEFAULT_USER_AGENT: &str = "codex_cli_rs/0.180.0 (linux x86_64)";
const OPENAI_QUOTA_TIMEOUT: Duration = Duration::from_secs(20);

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![
        (
            Method::Get,
            "/api/panel/kernels/codex",
            get(codex_kernel_get),
        ),
        (
            Method::Post,
            "/api/panel/kernels/codex",
            post(codex_kernel_post),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/openai-quota/refresh",
            post(openai_quota_refresh),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/openai-quota/reset",
            post(openai_quota_reset),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/fingerprint/reset",
            post(fingerprint_reset),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/migrate-host",
            post(migrate_host),
        ),
    ]
}

fn seg4(path: &str) -> String {
    path.split('/').nth(4).unwrap_or("").to_owned()
}

fn first_non_empty(items: &[Option<&str>]) -> String {
    for s in items.iter().flatten() {
        let t = s.trim();
        if !t.is_empty() {
            return t.to_owned();
        }
    }
    String::new()
}

pub fn codex_user_agent_override(routing: &Value) -> Option<String> {
    let raw = routing
        .get("codex")
        .and_then(|c| c.get("user_agent"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if raw.is_empty() || raw.eq_ignore_ascii_case("auto") {
        None
    } else {
        Some(raw.to_owned())
    }
}

pub fn is_local_egress_proxy(proxy: Option<&Value>) -> bool {
    let Some(obj) = proxy.and_then(Value::as_object) else {
        return false;
    };
    let id = obj.get("id").and_then(Value::as_str).unwrap_or("").trim();
    if id.eq_ignore_ascii_case("local")
        || id.eq_ignore_ascii_case("direct")
        || vm2_slot::naming::is_local_egress_id(id)
    {
        return true;
    }
    let scheme = obj
        .get("scheme")
        .or_else(|| obj.get("kind"))
        .or_else(|| obj.get("protocol"))
        .or_else(|| obj.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let host = obj
        .get("host")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    scheme == "local" || host == "local"
}

pub(crate) fn node_credential_proxy(vm: &Value) -> Result<Option<String>, &'static str> {
    if !is_local_egress_proxy(vm.get("proxy")) {
        return Ok(None);
    }
    let url = crate::cp_wire::refresh_record::local_egress_url(vm)?;
    Ok((!url.is_empty()).then_some(url))
}

fn format_https_proxy(
    host: &str,
    port: &JsValue,
    user: &str,
    pass: &str,
    pre_encoded: bool,
) -> Option<String> {
    let endpoint = vm2_slot::socks::socks_endpoint(host, port);
    if endpoint.is_empty() {
        return None;
    }
    let auth = if !user.is_empty() || (pre_encoded && !pass.is_empty()) {
        if pre_encoded {
            format!("{user}:{pass}@")
        } else {
            format!(
                "{}:{}@",
                vm2_slot::socks::encode_uri_component(user),
                vm2_slot::socks::encode_uri_component(pass)
            )
        }
    } else {
        String::new()
    };
    Some(format!("https://{auth}{endpoint}"))
}

/// Resolve and normalize the outbound proxy URL for a VM (`socks5://` -> `socks5h://`),
/// returning `None` for unbound or local-egress VMs.
pub fn host_proxy_url_for_vm(vm: &Value) -> Option<String> {
    let proxy = vm.get("proxy")?;
    if is_local_egress_proxy(Some(proxy)) {
        return None;
    }
    let obj = proxy.as_object()?;
    if let Some(raw_url) = obj
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        // 非空绑定即使无效也必须保留，由内核报错，不能降级为直连。
        let Ok(parsed) = url::Url::parse(raw_url) else {
            return Some(raw_url.to_owned());
        };
        if parsed.scheme() == "https" {
            let port = JsValue::Number(f64::from(parsed.port().unwrap_or(443)));
            return format_https_proxy(
                parsed.host_str().unwrap_or(""),
                &port,
                parsed.username(),
                parsed.password().unwrap_or(""),
                true,
            )
            .or_else(|| Some(raw_url.to_owned()));
        }
        let mut norm = JsObject::new();
        if let Some(id) = obj.get("id") {
            norm.set("id", from_serde(id));
        }
        norm.set("url", JsValue::String(raw_url.to_owned()));
        return vm2_slot::socks::bound_proxy_url(Some(&JsValue::Object(norm)), true)
            .ok()
            .filter(|s| !s.is_empty())
            .or_else(|| Some(raw_url.to_owned()));
    }

    let scheme_val = obj
        .get("scheme")
        .or_else(|| obj.get("type"))
        .or_else(|| obj.get("protocol"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let user = obj
        .get("username")
        .or_else(|| obj.get("user"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let pass = obj
        .get("password")
        .or_else(|| obj.get("pass"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");

    if scheme_val.is_some_and(|s| s.eq_ignore_ascii_case("https")) {
        let host = obj.get("host").and_then(Value::as_str).unwrap_or("");
        let port = from_serde(obj.get("port").unwrap_or(&Value::Null));
        return format_https_proxy(host, &port, user, pass, false);
    }

    let mut norm = JsObject::new();
    for key in ["id", "kind", "host", "port"] {
        if let Some(v) = obj.get(key) {
            norm.set(key, from_serde(v));
        }
    }
    if let Some(scheme) = scheme_val {
        norm.set("scheme", JsValue::String(scheme.to_owned()));
    }
    if !user.is_empty() {
        norm.set("username", JsValue::String(user.to_owned()));
        if !pass.is_empty() {
            norm.set("password", JsValue::String(pass.to_owned()));
        }
    }
    vm2_slot::socks::bound_proxy_url(Some(&JsValue::Object(norm)), true)
        .ok()
        .filter(|s| !s.is_empty())
}

pub fn codex_credentials_path(project_root: &Path, vm_id: &str) -> PathBuf {
    project_root
        .join("vms")
        .join(vm_id)
        .join("codex-credentials.json")
}

pub fn read_codex_accounts(project_root: &Path, vm_id: &str) -> Vec<Value> {
    let path = codex_credentials_path(project_root, vm_id);
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    parsed
        .get("accounts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// Summarize Codex credential presence `(has_token, has_refresh)` matching Node's
/// `summarizeCodexSlot` (`codex-slot.mjs:680-711`).
pub fn codex_credential_presence(project_root: &Path, vm: &Value) -> (bool, bool) {
    let vm_id = vm
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let accounts = if vm_id.is_empty() {
        Vec::new()
    } else {
        read_codex_accounts(project_root, vm_id)
    };
    let first = accounts.first();
    let non_empty = |v: Option<&Value>| {
        v.and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
    };
    let has_access = non_empty(first.and_then(|a| a.get("access_token")))
        || vm.pointer("/codex/has_access") == Some(&Value::Bool(true))
        || non_empty(vm.pointer("/codex/access_token"));
    let has_refresh = non_empty(first.and_then(|a| a.get("refresh_token")))
        || vm.pointer("/codex/has_refresh") == Some(&Value::Bool(true))
        || non_empty(vm.pointer("/codex/refresh_token"));
    (has_access || has_refresh, has_refresh)
}

/// `vmHasSchedulableCredential` Codex branch (`vm-registry.mjs:758-770`):
/// true when `codex-credentials.json` (`accounts[0]`) or `vm.codex` carries access or refresh token.
pub fn has_codex_credential(project_root: &Path, vm: &Value) -> bool {
    let (has_token, has_refresh) = codex_credential_presence(project_root, vm);
    has_token || has_refresh
}

/// Atomically replace `codex-credentials.json` (0600). Only for slots whose credential file has
/// no shared-kernel owner; in shared mode the kernel is the single writer.
pub fn write_codex_accounts(
    project_root: &Path,
    vm_id: &str,
    accounts: &[Value],
) -> std::io::Result<()> {
    let path = codex_credentials_path(project_root, vm_id);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let payload = json!({ "accounts": accounts });
    let bytes = serde_json::to_vec_pretty(&payload).map_err(std::io::Error::other)?;
    vm2_core::routing::atomic_write(&path, &bytes, 0o600)
}

/// Extract `chatgpt_account_id` and `email` from an OpenAI JWT payload without signature check.
pub fn decode_openai_jwt_claims(
    token: &str,
) -> (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
) {
    let mut parts = token.split('.');
    let _hdr = parts.next();
    let Some(payload_b64) = parts.next() else {
        return (None, None, None, None);
    };
    let Some(bytes) = b64url_decode_lax(payload_b64) else {
        return (None, None, None, None);
    };
    let Ok(v) = serde_json::from_slice::<Value>(&bytes) else {
        return (None, None, None, None);
    };
    let auth = v.get("https://api.openai.com/auth");
    let profile = v.get("https://api.openai.com/profile");
    let account_id = auth
        .and_then(|a| a.get("chatgpt_account_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let plan_type = auth
        .and_then(|a| a.get("chatgpt_plan_type"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let active_until = auth
        .and_then(|a| a.get("chatgpt_subscription_active_until"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let email = profile
        .and_then(|p| p.get("email"))
        .or_else(|| v.get("email"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    (account_id, email, plan_type, active_until)
}

/// `enrichCodexAccountIdentity(account)` (codex-slot.mjs:296): the id token's plan type and
/// subscription end win; `email` / `chatgpt_account_id` are filled from the tokens (id token
/// first, then access token) only when the account lacks them.
pub fn enrich_codex_account_identity(account: &mut Map<String, Value>) {
    let tok = |a: &Map<String, Value>, k: &str| {
        a.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned()
    };
    let id_token = tok(account, "id_token");
    let (id_acct, id_email, id_plan, id_until) = if id_token.is_empty() {
        (None, None, None, None)
    } else {
        decode_openai_jwt_claims(&id_token)
    };
    let (at_acct, at_email, _, _) = decode_openai_jwt_claims(&tok(account, "access_token"));
    if let Some(u) = id_until {
        account.insert("chatgpt_subscription_active_until".into(), json!(u));
    }
    if let Some(p) = id_plan {
        account.insert("chatgpt_plan_type".into(), json!(p));
    }
    if tok(account, "email").is_empty()
        && let Some(e) = id_email.or(at_email)
    {
        account.insert("email".into(), json!(e));
    }
    if tok(account, "chatgpt_account_id").is_empty()
        && let Some(a) = id_acct.or(at_acct)
    {
        account.insert("chatgpt_account_id".into(), json!(a));
    }
}

#[derive(Clone)]
pub struct LoadedCodexSlot {
    pub vm: Value,
    pub access: String,
    pub refresh: String,
    pub account_id: String,
    pub proxy_url: Option<String>,
    pub direct: bool,
}

impl LoadedCodexSlot {
    pub(crate) fn apply_refresh(&mut self, outcome: RefreshOutcome) {
        // Follow only the identity returned by this refresh. Reloading the slot
        // here could attribute the retry to a concurrent replacement.
        let requested = refresh_grant(&self.vm);
        if scheduler_proto::codex_quota::quota_account(&requested.account_key).is_none()
            && let Some(account) = decode_openai_jwt_claims(&outcome.access_token)
                .0
                .or_else(|| decode_openai_jwt_claims(&outcome.id_token).0)
            && let Some(codex) = self.vm.get_mut("codex").and_then(Value::as_object_mut)
        {
            codex.insert("chatgpt_account_id".into(), json!(account));
            self.account_id = account;
        }
        self.access = outcome.access_token;
        self.refresh = outcome.refresh_token;
    }
}

#[derive(Debug)]
struct QuotaFail {
    status: u16,
    code: String,
    message: String,
}

impl QuotaFail {
    fn new(status: u16, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status,
            code: code.into(),
            message: message.into(),
        }
    }

    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::BAD_GATEWAY);
        let err_type = if self.status == 404 {
            "not_found_error"
        } else if self.status >= 500 || self.status == 429 {
            "upstream_error"
        } else {
            "invalid_request_error"
        };
        panel_json(
            status,
            &json!({
                "ok": false,
                "error": {
                    "type": err_type,
                    "code": self.code,
                    "message": self.message,
                }
            }),
        )
    }
}

fn map_upstream_status(status: u16) -> u16 {
    match status {
        401 | 403 | 429 => status,
        _ => 502,
    }
}

fn load_codex_slot(cp: &CpRoutesState, vm_id: &str) -> Result<LoadedCodexSlot, QuotaFail> {
    load_codex_slot_from(&cp.project_root, &cp.vm_store, vm_id)
}

pub(crate) fn load_codex_slot_for_gateway(
    cp: &CpRoutesState,
    vm_id: &str,
) -> Result<LoadedCodexSlot, (u16, String, String)> {
    load_codex_slot(cp, vm_id).map_err(|e| (e.status, e.code, e.message))
}

fn load_codex_slot_from(
    project_root: &Path,
    vm_store: &vm2_slot::vm_file::VmStore,
    vm_id: &str,
) -> Result<LoadedCodexSlot, QuotaFail> {
    let Some(vm_obj) = vm_store.read(vm_id).ok().flatten() else {
        return Err(QuotaFail::new(404, "vm_not_found", "VM not found"));
    };
    let vm_js = JsValue::Object(vm_obj);
    if !vm2_slot::kind::is_codex_vm(&vm_js) {
        return Err(QuotaFail::new(400, "not_gpt_slot", "只有 GPT 槽支持重置券"));
    }
    let vm = to_serde(&vm_js);
    let accounts = read_codex_accounts(project_root, vm_id);
    let first = accounts.first();
    let access = first_non_empty(&[
        first
            .and_then(|a| a.get("access_token"))
            .and_then(Value::as_str),
        vm.get("codex")
            .and_then(|c| c.get("access_token"))
            .and_then(Value::as_str),
    ]);
    let refresh = first_non_empty(&[
        first
            .and_then(|a| a.get("refresh_token"))
            .and_then(Value::as_str),
        vm.get("codex")
            .and_then(|c| c.get("refresh_token"))
            .and_then(Value::as_str),
    ]);
    if access.is_empty() && refresh.is_empty() {
        return Err(QuotaFail::new(
            400,
            "no_oauth_token",
            "GPT 槽没有 OAuth 凭证",
        ));
    }
    let (jwt_acct, _, _, _) = decode_openai_jwt_claims(&access);
    let account_id = first_non_empty(&[
        jwt_acct.as_deref(),
        first
            .and_then(|a| a.get("chatgpt_account_id"))
            .and_then(Value::as_str),
        vm.get("codex")
            .and_then(|c| c.get("chatgpt_account_id"))
            .and_then(Value::as_str),
    ]);
    let direct = is_local_egress_proxy(vm.get("proxy"));
    let proxy_url = host_proxy_url_for_vm(&vm);
    Ok(LoadedCodexSlot {
        vm,
        access,
        refresh,
        account_id,
        proxy_url,
        direct,
    })
}

pub struct RefreshOutcome {
    pub access_token: String,
    pub refresh_token: String,
    pub id_token: String,
    pub expires_at: i64,
}

async fn refresh_codex_access_token_at(
    token_url: &str,
    refresh_token: &str,
    proxy_url: Option<&str>,
    user_agent: Option<&str>,
) -> Result<RefreshOutcome, (String, u16)> {
    let rt = refresh_token.trim();
    if rt.is_empty() {
        return Err(("missing_refresh_token".into(), 400));
    }
    let client = CpRoutesState::build_http_client_with_proxy(proxy_url, OPENAI_QUOTA_TIMEOUT)
        .map_err(|_| ("fetch_failed".to_owned(), 502))?;
    let form = [
        ("grant_type", "refresh_token"),
        ("refresh_token", rt),
        ("client_id", CODEX_OAUTH_CLIENT_ID),
        ("scope", CODEX_OAUTH_SCOPE),
    ];
    let resp = client
        .post(token_url)
        .header("accept", "application/json")
        .header("user-agent", user_agent.unwrap_or(CODEX_DEFAULT_USER_AGENT))
        .form(&form)
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                ("timeout".to_owned(), 502)
            } else {
                ("fetch_failed".to_owned(), 502)
            }
        })?;
    let status = resp.status().as_u16();
    let payload: Value = resp.json().await.unwrap_or(Value::Null);
    if status == 401 || status == 403 {
        let blob = format!(
            "{} {}",
            payload.get("error").and_then(Value::as_str).unwrap_or(""),
            payload
                .get("error_description")
                .and_then(Value::as_str)
                .unwrap_or("")
        )
        .to_ascii_lowercase();
        if blob.contains("token_revoked")
            || blob.contains("invalidated oauth token")
            || blob.contains("token has been revoked")
            || blob.contains("oauth_revoked")
        {
            return Err(("oauth_revoked".into(), status));
        }
        return Err(("refresh_rejected".into(), status));
    }
    if status >= 400 {
        return Err(("refresh_failed".into(), status));
    }
    let access = payload
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    if access.is_empty() {
        return Err(("refresh_empty".into(), status));
    }
    let next_refresh = payload
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(rt)
        .to_owned();
    let id_token = payload
        .get("id_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let expires_in = payload
        .get("expires_in")
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite() && *n > 0.0);
    let expires_at = expires_in
        .map(|s| CpRoutesState::now_ms() + (s * 1000.0) as i64)
        .unwrap_or(0);
    Ok(RefreshOutcome {
        access_token: access,
        refresh_token: next_refresh,
        id_token,
        expires_at,
    })
}

/// Refresh a Codex slot's access token after an upstream 401 and return the new tokens.
///
/// ABI 2 shared mode: the host kernel is the single writer of `codex-credentials.json`
/// (`isSharedCodexSingleWriter`, vm-test-chat.mjs:260): `ops/refresh` runs on the kernel and the
/// tokens it committed are read back. There is no local refresh and no fallback to one — a
/// kernel that cannot serve the slot fails the refresh, so the gateway never races the kernel
/// for the refresh token. Per-slot mode refreshes at the token endpoint and persists the result.
pub async fn refresh_codex_slot_tokens(
    cp: &CpRoutesState,
    vm_id: &str,
    vm: &Value,
    rejected_access: &str,
    refresh_token: &str,
    proxy_url: Option<&str>,
    user_agent: Option<&str>,
) -> Result<RefreshOutcome, (String, u16)> {
    if cp.codex_supervisor.mode() == CodexKernelMode::Shared {
        let lock = cp.codex_per_slot_refresher.slot_lock(vm_id);
        let _guard = lock.lock().await;
        let grant = refresh_grant(vm);
        verify_grant(&cp.vm_store, vm_id, &grant)?;
        let routing_cur = cp.routing.current();
        let ack = cp
            .codex_supervisor
            .refresh_shared_account(vm, &routing_cur)
            .await
            .map_err(|e| {
                tracing::warn!(vm_id = %vm_id, error = %e, "codex shared kernel refresh failed");
                shared_refresh_error(&e)
            })?;
        let outcome = shared_refresh_outcome(&cp.project_root, vm_id, ack.expires_at)?;
        verify_grant(&cp.vm_store, vm_id, &grant)?;
        mirror_refreshed_codex_metadata_to(
            &cp.vm_store,
            Some(&cp.vm2_store),
            vm_id,
            &outcome,
            &grant,
        )
        .await?;
        if let Ok(Some(record)) = cp.vm_store.read(vm_id) {
            sync_changed_plan(cp, vm_id, vm, &to_serde(&JsValue::Object(record))).await;
        }
        return Ok(outcome);
    }
    // Share the data plane's per-slot refresh mutex so concurrent panel probes/catalog syncs
    // and inference 401s cannot race on the same rotating refresh grant (#4635 P2-3).
    refresh_codex_slot_tokens_per_slot(
        &cp.project_root,
        &cp.vm_store,
        Some(&cp.vm2_store),
        &cp.codex_per_slot_refresher,
        vm_id,
        vm,
        rejected_access,
        refresh_token,
        proxy_url,
        user_agent,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn refresh_codex_slot_tokens_per_slot(
    project_root: &Path,
    vm_store: &vm2_slot::vm_file::VmStore,
    vm2_store: Option<&vm2_store::Store>,
    refresher: &crate::wiring::CodexPerSlotRefresher,
    vm_id: &str,
    vm: &Value,
    rejected_access: &str,
    refresh_token: &str,
    proxy_url: Option<&str>,
    user_agent: Option<&str>,
) -> Result<RefreshOutcome, (String, u16)> {
    let lock = refresher.slot_lock(vm_id);
    let _guard = lock.lock().await;
    let current =
        load_codex_slot_from(project_root, vm_store, vm_id).map_err(|e| (e.code, e.status))?;
    let requested = refresh_grant(vm);
    let grant = refresh_grant(&current.vm);
    let rotated = current.access != rejected_access || current.refresh != refresh_token;
    if requested != grant && !(rotated && grant.completes(&requested)) {
        return Err(("account_changed".into(), 409));
    }
    let old_acct = vm
        .pointer("/codex/chatgpt_account_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let cur_acct = (!current.account_id.is_empty())
        .then_some(current.account_id.as_str())
        .or_else(|| {
            current
                .vm
                .pointer("/codex/chatgpt_account_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        });
    if let (Some(old), Some(cur)) = (old_acct, cur_acct)
        && old != cur
    {
        return Err(("account_changed".into(), 409));
    }
    let effective_refresh = if rotated {
        let reused = match shared_refresh_outcome(project_root, vm_id, None) {
            Ok(outcome) => Some(outcome),
            Err(_) if !current.access.is_empty() => Some(RefreshOutcome {
                access_token: current.access,
                refresh_token: current.refresh.clone(),
                id_token: String::new(),
                expires_at: 0,
            }),
            Err(_) => None,
        };
        if let Some(outcome) = reused {
            // An ABI 1 writer may have committed the credential file before
            // the VM mirror. Finish the binding under the same slot lock.
            mirror_refreshed_codex_metadata_to(vm_store, vm2_store, vm_id, &outcome, &grant)
                .await?;
            return Ok(outcome);
        }
        current.refresh.as_str()
    } else {
        refresh_token
    };
    let node_proxy = node_credential_proxy(&current.vm).map_err(|code| (code.to_owned(), 503))?;
    let outcome = refresh_codex_access_token_at(
        refresher.token_url(),
        effective_refresh,
        node_proxy.as_deref().or(proxy_url),
        user_agent,
    )
    .await?;
    verify_grant(vm_store, vm_id, &grant)?;
    persist_refreshed_codex_tokens_to(project_root, vm_store, vm2_store, vm_id, &outcome, &grant)
        .await?;
    refresher.record_rotation(vm_id, &outcome.access_token);
    Ok(outcome)
}

/// The tokens the shared kernel committed to `codex-credentials.json` by `ops/refresh` (it
/// writes the slot's `credential_path`; the ack carries no token), with the ack's `expires_at`
/// (the access token's JWT `exp`). A missing access token is `refresh_failed`, never a stale
/// token handed back as fresh.
fn shared_refresh_outcome(
    project_root: &Path,
    vm_id: &str,
    expires_at: Option<u64>,
) -> Result<RefreshOutcome, (String, u16)> {
    let first = read_codex_accounts(project_root, vm_id)
        .into_iter()
        .next()
        .unwrap_or(Value::Null);
    let tok = |k: &str| {
        first
            .get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned()
    };
    let access = tok("access_token");
    if access.is_empty() {
        return Err(("refresh_failed".into(), 502));
    }
    Ok(RefreshOutcome {
        access_token: access,
        refresh_token: tok("refresh_token"),
        id_token: tok("id_token"),
        expires_at: expires_at.map(|v| v as i64).unwrap_or(0),
    })
}

/// The `(code, status)` of a failed shared-kernel refresh: `reauth_required` (401, grant dead)
/// is `oauth_revoked` like the panel refresh (`refresh_via_shared_kernel`) and Node
/// (`reauthRequired || grantDead`); every other kernel error keeps its code (502 when the kernel
/// gave no status).
fn shared_refresh_error(e: &crate::codex_supervisor::CodexKernelOpError) -> (String, u16) {
    if e.code == "reauth_required" {
        return ("oauth_revoked".into(), 502);
    }
    (e.code.clone(), if e.status == 0 { 502 } else { e.status })
}

fn verify_grant(
    store: &vm2_slot::vm_file::VmStore,
    id: &str,
    grant: &scheduler_proto::CodexGrant,
) -> Result<(), (String, u16)> {
    let vm = store
        .read(id)
        .map_err(|_| ("vm_read_failed".into(), 500))?
        .ok_or_else(|| ("vm_not_found".into(), 404))?;
    if record_grant(&vm) != *grant {
        return Err(("account_changed".into(), 409));
    }
    Ok(())
}

pub(super) async fn bind_refresh_identity(
    store: Option<&vm2_store::Store>,
    id: &str,
    requested: &scheduler_proto::CodexGrant,
    account: Option<&str>,
) -> Result<scheduler_proto::CodexGrant, (String, u16)> {
    let Some(key) = vm2_schedcfg::codex::chatgpt_id_key(account) else {
        return Ok(requested.clone());
    };
    if let Some(known) = scheduler_proto::codex_quota::quota_account(&requested.account_key)
        && known != key
    {
        return Err(("account_changed".into(), 409));
    }
    let resolved = scheduler_proto::CodexGrant {
        account_key: key.into(),
        version: requested.version,
    };
    if let Some(store) = store
        && resolved.version.is_some()
        && !store
            .codex_slot_runtime()
            .bind_refresh_account(id, &resolved)
            .await
            .map_err(|_| ("quota_store_failed".into(), 503))?
    {
        return Err(("account_changed".into(), 409));
    }
    Ok(resolved)
}

fn consistent_account(
    access: Option<String>,
    id: Option<String>,
) -> Result<Option<String>, (String, u16)> {
    if let (Some(a), Some(b)) = (&access, &id)
        && a.trim() != b.trim()
    {
        return Err(("account_changed".into(), 409));
    }
    Ok(access.or(id))
}

pub(crate) async fn persist_refreshed_codex_tokens_to(
    project_root: &Path,
    vm_store: &vm2_slot::vm_file::VmStore,
    vm2_store: Option<&vm2_store::Store>,
    vm_id: &str,
    outcome: &RefreshOutcome,
    grant: &scheduler_proto::CodexGrant,
) -> Result<(), (String, u16)> {
    let mut accounts = read_codex_accounts(project_root, vm_id);
    let (jwt_acct, jwt_email, jwt_plan, jwt_until) =
        decode_openai_jwt_claims(&outcome.access_token);
    let (id_acct, id_email, id_plan, id_until) = if outcome.id_token.is_empty() {
        (None, None, None, None)
    } else {
        decode_openai_jwt_claims(&outcome.id_token)
    };
    let account_id = consistent_account(jwt_acct, id_acct)?;
    bind_refresh_identity(None, vm_id, grant, account_id.as_deref()).await?;
    let email = jwt_email.or(id_email);
    let plan_type = jwt_plan.or(id_plan);
    let active_until = jwt_until.or(id_until);

    let mut first = accounts
        .first()
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    first.insert("access_token".into(), json!(outcome.access_token));
    first.insert("refresh_token".into(), json!(outcome.refresh_token));
    if !outcome.id_token.is_empty() {
        first.insert("id_token".into(), json!(outcome.id_token));
    }
    if outcome.expires_at > 0 {
        first.insert("expires_at".into(), json!(outcome.expires_at));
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
    if accounts.is_empty() {
        accounts.push(Value::Object(first));
    } else {
        accounts[0] = Value::Object(first);
    }
    if let Err(e) = write_codex_accounts(project_root, vm_id, &accounts) {
        tracing::error!(vm_id = %vm_id, error = %e, "persisting refreshed codex tokens failed");
        return Err(("credential_write_failed".into(), 500));
    }
    mirror_refreshed_codex_metadata_to(vm_store, vm2_store, vm_id, outcome, grant).await
}

#[cfg(test)]
pub(crate) async fn mirror_identity_for_test(
    store: &vm2_slot::vm_file::VmStore,
    vm: &Value,
    account: &str,
) -> Value {
    use base64::Engine as _;
    let claims = json!({"https://api.openai.com/auth":{"chatgpt_account_id":account}});
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
    let outcome = RefreshOutcome {
        access_token: format!("fake.{encoded}.fake"),
        refresh_token: String::new(),
        id_token: String::new(),
        expires_at: 0,
    };
    let id = vm["id"].as_str().unwrap();
    mirror_refreshed_codex_metadata_to(store, None, id, &outcome, &refresh_grant(vm))
        .await
        .unwrap();
    to_serde(&JsValue::Object(store.read(id).unwrap().unwrap()))
}

/// The reader prefers nonempty extra over usage. Copy the existing reading before
/// stamping its owner so that an owner-only extra cannot hide usage-only windows.
pub(super) fn bind_disk_quota(
    rec: &JsObject,
    codex: &mut JsObject,
    owner: &scheduler_proto::CodexGrant,
) {
    use vm2_schedcfg::codex_quota_record::ACCOUNT_KEY;
    let source = [
        codex.get("extra"),
        codex.get("usage"),
        rec.get("codex_extra"),
        rec.get("codex_usage"),
    ]
    .into_iter()
    .flatten()
    .find_map(|v| match v {
        JsValue::Object(obj) if !obj.is_empty() => Some(obj.clone()),
        _ => None,
    });
    let mut extra = source.unwrap_or_default();
    if extra.get(ACCOUNT_KEY).is_none() {
        extra.set(ACCOUNT_KEY, JsValue::String(owner.account_key.to_string()));
        codex.set("extra", JsValue::Object(extra));
    }
}

/// `vm.codex` mirror of a refreshed credential (expiry, email, account, plan) — the credential
/// file stays the source of truth; the record is what the panel reads.
async fn mirror_refreshed_codex_metadata_to(
    vm_store: &vm2_slot::vm_file::VmStore,
    vm2_store: Option<&vm2_store::Store>,
    vm_id: &str,
    outcome: &RefreshOutcome,
    grant: &scheduler_proto::CodexGrant,
) -> Result<(), (String, u16)> {
    let (jwt_acct, jwt_email, jwt_plan, jwt_until) =
        decode_openai_jwt_claims(&outcome.access_token);
    let (id_acct, id_email, id_plan, id_until) = if outcome.id_token.is_empty() {
        (None, None, None, None)
    } else {
        decode_openai_jwt_claims(&outcome.id_token)
    };
    let account_id = consistent_account(jwt_acct, id_acct)?;
    let resolved = bind_refresh_identity(vm2_store, vm_id, grant, account_id.as_deref()).await?;
    let email = jwt_email.or(id_email);
    let plan_type = jwt_plan.or(id_plan);
    let active_until = jwt_until.or(id_until);
    let now_iso = CpRoutesState::now_iso();
    let mut matched = false;
    vm_store.patch(vm_id, |rec| {
        if (vm2_store.is_some() || !grant.is_empty()) && record_grant(rec) != *grant {
            return Patch::Skip;
        }
        matched = true;
        let mut codex = match rec.get("codex") {
            Some(JsValue::Object(o)) => o.clone(),
            _ => JsObject::new(),
        };
        if outcome.expires_at > 0 {
            codex.set("expires_at", JsValue::Number(outcome.expires_at as f64));
        }
        if let Some(ref a) = account_id {
            if resolved.completes(grant) {
                bind_disk_quota(rec, &mut codex, &resolved);
            } else if !matches!(codex.get("chatgpt_account_id"), Some(JsValue::String(old)) if old.trim() == a.trim()) {
                for key in [
                    "extra", "usage", "credits", "reset_credits", "window_history",
                    "email", "plan_type", "chatgpt_plan_type", "chatgpt_subscription_active_until",
                ] {
                    codex.remove(key);
                }
                // The summary falls back to the top-level email: it is the old account's too.
                for key in [
                    "codex_extra", "codex_usage", "codex_credits", "reset_credits",
                    "temp_unschedulable_until", "temp_unschedulable_reason", "email",
                    "plan_type", "chatgpt_plan_type",
                ] {
                    rec.remove(key);
                }
            }
            codex.set("chatgpt_account_id", JsValue::String(a.clone()));
        }
        if let Some(ref e) = email {
            codex.set("email", JsValue::String(e.clone()));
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
        rec.remove("refresh_error_at");
        rec.set("codex", JsValue::Object(codex));
        rec.set("updated_at", JsValue::String(now_iso.clone()));
        Patch::Mutated
    }).map_err(|_|("vm_patch_failed".into(),500))?.ok_or_else(||("vm_not_found".into(),404))?;
    if !matched {
        return Err(("account_changed".into(), 409));
    }
    if let Some(store) = vm2_store {
        match store
            .codex_slot_runtime()
            .clear_refresh_error(vm_id, &now_iso, &resolved)
            .await
        {
            Ok(c) => {
                let _ = c.publish(store.cache().as_ref());
            }
            Err(e) => {
                tracing::warn!(vm_id,error=%e,"codex_slot_runtime.clear_refresh_error failed after metadata mirror")
            }
        }
    }
    Ok(())
}

fn build_quota_headers(
    access: &str,
    account_id: &str,
    user_agent: Option<&str>,
    is_json_post: bool,
) -> reqwest::header::HeaderMap {
    use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
    let mut h = HeaderMap::new();
    let pairs: Vec<(&str, String)> = vec![
        ("authorization", format!("Bearer {}", access.trim())),
        ("accept", "application/json".into()),
        ("openai-beta", CODEX_BETA.into()),
        ("oai-language", "zh-CN".into()),
        ("originator", CODEX_OAUTH_ORIGINATOR.into()),
        ("sec-fetch-site", "none".into()),
        ("sec-fetch-mode", "no-cors".into()),
        ("sec-fetch-dest", "empty".into()),
        ("priority", "u=4, i".into()),
    ];
    for (k, v) in pairs {
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(&v),
        ) {
            h.insert(name, val);
        }
    }
    if !account_id.is_empty() {
        if let Ok(val) = HeaderValue::from_str(account_id) {
            h.insert(HeaderName::from_static("chatgpt-account-id"), val);
        }
    }
    if let Some(ua) = user_agent.filter(|s| !s.trim().is_empty()) {
        if let Ok(val) = HeaderValue::from_str(ua) {
            h.insert(HeaderName::from_static("user-agent"), val);
        }
    }
    if is_json_post {
        h.insert(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("application/json"),
        );
    }
    h
}

fn num_val(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::Number(n) => n.as_f64().filter(|x| x.is_finite()),
        Value::String(s) => s.trim().parse::<f64>().ok().filter(|x| x.is_finite()),
        _ => None,
    }
}

type QuotaWindowTuple = (Option<f64>, Option<i64>, Option<i64>, Option<String>);

fn pick_window(w: Option<&Value>, now_ms: i64) -> Option<QuotaWindowTuple> {
    let obj = w?.as_object()?;
    let used = num_val(obj.get("used_percent").or_else(|| obj.get("usedPercent")));
    let after = num_val(
        obj.get("reset_after_seconds")
            .or_else(|| obj.get("resetAfterSeconds")),
    )
    .map(|n| n.trunc() as i64);
    let win_mins = num_val(
        obj.get("limit_window_seconds")
            .or_else(|| obj.get("limitWindowSeconds")),
    )
    .map(|s| (s / 60.0).round().max(0.0) as i64);
    let reset_at = num_val(obj.get("reset_at").or_else(|| obj.get("resetAt")))
        .filter(|n| *n > 0.0)
        .map(|n| {
            let ms = if n < 1e12 {
                (n * 1000.0) as i64
            } else {
                n as i64
            };
            vm2_store::jscompat_local::iso_from_ms(ms)
        })
        .or_else(|| after.map(|s| vm2_store::jscompat_local::iso_from_ms(now_ms + s * 1000)));
    Some((used, after, win_mins, reset_at))
}

pub(crate) fn build_extra_and_usage(
    rate_limit: &Value,
    now_ms: i64,
) -> (Map<String, Value>, Value) {
    let primary = pick_window(
        rate_limit
            .get("primary_window")
            .or_else(|| rate_limit.get("primaryWindow")),
        now_ms,
    );
    let secondary = pick_window(
        rate_limit
            .get("secondary_window")
            .or_else(|| rate_limit.get("secondaryWindow")),
        now_ms,
    );
    let mut extra = Map::new();
    let updated_iso = vm2_store::jscompat_local::iso_from_ms(now_ms);
    extra.insert("codex_usage_updated_at".into(), json!(updated_iso));

    // Resolve roles only once. A custom duration (e.g. 24h) must not be
    // persisted as a weekly snapshot or reappear under the other role.
    for (role, raw) in [("primary", primary), ("secondary", secondary)] {
        let (used, after, minutes, reset) = raw.unwrap_or_default();
        extra.insert(format!("codex_{role}_used_percent"), json!(used));
        extra.insert(format!("codex_{role}_reset_after_seconds"), json!(after));
        extra.insert(format!("codex_{role}_window_minutes"), json!(minutes));
        extra.insert(format!("codex_{role}_reset_at"), json!(reset));
    }
    let mut usage = vm2_schedcfg::codex::build_codex_usage_view(
        Some(&Value::Object(extra.clone())),
        now_ms as f64,
    );
    let limits = &usage["limits"];
    for key in ["5h", "7d"] {
        for (suffix, field) in [
            ("used_percent", format!("used_{key}_percent")),
            ("reset_after_seconds", format!("reset_{key}_seconds")),
            ("window_minutes", format!("window_{key}_minutes")),
            ("reset_at", format!("reset_{key}_at")),
        ] {
            extra.insert(format!("codex_{key}_{suffix}"), limits[field].clone());
        }
    }
    let limits = limits.as_object().cloned().unwrap_or_default();
    if let Some(quota) = usage["quota"].as_object_mut() {
        quota.extend(limits);
        quota.insert("updated_at".into(), json!(updated_iso));
    }
    usage["updated_at"] = json!(updated_iso);
    (extra, usage)
}

/// Check the original WHAM roles before normalization folds malformed or missing fields
/// into nulls. A weekly secondary alone can be a partial dual-window answer.
fn weekly_only_probe(payload: &Value, rate: &Value, extra: &Map<String, Value>, at: i64) -> bool {
    let primary = match (rate.get("primary_window"), rate.get("primaryWindow")) {
        (Some(w), None) | (None, Some(w)) => w,
        _ => return false,
    };
    let seconds = num_val(
        primary
            .get("limit_window_seconds")
            .or_else(|| primary.get("limitWindowSeconds")),
    );
    let reset = vm2_schedcfg::codex::codex_sample_time_ms(extra.get("codex_primary_reset_at"));
    if seconds != Some(604_800.0)
        || !num_val(extra.get("codex_primary_used_percent"))
            .is_some_and(|p| (0.0..=100.0).contains(&p))
        || reset.is_none_or(|ms| ms <= at)
        || !payload["error"].is_null()
        || (payload.get("rate_limit").is_some() && payload.get("rateLimit").is_some())
    {
        return false;
    }
    match (rate.get("secondary_window"), rate.get("secondaryWindow")) {
        (Some(Value::Null), None) | (None, Some(Value::Null)) => true,
        // Some responses omit the optional role. Require the plan and both status flags
        // from this answer as corroboration, never the slot's cached plan.
        (None, None) => {
            let plan = payload
                .get("plan_type")
                .or_else(|| payload.get("planType"))
                .and_then(Value::as_str);
            matches!(plan, Some("pro" | "prolite" | "promax"))
                && rate["allowed"].is_boolean()
                && rate
                    .get("limit_reached")
                    .or_else(|| rate.get("limitReached"))
                    .is_some_and(Value::is_boolean)
        }
        _ => false,
    }
}

pub(crate) fn probe_reading(payload: &Value, status: u16, at: i64) -> (Map<String, Value>, Value) {
    let rate = payload
        .get("rate_limit")
        .or_else(|| payload.get("rateLimit"))
        .unwrap_or(&Value::Null);
    let (mut extra, usage) = build_extra_and_usage(rate, at);
    if status == 200 && weekly_only_probe(payload, rate, &extra, at) {
        for (_, key) in CLEARED_5H {
            extra.insert(key.into(), json!(at));
        }
    }
    (extra, usage)
}

fn parse_reset_credits(usage_payload: &Value, detail_payload: Option<&Value>) -> Value {
    let extract_rows = |arr: &Vec<Value>| -> Vec<Value> {
        arr.iter()
            .filter_map(|row| {
                let obj = row.as_object()?;
                let rtype = obj
                    .get("reset_type")
                    .or_else(|| obj.get("resetType"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if !rtype.is_empty() && !rtype.eq_ignore_ascii_case("codex_rate_limits") {
                    return None;
                }
                let st = obj
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if !st.is_empty() && !st.eq_ignore_ascii_case("available") {
                    return None;
                }
                let exp = obj
                    .get("expires_at")
                    .or_else(|| obj.get("expiresAt"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())?;
                Some(json!({ "expires_at": exp }))
            })
            .collect()
    };

    let usage_rc = usage_payload
        .get("rate_limit_reset_credits")
        .or_else(|| usage_payload.get("rateLimitResetCredits"));
    let mut available_count: i64 = usage_rc
        .and_then(|u| num_val(u.get("available_count").or_else(|| u.get("availableCount"))))
        .map(|n| n.trunc() as i64)
        .unwrap_or(0);
    let mut credits: Vec<Value> = usage_rc
        .and_then(|u| u.get("credits"))
        .and_then(Value::as_array)
        .map(extract_rows)
        .unwrap_or_default();

    if let Some(detail) = detail_payload {
        if let Some(arr) = detail.as_array() {
            credits = extract_rows(arr);
            available_count = credits.len() as i64;
        } else if let Some(obj) = detail.as_object() {
            let list_val = obj
                .get("credits")
                .or_else(|| obj.get("rate_limit_reset_credits"))
                .or_else(|| obj.get("items"))
                .or_else(|| obj.get("data"));
            let list_present = list_val.is_some();
            if let Some(arr) = list_val.and_then(Value::as_array) {
                credits = extract_rows(arr);
            }
            if let Some(cnt) = num_val(
                obj.get("available_count")
                    .or_else(|| obj.get("availableCount")),
            ) {
                available_count = cnt.trunc() as i64;
            } else if list_present {
                available_count = credits.len() as i64;
            }
        }
    }

    json!({
        "available_count": available_count.max(0),
        "credits": credits,
        "fetched_at": CpRoutesState::now_iso(),
    })
}

fn normalize_codex_credits(raw: Option<&Value>, now_ms: i64) -> Option<Value> {
    let obj = raw?.as_object()?;
    let parse_flag = |v: Option<&Value>| -> Option<bool> {
        match v? {
            Value::Bool(b) => Some(*b),
            Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                "true" | "1" => Some(true),
                "false" | "0" => Some(false),
                _ => None,
            },
            Value::Number(n) => Some(n.as_f64().unwrap_or(0.0) != 0.0),
            _ => None,
        }
    };
    let has_credits = parse_flag(obj.get("has_credits").or_else(|| obj.get("hasCredits")))?;
    let unlimited = parse_flag(obj.get("unlimited"))?;
    let balance = match obj.get("balance") {
        Some(Value::String(s)) => {
            let t = s.trim();
            (!t.is_empty()).then(|| Value::String(t.to_owned()))
        }
        Some(Value::Number(n)) => n
            .as_f64()
            .filter(|x| x.is_finite())
            .map(|x| Value::String(x.to_string())),
        _ => None,
    };
    Some(json!({
        "has_credits": has_credits,
        "unlimited": unlimited,
        "balance": balance,
        "fetched_at": vm2_store::jscompat_local::iso_from_ms(now_ms),
    }))
}

/// What one `openai-quota/refresh` reading writes into the slot's vm.json `codex` block.
struct QuotaRecordPatch<'a> {
    grant: &'a scheduler_proto::CodexGrant,
    extra: &'a Map<String, Value>,
    usage: &'a Value,
    reset_credits: &'a Value,
    credits: Option<&'a Value>,
    plan_type: Option<&'a str>,
    email: Option<&'a str>,
    sampled_at_ms: i64,
    /// Read only after the locked record is available, including on a contended patch.
    wall_now_ms: &'a dyn Fn() -> i64,
}

/// Write a probe reading into vm.json under the one merge rule
/// ([`vm2_schedcfg::codex_quota_record::merge_codex_reading`], #4649 review round 4): 5h, 7d and
/// credits each land only when sampled after the value on disk (an answer without one of
/// them keeps it), a value of another ChatGPT account is dropped first, and the sample time is
/// clamped to the store's wall clock (the one stamping `updated_at`). Returns the record as it is
/// on disk afterwards and whether any field of this reading was written.
fn patch_vm_quota_record(
    vm_store: &vm2_slot::vm_file::VmStore,
    vm_id: &str,
    p: &QuotaRecordPatch<'_>,
) -> Option<(Value, bool)> {
    let mut written = false;
    let patched = vm_store
        .patch(vm_id, |rec| {
            let wall_now_ms = (p.wall_now_ms)();
            let now_iso = vm2_store::jscompat_local::iso_from_ms(wall_now_ms);
            let mut codex = match rec.get("codex") {
                Some(JsValue::Object(o)) => o.clone(),
                _ => JsObject::new(),
            };
            let codex_val = to_serde(&JsValue::Object(codex.clone()));
            if record_grant(rec) != *p.grant {
                return Patch::Skip;
            }
            let account = vm2_schedcfg::codex::codex_chatgpt_account_session_key(
                &json!({ "codex": codex_val }),
            );
            let merged = vm2_schedcfg::codex_quota_record::merge_codex_reading(
                vm2_schedcfg::codex_quota_record::stored_windows(&codex_val),
                codex_val.get("credits"),
                p.extra,
                p.credits,
                account.as_deref(),
                u64::try_from(wall_now_ms).unwrap_or(0),
                scheduler_proto::codex_quota::SampleOrder::Timestamp,
            );
            written = merged.applied.contains(&true);
            if !written {
                if !merged.future_clock_changed {
                    return Patch::Skip;
                }
                // A higher producer stamp can tie the held field after clamping. Record only
                // its ordering information, without refreshing usage or clearing an error.
                let mut extra = codex_val
                    .get("extra")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                vm2_schedcfg::codex_quota_record::copy_future_clocks(&mut extra, &merged.extra);
                codex.set("extra", from_serde(&Value::Object(extra)));
                rec.set("codex", JsValue::Object(codex));
                return Patch::Mutated;
            }
            let merged_extra = Value::Object(merged.extra);
            let usage = merged_usage_view(&merged_extra, p.usage, p.sampled_at_ms);
            codex.set("extra", from_serde(&merged_extra));
            codex.set("usage", from_serde(&usage));
            match &merged.credits {
                Some(c) => codex.set("credits", from_serde(c)),
                None => {
                    codex.remove("credits");
                }
            }
            if let Some(v) = p.plan_type.map(str::trim).filter(|s| !s.is_empty()) {
                codex.set("plan_type", JsValue::String(v.to_owned()));
            }
            if let Some(v) = p.email.map(str::trim).filter(|s| !s.is_empty()) {
                codex.set("email", JsValue::String(v.to_owned()));
            }
            codex.set("reset_credits", from_serde(p.reset_credits));
            let error_at = codex
                .get("refresh_error_at")
                .or_else(|| rec.get("refresh_error_at"))
                .and_then(JsValue::as_str)
                .and_then(vm2_store::jscompat_local::parse_date_ms);
            if error_at.is_none_or(|at| at < p.sampled_at_ms.min(wall_now_ms)) {
                codex.remove("refresh_error");
                codex.remove("refresh_error_at");
                rec.remove("refresh_error");
                rec.remove("refresh_error_at");
            }
            rec.set("codex", JsValue::Object(codex));
            rec.set("updated_at", JsValue::String(now_iso.clone()));
            Patch::Mutated
        })
        .ok()
        .flatten()?;
    Some((to_serde(&JsValue::Object(patched)), written))
}

/// [`patch_vm_quota_record`] with only the window reading, for the ordering tests.
#[cfg(test)]
pub(crate) fn patch_vm_quota_record_for_test(
    vm_store: &vm2_slot::vm_file::VmStore,
    extra: &Map<String, Value>,
    usage: &Value,
    sampled_at_ms: i64,
) -> Option<bool> {
    patch_vm_quota_record(
        vm_store,
        "vm-test",
        &QuotaRecordPatch {
            grant: &record_grant(&vm_store.read("vm-test").unwrap()?),
            extra,
            usage,
            reset_credits: &Value::Null,
            credits: None,
            plan_type: None,
            email: None,
            sampled_at_ms,
            wall_now_ms: &|| vm_store.now_ms(),
        },
    )
    .map(|(_, written)| written)
}

/// The usage view of a merged extra, keeping the probe's own `quota.updated_at` / `updated_at`
/// stamps (the answer's view, `build_extra_and_usage`) when the merge kept every key it wrote.
fn merged_usage_view(merged_extra: &Value, answer_usage: &Value, sampled_at_ms: i64) -> Value {
    let mut usage =
        vm2_schedcfg::codex::build_codex_usage_view(Some(merged_extra), sampled_at_ms as f64);
    let updated_iso = vm2_store::jscompat_local::iso_from_ms(sampled_at_ms);
    let limits = usage["limits"].as_object().cloned().unwrap_or_default();
    if let Some(quota) = usage["quota"].as_object_mut() {
        quota.extend(limits);
        quota.insert("updated_at".into(), json!(updated_iso));
    }
    usage["updated_at"] = answer_usage
        .get("updated_at")
        .cloned()
        .unwrap_or_else(|| json!(updated_iso));
    usage
}

/// The whole post-fetch persistence of one wham answer minus PG and the scheduler push, for the
/// ordering tests: the real parser (`build_extra_and_usage`, `normalize_codex_credits`), the
/// vm.json patch and the runtime row the probe upserts. Returns the record on disk afterwards,
/// the row and the usage view the probe pushes.
#[cfg(test)]
pub(crate) fn persist_probe_answer_for_test(
    vm_store: &vm2_slot::vm_file::VmStore,
    vm_id: &str,
    usage_payload: &Value,
    sampled_at_ms: i64,
    wall_now_ms: i64,
    existing_row: Option<&CodexSlotRuntimeRecord>,
) -> (Option<Value>, CodexSlotRuntimeRecord, Value) {
    let (extra, usage) = probe_reading(usage_payload, 200, sampled_at_ms);
    let credits = normalize_codex_credits(usage_payload.get("credits"), sampled_at_ms);
    let reset_credits = json!({ "available_count": 0, "credits": [] });
    let patched = patch_vm_quota_record(
        vm_store,
        vm_id,
        &QuotaRecordPatch {
            grant: &record_grant(&vm_store.read(vm_id).unwrap().unwrap()),
            extra: &extra,
            usage: &usage,
            reset_credits: &reset_credits,
            credits: credits.as_ref(),
            plan_type: None,
            email: None,
            sampled_at_ms,
            wall_now_ms: &|| wall_now_ms,
        },
    );
    let vm_after = patched.map(|(vm, _)| vm);
    let rec = probe_runtime_record(
        vm_id,
        vm_after.as_ref(),
        existing_row.cloned(),
        &extra,
        &usage,
        &reset_credits,
        credits.as_ref(),
        None,
        None,
        sampled_at_ms,
        wall_now_ms,
    );
    (vm_after, rec, usage)
}

/// Called under the runtime row lock. Passive events carry only an account hash, so a new
/// account's raw ID stays empty until a probe supplies it. Salvage explicitly marked quota
/// from older mixed rows without transferring the previous owner's limits or errors.
pub(crate) fn prepare_codex_runtime_row(row: &mut CodexSlotRuntimeRecord, owner: Option<&str>) {
    use vm2_schedcfg::codex_quota_record::{
        ACCOUNT_KEY, REFRESH_ERROR_ACCOUNT_KEY, identify_runtime_extra, is_window_key,
        runtime_metadata_matches,
    };
    if !row.extra.is_object() {
        row.extra = json!({});
    }
    let id = row.chatgpt_account_id.as_deref();
    row.extra = vm2_schedcfg::codex::materialize_runtime_windows(
        row.extra.take(),
        [row.used_5h_pct, row.used_7d_pct],
        [row.reset_5h_at.as_deref(), row.reset_7d_at.as_deref()],
        row.usage_updated_at.as_deref(),
        &row.updated_at,
    );
    identify_runtime_extra(&mut row.extra, id);
    if owner.is_none() || runtime_metadata_matches(owner, Some(&row.extra), id) {
        return;
    }
    let mut clean = CodexSlotRuntimeRecord {
        vm_id: std::mem::take(&mut row.vm_id),
        updated_at: std::mem::take(&mut row.updated_at),
        extra: json!({}),
        ..Default::default()
    };
    // An error recorded for this very account stays with it.
    let own_error = row.extra[REFRESH_ERROR_ACCOUNT_KEY].as_str() == owner;
    if own_error {
        clean.refresh_error = row.refresh_error.take();
        clean.refresh_error_at = row.refresh_error_at.take();
    }
    if row.extra[ACCOUNT_KEY].as_str() == owner {
        if let Some(extra) = row.extra.as_object_mut() {
            extra.retain(|key, _| is_window_key(key));
        }
        clean.extra = row.extra.take();
        clean.credits = row.credits.take();
        clean.used_5h_pct = row.used_5h_pct;
        clean.used_7d_pct = row.used_7d_pct;
        clean.reset_5h_at = row.reset_5h_at.take();
        clean.reset_7d_at = row.reset_7d_at.take();
    }
    if own_error {
        clean.extra[REFRESH_ERROR_ACCOUNT_KEY] = json!(owner);
    }
    *row = clean;
}

/// The `codex_slot_runtime` row one probe answer upserts: the answer merged onto the row read
/// just before (`existing`) under the one rule, keyed by the slot's ChatGPT account.
#[allow(clippy::too_many_arguments)]
fn probe_runtime_record(
    vm_id: &str,
    vm_after: Option<&Value>,
    mut existing: Option<CodexSlotRuntimeRecord>,
    extra: &Map<String, Value>,
    usage: &Value,
    reset_credits: &Value,
    credits: Option<&Value>,
    plan_type: Option<&str>,
    email: Option<&str>,
    now_ms: i64,
    wall_now_ms: i64,
) -> CodexSlotRuntimeRecord {
    let now_iso = vm2_store::jscompat_local::iso_from_ms(now_ms.min(wall_now_ms));
    let account = vm_after.and_then(vm2_schedcfg::codex::codex_chatgpt_account_session_key);
    if let Some(row) = &mut existing {
        prepare_codex_runtime_row(row, account.as_deref());
    }
    let merged = vm2_schedcfg::codex_quota_record::merge_codex_reading(
        existing.as_ref().map(|r| &r.extra),
        existing.as_ref().and_then(|r| r.credits.as_ref()),
        extra,
        credits,
        account.as_deref(),
        u64::try_from(wall_now_ms).unwrap_or(0),
        scheduler_proto::codex_quota::SampleOrder::Timestamp,
    );
    if !merged.applied.contains(&true)
        && let Some(mut row) = existing
    {
        if merged.future_clock_changed
            && let Some(extra) = row.extra.as_object_mut()
        {
            vm2_schedcfg::codex_quota_record::copy_future_clocks(extra, &merged.extra);
        }
        return row;
    }
    let existing = existing.as_ref();
    let extra_val = Value::Object(merged.extra);
    let merged_usage = merged_usage_view(&extra_val, usage, now_ms);
    let usage = &merged_usage;
    let codex_ref = vm_after.and_then(|v| v.get("codex"));
    let quota = usage.get("quota");
    // Quota sample ordering is independent of the modification watermark, 429 park
    // and refresh status. A late answer can contribute credits without clearing any of them.
    let updated_at = existing
        .map_or(now_iso.as_str(), |r| r.updated_at.as_str().max(&now_iso))
        .to_owned();
    let same_account = existing.filter(|row| {
        row.extra
            .get(vm2_schedcfg::codex_quota_record::ACCOUNT_KEY)
            .and_then(Value::as_str)
            == account.as_deref()
    });
    // After a switch the first quota and the already recorded error can have different owners.
    let keep_error = existing.filter(|row| {
        vm2_schedcfg::codex_quota_record::refresh_error_owned(
            account.as_deref(),
            Some(&row.extra),
            same_account.is_some(),
        ) && row.refresh_error_at.as_deref().unwrap_or(&row.updated_at) >= now_iso.as_str()
    });
    let usage_updated_at = same_account
        .and_then(|r| r.usage_updated_at.clone())
        .max(Some(now_iso));
    let used_5h_pct = quota
        .and_then(|q| q.get("used_5h_percent"))
        .and_then(Value::as_f64);
    let used_7d_pct = quota
        .and_then(|q| q.get("used_7d_percent"))
        .and_then(Value::as_f64);
    let reset_5h_at = quota
        .and_then(|q| q.get("reset_5h_at"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let reset_7d_at = quota
        .and_then(|q| q.get("reset_7d_at"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let window_history = vm2_sched_helpers::dataplane::window::roll_codex_window_history(
        same_account.and_then(|r| r.window_history.as_ref()),
        used_5h_pct,
        reset_5h_at.as_deref(),
        used_7d_pct,
        reset_7d_at.as_deref(),
        now_ms.min(wall_now_ms) as f64,
    );
    CodexSlotRuntimeRecord {
        vm_id: vm_id.to_owned(),
        chatgpt_account_id: codex_ref
            .and_then(|c| c.get("chatgpt_account_id"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        email: email.map(str::to_owned).or_else(|| {
            codex_ref
                .and_then(|c| c.get("email"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        }),
        plan_type: plan_type.map(str::to_owned).or_else(|| {
            codex_ref
                .and_then(|c| c.get("plan_type"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        }),
        chatgpt_plan_type: codex_ref
            .and_then(|c| c.get("chatgpt_plan_type"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        subscription_active_until: codex_ref
            .and_then(|c| c.get("chatgpt_subscription_active_until"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        extra: extra_val,
        credits: merged.credits,
        reset_credits: Some(reset_credits.clone()),
        window_history,
        used_5h_pct,
        used_7d_pct,
        reset_5h_at,
        reset_7d_at,
        limited_until_ms: same_account.and_then(|r| r.limited_until_ms),
        temp_unschedulable_until_ms: same_account.and_then(|r| r.temp_unschedulable_until_ms),
        temp_unschedulable_reason: same_account.and_then(|r| r.temp_unschedulable_reason.clone()),
        refresh_error: keep_error.and_then(|r| r.refresh_error.clone()),
        refresh_error_at: keep_error.and_then(|r| r.refresh_error_at.clone()),
        usage_updated_at,
        updated_at,
    }
}

async fn sync_changed_plan(cp: &CpRoutesState, id: &str, before: &Value, after: &Value) {
    use vm2_core::routing::capacity::openai_key;
    if openai_key(before) != openai_key(after)
        && cp.codex_supervisor.mode() == CodexKernelMode::Shared
    {
        let result = cp
            .codex_supervisor
            .reload_account_warm(&cp.routing.current(), id)
            .await;
        if result["status"] != "applied" {
            tracing::warn!(vm_id = id, status = ?result["status"], "Codex account limits not confirmed after plan change");
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn persist_quota_snapshot_and_runtime(
    cp: &CpRoutesState,
    vm_id: &str,
    slot: &LoadedCodexSlot,
    extra: &Map<String, Value>,
    usage: &Value,
    reset_credits: &Value,
    credits: Option<&Value>,
    plan_type: Option<&str>,
    email: Option<&str>,
    now_ms: i64,
) -> Result<(), QuotaFail> {
    let lock = cp.codex_per_slot_refresher.slot_lock(vm_id);
    let _guard = lock.lock().await;
    let grant = refresh_grant(&slot.vm);
    let stale = || QuotaFail::new(409, "account_changed", "授权已变更，请重新探测");
    verify_grant(&cp.vm_store, vm_id, &grant)
        .map_err(|(code, status)| QuotaFail::new(status, code, "无法确认探测授权"))?;
    let resolved =
        bind_refresh_identity(Some(&cp.vm2_store), vm_id, &grant, Some(&slot.account_id))
            .await
            .map_err(|(code, status)| QuotaFail::new(status, code, "无法绑定探测授权"))?;
    if resolved != grant
        && !patch_refresh_for_owner(&cp.vm_store, vm_id, &grant, |rec| {
            if let Some(JsValue::Object(mut codex)) = rec.get("codex").cloned() {
                if resolved.completes(&grant) {
                    bind_disk_quota(rec, &mut codex, &resolved);
                }
                codex.set(
                    "chatgpt_account_id",
                    JsValue::String(slot.account_id.clone()),
                );
                rec.set("codex", JsValue::Object(codex));
            }
        })
    {
        return Err(stale());
    }
    let grant = resolved;
    let (patched, written) = patch_vm_quota_record(
        &cp.vm_store,
        vm_id,
        &QuotaRecordPatch {
            grant: &grant,
            extra,
            usage,
            reset_credits,
            credits,
            plan_type,
            email,
            sampled_at_ms: now_ms,
            wall_now_ms: &|| cp.vm_store.now_ms(),
        },
    )
    .ok_or_else(|| QuotaFail::new(500, "vm_patch_failed", "保存额度失败"))?;
    if refresh_grant(&patched) != grant {
        return Err(stale());
    }
    if written {
        sync_changed_plan(cp, vm_id, &slot.vm, &patched).await;
    }
    if !written {
        tracing::info!(
            vm_id,
            sampled_at_ms = now_ms,
            "codex quota reading older than the one on disk; vm.json kept"
        );
    }

    // The row lands under the same rule, read and written under its row lock so a concurrent
    // write-behind of a passive frame is neither lost nor overwritten.
    let mut rolled_window = false;
    let merged = cp
        .vm2_store
        .codex_slot_runtime()
        .merge_with(vm_id, &grant, |existing| {
            let before_hist = existing.as_ref().and_then(|r| r.window_history.clone());
            let next = probe_runtime_record(
                vm_id,
                Some(&patched),
                existing,
                extra,
                usage,
                reset_credits,
                credits,
                plan_type,
                email,
                now_ms,
                cp.vm_store.now_ms(),
            );
            rolled_window = !vm2_sched_helpers::dataplane::window::rolled_prev_windows(
                before_hist.as_ref(),
                next.window_history.as_ref(),
            )
            .is_empty();
            Some(next)
        })
        .await;
    match merged {
        Ok(committed) => {
            if committed.value().is_none() {
                return Err(stale());
            }
            let saved_rec = committed.value().clone();
            committed.publish(cp.vm2_store.cache().as_ref());
            if rolled_window && let Some(saved) = saved_rec {
                vm2_panel::slot_usage::spawn_seal_codex_runtime(
                    cp.vm2_store.clone(),
                    saved,
                    cp.vm_store.now_ms(),
                );
            }
        }
        Err(e) => {
            tracing::warn!(
                vm_id = %vm_id,
                error = %e,
                "codex_slot_runtime merge failed after openai quota refresh"
            );
            return Err(QuotaFail::new(503, "quota_store_failed", "保存额度失败"));
        }
    }
    let selected = vm2_schedcfg::codex::quota_grant(&patched);
    crate::codex_cooldown_revalidation::push_grant_quota_reading(
        &cp.engine, vm_id, usage, credits, now_ms, &selected, extra,
    );
    cp.notify_topology_resync("openai_quota_updated", &["codex_slot_runtime", "vms"]);
    Ok(())
}

pub(crate) fn refresh_grant(vm: &Value) -> scheduler_proto::CodexGrant {
    vm2_schedcfg::codex::quota_grant(vm)
}

pub(crate) fn record_grant(rec: &JsObject) -> scheduler_proto::CodexGrant {
    refresh_grant(&json!({"id":rec.get("id").map(to_serde),"codex":rec.get("codex").map(to_serde)}))
}

/// Check ownership under the same record lock as the mutation. A skipped patch returns the
/// current record too, so explicitly distinguish it from a successful write.
pub(crate) fn patch_refresh_for_owner(
    store: &vm2_slot::vm_file::VmStore,
    vm_id: &str,
    requested: &scheduler_proto::CodexGrant,
    patch: impl FnOnce(&mut JsObject),
) -> bool {
    let mut matched = false;
    let result = store.patch(vm_id, |rec| {
        if record_grant(rec) != *requested {
            return Patch::Skip;
        }
        matched = true;
        patch(rec);
        Patch::Mutated
    });
    if result.is_err() {
        tracing::warn!(vm_id, "Codex refresh error VM record write failed");
    }
    matched && result.is_ok()
}

async fn mark_refresh_error(
    cp: &CpRoutesState,
    vm_id: &str,
    code: &str,
    grant: &scheduler_proto::CodexGrant,
) {
    let lock = cp.codex_per_slot_refresher.slot_lock(vm_id);
    let _guard = lock.lock().await;
    let now_iso = CpRoutesState::now_iso();
    let is_revoked = code == "oauth_revoked";
    if !patch_refresh_for_owner(&cp.vm_store, vm_id, grant, |rec| {
        rec.set("refresh_error", JsValue::String(code.to_owned()));
        let mut codex = match rec.get("codex") {
            Some(JsValue::Object(o)) => o.clone(),
            _ => JsObject::new(),
        };
        codex.set("refresh_error", JsValue::String(code.to_owned()));
        codex.set("refresh_error_at", JsValue::String(now_iso.clone()));
        rec.set("codex", JsValue::Object(codex));
        if is_revoked {
            rec.set("schedulable", JsValue::Bool(false));
            rec.set(
                "unschedulable",
                from_serde(&json!({
                    "reason": "oauth_revoked",
                    "at": now_iso,
                    "message": "GPT OAuth 凭证已被吊销，需重新授权导入",
                })),
            );
            if rec
                .get("status")
                .map(JsValue::to_js_string)
                .is_some_and(|s| s.eq_ignore_ascii_case("running"))
            {
                rec.set("status", JsValue::String("paused".into()));
            }
        }
        rec.set("updated_at", JsValue::String(now_iso.clone()));
    }) {
        return;
    }
    match cp
        .vm2_store
        .codex_slot_runtime()
        .set_refresh_error(vm_id, code, &now_iso, grant)
        .await
    {
        Ok(committed) => {
            committed.publish(cp.vm2_store.cache().as_ref());
        }
        Err(e) => tracing::warn!(vm_id, error = %e, "Codex runtime refresh error write failed"),
    }
    cp.notify_topology_resync("openai_quota_refresh_error", &["codex_slot_runtime", "vms"]);
}

fn effective_chatgpt_usage_url() -> String {
    std::env::var("KIN_CODEX_USAGE_URL")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| CHATGPT_USAGE_URL.to_owned())
}

fn effective_chatgpt_reset_credits_url() -> String {
    std::env::var("KIN_CODEX_RESET_CREDITS_URL")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| CHATGPT_RESET_CREDITS_URL.to_owned())
}

async fn query_openai_quota_upstream(
    cp: &CpRoutesState,
    vm_id: &str,
    mut slot: LoadedCodexSlot,
    rotate: bool,
    user_agent: Option<&str>,
) -> Result<Map<String, Value>, QuotaFail> {
    if slot.proxy_url.is_none() && !slot.direct {
        return Err(QuotaFail::new(400, "proxy_required", "GPT 槽未绑定 SOCKS5"));
    }
    let client = cp
        .build_http_client(slot.proxy_url.as_deref(), OPENAI_QUOTA_TIMEOUT)
        .map_err(|_| QuotaFail::new(502, "fetch_failed", "上游请求失败"))?;
    let usage_url = effective_chatgpt_usage_url();
    let reset_credits_url = effective_chatgpt_reset_credits_url();

    let fetch_pair = |access: String, acct: String| {
        let client_c = client.clone();
        let ua = user_agent.map(str::to_owned);
        let usage_u = usage_url.clone();
        let credits_u = reset_credits_url.clone();
        async move {
            let headers = build_quota_headers(&access, &acct, ua.as_deref(), false);
            let usage_resp = client_c
                .get(&usage_u)
                .headers(headers.clone())
                .send()
                .await
                .map_err(|e| {
                    if e.is_timeout() {
                        QuotaFail::new(502, "timeout", "上游超时")
                    } else {
                        QuotaFail::new(502, "fetch_failed", "上游请求失败")
                    }
                })?;
            let status = usage_resp.status().as_u16();
            let usage_payload: Value = usage_resp.json().await.unwrap_or(Value::Null);
            // The reading's own time: the reset-credit detail request and the writes below
            // run after it, and traffic seen meanwhile is newer than this reading.
            let sampled_at_ms = CpRoutesState::now_ms();
            if status == 401 || status == 403 {
                return Err(QuotaFail::new(
                    map_upstream_status(status),
                    "upstream_auth",
                    "GPT 凭证已失效，请重新导入",
                ));
            }
            if !(200..400).contains(&status) {
                return Err(QuotaFail::new(
                    map_upstream_status(status),
                    "upstream_error",
                    format!("上游返回 {status}"),
                ));
            }
            let detail_payload = match client_c.get(&credits_u).headers(headers).send().await {
                Ok(r) if r.status().is_success() => r.json::<Value>().await.ok(),
                _ => None,
            };
            Ok((usage_payload, detail_payload, sampled_at_ms, status))
        }
    };

    let (usage_payload, detail_payload, sampled_at_ms, status) =
        match fetch_pair(slot.access.clone(), slot.account_id.clone()).await {
            Ok(pair) => pair,
            Err(err) if err.code == "upstream_auth" && rotate && !slot.refresh.is_empty() => {
                let requested = refresh_grant(&slot.vm);
                match refresh_codex_slot_tokens(
                    cp,
                    vm_id,
                    &slot.vm,
                    &slot.access,
                    &slot.refresh,
                    slot.proxy_url.as_deref(),
                    user_agent,
                )
                .await
                {
                    Ok(outcome) => {
                        slot.apply_refresh(outcome);
                        fetch_pair(slot.access.clone(), slot.account_id.clone()).await?
                    }
                    Err((code, _)) => {
                        if matches!(
                            code.as_str(),
                            "refresh_rejected"
                                | "refresh_empty"
                                | "missing_refresh_token"
                                | "oauth_revoked"
                        ) {
                            mark_refresh_error(cp, vm_id, &code, &requested).await;
                        }
                        let msg = if code == "oauth_revoked" {
                            "GPT OAuth 凭证已被吊销，需重新授权导入"
                        } else {
                            "GPT OAuth 刷新失败，请重新导入"
                        };
                        return Err(QuotaFail::new(502, code, msg));
                    }
                }
            }
            Err(err) => return Err(err),
        };

    let now_ms = sampled_at_ms;
    let (extra, usage) = probe_reading(&usage_payload, status, now_ms);
    let reset_credits = parse_reset_credits(&usage_payload, detail_payload.as_ref());
    let credits = normalize_codex_credits(usage_payload.get("credits"), now_ms);
    let plan_type = usage_payload
        .get("plan_type")
        .or_else(|| usage_payload.get("planType"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let email = usage_payload
        .get("email")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    persist_quota_snapshot_and_runtime(
        cp,
        vm_id,
        &slot,
        &extra,
        &usage,
        &reset_credits,
        credits.as_ref(),
        plan_type,
        email,
        now_ms,
    )
    .await?;

    let mut out = Map::new();
    out.insert("ok".into(), json!(true));
    out.insert("usage".into(), usage.clone());
    out.insert(
        "quota".into(),
        usage.get("quota").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "windows".into(),
        usage.get("windows").cloned().unwrap_or_else(|| json!([])),
    );
    out.insert("reset_credits".into(), reset_credits.clone());
    out.insert("credits".into(), credits.unwrap_or(Value::Null));
    out.insert("plan_type".into(), json!(plan_type));
    out.insert("email".into(), json!(email));
    out.insert(
        "fetched_at".into(),
        reset_credits
            .get("fetched_at")
            .cloned()
            .unwrap_or_else(|| json!(CpRoutesState::now_iso())),
    );
    Ok(out)
}

/// Read-only / out-of-band Codex quota probe used by `#4190` cooldown revalidation.
pub(crate) async fn query_openai_quota_for_slot(cp: &CpRoutesState, vm_id: &str) -> Value {
    let slot = match load_codex_slot(cp, vm_id) {
        Ok(s) => s,
        Err(e) => {
            return json!({
                "ok": false,
                "status": e.status,
                "code": e.code,
                "error": e.code,
                "message": e.message,
            });
        }
    };
    probe_loaded_slot(cp, vm_id, slot).await
}

pub(crate) async fn query_quota_for_grant(
    cp: &CpRoutesState,
    vm_id: &str,
    grant: &scheduler_proto::CodexGrant,
) -> Value {
    match load_codex_slot(cp, vm_id) {
        Ok(slot) if vm2_schedcfg::codex::quota_grant(&slot.vm) == *grant => {
            probe_loaded_slot(cp, vm_id, slot).await
        }
        Ok(_) => json!({"ok":false,"code":"account_changed"}),
        Err(e) => json!({"ok":false,"code":e.code,"status":e.status}),
    }
}

async fn probe_loaded_slot(cp: &CpRoutesState, vm_id: &str, slot: LoadedCodexSlot) -> Value {
    let routing = cp.routing.current();
    let ua = codex_user_agent_override(&routing);
    match query_openai_quota_upstream(cp, vm_id, slot, true, ua.as_deref()).await {
        Ok(map) => Value::Object(map),
        Err(e) => json!({
            "ok": false,
            "status": e.status,
            "code": e.code,
            "error": e.code,
            "message": e.message,
        }),
    }
}

/// `POST /api/panel/vms/:id/openai-quota/refresh`
async fn openai_quota_refresh(
    Extension(cp): Extension<Arc<CpRoutesState>>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let _ = read_json_body_or_empty(body, 4096).await;
    let id = seg4(&meta.path);
    let slot = match load_codex_slot(&cp, &id) {
        Ok(s) => s,
        Err(e) => return e.into_response(),
    };
    let routing = cp.routing.current();
    let ua = codex_user_agent_override(&routing);
    match query_openai_quota_upstream(&cp, &id, slot, true, ua.as_deref()).await {
        Ok(mut result) => {
            result.insert("vm_id".into(), json!(id));
            result.insert("source".into(), json!("openai-wham-usage"));
            panel_json(StatusCode::OK, &panel_ok(Value::Object(result)))
        }
        Err(e) => e.into_response(),
    }
}

/// `POST /api/panel/vms/:id/openai-quota/reset`
async fn openai_quota_reset(
    Extension(cp): Extension<Arc<CpRoutesState>>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let _ = read_json_body_or_empty(body, 4096).await;
    let id = seg4(&meta.path);
    let mut slot = match load_codex_slot(&cp, &id) {
        Ok(s) => s,
        Err(e) => return e.into_response(),
    };
    if slot.proxy_url.is_none() && !slot.direct {
        return QuotaFail::new(400, "proxy_required", "GPT 槽未绑定 SOCKS5").into_response();
    }
    let routing = cp.routing.current();
    let ua = codex_user_agent_override(&routing);
    let client = match cp.build_http_client(slot.proxy_url.as_deref(), OPENAI_QUOTA_TIMEOUT) {
        Ok(c) => c,
        Err(_) => return QuotaFail::new(502, "fetch_failed", "上游请求失败").into_response(),
    };
    let redeem_id = Uuid::new_v4().to_string();

    let consume_once = |access: String, acct: String| {
        let client_c = client.clone();
        let ua_c = ua.clone();
        let rid = redeem_id.clone();
        async move {
            let headers = build_quota_headers(&access, &acct, ua_c.as_deref(), true);
            let resp = client_c
                .post(CHATGPT_RESET_CONSUME_URL)
                .headers(headers)
                .json(&json!({ "redeem_request_id": rid }))
                .send()
                .await
                .map_err(|e| {
                    if e.is_timeout() {
                        QuotaFail::new(502, "timeout", "上游超时")
                    } else {
                        QuotaFail::new(502, "fetch_failed", "上游请求失败")
                    }
                })?;
            let status = resp.status().as_u16();
            let payload: Value = resp.json().await.unwrap_or(Value::Null);
            Ok::<(u16, Value), QuotaFail>((status, payload))
        }
    };

    let (mut status, mut payload) =
        match consume_once(slot.access.clone(), slot.account_id.clone()).await {
            Ok(r) => r,
            Err(e) => return e.into_response(),
        };
    if (status == 401 || status == 403) && !slot.refresh.is_empty() {
        let requested = refresh_grant(&slot.vm);
        match refresh_codex_slot_tokens(
            &cp,
            &id,
            &slot.vm,
            &slot.access,
            &slot.refresh,
            slot.proxy_url.as_deref(),
            ua.as_deref(),
        )
        .await
        {
            Ok(outcome) => {
                slot.apply_refresh(outcome);
                match consume_once(slot.access.clone(), slot.account_id.clone()).await {
                    Ok(r) => {
                        status = r.0;
                        payload = r.1;
                    }
                    Err(e) => return e.into_response(),
                }
            }
            Err((code, _)) => {
                if matches!(
                    code.as_str(),
                    "refresh_rejected"
                        | "refresh_empty"
                        | "missing_refresh_token"
                        | "oauth_revoked"
                ) {
                    mark_refresh_error(&cp, &id, &code, &requested).await;
                }
                let msg = if code == "oauth_revoked" {
                    "GPT OAuth 凭证已被吊销，需重新授权导入"
                } else {
                    "GPT OAuth 刷新失败，请重新导入"
                };
                return QuotaFail::new(502, code, msg).into_response();
            }
        }
    }

    if status == 401 || status == 403 {
        return QuotaFail::new(
            map_upstream_status(status),
            "upstream_auth",
            "GPT 凭证已失效，请重新导入",
        )
        .into_response();
    }
    if !(200..400).contains(&status) {
        return QuotaFail::new(
            map_upstream_status(status),
            "upstream_error",
            format!("消费重置券失败（{status}）"),
        )
        .into_response();
    }

    let consume_code = payload
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or("ok")
        .to_owned();
    let windows_reset = num_val(
        payload
            .get("windows_reset")
            .or_else(|| payload.get("windowsReset")),
    )
    .map(|n| n.trunc() as i64)
    .unwrap_or(0);

    let mut out = match query_openai_quota_upstream(&cp, &id, slot, false, ua.as_deref()).await {
        Ok(after) => after,
        Err(_) => {
            let mut m = Map::new();
            m.insert("ok".into(), json!(true));
            m.insert("warning".into(), json!("reset_credit_cache_refresh_failed"));
            m.insert("reset_credits".into(), Value::Null);
            m.insert("credits".into(), Value::Null);
            m.insert("usage".into(), Value::Null);
            m.insert("quota".into(), Value::Null);
            m.insert("windows".into(), json!([]));
            m
        }
    };
    out.insert("vm_id".into(), json!(id));
    out.insert("source".into(), json!("openai-wham-reset"));
    out.insert("code".into(), json!(consume_code));
    out.insert("windows_reset".into(), json!(windows_reset));
    panel_json(StatusCode::OK, &panel_ok(Value::Object(out)))
}

// ---------------------------------------------------------------------------
// Unified Linux physical identity helpers (`fingerprint/reset` & `migrate-host`)

fn codex_computer_dir(project_root: &Path, vm_id: &str) -> PathBuf {
    project_root.join("data").join("computers").join(vm_id)
}

fn read_computer_profile(computer_dir: &Path) -> Option<Value> {
    let raw = std::fs::read_to_string(computer_dir.join("computer-profile.json")).ok()?;
    let parsed: Value = serde_json::from_str(&raw).ok()?;
    parsed.is_object().then_some(parsed)
}

fn is_uuid_v4(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    b.iter().enumerate().all(|(i, c)| match i {
        8 | 13 | 18 | 23 => *c == b'-',
        14 => *c == b'4',
        19 => matches!(c.to_ascii_lowercase(), b'8' | b'9' | b'a' | b'b'),
        _ => c.is_ascii_hexdigit(),
    })
}

fn deterministic_hex(seed: &str, tag: &str) -> String {
    sha256_hex(format!("{seed}:{tag}").as_bytes())
}

fn deterministic_uuid_v4(seed: &str, tag: &str) -> String {
    let digest = sha256_bytes(format!("{seed}:{tag}").as_bytes());
    let mut b = [0u8; 16];
    b.copy_from_slice(&digest[..16]);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    Uuid::from_bytes(b).to_string()
}

fn deterministic_mac(seed: &str) -> String {
    let d = sha256_bytes(format!("{seed}:mac").as_bytes());
    let b0 = (d[0] & 0xfe) | 0x02;
    format!(
        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        b0, d[1], d[2], d[3], d[4], d[5]
    )
}

fn sanitize_codex_profile_for_api(profile: Option<&Value>) -> Value {
    let Some(obj) = profile.and_then(Value::as_object) else {
        return Value::Null;
    };
    let egress = obj.get("egress").and_then(Value::as_object);
    let geo = egress.and_then(|e| e.get("geo")).and_then(Value::as_object);
    let device = obj.get("device").and_then(Value::as_object);
    let account = obj.get("account").and_then(Value::as_object);
    let clean = |map: Option<&Map<String, Value>>, key: &str| -> Value {
        map.and_then(|m| m.get(key))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| Value::String(s.to_owned()))
            .unwrap_or(Value::Null)
    };
    let sanitized_geo = geo.map(|g| {
        json!({
            "country": clean(Some(g), "country"),
            "iso3166": clean(Some(g), "iso3166"),
            "region": clean(Some(g), "region"),
            "region_code": clean(Some(g), "region_code"),
            "city": clean(Some(g), "city"),
            "timezone": clean(Some(g), "timezone"),
            "locale": clean(Some(g), "locale"),
            "source": clean(Some(g), "source"),
        })
    });
    let os_rel = device
        .and_then(|d| d.get("os_release"))
        .and_then(Value::as_object)
        .map(|o| {
            json!({
                "id": clean(Some(o), "id"),
                "version_id": clean(Some(o), "version_id"),
            })
        });
    json!({
        "schema_version": obj.get("schema_version").and_then(Value::as_i64).unwrap_or(2),
        "provider": "codex",
        "platform": clean(Some(obj), "platform").as_str().unwrap_or("linux"),
        "fingerprint_rev": obj.get("fingerprint_rev").and_then(Value::as_i64).unwrap_or(1),
        "created_at": clean(Some(obj), "created_at"),
        "updated_at": clean(Some(obj), "updated_at"),
        "egress": {
            "bound_ip": clean(egress, "bound_ip"),
            "request_ip_address": clean(egress, "request_ip_address"),
            "geo": sanitized_geo,
        },
        "device": {
            "hostname": clean(device, "hostname"),
            "mac_address": clean(device, "mac_address"),
            "machine_id": clean(device, "machine_id"),
            "installation_id": clean(device, "installation_id"),
            "os_release": os_rel,
            "arch": clean(device, "arch").as_str().unwrap_or("x86_64"),
            "platform": clean(device, "platform").as_str().unwrap_or("linux"),
            "locale": clean(device, "locale"),
            "posix_locale": clean(device, "posix_locale"),
            "timezone": clean(device, "timezone"),
        },
        "account": {
            "email": clean(account, "email"),
            "chatgpt_account_id": clean(account, "chatgpt_account_id"),
        },
    })
}

#[allow(clippy::too_many_arguments)]
fn create_codex_unified_computer_identity(
    project_root: &Path,
    vm_id: &str,
    bound_ip: Option<&str>,
    explicit_geo: Option<&Value>,
    proxy_geo: Option<&Value>,
    prev_profile: Option<&Value>,
    rev: i64,
    preserve_installation_id: Option<&str>,
    email: Option<&str>,
    chatgpt_account_id: Option<&str>,
) -> Result<Value, String> {
    let computer_dir = codex_computer_dir(project_root, vm_id);
    std::fs::create_dir_all(&computer_dir)
        .map_err(|e| format!("failed to create computer dir: {e}"))?;

    let ip_part = bound_ip
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("local");
    let seed_id = format!("{vm_id}:{ip_part}:r{rev}");

    let geo_src = explicit_geo
        .and_then(Value::as_object)
        .or_else(|| proxy_geo.and_then(Value::as_object))
        .or_else(|| {
            prev_profile
                .and_then(|p| p.get("egress"))
                .and_then(|e| e.get("geo"))
                .and_then(Value::as_object)
        });
    let g_str = |k: &str, fallback: &str| -> String {
        geo_src
            .and_then(|g| g.get(k))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(fallback)
            .to_owned()
    };
    let tz = g_str("timezone", "America/New_York");
    let locale = g_str("locale", "en-US");
    let posix_locale = format!("{}.UTF-8", locale.replace('-', "_"));
    let geo = json!({
        "country": g_str("country", "United States"),
        "iso3166": g_str("iso3166", "US"),
        "region": g_str("region", "New York"),
        "region_code": g_str("region_code", "NY"),
        "city": g_str("city", "New York"),
        "timezone": tz,
        "locale": locale,
        "source": if explicit_geo.is_some() { "explicit" } else if proxy_geo.is_some() { "proxy" } else { "default" },
    });

    let distros = [("debian", "12"), ("ubuntu", "24.04"), ("fedora", "41")];
    let hash_bytes = sha256_bytes(seed_id.as_bytes());
    let (os_id, os_ver) = distros[(hash_bytes[0] as usize) % distros.len()];
    let hostname = format!("ws-{}", &deterministic_hex(&seed_id, "host")[..8]);
    let mac = deterministic_mac(&seed_id);
    let machine_id = deterministic_hex(&seed_id, "machine_id")[..32].to_owned();
    let boot_id = deterministic_uuid_v4(&seed_id, "boot_id");
    let installation_id = preserve_installation_id
        .map(str::trim)
        .filter(|s| is_uuid_v4(s))
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| deterministic_uuid_v4(&seed_id, "installation_id"));

    let now_iso = CpRoutesState::now_iso();
    let identity_json = json!({
        "vm_id": seed_id,
        "hostname": hostname,
        "mac": mac,
        "machine_id": machine_id,
        "boot_id": boot_id,
        "os": "linux",
        "os_release": { "id": os_id, "version_id": os_ver },
        "arch": "x86_64",
        "timezone": tz,
        "locale": posix_locale,
        "updated_at": now_iso,
    });
    let identity_bytes = serde_json::to_vec_pretty(&identity_json).map_err(|e| e.to_string())?;
    vm2_core::routing::atomic_write(&computer_dir.join("identity.json"), &identity_bytes, 0o600)
        .map_err(|e| format!("failed to write identity.json: {e}"))?;

    let profile = json!({
        "schema_version": 2,
        "provider": "codex",
        "platform": "linux",
        "env_id": vm_id,
        "seed_id": seed_id,
        "fingerprint_rev": rev,
        "created_at": now_iso,
        "updated_at": now_iso,
        "egress": {
            "bound_ip": bound_ip,
            "request_ip_address": bound_ip,
            "geo": geo,
        },
        "device": {
            "hostname": hostname,
            "mac_address": mac,
            "machine_id": machine_id,
            "boot_id": boot_id,
            "installation_id": installation_id,
            "os_release": { "id": os_id, "version_id": os_ver },
            "arch": "x86_64",
            "platform": "linux",
            "locale": locale,
            "posix_locale": posix_locale,
            "timezone": tz,
        },
        "account": {
            "email": email,
            "chatgpt_account_id": chatgpt_account_id,
        },
        "telemetry": {
            "enabled": false,
            "mode": "inherit",
        },
    });
    let profile_bytes = serde_json::to_vec_pretty(&profile).map_err(|e| e.to_string())?;
    vm2_core::routing::atomic_write(
        &computer_dir.join("computer-profile.json"),
        &profile_bytes,
        0o600,
    )
    .map_err(|e| format!("failed to write computer-profile.json: {e}"))?;
    Ok(profile)
}

fn resolve_proxy_bound_ip(vm: &Value) -> Option<String> {
    let proxy = vm.get("proxy")?;
    let host = proxy
        .get("exit_ip")
        .or_else(|| proxy.get("geo").and_then(|g| g.get("ip")))
        .or_else(|| proxy.get("host"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("local"))?;
    Some(host.to_owned())
}

/// `POST /api/panel/vms/:id/fingerprint/reset`
async fn fingerprint_reset(
    Extension(cp): Extension<Arc<CpRoutesState>>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let id = seg4(&meta.path);
    if !is_valid_vm_id(&id) {
        return panel_json(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": { "code": "invalid_vm_id", "message": "非法槽位 ID" } }),
        );
    }
    let body_json = read_json_body_or_empty(body, 4096).await;
    let Some(vm_obj) = cp.vm_store.read(&id).ok().flatten() else {
        return panel_json(
            StatusCode::NOT_FOUND,
            &json!({ "ok": false, "error": { "code": "vm_not_found", "message": "vm not found" } }),
        );
    };
    let vm_js = JsValue::Object(vm_obj);
    if !vm2_slot::kind::is_codex_vm(&vm_js) {
        return panel_json(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": { "code": "codex_slot_only", "message": "仅 OpenAI/Codex 槽位支持重置统一物理机特征" } }),
        );
    }
    let vm = to_serde(&vm_js);
    let comp_dir = codex_computer_dir(&cp.project_root, &id);
    let prev_profile = read_computer_profile(&comp_dir);
    let prev_rev = prev_profile
        .as_ref()
        .and_then(|p| p.get("fingerprint_rev"))
        .and_then(Value::as_i64)
        .unwrap_or(1);
    let next_rev = if prev_rev >= 1 { prev_rev + 1 } else { 2 };

    let bound_ip = resolve_proxy_bound_ip(&vm).or_else(|| {
        prev_profile
            .as_ref()
            .and_then(|p| p.get("egress"))
            .and_then(|e| e.get("bound_ip"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    });
    let explicit_geo = body_json.get("geo").filter(|v| v.is_object());
    let proxy_geo = vm
        .get("proxy")
        .and_then(|p| p.get("geo"))
        .filter(|v| v.is_object());
    let email = prev_profile
        .as_ref()
        .and_then(|p| p.get("account"))
        .and_then(|a| a.get("email"))
        .and_then(Value::as_str)
        .or_else(|| {
            vm.get("codex")
                .and_then(|c| c.get("email"))
                .and_then(Value::as_str)
        })
        .or_else(|| vm.get("email").and_then(Value::as_str));
    let chatgpt_account_id = prev_profile
        .as_ref()
        .and_then(|p| p.get("account"))
        .and_then(|a| a.get("chatgpt_account_id"))
        .and_then(Value::as_str)
        .or_else(|| {
            vm.get("codex")
                .and_then(|c| c.get("chatgpt_account_id"))
                .and_then(Value::as_str)
        });

    let profile = match create_codex_unified_computer_identity(
        &cp.project_root,
        &id,
        bound_ip.as_deref(),
        explicit_geo,
        proxy_geo,
        prev_profile.as_ref(),
        next_rev,
        None,
        email,
        chatgpt_account_id,
    ) {
        Ok(p) => p,
        Err(e) => {
            return panel_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({
                    "ok": false,
                    "error": {
                        "code": "fingerprint_reset_failed",
                        "message": e.chars().take(240).collect::<String>(),
                    }
                }),
            );
        }
    };

    let next_install_id = profile
        .get("device")
        .and_then(|d| d.get("installation_id"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let next_tz = profile
        .get("device")
        .and_then(|d| d.get("timezone"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let next_locale = profile
        .get("device")
        .and_then(|d| d.get("locale"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    let updated = cp
        .vm_store
        .patch(&id, |rec| {
            if let Some(ref iid) = next_install_id {
                rec.set("device_id", JsValue::String(iid.clone()));
                let mut codex = match rec.get("codex") {
                    Some(JsValue::Object(o)) => o.clone(),
                    _ => JsObject::new(),
                };
                codex.set("installation_id", JsValue::String(iid.clone()));
                rec.set("codex", JsValue::Object(codex));
            }
            if let Some(ref tz) = next_tz {
                let manual = rec
                    .get("timezone_source")
                    .map(JsValue::to_js_string)
                    .is_some_and(|s| s == "manual");
                if !manual {
                    rec.set("timezone", JsValue::String(tz.clone()));
                }
            }
            if let Some(ref loc) = next_locale {
                rec.set("locale", JsValue::String(loc.clone()));
            }
            rec.set("updated_at", JsValue::String(CpRoutesState::now_iso()));
            Patch::Mutated
        })
        .ok()
        .flatten()
        .map(|o| to_serde(&JsValue::Object(o)))
        .unwrap_or(vm);

    // Sync credentials & notify kernel to reload via Wave 3.1 HostCredentialsService
    // (ClusterRefreshPublisher + local/remote KvmSlotAgentClient + UDS kernel notifier).
    let slot_dir = cp.project_root.join("vms").join(&id);
    if let Err(e) = cp.credentials.sync_slot_credentials(&id, &slot_dir).await {
        tracing::warn!(vm = %id, error = %e, "codex fingerprint/reset credential/kernel sync degraded");
    }
    cp.notify_topology_resync("codex_fingerprint_reset", &["vms"]);

    let sanitized = sanitize_codex_profile_for_api(Some(&profile));
    let routing_cur = cp.routing.current();
    let mut vm_summary =
        summarize_vm_with_routing(&updated, CpRoutesState::now_ms() as f64, Some(&routing_cur));
    if let Some(obj) = vm_summary.as_object_mut() {
        obj.insert("computer_profile".into(), sanitized.clone());
    }
    panel_json(
        StatusCode::OK,
        &panel_ok(json!({
            "ok": true,
            "computer_profile": sanitized,
            "vm": vm_summary,
        })),
    )
}

fn read_legacy_installation_id(
    vm: &Value,
    project_root: &Path,
    existing_profile: Option<&Value>,
) -> Option<String> {
    let check = |v: Option<&str>| -> Option<String> {
        let s = v?.trim().to_ascii_lowercase();
        is_uuid_v4(&s).then_some(s)
    };
    if let Some(id) = check(
        existing_profile
            .and_then(|p| p.get("device"))
            .and_then(|d| d.get("installation_id"))
            .and_then(Value::as_str),
    ) {
        return Some(id);
    }
    if let Some(id) = check(
        vm.get("codex")
            .and_then(|c| c.get("installation_id"))
            .and_then(Value::as_str),
    ) {
        return Some(id);
    }
    if let Some(vm_id) = vm.get("id").and_then(Value::as_str) {
        let file = project_root
            .join("vms")
            .join(vm_id)
            .join("run")
            .join("codex-installation-id");
        if let Ok(raw) = std::fs::read_to_string(file) {
            if let Some(id) = check(Some(&raw)) {
                return Some(id);
            }
        }
    }
    check(vm.get("device_id").and_then(Value::as_str))
}

fn runtime_kind_of(vm: &Value) -> String {
    vm.get("runtime")
        .and_then(|r| r.get("type"))
        .or_else(|| vm.get("runtime_type"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "docker".to_owned())
}

/// Stop any companion desktop (best-effort) and the slot's Codex kernel before tearing down
/// a legacy Docker/KVM Codex container during `migrate-host` (`codex-slot.mjs:813-829`).
async fn stop_legacy_codex_before_migrate(
    id: &str,
    vm: &Value,
    old_type: &str,
    had_desktop: bool,
    desktop: Option<&vm2_hostports::desktop::SlotDesktop>,
    codex_supervisor: &crate::codex_supervisor::CodexKernelSupervisor,
) -> Result<(), String> {
    if had_desktop && old_type == "docker" {
        if let Some(desk) = desktop {
            if let Err(e) = desk.stop_vm(vm).await {
                tracing::warn!(
                    vm = %id,
                    error = %e,
                    "[codex-migrate-host] desktop stop failed"
                );
            }
        }
    }
    codex_supervisor.stop_codex_kernel_and_wait(id).await
}

/// `POST /api/panel/vms/:id/migrate-host`
async fn migrate_host(
    Extension(cp): Extension<Arc<CpRoutesState>>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let id = seg4(&meta.path);
    if !is_valid_vm_id(&id) {
        return panel_json(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": { "code": "invalid_vm_id", "message": "非法槽位 ID" } }),
        );
    }
    let _ = read_json_body_or_empty(body, 4096).await;
    let Some(vm_obj) = cp.vm_store.read(&id).ok().flatten() else {
        return panel_json(
            StatusCode::NOT_FOUND,
            &json!({ "ok": false, "error": { "code": "vm_not_found", "message": "vm not found" } }),
        );
    };
    let vm_js = JsValue::Object(vm_obj);
    if !vm2_slot::kind::is_codex_vm(&vm_js) {
        return panel_json(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": { "code": "codex_slot_only", "message": "仅 OpenAI/Codex 槽位支持迁移到宿主机模式" } }),
        );
    }
    let vm = to_serde(&vm_js);
    let comp_dir = codex_computer_dir(&cp.project_root, &id);
    let existing_profile = read_computer_profile(&comp_dir);
    let old_type = runtime_kind_of(&vm);

    if old_type == "host" {
        let sanitized = sanitize_codex_profile_for_api(existing_profile.as_ref());
        let routing_cur = cp.routing.current();
        let mut vm_summary =
            summarize_vm_with_routing(&vm, CpRoutesState::now_ms() as f64, Some(&routing_cur));
        if let Some(obj) = vm_summary.as_object_mut() {
            obj.insert("computer_profile".into(), sanitized.clone());
        }
        return panel_json(
            StatusCode::OK,
            &panel_ok(json!({
                "ok": true,
                "already_host": true,
                "migrated_from": Value::Null,
                "container_removed": false,
                "computer_profile": sanitized,
                "vm": vm_summary,
            })),
        );
    }

    // Align with codex-slot.mjs:813-872:
    // 1. Best-effort stop companion desktop before dropping its netns (retain profile volume).
    // 2. Stop any running Codex kernel for this slot before removing the legacy container.
    let had_desktop = vm.get("desktop").is_some_and(|v| !v.is_null());
    if let Err(e) = stop_legacy_codex_before_migrate(
        &id,
        &vm,
        &old_type,
        had_desktop,
        cp.desktop.as_deref(),
        &cp.codex_supervisor,
    )
    .await
    {
        return panel_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({
                "ok": false,
                "error": {
                    "code": "codex_kernel_stop_failed",
                    "message": e.chars().take(240).collect::<String>(),
                }
            }),
        );
    }

    // Best-effort stop & remove any legacy Docker container (preserving credentials/proxy/stats).
    let mut container_removed = false;
    let container_name = vm
        .get("runtime")
        .and_then(|r| r.get("container"))
        .or_else(|| vm.get("container"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if old_type == "docker" {
        if let Some(ref cname) = container_name {
            let status = tokio::process::Command::new("docker")
                .args(["rm", "-f", cname])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .await;
            if let Ok(st) = status {
                container_removed = st.success();
            }
        }
    }

    let preserved_iid =
        read_legacy_installation_id(&vm, &cp.project_root, existing_profile.as_ref());
    let bound_ip = resolve_proxy_bound_ip(&vm);
    let proxy_geo = vm
        .get("proxy")
        .and_then(|p| p.get("geo"))
        .filter(|v| v.is_object());
    let email = vm
        .get("codex")
        .and_then(|c| c.get("email"))
        .and_then(Value::as_str)
        .or_else(|| vm.get("email").and_then(Value::as_str));
    let chatgpt_account_id = vm
        .get("codex")
        .and_then(|c| c.get("chatgpt_account_id"))
        .and_then(Value::as_str);

    let profile = match create_codex_unified_computer_identity(
        &cp.project_root,
        &id,
        bound_ip.as_deref(),
        None,
        proxy_geo,
        existing_profile.as_ref(),
        existing_profile
            .as_ref()
            .and_then(|p| p.get("fingerprint_rev"))
            .and_then(Value::as_i64)
            .unwrap_or(1),
        preserved_iid.as_deref(),
        email,
        chatgpt_account_id,
    ) {
        Ok(p) => p,
        Err(e) => {
            return panel_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({
                    "ok": false,
                    "error": {
                        "code": "migrate_host_failed",
                        "message": e.chars().take(240).collect::<String>(),
                    }
                }),
            );
        }
    };

    let installation_id = profile
        .get("device")
        .and_then(|d| d.get("installation_id"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or(preserved_iid);
    let migrated_at = CpRoutesState::now_iso();

    let updated = cp
        .vm_store
        .patch(&id, |rec| {
            let running = rec
                .get("status")
                .map(JsValue::to_js_string)
                .is_some_and(|s| s.eq_ignore_ascii_case("running"));
            let mut rt = JsObject::new();
            rt.set("type", JsValue::String("host".into()));
            rt.set("migrated_from", JsValue::String(old_type.clone()));
            rt.set("migrated_at", JsValue::String(migrated_at.clone()));
            rt.set("stopped", JsValue::Bool(!running));
            if old_type == "docker" && had_desktop {
                let mut dp = JsObject::new();
                dp.set(
                    "container",
                    container_name
                        .as_deref()
                        .map(|s| JsValue::String(s.to_owned()))
                        .unwrap_or(JsValue::Null),
                );
                rt.set("desktop_profile", JsValue::Object(dp));
            }
            rec.set("runtime", JsValue::Object(rt));
            rec.remove("runtime_type");
            rec.remove("container");
            rec.remove("machine");
            rec.remove("desktop");
            if let Some(ref iid) = installation_id {
                let mut codex = match rec.get("codex") {
                    Some(JsValue::Object(o)) => o.clone(),
                    _ => JsObject::new(),
                };
                codex.set("installation_id", JsValue::String(iid.clone()));
                rec.set("codex", JsValue::Object(codex));
            }
            rec.set("updated_at", JsValue::String(migrated_at.clone()));
            Patch::Mutated
        })
        .ok()
        .flatten()
        .map(|o| to_serde(&JsValue::Object(o)))
        .unwrap_or(vm);

    let slot_dir = cp.project_root.join("vms").join(&id);
    if let Err(e) = cp.credentials.sync_slot_credentials(&id, &slot_dir).await {
        tracing::warn!(vm = %id, error = %e, "codex migrate-host credential/kernel sync degraded");
    }
    cp.notify_topology_resync("codex_migrate_host", &["vms"]);

    let sanitized = sanitize_codex_profile_for_api(Some(&profile));
    let routing_cur = cp.routing.current();
    let mut vm_summary =
        summarize_vm_with_routing(&updated, CpRoutesState::now_ms() as f64, Some(&routing_cur));
    if let Some(obj) = vm_summary.as_object_mut() {
        obj.insert("computer_profile".into(), sanitized.clone());
    }
    panel_json(
        StatusCode::OK,
        &panel_ok(json!({
            "ok": true,
            "already_host": false,
            "migrated_from": old_type,
            "container_removed": container_removed,
            "computer_profile": sanitized,
            "vm": vm_summary,
        })),
    )
}

// ---------------------------------------------------------------------------
// #4057 Independent Codex Kernel Maintenance (`GET/POST /api/panel/kernels/codex`)
// 1:1 port of `src/lib/admin/codex-kernel-maintenance.mjs` & `panel-routes.mjs:5572-5587`

const CODEX_CATALOG_URL: &str =
    "https://raw.githubusercontent.com/dofastted/vm2api/main/config/codex-kernel-updates.json";
const CODEX_RELEASE_BASE: &str = "https://github.com/dofastted/vm2api/releases/download/";
const CODEX_SHIPPED_CATALOG_RAW: &str =
    include_str!("../../../../../config/codex-kernel-updates.json");
const CODEX_MAX_ASSET_BYTES: u64 = 64 * 1024 * 1024;
const CODEX_MAX_CATALOG_BYTES: usize = 128 * 1024;

static CODEX_RELEASE_TAG_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"^payload-[\d.]+-[a-z0-9][a-z0-9.-]{0,90}$")
        .expect("codex release tag regex")
});
static CODEX_VERSION_TAG_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"^\d{1,6}\.\d{1,6}\.\d{1,6}$").expect("codex version tag regex")
});
static CODEX_SHIPPED_CATALOG: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(CODEX_SHIPPED_CATALOG_RAW)
        .unwrap_or_else(|_| json!({ "schema": 1, "releases": [] }))
});
static CODEX_MAINT_PENDING: LazyLock<Mutex<HashSet<PathBuf>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

struct CodexMaintError {
    status: u16,
    code: &'static str,
    message: &'static str,
}

impl CodexMaintError {
    fn new(status: u16, code: &'static str, message: &'static str) -> Self {
        Self {
            status,
            code,
            message,
        }
    }

    fn into_response(self) -> Response {
        panel_json(
            StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            &json!({
                "ok": false,
                "error": {
                    "code": self.code,
                    "message": self.message,
                }
            }),
        )
    }
}

struct PendingGuard(PathBuf);

impl Drop for PendingGuard {
    fn drop(&mut self) {
        CODEX_MAINT_PENDING.lock().remove(&self.0);
    }
}

#[derive(Clone, Debug)]
struct EligibleCodexRelease {
    sha256: String,
    size: u64,
    tag: String,
    version: String,
}

struct MaintState {
    sel: CodexKernelSelectionState,
    supported: bool,
}

fn codex_maint_exclusive(cp: &CpRoutesState) -> bool {
    cp.handover.role() == GatewayRole::Leader && !cp.handover.is_shutting_down()
}

fn codex_maint_state(cp: &CpRoutesState) -> MaintState {
    let bundled = bundled_codex_kernel_path(&cp.project_root);
    let sel = selected_codex_kernel_state(&cp.project_root, &bundled);
    let supported = codex_maintenance_supported(&cp.project_root, &bundled)
        && cp.codex_supervisor.mode() == CodexKernelMode::Shared;
    MaintState { sel, supported }
}

fn eligible_codex_releases(
    document: &Value,
    controller: &str,
    bundle: &str,
    active: Option<&str>,
) -> Result<Vec<EligibleCodexRelease>, CodexMaintError> {
    if document.get("schema").and_then(Value::as_i64) != Some(1) {
        return Err(CodexMaintError::new(
            502,
            "codex_catalog_unavailable",
            "暂时无法读取 Codex 内核兼容目录",
        ));
    }
    let Some(list) = document.get("releases").and_then(Value::as_array) else {
        return Err(CodexMaintError::new(
            502,
            "codex_catalog_unavailable",
            "暂时无法读取 Codex 内核兼容目录",
        ));
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in list {
        let Some(obj) = item.as_object() else {
            continue;
        };
        if obj.get("controller").and_then(Value::as_str) != Some(controller)
            || obj.get("bundle").and_then(Value::as_str) != Some(bundle)
            || obj.get("platform").and_then(Value::as_str) != Some("linux-amd64")
            || obj.get("abi").and_then(Value::as_i64) != Some(2)
        {
            continue;
        }
        let Some(sha256) = obj.get("sha256").and_then(Value::as_str) else {
            continue;
        };
        if !is_codex_digest(sha256)
            || sha256 == bundle
            || active == Some(sha256)
            || seen.contains(sha256)
        {
            continue;
        }
        let Some(tag) = obj.get("tag").and_then(Value::as_str) else {
            continue;
        };
        if !CODEX_RELEASE_TAG_RE.is_match(tag) {
            continue;
        }
        let Some(version) = obj.get("version").and_then(Value::as_str) else {
            continue;
        };
        if !CODEX_VERSION_TAG_RE.is_match(version) {
            continue;
        }
        let Some(size) = obj.get("size").and_then(Value::as_u64) else {
            continue;
        };
        if !(1..=CODEX_MAX_ASSET_BYTES).contains(&size) {
            continue;
        }
        seen.insert(sha256.to_owned());
        out.push(EligibleCodexRelease {
            sha256: sha256.to_owned(),
            size,
            tag: tag.to_owned(),
            version: version.to_owned(),
        });
    }
    Ok(out)
}

fn codex_maintenance_status(cp: &CpRoutesState) -> Value {
    let st = codex_maint_state(cp);
    let shared_info = cp.codex_supervisor.shared_kernel_info();
    let running = shared_info
        .get("alive")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let abi = shared_info.get("abi_version").and_then(Value::as_u64);
    let bin_digest = shared_info
        .get("running_digest")
        .and_then(Value::as_str)
        .map(str::to_owned);

    let mut versions = Map::new();
    let shipped_releases = CODEX_SHIPPED_CATALOG
        .get("releases")
        .and_then(Value::as_array);
    let ids = [
        st.sel.bundle.as_deref(),
        st.sel.active.as_deref(),
        st.sel.previous.as_deref(),
        bin_digest.as_deref(),
    ];
    for id in ids.into_iter().flatten() {
        if !is_codex_digest(id) {
            continue;
        }
        if let Some(known) = shipped_releases.and_then(|arr| {
            arr.iter()
                .find(|entry| entry.get("sha256").and_then(Value::as_str) == Some(id))
                .and_then(|entry| entry.get("version").and_then(Value::as_str))
        }) {
            versions.insert(id.to_owned(), json!(known));
        } else if let Some(installed) = installed_codex_path(&cp.project_root, id) {
            let ver_path = PathBuf::from(format!("{}.version", installed.to_string_lossy()));
            if let Ok(raw) = std::fs::read_to_string(ver_path) {
                let v = raw.trim();
                if CODEX_VERSION_TAG_RE.is_match(v) {
                    versions.insert(id.to_owned(), json!(v));
                }
            }
        }
    }

    let active = st.sel.active.clone().or_else(|| st.sel.bundle.clone());
    let busy = !codex_maint_exclusive(cp) || CODEX_MAINT_PENDING.lock().contains(&cp.project_root);

    json!({
        "versions": versions,
        "supported": st.supported,
        "bundle": st.sel.bundle,
        "active": active,
        "previous": st.sel.previous,
        "running": if running { bin_digest } else { None },
        "abi": if running { abi } else { None },
        "busy": busy,
    })
}

async fn fetch_codex_releases(
    _cp: &CpRoutesState,
    current: &MaintState,
) -> Result<Vec<EligibleCodexRelease>, CodexMaintError> {
    if !current.supported {
        return Ok(Vec::new());
    }
    let (Some(controller), Some(bundle)) = (
        current.sel.controller.as_deref(),
        current.sel.bundle.as_deref(),
    ) else {
        return Ok(Vec::new());
    };
    let catalog_url = std::env::var("KIN_CODEX_CATALOG_URL")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| CODEX_CATALOG_URL.to_owned());
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| {
            CodexMaintError::new(
                502,
                "codex_catalog_unavailable",
                "暂时无法读取 Codex 内核兼容目录",
            )
        })?;
    let mut resp = client.get(&catalog_url).send().await.map_err(|_| {
        CodexMaintError::new(
            502,
            "codex_catalog_unavailable",
            "暂时无法读取 Codex 内核兼容目录",
        )
    })?;
    if resp.status() == StatusCode::NOT_FOUND {
        return eligible_codex_releases(
            &CODEX_SHIPPED_CATALOG,
            controller,
            bundle,
            current.sel.active.as_deref(),
        );
    }
    if !resp.status().is_success() {
        return Err(CodexMaintError::new(
            502,
            "codex_catalog_unavailable",
            "暂时无法读取 Codex 内核兼容目录",
        ));
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|_| {
        CodexMaintError::new(
            502,
            "codex_catalog_unavailable",
            "暂时无法读取 Codex 内核兼容目录",
        )
    })? {
        if buf.len().saturating_add(chunk.len()) > CODEX_MAX_CATALOG_BYTES {
            return Err(CodexMaintError::new(
                502,
                "codex_catalog_unavailable",
                "暂时无法读取 Codex 内核兼容目录",
            ));
        }
        buf.extend_from_slice(&chunk);
    }
    let doc: Value = serde_json::from_slice(&buf).map_err(|_| {
        CodexMaintError::new(
            502,
            "codex_catalog_unavailable",
            "暂时无法读取 Codex 内核兼容目录",
        )
    })?;
    eligible_codex_releases(&doc, controller, bundle, current.sel.active.as_deref())
}

async fn codex_kernel_get(
    Extension(cp): Extension<Arc<CpRoutesState>>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let check = url::form_urlencoded::parse(meta.search.trim_start_matches('?').as_bytes())
        .any(|(k, v)| k == "check" && v == "1");
    if check {
        let current = codex_maint_state(&cp);
        match fetch_codex_releases(&cp, &current).await {
            Ok(releases) => {
                let arr: Vec<Value> = releases
                    .into_iter()
                    .map(|r| {
                        json!({
                            "sha256": r.sha256,
                            "size": r.size,
                            "tag": r.tag,
                            "version": r.version,
                        })
                    })
                    .collect();
                panel_json(StatusCode::OK, &panel_ok(json!({ "releases": arr })))
            }
            Err(e) => e.into_response(),
        }
    } else {
        panel_json(StatusCode::OK, &panel_ok(codex_maintenance_status(&cp)))
    }
}

async fn codex_kernel_select(cp: &CpRoutesState, body: &Value) -> Result<Value, CodexMaintError> {
    let action = body.get("action").and_then(Value::as_str).unwrap_or("");
    let expected = body.get("expected").and_then(Value::as_str).unwrap_or("");
    let sha256 = body.get("sha256").and_then(Value::as_str).unwrap_or("");
    if !matches!(action, "install" | "rollback")
        || !is_codex_digest(expected)
        || (action == "install" && !is_codex_digest(sha256))
    {
        return Err(CodexMaintError::new(
            400,
            "codex_kernel_invalid",
            "请选择有效的 Codex 内核版本",
        ));
    }
    if CODEX_MAINT_PENDING.lock().contains(&cp.project_root) {
        return Err(CodexMaintError::new(
            409,
            "codex_kernel_busy",
            "已有 Codex 内核维护操作",
        ));
    }
    if !codex_maint_exclusive(cp) {
        return Err(CodexMaintError::new(
            409,
            "codex_kernel_busy",
            "控制器正在交接，请稍后重试",
        ));
    }
    let before = codex_maint_state(cp);
    let (Some(controller), Some(bundle)) = (
        before.sel.controller.as_deref(),
        before.sel.bundle.as_deref(),
    ) else {
        return Err(CodexMaintError::new(
            409,
            "codex_kernel_unsupported",
            "当前部署不支持独立维护 Codex 内核",
        ));
    };
    if !before.supported {
        return Err(CodexMaintError::new(
            409,
            "codex_kernel_unsupported",
            "当前部署不支持独立维护 Codex 内核",
        ));
    }
    if before.sel.active.as_deref().unwrap_or(bundle) != expected {
        return Err(CodexMaintError::new(
            409,
            "codex_kernel_changed",
            "已选择的内核版本发生变化，请刷新后重试",
        ));
    }

    {
        let mut guard = CODEX_MAINT_PENDING.lock();
        if !guard.insert(cp.project_root.clone()) {
            return Err(CodexMaintError::new(
                409,
                "codex_kernel_busy",
                "已有 Codex 内核维护操作",
            ));
        }
    }
    let _pending_guard = PendingGuard(cp.project_root.clone());

    let next: Option<String> = if action == "install" {
        let releases = fetch_codex_releases(cp, &before).await?;
        let Some(item) = releases.into_iter().find(|entry| entry.sha256 == sha256) else {
            return Err(CodexMaintError::new(
                409,
                "codex_kernel_incompatible",
                "该版本未声明与当前应用兼容",
            ));
        };
        let Some(bin) = installed_codex_path(&cp.project_root, &item.sha256) else {
            return Err(CodexMaintError::new(
                400,
                "codex_kernel_invalid",
                "请选择有效的 Codex 内核版本",
            ));
        };
        let Some(parent) = bin.parent() else {
            return Err(CodexMaintError::new(
                502,
                "codex_kernel_validation_failed",
                "下载或本地校验失败，当前内核未切换",
            ));
        };
        let _ = std::fs::create_dir_all(parent);
        let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        let temp = parent.join(format!("candidate-{}", Uuid::new_v4()));

        let download_res = async {
            let release_base = std::env::var("KIN_CODEX_RELEASE_BASE")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| CODEX_RELEASE_BASE.to_owned());
            let url = format!("{release_base}{}/{CODEX_KERNEL_BIN}", item.tag);
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(45))
                .build()
                .map_err(|_| ())?;
            let mut resp = client.get(&url).send().await.map_err(|_| ())?;
            if !resp.status().is_success() {
                return Err(());
            }
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o700)
                .open(&temp)
                .map_err(|_| ())?;
            let mut written: u64 = 0;
            while let Some(chunk) = resp.chunk().await.map_err(|_| ())? {
                written = written.saturating_add(chunk.len() as u64);
                if written > item.size {
                    return Err(());
                }
                file.write_all(&chunk).map_err(|_| ())?;
            }
            file.flush().map_err(|_| ())?;
            drop(file);
            let meta_len = std::fs::metadata(&temp).map_err(|_| ())?.len();
            if meta_len != item.size {
                return Err(());
            }
            let digest = sha256_file_hex(&temp).map_err(|_| ())?;
            if digest != item.sha256 {
                return Err(());
            }
            let probe = cp.codex_supervisor.probe_codex_kernel(&temp).await;
            if !probe.ok || !probe.shared_abi2 {
                return Err(());
            }
            std::fs::rename(&temp, &bin).map_err(|_| ())?;
            let ver_path = PathBuf::from(format!("{}.version", bin.to_string_lossy()));
            let _ = vm2_core::routing::atomic_write(&ver_path, item.version.as_bytes(), 0o600);
            Ok::<(), ()>(())
        }
        .await;
        let _ = std::fs::remove_file(&temp);
        if download_res.is_err() {
            return Err(CodexMaintError::new(
                502,
                "codex_kernel_validation_failed",
                "下载或本地校验失败，当前内核未切换",
            ));
        }
        Some(item.sha256)
    } else {
        if before.sel.active.is_none() && before.sel.previous.is_none() {
            return Err(CodexMaintError::new(
                409,
                "codex_kernel_no_previous",
                "没有可回退的 Codex 内核",
            ));
        }
        before.sel.previous.clone()
    };

    if !codex_maint_exclusive(cp) {
        return Err(CodexMaintError::new(
            409,
            "codex_kernel_busy",
            "控制器正在交接，请稍后重试",
        ));
    }
    let after = codex_maint_state(cp);
    if after.sel.controller != before.sel.controller
        || after.sel.bundle != before.sel.bundle
        || after.sel.active != before.sel.active
        || after.sel.previous != before.sel.previous
    {
        return Err(CodexMaintError::new(
            409,
            "codex_kernel_changed",
            "已选择的内核版本发生变化，请刷新后重试",
        ));
    }
    let prev_to_save = if action == "install" {
        before.sel.active.as_deref()
    } else {
        None
    };
    write_codex_selection(
        &cp.project_root,
        controller,
        bundle,
        next.as_deref(),
        prev_to_save,
    )
    .map_err(|_| CodexMaintError::new(500, "codex_kernel_io", "无法保存 Codex 内核选择"))?;

    drop(_pending_guard);
    spawn_codex_kernel_recycle(cp);
    Ok(codex_maintenance_status(cp))
}

/// After a kernel switch: recycle the shared / per-slot kernels still running the previous
/// binary (`recycleStaleCodexKernels`) in the background, so the selection takes effect now
/// instead of at the next handover exclusive pass. Only on an exclusive leader (re-checked in
/// the task); the supervisor compares digests, leaves busy kernels alone and re-registers the
/// accounts into the fresh shared daemon.
fn spawn_codex_kernel_recycle(cp: &CpRoutesState) {
    if !codex_maint_exclusive(cp) {
        return;
    }
    let sup = cp.codex_supervisor.clone();
    let handover = cp.handover.clone();
    let vm_store = cp.vm_store.clone();
    let routing = cp.routing.clone();
    tokio::spawn(async move {
        let exclusive = handover.role() == GatewayRole::Leader && !handover.is_shutting_down();
        let inflight = handover.in_flight_count() as u64;
        let vms = crate::control_plane::collect_local_codex_vms(&vm_store);
        let routing_cur = (*routing.current()).clone();
        let outcome = sup
            .recycle_stale_codex_kernels(exclusive, inflight, &vms, &routing_cur)
            .await;
        tracing::info!(
            recycled_shared = outcome.recycled_shared,
            recycled_per_slot = ?outcome.recycled_per_slot,
            "codex kernel switch: stale kernel recycle pass"
        );
    });
}

async fn codex_kernel_post(Extension(cp): Extension<Arc<CpRoutesState>>, body: Body) -> Response {
    let body = read_json_body_or_empty(body, 2048).await;
    match codex_kernel_select(&cp, &body).await {
        Ok(status) => panel_json(StatusCode::OK, &panel_ok(status)),
        Err(e) => e.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn audit_probe_4720_refresh_completes_retry_owner() {
        use base64::Engine as _;
        let dir = std::env::temp_dir().join(format!("fake-probe-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("vms")).unwrap();
        let files = vm2_slot::vm_file::VmStore::new(
            dir.to_string_lossy().into_owned(),
            Arc::new(vm2_slot::util::SystemClock),
        );
        let vm = json!({"id":"vm-test","platform":"openai","codex":{"_token_version":1,"access_token":"fake-rejected","refresh_token":"fake-refresh"}});
        let JsValue::Object(record) = from_serde(&vm) else {
            unreachable!()
        };
        files.write("vm-test", &record).unwrap();
        let mut slot = load_codex_slot_from(&dir, &files, "vm-test").unwrap();
        let claims = json!({"https://api.openai.com/auth":{"chatgpt_account_id":"fake-a"}});
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
        let answer = RefreshOutcome {
            access_token: format!("fake.{encoded}.fake"),
            refresh_token: "fake-next".into(),
            id_token: String::new(),
            expires_at: 0,
        };
        persist_refreshed_codex_tokens_to(
            &dir,
            &files,
            None,
            "vm-test",
            &answer,
            &refresh_grant(&slot.vm),
        )
        .await
        .unwrap();
        slot.apply_refresh(answer);
        verify_grant(&files, "vm-test", &refresh_grant(&slot.vm)).unwrap();
        assert_eq!(slot.account_id, "fake-a");
        let t = 1_800_000_000_000;
        let (_, row, _) = persist_probe_answer_for_test(
            &files,
            "vm-test",
            &json!({"rate_limit":{"primary_window":{"used_percent":100,"limit_window_seconds":18000}}}),
            t,
            t,
            None,
        );
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(row.used_5h_pct, Some(100.));
    }

    #[test]
    fn only_complete_weekly_primary_can_retire_5h() {
        let retires = |payload: &Value, status| {
            let (extra, _) = probe_reading(payload, status, 1_800_000_000_000);
            CLEARED_5H.iter().all(|(_, key)| extra.contains_key(*key))
        };
        let mut answer = json!({"rateLimit":{
            "primaryWindow":{"usedPercent":0, "limitWindowSeconds":604800, "resetAfterSeconds":60},
            "secondaryWindow":null
        }});
        assert!(retires(&answer, 200));
        for status in [206, 302, 429, 500] {
            assert!(!retires(&answer, status));
        }
        for (field, value) in [
            ("limitWindowSeconds", json!(604799)),
            ("usedPercent", json!("bad")),
            ("resetAfterSeconds", json!(-1)),
        ] {
            let mut incomplete = answer.clone();
            incomplete["rateLimit"]["primaryWindow"][field] = value;
            assert!(!retires(&incomplete, 200));
        }
        answer["rateLimit"]["secondaryWindow"] = json!({"limitWindowSeconds":18000});
        assert!(!retires(&answer, 200));
        answer["rateLimit"]
            .as_object_mut()
            .unwrap()
            .remove("secondaryWindow");
        assert!(!retires(&answer, 200));
        answer["rateLimit"]["allowed"] = json!(true);
        answer["rateLimit"]["limitReached"] = json!(false);
        for plan in ["pro", "prolite", "promax", "plus", "team"] {
            answer["planType"] = json!(plan);
            assert_eq!(retires(&answer, 200), plan.starts_with("pro"));
        }
    }

    #[test]
    fn quota_refresh_and_runtime_use_the_same_window_ids() {
        for (seconds, key) in [(86400, "24h"), (18000, "5h"), (604800, "7d")] {
            let (extra, usage) = build_extra_and_usage(
                &json!({
                    "primary_window":{"used_percent":1, "limit_window_seconds":seconds, "reset_after_seconds":60}
                }),
                1_800_000_000_000,
            );
            let view = vm2_schedcfg::codex::build_codex_usage_view(
                Some(&Value::Object(extra)),
                1_800_000_000_001.0,
            );
            assert_eq!(view["windows"], usage["windows"]);
            for period in ["5h", "7d"] {
                let pct = &usage["quota"][format!("used_{period}_percent")];
                assert_eq!(pct.as_f64(), (period == key).then_some(1.0));
                assert_eq!(
                    view["quota"][format!("utilization_{period}")].as_f64(),
                    (period == key).then_some(0.01)
                );
            }
        }
    }

    #[test]
    fn default_codex_user_agent_matches_0_180_0() {
        assert_eq!(
            CODEX_DEFAULT_USER_AGENT,
            "codex_cli_rs/0.180.0 (linux x86_64)"
        );
        assert_eq!(codex_user_agent_override(&json!({})), None);
        assert_eq!(
            codex_user_agent_override(&json!({ "codex": { "user_agent": "auto" } })),
            None
        );
        assert_eq!(
            codex_user_agent_override(&json!({ "codex": { "user_agent": "  AUTO  " } })),
            None
        );
        assert_eq!(
            codex_user_agent_override(
                &json!({ "codex": { "user_agent": " codex_cli_rs/0.170.0 (linux x86_64) " } })
            ),
            Some("codex_cli_rs/0.170.0 (linux x86_64)".to_owned())
        );
    }

    #[test]
    fn host_proxy_url_for_vm_normalizes_socks5_and_preserves_http_local_auth_ipv6() {
        // 1. Serialized `url` field: `socks5://` / `SOCKS5://` -> `socks5h://`, default ports, auth & IPv6
        assert_eq!(
            host_proxy_url_for_vm(&json!({ "proxy": { "url": "socks5://1.2.3.4:1080" } })),
            Some("socks5h://1.2.3.4:1080".to_owned())
        );
        assert_eq!(
            host_proxy_url_for_vm(
                &json!({ "proxy": { "url": "SOCKS5://alice:s3cr%40t@proxy.example.com:1080" } })
            ),
            Some("socks5h://alice:s3cr%40t@proxy.example.com:1080".to_owned())
        );
        assert_eq!(
            host_proxy_url_for_vm(&json!({ "proxy": { "url": "socks5://proxy.example.com" } })),
            Some("socks5h://proxy.example.com:1080".to_owned())
        );
        assert_eq!(
            host_proxy_url_for_vm(
                &json!({ "proxy": { "url": "socks5://u:pw@[2001:DB8::1]:1080" } })
            ),
            Some("socks5h://u:pw@[2001:db8::1]:1080".to_owned())
        );
        assert_eq!(
            host_proxy_url_for_vm(&json!({ "proxy": { "url": "socks5h://127.0.0.1:1080" } })),
            Some("socks5h://127.0.0.1:1080".to_owned())
        );

        // 2. `http://` & `https://` URLs stay on their protocol with default ports and IPv6
        assert_eq!(
            host_proxy_url_for_vm(&json!({ "proxy": { "url": "http://10.0.0.2:8080" } })),
            Some("http://10.0.0.2:8080".to_owned())
        );
        assert_eq!(
            host_proxy_url_for_vm(&json!({ "proxy": { "url": "HTTP://proxy.example.com" } })),
            Some("http://proxy.example.com:80".to_owned())
        );
        assert_eq!(
            host_proxy_url_for_vm(&json!({ "proxy": { "url": "https://u:p%40ss@[2001:DB8::1]" } })),
            Some("https://u:p%40ss@[2001:db8::1]:443".to_owned())
        );

        // 3. `host` + `port` fallback: scheme/type normalization, credentials, IPv6 bracketing
        assert_eq!(
            host_proxy_url_for_vm(&json!({ "proxy": { "host": "1.2.3.4", "port": 1080 } })),
            Some("socks5h://1.2.3.4:1080".to_owned())
        );
        assert_eq!(
            host_proxy_url_for_vm(
                &json!({ "proxy": { "host": "1.2.3.4", "port": "1080", "scheme": "socks5" } })
            ),
            Some("socks5h://1.2.3.4:1080".to_owned())
        );
        assert_eq!(
            host_proxy_url_for_vm(&json!({
                "proxy": {
                    "host": "2001:DB8::1",
                    "port": 1080,
                    "type": "SOCKS5",
                    "user": "a b",
                    "pass": "p@1"
                }
            })),
            Some("socks5h://a%20b:p%401@[2001:db8::1]:1080".to_owned())
        );
        assert_eq!(
            host_proxy_url_for_vm(&json!({
                "proxy": { "host": "10.0.0.2", "port": 8080, "scheme": "http", "username": "u1", "password": "p1" }
            })),
            Some("http://u1:p1@10.0.0.2:8080".to_owned())
        );
        assert_eq!(
            host_proxy_url_for_vm(&json!({
                "proxy": { "host": "proxy.example.com", "port": 8443, "scheme": "https", "username": "u1", "password": "p@1" }
            })),
            Some("https://u1:p%401@proxy.example.com:8443".to_owned())
        );

        // 4. Local egress & missing proxy return None
        assert_eq!(host_proxy_url_for_vm(&json!({})), None);
        assert_eq!(
            host_proxy_url_for_vm(
                &json!({ "proxy": { "id": "local", "url": "socks5://127.0.0.1:1080" } })
            ),
            None
        );
        assert_eq!(
            host_proxy_url_for_vm(
                &json!({ "proxy": { "id": "px-local", "host": "local", "port": 0 } })
            ),
            None
        );
        assert_eq!(
            host_proxy_url_for_vm(
                &json!({ "proxy": { "scheme": "local", "host": "1.2.3.4", "port": 1080 } })
            ),
            None
        );
    }

    #[test]
    fn has_codex_credential_reads_accounts_file_and_vm_codex_flags() {
        let dir = std::env::temp_dir().join(format!(
            "kin-vm-codex-cred-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.as_path();

        // No credentials on disk and no vm.codex flags (even with vm.claude stub) -> false
        let stub_vm = json!({
            "id": "vm-cx1",
            "codex_kernel": true,
            "claude": { "has_access": true, "refresh_error": "credential_required" },
            "codex": { "has_access": false, "has_refresh": false },
        });
        assert!(!has_codex_credential(root, &stub_vm));

        // vm.codex.has_refresh = true -> true
        let refresh_flag_vm = json!({
            "id": "vm-cx1",
            "codex_kernel": true,
            "codex": { "has_access": false, "has_refresh": true },
        });
        assert!(has_codex_credential(root, &refresh_flag_vm));

        // codex-credentials.json accounts[0] with access_token -> true even when vm.codex flags are false
        write_codex_accounts(
            root,
            "vm-cx1",
            &[json!({ "id": "acc1", "access_token": "tok-access" })],
        )
        .unwrap();
        assert!(has_codex_credential(root, &stub_vm));

        // codex-credentials.json accounts[0] with refresh_token only -> true
        write_codex_accounts(
            root,
            "vm-cx1",
            &[json!({ "id": "acc1", "access_token": "", "refresh_token": "rt-123" })],
        )
        .unwrap();
        assert!(has_codex_credential(root, &stub_vm));

        // Empty tokens in codex-credentials.json -> false
        write_codex_accounts(
            root,
            "vm-cx1",
            &[json!({ "id": "acc1", "access_token": "   ", "refresh_token": "" })],
        )
        .unwrap();
        assert!(!has_codex_credential(root, &stub_vm));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shared_refresh_reads_back_the_kernel_committed_tokens() {
        let root =
            std::env::temp_dir().join(format!("vm-codex-shared-refresh-{}", uuid::Uuid::new_v4()));
        let vm_dir = root.join("vms").join("vm-c1");
        std::fs::create_dir_all(&vm_dir).unwrap();
        // What the kernel wrote to `credential_path` after `ops/refresh`.
        std::fs::write(
            vm_dir.join("codex-credentials.json"),
            r#"{"accounts":[{"access_token":"at-new","refresh_token":"rt-rotated","id_token":"it"}],"kin_credential_generation":3}"#,
        )
        .unwrap();
        let out = shared_refresh_outcome(&root, "vm-c1", Some(1_797_444_690_000)).unwrap();
        assert_eq!(out.access_token, "at-new");
        assert_eq!(out.refresh_token, "rt-rotated");
        assert_eq!(out.id_token, "it");
        assert_eq!(out.expires_at, 1_797_444_690_000);
        // No access token on disk: a failure, never an empty token handed back as fresh.
        std::fs::write(
            vm_dir.join("codex-credentials.json"),
            r#"{"accounts":[{"refresh_token":"rt"}]}"#,
        )
        .unwrap();
        assert_eq!(
            shared_refresh_outcome(&root, "vm-c1", None).err(),
            Some(("refresh_failed".to_owned(), 502))
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// #4663 review P2-2: a refresh that switches the account and carries only the new account
    /// ID leaves neither the nested nor the top-level email (or plan) of the old account.
    #[tokio::test]
    async fn switch_mirror_drops_the_old_top_level_identity() {
        use base64::Engine as _;
        let root = std::env::temp_dir().join(format!("codex-mirror-switch-{}", std::process::id()));
        std::fs::create_dir_all(root.join("vms")).unwrap();
        let store = vm2_slot::vm_file::VmStore::new(
            root.to_string_lossy().into_owned(),
            std::sync::Arc::new(vm2_slot::util::FixedClock(1_800_000_000_000)),
        );
        let old = json!({
            "id": "vm-test", "platform": "openai", "status": "running",
            "email": "fake-b@example.invalid", "plan_type": "fake-plan",
            "codex": {"chatgpt_account_id": "fake-b", "email": "fake-b@example.invalid",
                      "chatgpt_plan_type": "fake-plan"}
        });
        std::fs::write(
            root.join("vms/vm-test.json"),
            serde_json::to_vec(&old).unwrap(),
        )
        .unwrap();
        let claims = json!({"https://api.openai.com/auth": {"chatgpt_account_id": "fake-a"}});
        let b = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&claims).unwrap());
        let outcome = RefreshOutcome {
            access_token: format!("h.{b}.s"),
            refresh_token: String::new(),
            id_token: String::new(),
            expires_at: 0,
        };
        mirror_refreshed_codex_metadata_to(&store, None, "vm-test", &outcome, &Default::default())
            .await
            .unwrap();
        let vm = to_serde(&JsValue::Object(store.read("vm-test").unwrap().unwrap()));
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(vm["codex"]["chatgpt_account_id"], "fake-a");
        for path in [
            "/email",
            "/plan_type",
            "/codex/email",
            "/codex/chatgpt_plan_type",
        ] {
            assert!(vm.pointer(path).is_none(), "{path} kept: {vm}");
        }
        let summary = vm2_schedcfg::list_vms(std::slice::from_ref(&vm), &json!({}), 0.0);
        assert!(
            summary[0]["email"].is_null(),
            "summary email {}",
            summary[0]["email"]
        );
    }

    #[test]
    fn enrich_fills_missing_identity_from_the_tokens_and_keeps_explicit_fields() {
        use base64::Engine as _;
        let jwt = |payload: Value| {
            let b = base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(serde_json::to_vec(&payload).unwrap());
            format!("h.{b}.s")
        };
        let access = jwt(json!({
            "https://api.openai.com/auth": {"chatgpt_account_id": "acct-at"},
            "https://api.openai.com/profile": {"email": "at@example.invalid"}
        }));
        let id = jwt(json!({
            "email": "id@example.invalid",
            "https://api.openai.com/auth": {
                "chatgpt_plan_type": "pro",
                "chatgpt_subscription_active_until": "2027-01-01T00:00:00Z"
            }
        }));
        let mut bare = json!({"access_token": access, "id_token": id, "chatgpt_plan_type": "free"})
            .as_object()
            .cloned()
            .unwrap();
        enrich_codex_account_identity(&mut bare);
        assert_eq!(bare["email"], "id@example.invalid", "id token first");
        assert_eq!(
            bare["chatgpt_account_id"], "acct-at",
            "access token fills the gap"
        );
        assert_eq!(bare["chatgpt_plan_type"], "pro", "id token claim wins");
        assert_eq!(
            bare["chatgpt_subscription_active_until"],
            "2027-01-01T00:00:00Z"
        );

        let mut explicit = json!({"access_token": access, "email": "pkg@example.invalid", "chatgpt_account_id": "acct-pkg"})
            .as_object()
            .cloned()
            .unwrap();
        enrich_codex_account_identity(&mut explicit);
        assert_eq!(explicit["email"], "pkg@example.invalid");
        assert_eq!(explicit["chatgpt_account_id"], "acct-pkg");
        assert!(explicit.get("chatgpt_plan_type").is_none());
    }

    #[test]
    fn shared_refresh_errors_map_like_the_panel_refresh() {
        let err = |status: u16, code: &str| crate::codex_supervisor::CodexKernelOpError {
            status,
            code: code.into(),
            message: String::new(),
        };
        // Grant dead → `oauth_revoked` (the callers mark the slot's refresh error).
        assert_eq!(
            shared_refresh_error(&err(401, "reauth_required")),
            ("oauth_revoked".to_owned(), 502)
        );
        // Kernel unavailable is a failure, not a licence to refresh locally.
        assert_eq!(
            shared_refresh_error(&err(503, "codex_kernel_unavailable")),
            ("codex_kernel_unavailable".to_owned(), 503)
        );
        assert_eq!(
            shared_refresh_error(&err(0, "refresh_failed")),
            ("refresh_failed".to_owned(), 502)
        );
    }

    #[tokio::test]
    async fn stop_legacy_codex_before_migrate_stops_shared_codex_kernel() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::UnixListener;

        let dir = std::env::temp_dir().join(format!(
            "kin-migrate-host-uds-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..10]
        ));
        let sup = crate::codex_supervisor::CodexKernelSupervisor::new(dir.clone());
        let shared = sup.shared_paths();
        std::fs::create_dir_all(shared.sock_path.parent().unwrap()).unwrap();
        std::fs::write(&shared.token_path, "tok-mig").unwrap();

        let listener = UnixListener::bind(&shared.sock_path).unwrap();
        let captured = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let cap_srv = Arc::clone(&captured);
        let srv = tokio::spawn(async move {
            let mut delete_idx = 0usize;
            for _ in 0..4 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 2048];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let first = String::from_utf8_lossy(&buf[..n])
                    .lines()
                    .next()
                    .unwrap_or("")
                    .to_owned();
                cap_srv.lock().unwrap().push(first.clone());
                let (status_line, body) = if first.starts_with("GET /internal/v1/accounts ") {
                    (
                        "200 OK",
                        r#"{"accounts":[{"ref":"vm-cx-mig","env_generation":1,"state":"ready"}]}"#,
                    )
                } else {
                    delete_idx += 1;
                    if delete_idx == 1 {
                        ("200 OK", r#"{"ok":true,"tombstone_generation":2}"#)
                    } else {
                        ("500 Internal Server Error", r#"{"error":"busy"}"#)
                    }
                };
                let resp = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let vm = json!({
            "id": "vm-cx-mig",
            "platform": "openai",
            "runtime": { "type": "docker" },
        });
        stop_legacy_codex_before_migrate("vm-cx-mig", &vm, "docker", true, None, &sup)
            .await
            .expect("stop_legacy_codex_before_migrate succeeds on 200");

        let err = stop_legacy_codex_before_migrate("vm-cx-mig", &vm, "docker", false, None, &sup)
            .await
            .unwrap_err();
        assert!(!err.is_empty());
        let _ = srv.await;

        let reqs = captured.lock().unwrap().clone();
        assert_eq!(reqs.len(), 4, "got {:?}", reqs);
        assert_eq!(
            reqs.iter()
                .filter(|r| r.starts_with("DELETE /internal/v1/accounts/vm-cx-mig"))
                .count(),
            2,
            "got {:?}",
            reqs
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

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
        fn read_token_cached(&self, _path: &Path) -> Result<Arc<str>, StoreError> {
            Err(StoreError::NotFound("none".into()))
        }
    }

    #[tokio::test]
    #[ignore = "isolated PG18"]
    async fn review4722_coalesce() {
        rotation_cases(false).await;
    }

    #[tokio::test]
    #[ignore = "isolated PG18"]
    async fn review4725_legacy() {
        rotation_cases(true).await;
    }

    async fn rotation_cases(dataplane: bool) {
        use axum::{Router, routing::post};
        use base64::Engine as _;
        use gateway_upstream::CodexAccessRefreshOutcome;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let pg = crate::wiring::quota_pg_tests::isolated_store().await;
        let cases = [(Some(1), ""), (Some(2), "fake-a"), (None, "")];
        for (version, account) in cases.into_iter().take(if dataplane { 3 } else { 2 }) {
            let id = if dataplane { "vm-race-abi1" } else { "vm-race" };
            let dir = std::env::temp_dir().join(format!("fake-coalesce-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(dir.join("vms")).unwrap();
            let files = vm2_slot::vm_file::VmStore::new(
                dir.to_string_lossy().into_owned(),
                Arc::new(vm2_slot::util::SystemClock),
            );
            let mut vm = json!({"id":id,"platform":"openai","status":"running","schedulable":true,"codex":{"chatgpt_account_id":account}});
            if let Some(v) = version {
                vm["codex"]["_token_version"] = json!(v);
            }
            files
                .write(
                    id,
                    &vm2_slot::json_bridge::obj_from_serde(vm.as_object().unwrap()),
                )
                .unwrap();
            let initial = json!({"access_token":"fake-rejected","refresh_token":"fake-old","chatgpt_account_id":account});
            write_codex_accounts(&dir, id, std::slice::from_ref(&initial)).unwrap();
            let db = pg.db().write().await.unwrap();
            db.execute("DELETE FROM codex_slot_revision WHERE vm_id=$1", &[&id])
                .await
                .unwrap();
            db.execute("DELETE FROM codex_slot_runtime WHERE vm_id=$1", &[&id])
                .await
                .unwrap();
            drop(db);
            if version.is_some() {
                let _ = pg
                    .codex_slot_runtime()
                    .replace_grant(id, &refresh_grant(&vm))
                    .await
                    .unwrap()
                    .into_parts();
            }
            let mut slot = load_codex_slot_from(&dir, &files, id).unwrap();
            let hits = Arc::new(AtomicUsize::new(0));
            let count = hits.clone();
            let claims = json!({"https://api.openai.com/auth":{"chatgpt_account_id":"fake-b"}});
            let encoded =
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
            let app=Router::new().route("/oauth/token",post(move || {
                count.fetch_add(1,Ordering::SeqCst);
                let access=format!("fake.{encoded}.fake");
                async move { axum::Json(json!({"access_token":access,"refresh_token":"fake-next","expires_in":3600})) }
            }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            let refresher = crate::wiring::CodexPerSlotRefresher::new(
                dir.clone(),
                Arc::new(EmptyFleet),
                Some(pg.clone()),
            )
            .with_token_url(format!("http://{addr}/oauth/token"));
            let refresher = Arc::new(refresher);
            let result = if dataplane {
                refresher.clone().as_hook()(id.into(), vm2_schedcfg::codex::quota_grant(&vm)).await
            } else {
                refresher.refresh_per_slot(id).await
            };
            srv.abort();
            assert_eq!(hits.load(Ordering::SeqCst), 1);
            let saved = read_codex_accounts(&dir, id);
            if account.is_empty() {
                assert_eq!(result, CodexAccessRefreshOutcome::Rotated);
                if version.is_none() {
                    assert_eq!(saved[0]["chatgpt_account_id"], "fake-b");
                    let actual = files.read(id).unwrap().unwrap();
                    assert_eq!(
                        record_grant(&actual),
                        refresh_grant(&json!({"id":id,"codex":{"chatgpt_account_id":"fake-b"}}))
                    );
                    assert!(
                        pg.db()
                            .write()
                            .await
                            .unwrap()
                            .query_opt("SELECT 1 FROM codex_slot_revision WHERE vm_id=$1", &[&id])
                            .await
                            .unwrap()
                            .is_none()
                    );
                    std::fs::remove_dir_all(dir).unwrap();
                    continue;
                }
                let answer = refresh_codex_slot_tokens_per_slot(
                    &dir,
                    &files,
                    Some(&pg),
                    &refresher,
                    id,
                    &slot.vm,
                    &slot.access,
                    &slot.refresh,
                    None,
                    None,
                )
                .await
                .unwrap();
                slot.apply_refresh(answer);
                verify_grant(&files, id, &refresh_grant(&slot.vm)).unwrap();
                assert_eq!(slot.account_id, "fake-b");
                assert_eq!(saved[0]["chatgpt_account_id"], "fake-b");
            } else {
                assert!(
                    matches!(result,CodexAccessRefreshOutcome::Skipped{reason} if reason=="account_changed")
                );
                assert!(saved == [initial]);
                verify_grant(&files, id, &refresh_grant(&vm)).unwrap();
            }
            let revision = pg
                .db()
                .write()
                .await
                .unwrap()
                .query_one(
                    "DELETE FROM codex_slot_revision WHERE vm_id=$1 RETURNING grant_account",
                    &[&id],
                )
                .await
                .unwrap();
            assert_eq!(
                revision.get::<_, String>(0),
                refresh_grant(&slot.vm).account_key.as_str()
            );
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn refresh_codex_slot_tokens_shares_per_slot_lock_with_dataplane_refresher() {
        use axum::{Router, routing::post};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = std::env::temp_dir().join(format!(
            "vm2api-shared-lock-race-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..10]
        ));
        std::fs::create_dir_all(dir.join("vms")).unwrap();
        let vm_store = vm2_slot::vm_file::VmStore::new(
            dir.to_string_lossy().into_owned(),
            Arc::new(vm2_slot::util::SystemClock),
        );
        let vm = json!({
            "id": "vm-race",
            "platform": "openai",
            "codex": { "chatgpt_account_id": "acct-1" },
        });
        let JsValue::Object(vm_obj) = from_serde(&vm) else {
            unreachable!();
        };
        vm_store.write("vm-race", &vm_obj).unwrap();
        write_codex_accounts(
            &dir,
            "vm-race",
            &[json!({
                "access_token": "at-v1",
                "refresh_token": "rt-v1",
                "chatgpt_account_id": "acct-1",
            })],
        )
        .unwrap();

        // Single-use rotating OAuth mock: accepting `rt-v1` once, returning `refresh_token_reused`
        // if a concurrent racer submits `rt-v1` a second time.
        let oauth_hits = Arc::new(AtomicUsize::new(0));
        let spent = Arc::new(std::sync::Mutex::new(
            std::collections::HashSet::<String>::new(),
        ));
        let hits_srv = Arc::clone(&oauth_hits);
        let spent_srv = Arc::clone(&spent);
        let app = Router::new().route(
            "/oauth/token",
            post(move |body: String| {
                let hits = Arc::clone(&hits_srv);
                let spent = Arc::clone(&spent_srv);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    let rt = body
                        .split('&')
                        .find_map(|kv| kv.strip_prefix("refresh_token="))
                        .unwrap_or("")
                        .to_owned();
                    let already_spent = !spent.lock().unwrap().insert(rt);
                    tokio::time::sleep(Duration::from_millis(60)).await;
                    if already_spent {
                        (
                            StatusCode::UNAUTHORIZED,
                            axum::Json(json!({
                                "error": "invalid_grant",
                                "error_description": "refresh_token_reused",
                            })),
                        )
                    } else {
                        (
                            StatusCode::OK,
                            axum::Json(json!({
                                "access_token": "at-v2",
                                "refresh_token": "rt-v2",
                                "expires_in": 3600,
                            })),
                        )
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let refresher = Arc::new(
            crate::wiring::CodexPerSlotRefresher::new(dir.clone(), Arc::new(EmptyFleet), None)
                .with_token_url(format!("http://{addr}/oauth/token")),
        );

        let (dp_res, cp_res) = tokio::join!(
            refresher.refresh_per_slot("vm-race"),
            refresh_codex_slot_tokens_per_slot(
                &dir, &vm_store, None, &refresher, "vm-race", &vm, "at-v1", "rt-v1", None, None,
            )
        );

        assert_eq!(
            dp_res,
            gateway_upstream::CodexAccessRefreshOutcome::Rotated,
            "data-plane refresh must coalesce instead of hitting refresh_token_reused"
        );
        let cp_outcome = cp_res.expect("control-plane refresh must succeed");
        assert_eq!(cp_outcome.access_token, "at-v2");
        assert_eq!(cp_outcome.refresh_token, "rt-v2");
        assert_eq!(
            oauth_hits.load(Ordering::SeqCst),
            1,
            "concurrent control-plane + data-plane refreshes must execute exactly 1 OAuth POST"
        );

        // Immediate follow-up data-plane 401 right after a control-plane rotation must also
        // coalesce via `record_rotation` instead of rotating `rt-v2` unnecessarily.
        let follow_up = refresher.refresh_per_slot("vm-race").await;
        assert_eq!(
            follow_up,
            gateway_upstream::CodexAccessRefreshOutcome::Rotated
        );
        assert_eq!(oauth_hits.load(Ordering::SeqCst), 1);

        // Account switch while waiting on the shared lock returns 409 account_changed without
        // touching OAuth.
        let guard = refresher.slot_lock("vm-race").lock_owned().await;
        let switched_vm = json!({
            "id": "vm-race",
            "platform": "openai",
            "codex": { "chatgpt_account_id": "acct-2" },
        });
        let JsValue::Object(switched_obj) = from_serde(&switched_vm) else {
            unreachable!();
        };
        vm_store.write("vm-race", &switched_obj).unwrap();
        write_codex_accounts(
            &dir,
            "vm-race",
            &[json!({
                "access_token": "at-acct2",
                "refresh_token": "rt-acct2",
                "chatgpt_account_id": "acct-2",
            })],
        )
        .unwrap();
        drop(guard);
        let switch_err = refresh_codex_slot_tokens_per_slot(
            &dir, &vm_store, None, &refresher, "vm-race", &vm, "at-v2", "rt-v2", None, None,
        )
        .await
        .err();
        assert_eq!(switch_err, Some(("account_changed".to_owned(), 409)));
        assert_eq!(oauth_hits.load(Ordering::SeqCst), 1);

        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
