use super::authlink::{codex_err_response, normalize_oauth_flavor, proxy_mismatch};
use super::commit::{CommitArgs, commit_imported_oauth};
use super::edit::{is_sub2api_account_export, sub2api_account_to_oauth};
use super::import::finalize_codex_credential_commit;
use super::port::Grant;
use super::{actor_of, commit_ctx, err, msg, ok, read_existing, st, summary};
use crate::acl::PanelRole;
use crate::auth::AuthContext;
use crate::body::read_json_body;
use crate::handlers::RequestMeta;
use crate::handlers::slots::js::{path, string_or_empty, trim, truthy};
use crate::handlers::slots::lifecycle::{
    attach_supplier, public_allocated_proxy, public_vm_boot_view, start_bound,
};
use crate::handlers::slots::list::service;
use crate::handlers::slots::patch::{
    normalize_auth_scheme, parse_active_hours, parse_quota_override, parse_schedule_level,
    parse_subscription_expires_at, run_patch, strict_integer,
};
use crate::handlers::slots::summary::{normalize_owner, valid_timezone};
use crate::response::json;
use crate::state::PanelState;
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::LazyLock;
use vm2_oauth::mode::looks_like_console_api_key;
use vm2_oauth::setup_token::{SETUP_TOKEN_FLAVOR, looks_like_official_setup_token};
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::{from_serde, to_serde};
use vm2_slot::lifecycle::create::{Caller, CreateSpec};
use vm2_slot::lifecycle::{SlotCmd, StartBy};

const DRAFT_TTL_MS: i64 = 15 * 60 * 1000;
const MAX_DRAFTS: usize = 128;
const SIWC_UNSUPPORTED_CODE: &str = "siwc_not_supported";
const SIWC_UNSUPPORTED_MESSAGE: &str =
    "账号导入仅支持普通 Codex / Claude 账号；SIWC 请使用专用的 SIWC 授权入口";

fn has_siwc_marker(v: &Value) -> bool {
    if crate::handlers::siwc_terms::is_siwc_request(v) {
        return true;
    }
    [
        "flavor",
        "type",
        "mode",
        "credential_mode",
        "import_mode",
        "source",
        "authenticationKind",
        "authentication_kind",
    ]
    .iter()
    .filter_map(|key| v.get(*key).and_then(Value::as_str))
    .any(|val| val.trim().eq_ignore_ascii_case("siwc"))
}

fn contains_siwc_payload(v: &Value, depth: usize) -> bool {
    if depth > 6 {
        return false;
    }
    match v {
        Value::Object(map) => {
            if has_siwc_marker(v) || map.contains_key("ext_agent_host_id") {
                return true;
            }
            map.values()
                .any(|child| contains_siwc_payload(child, depth + 1))
        }
        Value::Array(items) => items
            .iter()
            .any(|item| contains_siwc_payload(item, depth + 1)),
        Value::String(s) => {
            let trimmed = s.trim();
            if (trimmed.starts_with('{') || trimmed.starts_with('['))
                && let Ok(parsed) = serde_json::from_str::<Value>(trimmed)
            {
                return contains_siwc_payload(&parsed, depth + 1);
            }
            false
        }
        _ => false,
    }
}

fn siwc_not_supported() -> Response {
    err(400, SIWC_UNSUPPORTED_CODE, SIWC_UNSUPPORTED_MESSAGE)
}

fn random_hex_16() -> String {
    let mut bytes = [0u8; 16];
    let _ = getrandom::getrandom(&mut bytes);
    hex::encode(bytes)
}

fn codex_scope(scope: &str, proxy_id: Option<&str>, target: &Value) -> String {
    use sha2::{Digest, Sha256};
    let key = json!([scope, proxy_id, target]).to_string();
    format!("draft-{}", hex::encode(Sha256::digest(key.as_bytes())))
}

fn codex_target(
    cx: &super::CommitCtx,
    auth: &AuthContext,
    body: &Value,
) -> Result<Value, Response> {
    let Some(id) = opt_str(body.get("target_vm_id")) else {
        return Ok(Value::Null);
    };
    let Some(vm) = read_existing(cx, &id) else {
        return Err(super::vm_not_found());
    };
    if super::import::user_misses(auth, Some(&vm)) || !vm2_slot::kind::is_codex_vm(&from_serde(&vm))
    {
        return Err(super::vm_not_found());
    }
    let bound = vm.pointer("/proxy/id").cloned().unwrap_or(Value::Null);
    if body.get("previous_proxy_id") != Some(&bound) {
        return Err(proxy_mismatch());
    }
    Ok(json!([id, bound]))
}

#[derive(Clone, Debug)]
pub enum DraftSecret {
    Claude { grant: Grant, source: String },
    Codex { tokens_json: Value, source: String },
}

#[derive(Clone, Debug)]
pub struct AuthDraft {
    pub draft_id: String,
    pub platform: String,
    pub credential_kind: String,
    pub owner_user_id: Option<String>,
    pub caller_role: String,
    pub proxy_id: Option<String>,
    pub target: Value,
    pub proxy_url: String,
    pub profile: Value,
    pub secret: DraftSecret,
    pub created_at_ms: i64,
    pub expires_at_ms: i64,
}

#[derive(Default)]
pub struct AuthDraftStore {
    inner: Mutex<HashMap<String, AuthDraft>>,
}

impl AuthDraftStore {
    pub fn insert(&self, draft: AuthDraft, now_ms: i64) {
        let mut g = self.inner.lock();
        g.retain(|_, d| d.expires_at_ms > now_ms);
        if g.len() >= MAX_DRAFTS {
            if let Some(oldest) = g
                .iter()
                .min_by_key(|(_, d)| d.created_at_ms)
                .map(|(k, _)| k.clone())
            {
                g.remove(&oldest);
            }
        }
        g.insert(draft.draft_id.clone(), draft);
    }

    pub fn peek_verified(
        &self,
        draft_id: &str,
        owner_user_id: Option<&str>,
        caller_role: &str,
        expected_platform: Option<&str>,
        now_ms: i64,
    ) -> Result<AuthDraft, (u16, &'static str, &'static str)> {
        let mut g = self.inner.lock();
        g.retain(|_, d| d.expires_at_ms > now_ms);
        let Some(draft) = g.get(draft_id) else {
            return Err((
                404,
                "draft_expired",
                "授权草稿不存在或已过期，请重新执行 OAuth 认证",
            ));
        };
        let same_caller =
            draft.caller_role == caller_role && draft.owner_user_id.as_deref() == owner_user_id;
        if !same_caller {
            return Err((403, "draft_owner_mismatch", "该授权草稿不属于当前操作账号"));
        }
        if let Some(plat) = expected_platform
            && !plat.is_empty()
            && draft.platform != plat
        {
            return Err((
                400,
                "draft_platform_mismatch",
                "授权草稿平台与当前所选平台不一致",
            ));
        }
        Ok(draft.clone())
    }

    /// Atomically verifies and removes a draft under one lock so concurrent submits cannot double-consume.
    pub fn take_verified(
        &self,
        draft_id: &str,
        owner_user_id: Option<&str>,
        caller_role: &str,
        expected_platform: Option<&str>,
        now_ms: i64,
    ) -> Result<AuthDraft, (u16, &'static str, &'static str)> {
        let mut g = self.inner.lock();
        g.retain(|_, d| d.expires_at_ms > now_ms);
        let Some(draft) = g.get(draft_id) else {
            return Err((
                404,
                "draft_expired",
                "授权草稿不存在或已过期，请重新执行 OAuth 认证",
            ));
        };
        let same_caller =
            draft.caller_role == caller_role && draft.owner_user_id.as_deref() == owner_user_id;
        if !same_caller {
            return Err((403, "draft_owner_mismatch", "该授权草稿不属于当前操作账号"));
        }
        if let Some(plat) = expected_platform
            && !plat.is_empty()
            && draft.platform != plat
        {
            return Err((
                400,
                "draft_platform_mismatch",
                "授权草稿平台与当前所选平台不一致",
            ));
        }
        g.remove(draft_id).ok_or((
            404,
            "draft_expired",
            "授权草稿不存在或已过期，请重新执行 OAuth 认证",
        ))
    }

    pub fn restore(&self, draft: AuthDraft, now_ms: i64) {
        if draft.expires_at_ms > now_ms {
            self.insert(draft, now_ms);
        }
    }
}

static AUTH_DRAFTS: LazyLock<AuthDraftStore> = LazyLock::new(AuthDraftStore::default);

fn normalize_platform(raw: Option<&Value>) -> Result<&'static str, &'static str> {
    let s = trim(&string_or_empty(raw)).to_ascii_lowercase();
    match s.as_str() {
        "" | "anthropic" | "claude" => Ok("anthropic"),
        "openai" | "codex" | "chatgpt" | "gpt" => Ok("openai"),
        _ => Err("仅支持 anthropic (Claude) 或 openai (Codex) 平台"),
    }
}

fn opt_str(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn suggested_name_from_email(email: Option<&str>, fallback: Option<&str>) -> Option<String> {
    if let Some(e) = email.map(str::trim).filter(|s| !s.is_empty()) {
        let local = e.split('@').next().unwrap_or(e).trim();
        let cleaned: String = local.chars().take(48).collect();
        if !cleaned.is_empty() {
            return Some(cleaned);
        }
    }
    fallback
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(48).collect())
}

pub fn extract_claude_non_secret_profile(
    oauth: &Value,
    proxy_id: Option<&str>,
    proxy_hint: Option<&str>,
    credential_kind: &str,
    source: &str,
) -> Value {
    let email = opt_str(oauth.get("email"));
    let account_uuid = opt_str(oauth.get("account_uuid"))
        .or_else(|| opt_str(oauth.get("accountUuid")))
        .or_else(|| opt_str(oauth.pointer("/account/uuid")));
    let org_uuid = opt_str(oauth.get("org_uuid"))
        .or_else(|| opt_str(oauth.get("orgUuid")))
        .or_else(|| opt_str(oauth.pointer("/organization/uuid")));
    let tier = opt_str(oauth.get("subscription_type"))
        .or_else(|| opt_str(oauth.get("account_tier")))
        .or_else(|| opt_str(oauth.get("plan_type")))
        .or_else(|| opt_str(oauth.pointer("/organization/subscription_type")));
    let sub_exp = opt_str(oauth.get("subscription_expires_at"))
        .or_else(|| opt_str(oauth.get("subscription_active_until")));
    let has_refresh = truthy(oauth.get("refresh_token")) || truthy(oauth.get("refreshToken"));
    let token_expires_at = oauth
        .get("expires_at")
        .or_else(|| oauth.get("expiresAt"))
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or(Value::Null);
    let scope = opt_str(oauth.get("scope"));
    let auth_scheme = opt_str(oauth.get("auth_scheme")).unwrap_or_else(|| {
        if credential_kind == "apikey" {
            "x_api_key".into()
        } else {
            "authorization_bearer".into()
        }
    });
    let suggested_name = suggested_name_from_email(email.as_deref(), account_uuid.as_deref());
    json!({
        "email": email,
        "suggested_name": suggested_name,
        "account_uuid": account_uuid,
        "org_uuid": org_uuid,
        "tier": tier,
        "plan_type": tier,
        "subscription_expires_at": sub_exp,
        "has_refresh": has_refresh,
        "token_expires_at": token_expires_at,
        "scope": scope,
        "auth_scheme": auth_scheme,
        "proxy_id": proxy_id,
        "proxy_hint": proxy_hint,
        "source": source,
    })
}

pub fn sanitize_codex_non_secret_profile(
    raw: &Value,
    proxy_id: Option<&str>,
    proxy_hint: Option<&str>,
) -> Value {
    let email = opt_str(raw.get("email"));
    let account_uuid =
        opt_str(raw.get("account_uuid")).or_else(|| opt_str(raw.get("chatgpt_account_id")));
    let org_uuid = opt_str(raw.get("org_uuid")).or_else(|| opt_str(raw.get("chatgpt_account_id")));
    let plan_type = opt_str(raw.get("plan_type")).or_else(|| opt_str(raw.get("chatgpt_plan_type")));
    let sub_exp = opt_str(raw.get("subscription_expires_at"))
        .or_else(|| opt_str(raw.get("chatgpt_subscription_active_until")));
    let has_refresh = raw.get("has_refresh") == Some(&Value::Bool(true));
    let token_expires_at = raw
        .get("token_expires_at")
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or(Value::Null);
    let suggested_name = suggested_name_from_email(email.as_deref(), account_uuid.as_deref());
    json!({
        "email": email,
        "suggested_name": suggested_name,
        "account_uuid": account_uuid,
        "org_uuid": org_uuid,
        "tier": plan_type,
        "plan_type": plan_type,
        "subscription_expires_at": sub_exp,
        "has_refresh": has_refresh,
        "token_expires_at": token_expires_at,
        "scope": Value::Null,
        "auth_scheme": Value::Null,
        "proxy_id": proxy_id,
        "proxy_hint": proxy_hint,
        "source": "codex-oauth",
    })
}

pub fn validate_account_config(
    config: &Map<String, Value>,
    is_codex: bool,
) -> Result<(), (u16, String, String)> {
    fn bad(code: &str, m: impl Into<String>) -> Result<(), (u16, String, String)> {
        Err((400, code.to_owned(), m.into()))
    }
    if let Some(name) = config.get("name")
        && !name.is_null()
        && let Err(m) = vm2_slot::slot_code::parse_vm_display_name(&from_serde(name))
    {
        return bad("invalid_name", m);
    }
    if let Some(exp) = config.get("subscription_expires_at")
        && let Err(m) = parse_subscription_expires_at(exp)
    {
        return bad("invalid_subscription_expires_at", m);
    }
    if let Some(hours) = config.get("active_hours")
        && let Err(m) = parse_active_hours(hours)
    {
        return bad("invalid_active_hours", m);
    }
    if let Some(tz) = config.get("timezone")
        && !tz.is_null()
        && !trim(&string_or_empty(Some(tz))).is_empty()
        && valid_timezone(Some(tz)).is_none()
    {
        return bad(
            "invalid_timezone",
            "时区必须是有效的 IANA 名称，如 Asia/Tokyo",
        );
    }
    if let Some(v) = config.get("max_concurrency").filter(|v| !v.is_null())
        && let Err(m) = strict_integer(v, 1.0, 256.0, "max_concurrency")
    {
        return bad("invalid_scheduling_value", m);
    }
    if let Some(v) = config.get("max_rpm").filter(|v| !v.is_null())
        && let Err(m) = strict_integer(v, 0.0, 1_000_000.0, "max_rpm")
    {
        return bad("invalid_scheduling_value", m);
    }
    if let Some(v) = config.get("session_slots").filter(|v| !v.is_null())
        && let Err(m) = strict_integer(v, 1.0, 20.0, "session_slots")
    {
        return bad("invalid_scheduling_value", m);
    }
    if let Some(v) = config.get("max_primary_sessions").filter(|v| !v.is_null())
        && let Err(m) = strict_integer(v, 1.0, 256.0, "max_primary_sessions")
    {
        return bad("invalid_scheduling_value", m);
    }
    if let Some(v) = config
        .get("max_subagents_per_session")
        .filter(|v| !v.is_null())
        && let Err(m) = strict_integer(v, 0.0, 256.0, "max_subagents_per_session")
    {
        return bad("invalid_scheduling_value", m);
    }
    if let Some(v) = config.get("ws_warm_target").filter(|v| !v.is_null()) {
        if !is_codex {
            return bad(
                "claude_ws_warm_forbidden",
                "Claude 槽不使用 Codex WS 预热目标",
            );
        }
        if let Err(m) = strict_integer(v, 0.0, 128.0, "ws_warm_target") {
            return bad("invalid_scheduling_value", m);
        }
    }
    if let Some(v) = config.get("max_sessions").filter(|v| !v.is_null()) {
        if !is_codex {
            return bad(
                "claude_max_sessions_forbidden",
                "Claude 槽不使用 OpenAI 会话容量上限",
            );
        }
        if let Err(m) = strict_integer(v, 0.0, 256.0, "max_sessions") {
            return bad("invalid_scheduling_value", m);
        }
    }
    if let Some(v) = config.get("weight").filter(|v| !v.is_null())
        && let Err(m) = strict_integer(v, 1.0, 100.0, "weight")
    {
        return bad("invalid_scheduling_value", m);
    }
    if let Some(level) = config.get("schedule_level")
        && let Err(m) = parse_schedule_level(level, is_codex)
    {
        return bad("invalid_schedule_level", m);
    }
    if let Some(q) = config.get("quota_override") {
        let parsed = match parse_quota_override(q) {
            Ok(v) => v,
            Err(m) => return bad("invalid_quota_override", m),
        };
        if let Value::Object(map) = &parsed {
            if is_codex
                && map
                    .keys()
                    .any(|k| k != "limit_5h" && k != "limit_7d" && k != "daily_image_limit")
            {
                return bad(
                    "gpt_quota_override_forbidden",
                    "GPT slots do not use Claude quota tiers",
                );
            }
            if !is_codex && map.contains_key("daily_image_limit") {
                return bad(
                    "claude_image_limit_forbidden",
                    "Claude slots do not use OpenAI daily image limits",
                );
            }
        }
    }
    if let Some(scheme) = config.get("auth_scheme").filter(|v| truthy(Some(v))) {
        let raw = string_or_empty(Some(scheme));
        let norm = normalize_auth_scheme(&raw);
        if norm != "authorization_bearer" && norm != "x_api_key" {
            return bad(
                "invalid_auth_scheme",
                "auth_scheme 仅支持 authorization_bearer 或 x_api_key",
            );
        }
    }
    if let Some(note) = config.get("note")
        && !note.is_null()
        && !note.is_string()
    {
        return bad("invalid_note", "note must be a string or null");
    }
    if let Some(sched) = config.get("schedulable")
        && !sched.is_boolean()
    {
        return bad("invalid_request", "schedulable must be a boolean");
    }
    if let Some(follow) = config.get("timezone_follow_proxy")
        && !follow.is_boolean()
    {
        return bad(
            "invalid_timezone_follow_proxy",
            "timezone_follow_proxy must be a boolean",
        );
    }
    if let Some(pid) = config.get("proxy_id")
        && !pid.is_null()
        && !pid.is_string()
    {
        return bad("invalid_proxy_id", "proxy_id must be a string or null");
    }
    if let Some(models) = config.get("allowed_models")
        && !models.is_null()
    {
        let valid_arr = models.as_array().is_some_and(|arr| {
            arr.iter()
                .all(|item| item.as_str().is_some_and(|s| !s.trim().is_empty()))
        });
        if !valid_arr {
            return bad(
                "invalid_allowed_models",
                "allowed_models must be null or an array of non-empty model strings",
            );
        }
    }
    Ok(())
}

fn extract_patch_body(config: &Map<String, Value>, is_codex: bool) -> Map<String, Value> {
    const ALLOWED_KEYS: &[&str] = &[
        "name",
        "subscription_expires_at",
        "active_hours",
        "timezone",
        "timezone_follow_proxy",
        "max_concurrency",
        "max_rpm",
        "session_slots",
        "max_primary_sessions",
        "max_subagents_per_session",
        "max_sessions",
        "ws_warm_target",
        "quota_override",
        "allowed_models",
        "auth_scheme",
        "schedule_level",
        "weight",
        "note",
        "schedulable",
        "supplier",
        "supplier_id",
        "supplier_name",
        "supplier_email",
        "supplier_tier",
        "external_source",
    ];
    let mut out = Map::new();
    for k in ALLOWED_KEYS {
        if let Some(v) = config.get(*k) {
            if matches!(*k, "max_sessions" | "ws_warm_target") && !is_codex {
                continue;
            }
            if *k == "session_slots" && is_codex {
                continue;
            }
            if *k == "auth_scheme" && (is_codex || !truthy(Some(v))) {
                continue;
            }
            if *k == "timezone" && trim(&string_or_empty(Some(v))).is_empty() {
                continue;
            }
            out.insert((*k).to_owned(), v.clone());
        }
    }
    out
}

pub async fn auth_url(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let cx = match commit_ctx(&state) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let body = match read_json_body(body, 16 * 1024).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    if has_siwc_marker(&body) {
        return siwc_not_supported();
    }
    let platform = match normalize_platform(body.get("platform")) {
        Ok(p) => p,
        Err(m) => return err(400, "invalid_platform", m),
    };
    let proxy_id = opt_str(body.get("proxy_id"));
    let resolved = match cx.rt.resolve_import_proxy_by_id(proxy_id.as_deref()) {
        Ok(r) => r,
        Err(e) => {
            return err(
                e.status,
                e.reason.as_deref().unwrap_or("proxy_required"),
                &e.message,
            );
        }
    };
    let scope_id = format!("draft-{}", random_hex_16());
    if platform == "openai" {
        let target = match codex_target(&cx, &auth, &body) {
            Ok(target) => target,
            Err(e) => return e,
        };
        let scope = codex_scope(&scope_id, resolved.proxy_id.as_deref(), &target);
        return match cx
            .rt
            .codex_generate_auth_url(&scope, &resolved.proxy_url, &body)
            .await
        {
            Ok(generated) => {
                let mut out = generated.as_object().cloned().unwrap_or_default();
                out.insert("vm_id".into(), json!(scope_id));
                out.insert("draft_scope_id".into(), json!(scope_id));
                out.insert("platform".into(), json!("openai"));
                out.insert("flavor".into(), json!("codex"));
                out.insert("proxy_id".into(), json!(resolved.proxy_id));
                out.insert("proxy_hint".into(), json!(resolved.proxy_hint));
                ok(Value::Object(out))
            }
            Err(e) => codex_err_response(e),
        };
    }
    let flavor_raw = opt_str(body.get("flavor")).unwrap_or_else(|| "cai".into());
    let flavor = normalize_oauth_flavor(&flavor_raw);
    if flavor == "claude_code" {
        return err(
            409,
            "native_login_required",
            "Claude Code 终端授权需要先创建槽位；请使用标准 OAuth 或 Setup Token 授权链接",
        );
    }
    match cx
        .rt
        .generate_auth_url(&scope_id, &resolved.proxy_url, &json!(flavor))
        .await
    {
        Ok(generated) => {
            let mut out = generated.as_object().cloned().unwrap_or_default();
            out.insert("draft_scope_id".into(), json!(scope_id));
            out.insert("platform".into(), json!("anthropic"));
            out.insert("flavor".into(), json!(flavor));
            out.insert("proxy_id".into(), json!(resolved.proxy_id));
            out.insert("proxy_hint".into(), json!(resolved.proxy_hint));
            ok(Value::Object(out))
        }
        Err(e) => err(
            400,
            e.code.as_deref().unwrap_or("generate_auth_url_failed"),
            &vm2_oauth::js::slice_utf16(&e.message, 240),
        ),
    }
}

pub async fn exchange(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let cx = match commit_ctx(&state) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let body = match read_json_body(body, 32 * 1024).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    if has_siwc_marker(&body) {
        return siwc_not_supported();
    }
    let platform = match normalize_platform(body.get("platform")) {
        Ok(p) => p,
        Err(m) => return err(400, "invalid_platform", m),
    };
    let draft_scope_id = opt_str(body.get("draft_scope_id")).unwrap_or_default();
    let session_id = opt_str(body.get("session_id"))
        .or_else(|| opt_str(body.get("sessionId")))
        .unwrap_or_default();
    let code = opt_str(body.get("code"))
        .or_else(|| opt_str(body.get("auth_code")))
        .or_else(|| opt_str(body.get("callback")))
        .or_else(|| opt_str(body.get("callback_url")))
        .unwrap_or_default();
    if code.is_empty() {
        return err(400, "code_required", "请粘贴授权回调链接或授权码");
    }
    let proxy_id = opt_str(body.get("proxy_id"));
    let resolved = match cx.rt.resolve_import_proxy_by_id(proxy_id.as_deref()) {
        Ok(r) => r,
        Err(e) => {
            return err(
                e.status,
                e.reason.as_deref().unwrap_or("proxy_required"),
                &e.message,
            );
        }
    };
    let now_ms = cx.now();
    let owner_user_id = normalize_owner(
        auth.user_id
            .as_ref()
            .map(|s| Value::String(s.clone()))
            .as_ref(),
    );
    let caller_role = auth.identity().role.as_str().to_owned();
    let draft_id = format!("draft_{}", random_hex_16());

    if platform == "openai" {
        if draft_scope_id.is_empty() || session_id.is_empty() {
            return err(
                400,
                "session_expired",
                "缺少授权会话信息，请重新生成授权链接",
            );
        }
        let target = match codex_target(&cx, &auth, &body) {
            Ok(target) => target,
            Err(e) => return e,
        };
        let scope = codex_scope(&draft_scope_id, resolved.proxy_id.as_deref(), &target);
        let exchanged = match cx
            .rt
            .draft_exchange_codex(&scope, &session_id, &code, &resolved.proxy_url)
            .await
        {
            Ok(v) => v,
            Err(e) if e.code == "session_vm_mismatch" => return proxy_mismatch(),
            Err(e) => return codex_err_response(e),
        };
        let tokens_json = exchanged.get("tokens_json").cloned().unwrap_or(Value::Null);
        if !tokens_json.is_object() {
            return err(502, "exchange_empty", "Codex OAuth 换票结果无效");
        }
        let profile = sanitize_codex_non_secret_profile(
            exchanged.get("profile").unwrap_or(&Value::Null),
            resolved.proxy_id.as_deref(),
            resolved.proxy_hint.as_deref(),
        );
        let draft = AuthDraft {
            draft_id: draft_id.clone(),
            platform: "openai".into(),
            credential_kind: "codex".into(),
            owner_user_id,
            caller_role,
            proxy_id: resolved.proxy_id.clone(),
            target,
            proxy_url: resolved.proxy_url,
            profile: profile.clone(),
            secret: DraftSecret::Codex {
                tokens_json,
                source: "codex_oauth".into(),
            },
            created_at_ms: now_ms,
            expires_at_ms: now_ms + DRAFT_TTL_MS,
        };
        AUTH_DRAFTS.insert(draft, now_ms);
        return ok(json!({
            "draft_id": draft_id,
            "expires_at": now_ms + DRAFT_TTL_MS,
            "platform": "openai",
            "credential_kind": "codex",
            "profile": profile,
        }));
    }

    let flavor_raw = opt_str(body.get("flavor")).unwrap_or_else(|| "cai".into());
    let flavor = normalize_oauth_flavor(&flavor_raw);
    let official_setup = looks_like_official_setup_token(&code);
    if !official_setup && (draft_scope_id.is_empty() || session_id.is_empty()) {
        return err(
            400,
            "session_expired",
            "缺少授权会话信息，请重新生成授权链接",
        );
    }
    let mut grant = match cx
        .rt
        .draft_exchange_claude(
            &draft_scope_id,
            &session_id,
            &code,
            &resolved.proxy_url,
            flavor,
        )
        .await
    {
        Ok(g) => g,
        Err(e) => {
            let code_s = e.code.as_deref().unwrap_or("");
            if matches!(
                code_s,
                "session_expired" | "session_vm_mismatch" | "code_required"
            ) {
                return err(400, code_s, &vm2_oauth::js::slice_utf16(&e.message, 240));
            }
            let (status, error) =
                vm2_oauth::oauth_auth::panel_import_error_payload(&e.message, e.code.as_deref());
            let status = if status == 500 { 502 } else { status };
            return json(st(status), &json!({ "ok": false, "error": error }));
        }
    };
    if !grant.oauth.is_object() {
        grant.oauth = json!({});
    }
    let oflavor = string_or_empty(grant.oauth.get("flavor"));
    let wants_setup =
        flavor == "setup_token" || oflavor == "setup_token" || oflavor == "setup-token";
    let credential_kind = if official_setup
        || oflavor == SETUP_TOKEN_FLAVOR
        || vm2_oauth::mode::is_official_setup_token_grant(&grant.oauth)
    {
        if let Some(m) = grant.oauth.as_object_mut() {
            m.insert("type".into(), json!("official-setup-token"));
            m.insert("mode".into(), json!("official-setup-token"));
        }
        "setup-token"
    } else if wants_setup {
        if let Some(m) = grant.oauth.as_object_mut() {
            m.insert("type".into(), json!("setup-token"));
            m.insert("mode".into(), json!("setup-token"));
            m.insert("oauth_registration".into(), json!("console"));
        }
        "setup-token"
    } else {
        "oauth"
    };
    if truthy(grant.oauth.get("access_token")) {
        grant.oauth = cx
            .rt
            .enrich_identity(grant.oauth, &resolved.proxy_url)
            .await;
    }
    let source = opt_str(grant.oauth.get("source")).unwrap_or_else(|| "oauth-auth-url".into());
    let profile = extract_claude_non_secret_profile(
        &grant.oauth,
        resolved.proxy_id.as_deref(),
        resolved.proxy_hint.as_deref(),
        credential_kind,
        &source,
    );
    let draft = AuthDraft {
        draft_id: draft_id.clone(),
        platform: "anthropic".into(),
        credential_kind: credential_kind.into(),
        owner_user_id,
        caller_role,
        proxy_id: resolved.proxy_id.clone(),
        target: Value::Null,
        proxy_url: resolved.proxy_url,
        profile: profile.clone(),
        secret: DraftSecret::Claude { grant, source },
        created_at_ms: now_ms,
        expires_at_ms: now_ms + DRAFT_TTL_MS,
    };
    AUTH_DRAFTS.insert(draft, now_ms);
    ok(json!({
        "draft_id": draft_id,
        "expires_at": now_ms + DRAFT_TTL_MS,
        "platform": "anthropic",
        "credential_kind": credential_kind,
        "profile": profile,
    }))
}

fn build_manual_claude_oauth(
    manual: &Value,
    existing: &Value,
    now_ms: i64,
) -> Result<Option<(Value, Option<String>, bool)>, Response> {
    let session_key = opt_str(manual.get("session_key"))
        .or_else(|| opt_str(manual.get("sessionKey")))
        .unwrap_or_default();
    let access_token = opt_str(manual.get("access_token"))
        .or_else(|| opt_str(manual.get("token")))
        .unwrap_or_default();
    let api_key_raw = opt_str(manual.get("api_key"))
        .or_else(|| opt_str(manual.get("apiKey")))
        .unwrap_or_default();
    let requested = opt_str(manual.get("type"))
        .or_else(|| opt_str(manual.get("credential_mode")))
        .unwrap_or_default()
        .to_ascii_lowercase();
    let export_doc = [manual.get("sub2api"), manual.get("account"), Some(manual)]
        .into_iter()
        .flatten()
        .find(|c| is_sub2api_account_export(Some(c), 0))
        .cloned();
    let key_probe = [&api_key_raw, &session_key, &access_token]
        .into_iter()
        .find(|s| !s.is_empty())
        .cloned()
        .unwrap_or_default();
    let wants_api_key = looks_like_console_api_key(Some(&json!(key_probe)))
        || requested == "apikey"
        || requested == "console";
    let inference = matches!(
        requested.as_str(),
        "inference" | "setup-token" | "setup_token"
    ) || opt_str(manual.get("scope"))
        .is_some_and(|s| s.eq_ignore_ascii_case("inference"));

    if !wants_api_key && session_key.is_empty() && export_doc.is_none() && access_token.is_empty() {
        return Ok(None);
    }
    if wants_api_key {
        let key = trim(&key_probe).to_owned();
        if !looks_like_console_api_key(Some(&json!(key))) {
            return Err(msg(400, "需要 sk-ant-api03-… Console API Key"));
        }
        let mut o = Map::new();
        o.insert("type".into(), json!("apikey"));
        o.insert("mode".into(), json!("apikey"));
        o.insert("api_key".into(), json!(key));
        o.insert("access_token".into(), json!(key));
        o.insert(
            "base_url".into(),
            manual
                .get("base_url")
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or(json!("https://api.anthropic.com")),
        );
        o.insert("source".into(), json!("console-api-key"));
        if let Some(s) = manual.get("auth_scheme").filter(|v| truthy(Some(v))) {
            o.insert("auth_scheme".into(), s.clone());
        }
        return Ok(Some((Value::Object(o), None, false)));
    }
    if !session_key.is_empty() {
        return Ok(Some((Value::Null, Some(session_key), inference)));
    }
    if let Some(doc) = &export_doc {
        return Ok(Some((
            sub2api_account_to_oauth(doc, existing, now_ms),
            None,
            inference,
        )));
    }
    let mut o = Map::new();
    o.insert("access_token".into(), json!(trim(&access_token)));
    o.insert(
        "refresh_token".into(),
        manual
            .get("refresh_token")
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(Value::Null),
    );
    o.insert(
        "expires_at".into(),
        manual
            .get("expires_at")
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(Value::Null),
    );
    o.insert(
        "email".into(),
        manual
            .get("email")
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(Value::Null),
    );
    o.insert(
        "account_uuid".into(),
        manual
            .get("account_uuid")
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(Value::Null),
    );
    o.insert(
        "org_uuid".into(),
        manual
            .get("org_uuid")
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(Value::Null),
    );
    let rt_text = opt_str(manual.get("refresh_token")).unwrap_or_default();
    if looks_like_official_setup_token(&access_token) || (inference && rt_text.is_empty()) {
        o.insert("type".into(), json!("official-setup-token"));
        o.insert("mode".into(), json!("official-setup-token"));
        o.insert("refresh_token".into(), json!(""));
        o.insert("scope".into(), json!("user:inference"));
        o.insert("source".into(), json!("claude-setup-token"));
        if !truthy(o.get("expires_at")) {
            o.insert(
                "expires_at".into(),
                json!(now_ms + 365 * 24 * 60 * 60 * 1000),
            );
        }
    } else if inference {
        o.insert("type".into(), json!("setup-token"));
        o.insert("mode".into(), json!("setup-token"));
        o.insert("source".into(), json!("claude-setup-token"));
    } else {
        o.insert("source".into(), json!("access-token"));
    }
    if let Some(s) = manual.get("auth_scheme").filter(|v| truthy(Some(v))) {
        o.insert("auth_scheme".into(), s.clone());
    }
    Ok(Some((Value::Object(o), None, inference)))
}

pub async fn commit(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
    token: Option<Extension<crate::IntegrationTokenId>>,
    body: Body,
) -> Response {
    let Some(svc) = service(&state) else {
        return super::super::list::unavailable();
    };
    let cx = match commit_ctx(&state) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let body = match read_json_body(body, 1024 * 1024).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let target_vm_id = opt_str(body.get("target_vm_id"));
    let draft_id = opt_str(body.get("draft_id"));
    let create_obj = body
        .get("create")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let config_obj = body
        .get("config")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let manual_cred = body
        .get("manual_credential")
        .filter(|v| v.is_object())
        .cloned();
    if has_siwc_marker(&body)
        || body.get("create").is_some_and(has_siwc_marker)
        || body
            .get("manual_credential")
            .is_some_and(|manual| contains_siwc_payload(manual, 0))
    {
        return siwc_not_supported();
    }

    let existing_target = if let Some(ref tid) = target_vm_id {
        let Some(rec) = read_existing(&cx, tid) else {
            return err(404, "vm_not_found", "目标槽位不存在");
        };
        Some(rec)
    } else {
        None
    };
    let platform = if let Some(ref existing) = existing_target {
        if vm2_slot::kind::is_codex_vm(&from_serde(existing)) {
            "openai"
        } else {
            "anthropic"
        }
    } else {
        match normalize_platform(body.get("platform").or_else(|| create_obj.get("platform"))) {
            Ok(p) => p,
            Err(m) => return err(400, "invalid_platform", m),
        }
    };
    let is_codex = platform == "openai";

    if let Err((status, code, message)) = validate_account_config(&config_obj, is_codex) {
        return err(status, &code, &message);
    }
    let patch_map = extract_patch_body(&config_obj, is_codex);
    if target_vm_id.is_none()
        && draft_id.is_none()
        && create_obj.is_empty()
        && patch_map.is_empty()
        && manual_cred
            .as_ref()
            .and_then(Value::as_object)
            .is_none_or(Map::is_empty)
    {
        return err(400, "invalid_request", "请提供账号凭证、授权草稿或槽位配置");
    }

    let ident = auth.identity();
    let role = ident.role;
    let user_id = normalize_owner(
        auth.user_id
            .as_ref()
            .map(|s| Value::String(s.clone()))
            .as_ref(),
    );
    let now_ms = cx.now();
    let peeked_draft = if let Some(ref did) = draft_id {
        match AUTH_DRAFTS.peek_verified(
            did,
            user_id.as_deref(),
            role.as_str(),
            Some(platform),
            now_ms,
        ) {
            Ok(d) => Some(d),
            Err((s, c, m)) => return err(s, c, m),
        }
    } else {
        None
    };

    let requested = if existing_target.is_some() {
        config_obj.get("proxy_id")
    } else {
        create_obj.get("proxy_id")
    };
    let draft_proxy = peeked_draft.as_ref().and_then(|d| d.proxy_id.as_deref());
    if is_codex
        && let Some(draft) = &peeked_draft
        && !draft.target.is_null()
        && draft.target
            != json!([
                target_vm_id,
                existing_target
                    .as_ref()
                    .and_then(|vm| vm.pointer("/proxy/id"))
            ])
    {
        return proxy_mismatch();
    }
    if is_codex
        && let Some(target) = &existing_target
        && let Some(previous) = body.get("previous_proxy_id")
        && target.pointer("/proxy/id").unwrap_or(&Value::Null) != previous
    {
        return proxy_mismatch();
    }
    if is_codex
        && draft_proxy.is_some()
        && requested.is_some()
        && opt_str(requested).as_deref() != draft_proxy
    {
        return proxy_mismatch();
    }
    let expected = if is_codex {
        opt_str(requested).or_else(|| draft_proxy.map(str::to_owned))
    } else {
        None
    };
    let mut created_new = false;
    let mut allocated_proxy = Value::Null;
    let mut start_error = Value::Null;
    let mut proxy_error = Value::Null;
    let vm_id: String = if let Some(tid) = target_vm_id {
        tid
    } else {
        let Some(create_rt) = svc.create_runtime.clone() else {
            return err(
                503,
                "slot_create_unavailable",
                "slot create runtime not configured",
            );
        };
        let mut create_body = create_obj.clone();
        create_body.insert("platform".into(), json!(platform));
        if expected.is_some() {
            create_body.insert("require_proxy".into(), json!(true));
            create_body.insert("auto_allocate_proxy".into(), json!(false));
        }
        if let Some(name) = config_obj.get("name").filter(|v| truthy(Some(v))) {
            create_body
                .entry("name".to_owned())
                .or_insert_with(|| name.clone());
        }
        if !create_body.contains_key("proxy_id")
            && let Some(pid) = peeked_draft.as_ref().and_then(|d| d.proxy_id.clone())
        {
            create_body.insert("proxy_id".into(), json!(pid));
        }
        // Delay start until after credential commit and `run_patch` so the slot boots with all settings written.
        create_body.insert("start".into(), json!(false));
        let body_owner = normalize_owner(create_body.get("owner_user_id"));
        if role == PanelRole::Admin {
            let mut supplier_check = create_body.clone();
            for k in [
                "supplier",
                "supplier_id",
                "supplier_name",
                "supplier_email",
                "supplier_tier",
                "external_source",
            ] {
                if let Some(v) = config_obj.get(k) {
                    supplier_check.insert(k.to_owned(), v.clone());
                }
            }
            if let Err((s, c, m)) =
                create_rt.check_supplier(&Value::Object(supplier_check), body_owner.as_deref())
            {
                return err(s, &c, &m);
            }
        }
        let js_body = match from_serde(&Value::Object(create_body.clone())) {
            JsValue::Object(o) => o,
            _ => JsObject::new(),
        };
        let bind = auth.is_master_kind()
            || (!auth.has_api_key_kind()
                && role == PanelRole::Admin
                && ident.user.as_deref().is_some_and(|u| !u.is_empty())
                && meta.same_origin_post(state.config.base_url.as_deref()));
        let caller = Caller {
            role: role.as_str().to_owned(),
            user_id: user_id.clone(),
            bind_subscription: bind,
            integration_token_id: token.map(|Extension(t)| t.0),
        };
        let spec = CreateSpec {
            requested_id: create_body
                .get("id")
                .filter(|v| truthy(Some(v)))
                .map(|v| super::super::js::string(Some(v))),
            historic_ids: create_rt.historic_ids().await,
            ..CreateSpec::default()
        };
        if let Some(raw_id) = &spec.requested_id
            && is_codex
        {
            let sanitized = vm2_slot::lifecycle::create::sanitize_requested_id(raw_id);
            let occupied = match create_rt.codex_id_in_use(&sanitized).await {
                Ok(found) => found || spec.historic_ids.contains(&sanitized),
                Err(m) => return err(503, "codex_check_failed", &m),
            };
            if occupied {
                return err(409, "vm_id_exists", "vm id exists");
            }
        }
        let factory = create_rt.factory(&js_body, caller).await;
        let done = match cx.lc.create(spec, factory.as_ref()).await {
            Ok(d) => d,
            Err(e) => return err(e.status, &e.code, &e.message),
        };
        drop(factory);
        let new_id = done
            .extra
            .get("id")
            .map(JsValue::to_js_string)
            .unwrap_or_default();
        if new_id.is_empty() {
            return err(500, "slot_create_failed", "新建槽位未返回有效 ID");
        }
        created_new = true;
        if let Some(vm_val) = done
            .vm
            .as_ref()
            .map(|o| to_serde(&JsValue::Object(o.clone())))
        {
            let row = vm_val
                .get("proxy")
                .and_then(|p| p.get("id"))
                .and_then(Value::as_str)
                .and_then(|pid| create_rt.exit_row(&new_id, pid));
            if let Some(p) = vm_val
                .get("proxy")
                .filter(|p| p.get("id").is_some_and(|i| truthy(Some(i))))
            {
                allocated_proxy = public_allocated_proxy(Some(p), row.as_ref());
            }
        }
        if let Some(v) = done.extra.get("start_error").filter(|v| v.truthy()) {
            start_error = to_serde(v);
        }
        if let Some(v) = done.extra.get("proxy_error").filter(|v| v.truthy()) {
            proxy_error = to_serde(v);
        }
        if role == PanelRole::Admin {
            let owner =
                read_existing(&cx, &new_id).and_then(|v| normalize_owner(v.get("owner_user_id")));
            let _ = create_rt.apply_supplier(
                &new_id,
                &Value::Object(config_obj.clone()),
                owner.as_deref(),
            );
        }
        new_id
    };

    // Rollback must pass `force: false`: `delete_route` rejects `force: true` on local slots.
    let rollback_actor = actor_of(&auth);
    let rollback_new_slot = |lc: std::sync::Arc<vm2_slot::lifecycle::SlotLifecycle>,
                             id: String,
                             actor: String| async move {
        if let Err(e) = lc
            .execute(
                &id,
                SlotCmd::Delete {
                    force: false,
                    actor,
                },
            )
            .await
        {
            tracing::warn!(
                vm_id = %id,
                code = %e.code,
                message = %e.message,
                "account-import rollback failed to delete newly created slot"
            );
        }
    };

    // Commit credential before `run_patch` so subscription expiry, `auth_scheme`, tier, and `schedulable` bind to the new identity.
    let mut credential_committed = false;
    let mut oauth_email = Value::Null;
    let mut official_cc_bootstrap = Value::Null;
    let mut draft_backup_for_rollback: Option<AuthDraft> = None;
    let mut existing = match read_existing(&cx, &vm_id) {
        Some(v) => v,
        None => return err(404, "vm_not_found", "槽位不存在"),
    };

    // Rebind exit proxy before credential commit on existing slots so `require_slot_proxy` uses the new proxy.
    if !created_new && let Some(req_pid) = opt_str(config_obj.get("proxy_id")) {
        let cur_pid = opt_str(path(Some(&existing), &["proxy", "id"]))
            .or_else(|| opt_str(existing.get("proxy_id")));
        if cur_pid.as_deref() != Some(req_pid.as_str()) {
            let rebind_resp = {
                let lc = cx.lc.clone();
                let lc2 = lc.clone();
                let svc2 = svc.clone();
                let rt = svc.patch_runtime.clone();
                let id2 = vm_id.clone();
                let state2 = state.clone();
                let meta2 = meta.clone();
                let auth2 = auth.clone();
                lc.exec
                    .run(&vm_id, move || async move {
                        run_patch(
                            &state2,
                            &svc2,
                            &lc2,
                            rt.as_deref(),
                            &id2,
                            json!({ "proxy_id": req_pid }),
                            role,
                            &meta2,
                            &auth2,
                        )
                        .await
                    })
                    .await
            };
            match rebind_resp {
                Ok(resp) if !resp.status().is_success() => return resp,
                Err(e) => return err(409, "migration_busy", &e.to_string()),
                _ => {
                    if let Some(latest) = read_existing(&cx, &vm_id) {
                        existing = latest;
                    }
                }
            }
        }
    }

    if let Some(id) = expected.as_deref()
        && (existing.pointer("/proxy/id").and_then(Value::as_str) != Some(id)
            || cx.rt.proxy_desynced(&existing)
            || (created_new && allocated_proxy.get("id").and_then(Value::as_str) != Some(id)))
    {
        if created_new {
            rollback_new_slot(cx.lc.clone(), vm_id, rollback_actor.clone()).await;
        }
        return proxy_mismatch();
    }

    if let Some(did) = draft_id {
        let draft = match AUTH_DRAFTS.take_verified(
            &did,
            user_id.as_deref(),
            role.as_str(),
            Some(platform),
            cx.now(),
        ) {
            Ok(d) => d,
            Err((s, c, m)) => {
                if created_new {
                    rollback_new_slot(cx.lc.clone(), vm_id, rollback_actor.clone()).await;
                }
                return err(s, c, m);
            }
        };
        let draft_backup = draft.clone();
        match draft.secret {
            DraftSecret::Claude { mut grant, source } => {
                if let Some(scheme) = config_obj.get("auth_scheme").filter(|v| truthy(Some(v)))
                    && let Some(m) = grant.oauth.as_object_mut()
                {
                    m.insert("auth_scheme".into(), scheme.clone());
                }
                let committed = commit_imported_oauth(
                    &cx,
                    &mut existing,
                    CommitArgs {
                        vm_id: vm_id.clone(),
                        oauth: grant.oauth,
                        source: source.clone(),
                        name: config_obj.get("name").cloned(),
                        skip_official_cc: false,
                        actor: actor_of(&auth),
                        load_source: source,
                        attempt: grant.attempt,
                        from_native_login: false,
                        force_overwrite: true,
                        allow_duplicate_refresh: false,
                    },
                )
                .await;
                if !committed.ok {
                    AUTH_DRAFTS.restore(draft_backup, cx.now());
                    if created_new {
                        rollback_new_slot(cx.lc.clone(), vm_id, rollback_actor.clone()).await;
                    }
                    return json(
                        st(committed.status.unwrap_or(502)),
                        &json!({ "ok": false, "error": committed.error }),
                    );
                }
                draft_backup_for_rollback = Some(draft_backup);
                credential_committed = true;
                oauth_email = path(Some(&existing), &["claude", "email"])
                    .cloned()
                    .unwrap_or(Value::Null);
                if truthy(Some(&committed.official_cc_bootstrap)) {
                    official_cc_bootstrap = committed.official_cc_bootstrap;
                }
            }
            DraftSecret::Codex {
                tokens_json,
                source,
            } => {
                let import_body = json!({
                    "vm_id": vm_id,
                    "type": "codex",
                    "mode": "json",
                    "auth_json": tokens_json,
                });
                let proxy_url = match cx.rt.require_slot_proxy(&existing, &import_body) {
                    Ok(u) if u != draft_backup.proxy_url => {
                        AUTH_DRAFTS.restore(draft_backup, cx.now());
                        if created_new {
                            rollback_new_slot(cx.lc.clone(), vm_id, rollback_actor.clone()).await;
                        }
                        return proxy_mismatch();
                    }
                    Ok(u) => u,
                    Err(r) => {
                        AUTH_DRAFTS.restore(draft_backup, cx.now());
                        if created_new {
                            rollback_new_slot(cx.lc.clone(), vm_id, rollback_actor.clone()).await;
                        }
                        return err(
                            r.status,
                            r.reason.as_deref().unwrap_or("proxy_required"),
                            &r.message,
                        );
                    }
                };
                let actor = actor_of(&auth);
                match cx
                    .rt
                    .codex_import_credential(&existing, &import_body, &proxy_url, &actor)
                    .await
                {
                    Ok(mut data) => {
                        finalize_codex_credential_commit(
                            &cx,
                            &vm_id,
                            &existing,
                            &import_body,
                            &proxy_url,
                            actor,
                            source,
                            &mut data,
                        );
                        draft_backup_for_rollback = Some(draft_backup);
                        credential_committed = true;
                        if let Some(latest) = read_existing(&cx, &vm_id) {
                            existing = latest;
                        }
                        oauth_email = path(Some(&existing), &["codex", "email"])
                            .cloned()
                            .unwrap_or(Value::Null);
                    }
                    Err(e) => {
                        AUTH_DRAFTS.restore(draft_backup, cx.now());
                        if created_new {
                            rollback_new_slot(cx.lc.clone(), vm_id, rollback_actor.clone()).await;
                        }
                        return codex_err_response(e);
                    }
                }
            }
        }
    } else if let Some(manual) = manual_cred {
        if is_codex {
            let mut import_body = manual.as_object().cloned().unwrap_or_default();
            import_body.insert("vm_id".into(), json!(vm_id));
            import_body
                .entry("type".to_owned())
                .or_insert_with(|| json!("codex"));
            let import_val = Value::Object(import_body);
            let proxy_url = match cx.rt.require_slot_proxy(&existing, &import_val) {
                Ok(u) => u,
                Err(r) => {
                    if created_new {
                        rollback_new_slot(cx.lc.clone(), vm_id, rollback_actor.clone()).await;
                    }
                    return err(
                        r.status,
                        r.reason.as_deref().unwrap_or("proxy_required"),
                        &r.message,
                    );
                }
            };
            let actor = actor_of(&auth);
            match cx
                .rt
                .codex_import_credential(&existing, &import_val, &proxy_url, &actor)
                .await
            {
                Ok(mut data) => {
                    finalize_codex_credential_commit(
                        &cx,
                        &vm_id,
                        &existing,
                        &import_val,
                        &proxy_url,
                        actor,
                        "account_import_manual".into(),
                        &mut data,
                    );
                    credential_committed = true;
                    if let Some(latest) = read_existing(&cx, &vm_id) {
                        existing = latest;
                    }
                    oauth_email = path(Some(&existing), &["codex", "email"])
                        .cloned()
                        .unwrap_or(Value::Null);
                }
                Err(e) => {
                    if created_new {
                        rollback_new_slot(cx.lc.clone(), vm_id, rollback_actor.clone()).await;
                    }
                    return codex_err_response(e);
                }
            }
        } else {
            let built = match build_manual_claude_oauth(&manual, &existing, cx.now()) {
                Ok(v) => v,
                Err(resp) => {
                    if created_new {
                        rollback_new_slot(cx.lc.clone(), vm_id, rollback_actor.clone()).await;
                    }
                    return resp;
                }
            };
            if let Some((mut oauth, session_key_opt, inference)) = built {
                let proxy_url = match cx.rt.require_slot_proxy(&existing, &manual) {
                    Ok(u) => u,
                    Err(r) => {
                        if created_new {
                            rollback_new_slot(cx.lc.clone(), vm_id, rollback_actor.clone()).await;
                        }
                        return err(
                            r.status,
                            r.reason.as_deref().unwrap_or("proxy_required"),
                            &r.message,
                        );
                    }
                };
                let mut attempt = None;
                let mut from_vm = false;
                if let Some(sk) = session_key_opt {
                    match cx
                        .rt
                        .session_key_to_oauth(&existing, trim(&sk), inference)
                        .await
                    {
                        Ok(g) => {
                            from_vm = !g.on_controller;
                            attempt = g.attempt;
                            oauth = g.oauth;
                            if inference && let Some(m) = oauth.as_object_mut() {
                                m.insert("type".into(), json!("setup-token"));
                                m.insert("mode".into(), json!("setup-token"));
                                m.insert("oauth_registration".into(), json!("console"));
                            }
                        }
                        Err(e) => {
                            if created_new {
                                rollback_new_slot(cx.lc.clone(), vm_id, rollback_actor.clone())
                                    .await;
                            }
                            let (status, error) = vm2_oauth::oauth_auth::panel_import_error_payload(
                                &e.message,
                                e.code.as_deref(),
                            );
                            return json(st(status), &json!({ "ok": false, "error": error }));
                        }
                    }
                }
                if let Some(scheme) = config_obj.get("auth_scheme").filter(|v| truthy(Some(v)))
                    && let Some(m) = oauth.as_object_mut()
                {
                    m.insert("auth_scheme".into(), scheme.clone());
                }
                let is_api_key = opt_str(oauth.get("type")).as_deref() == Some("apikey");
                if truthy(oauth.get("access_token"))
                    && !is_api_key
                    && (!from_vm || (!truthy(oauth.get("email")) && !proxy_url.is_empty()))
                {
                    oauth = cx.rt.enrich_identity(oauth, &proxy_url).await;
                }
                let source =
                    opt_str(oauth.get("source")).unwrap_or_else(|| "account-import-manual".into());
                let committed = commit_imported_oauth(
                    &cx,
                    &mut existing,
                    CommitArgs {
                        vm_id: vm_id.clone(),
                        oauth,
                        source: source.clone(),
                        name: config_obj.get("name").cloned(),
                        skip_official_cc: false,
                        actor: actor_of(&auth),
                        load_source: source,
                        attempt,
                        from_native_login: false,
                        force_overwrite: true,
                        allow_duplicate_refresh: false,
                    },
                )
                .await;
                if !committed.ok {
                    if created_new {
                        rollback_new_slot(cx.lc.clone(), vm_id, rollback_actor.clone()).await;
                    }
                    return json(
                        st(committed.status.unwrap_or(502)),
                        &json!({ "ok": false, "error": committed.error }),
                    );
                }
                credential_committed = true;
                oauth_email = path(Some(&existing), &["claude", "email"])
                    .cloned()
                    .unwrap_or(Value::Null);
                if truthy(Some(&committed.official_cc_bootstrap)) {
                    official_cc_bootstrap = committed.official_cc_bootstrap;
                }
            }
        }
    }

    if !patch_map.is_empty() {
        let patch_resp = {
            let lc = cx.lc.clone();
            let lc2 = lc.clone();
            let svc2 = svc.clone();
            let rt = svc.patch_runtime.clone();
            let id2 = vm_id.clone();
            let state2 = state.clone();
            let meta2 = meta.clone();
            let auth2 = auth.clone();
            lc.exec
                .run(&vm_id, move || async move {
                    run_patch(
                        &state2,
                        &svc2,
                        &lc2,
                        rt.as_deref(),
                        &id2,
                        Value::Object(patch_map),
                        role,
                        &meta2,
                        &auth2,
                    )
                    .await
                })
                .await
        };
        match patch_resp {
            Ok(resp) if !resp.status().is_success() => {
                if created_new {
                    if let Some(backup) = draft_backup_for_rollback {
                        AUTH_DRAFTS.restore(backup, cx.now());
                    }
                    rollback_new_slot(cx.lc.clone(), vm_id, rollback_actor.clone()).await;
                }
                return resp;
            }
            Err(e) => {
                if created_new {
                    if let Some(backup) = draft_backup_for_rollback {
                        AUTH_DRAFTS.restore(backup, cx.now());
                    }
                    rollback_new_slot(cx.lc.clone(), vm_id, rollback_actor.clone()).await;
                }
                return err(409, "migration_busy", &e.to_string());
            }
            _ => {
                if let Some(latest) = read_existing(&cx, &vm_id) {
                    existing = latest;
                }
            }
        }
    }

    let wants_start = create_obj.get("start") == Some(&Value::Bool(true))
        || config_obj.get("start") == Some(&Value::Bool(true));
    if created_new && wants_start {
        let bind_sub = auth.is_master_kind()
            || (!auth.has_api_key_kind()
                && role == PanelRole::Admin
                && ident.user.as_deref().is_some_and(|u| !u.is_empty())
                && meta.same_origin_post(state.config.base_url.as_deref()));
        if let Err(e) = start_bound(
            &cx.lc,
            &vm_id,
            SlotCmd::Start {
                by: StartBy::Start,
                bind_subscription: bind_sub,
                actor: rollback_actor,
            },
            expected,
        )
        .await
        {
            start_error = json!(e.message);
        }
        if let Some(latest) = read_existing(&cx, &vm_id) {
            existing = latest;
        }
    }

    let tag = cx.rt.supplier_tag(&vm_id);
    let vm_summary = summary(&cx, &existing);
    let vm_view = if created_new {
        attach_supplier(public_vm_boot_view(&vm_summary), tag.as_ref())
    } else {
        attach_supplier(vm_summary, tag.as_ref())
    };
    let mut out = json!({
        "vm": vm_view,
        "created_new": created_new,
        "credential_committed": credential_committed,
        "oauth_email": oauth_email,
        "official_cc_bootstrap": official_cc_bootstrap,
        "allocated_proxy": allocated_proxy,
    });
    if truthy(Some(&start_error)) {
        out["start_error"] = start_error;
    }
    if truthy(Some(&proxy_error)) {
        out["proxy_error"] = proxy_error;
    }
    ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_draft(id: &str, owner: Option<&str>, role: &str, platform: &str, exp: i64) -> AuthDraft {
        AuthDraft {
            draft_id: id.into(),
            platform: platform.into(),
            credential_kind: "oauth".into(),
            owner_user_id: owner.map(str::to_owned),
            caller_role: role.into(),
            proxy_id: Some("px-1".into()),
            target: Value::Null,
            proxy_url: "socks5://127.0.0.1:1080".into(),
            profile: json!({ "email": "alice@example.com" }),
            secret: DraftSecret::Claude {
                grant: Grant {
                    oauth: json!({
                        "access_token": "secret-access-token-xyz",
                        "refresh_token": "secret-refresh-token-xyz",
                        "email": "alice@example.com"
                    }),
                    on_controller: true,
                    attempt: None,
                },
                source: "oauth-auth-url".into(),
            },
            created_at_ms: exp - DRAFT_TTL_MS,
            expires_at_ms: exp,
        }
    }

    #[test]
    fn draft_store_enforces_caller_isolation_platform_match_ttl_and_single_use() {
        let store = AuthDraftStore::default();
        let now = 1_700_000_000_000i64;
        store.insert(
            mk_draft("d-1", Some("u-1"), "admin", "anthropic", now + 60_000),
            now,
        );

        let wrong_user = store.peek_verified("d-1", Some("u-2"), "admin", Some("anthropic"), now);
        assert_eq!(wrong_user.unwrap_err().1, "draft_owner_mismatch");

        let wrong_plat = store.peek_verified("d-1", Some("u-1"), "admin", Some("openai"), now);
        assert_eq!(wrong_plat.unwrap_err().1, "draft_platform_mismatch");

        let taken = store
            .take_verified("d-1", Some("u-1"), "admin", Some("anthropic"), now)
            .expect("owner can take draft");
        assert_eq!(taken.draft_id, "d-1");
        let second = store.take_verified("d-1", Some("u-1"), "admin", Some("anthropic"), now);
        assert_eq!(second.unwrap_err().1, "draft_expired");

        store.insert(
            mk_draft("d-exp", Some("u-1"), "admin", "anthropic", now + 1000),
            now,
        );
        let expired = store.peek_verified("d-exp", Some("u-1"), "admin", None, now + 2000);
        assert_eq!(expired.unwrap_err().1, "draft_expired");
    }

    #[test]
    fn non_secret_profile_extractors_never_leak_tokens_or_keys() {
        let claude_oauth = json!({
            "access_token": "sk-ant-oat01-SUPER-SECRET-TOKEN",
            "refresh_token": "sk-ant-ort01-SUPER-SECRET-REFRESH",
            "api_key": "sk-ant-api03-SECRET",
            "email": "edwardlewis@piplm.cloud",
            "account_uuid": "acct-uuid-1",
            "org_uuid": "org-uuid-1",
            "subscription_type": "pro",
            "expires_at": 1_800_000_000_000i64,
            "scope": "user:profile user:inference"
        });
        let profile = extract_claude_non_secret_profile(
            &claude_oauth,
            Some("px-134"),
            Some("#134 · 77.242.1.1:1080"),
            "oauth",
            "oauth-auth-url",
        );
        let serialized = serde_json::to_string(&profile).unwrap();
        assert!(!serialized.contains("SUPER-SECRET"));
        assert!(!serialized.contains("sk-ant-"));
        assert!(!serialized.contains("access_token"));
        assert!(!serialized.contains("refresh_token"));
        assert_eq!(profile["email"], json!("edwardlewis@piplm.cloud"));
        assert_eq!(profile["suggested_name"], json!("edwardlewis"));
        assert_eq!(profile["tier"], json!("pro"));
        assert_eq!(profile["has_refresh"], json!(true));

        let codex_raw = json!({
            "access_token": "eyJ-SECRET-ACCESS",
            "refresh_token": "rt_SECRET_REFRESH",
            "id_token": "eyJ-SECRET-ID",
            "email": "gpt@example.com",
            "chatgpt_account_id": "org-gpt-9",
            "chatgpt_plan_type": "team",
            "chatgpt_subscription_active_until": "2027-01-30T00:00:00Z",
            "has_refresh": true
        });
        let codex_profile =
            sanitize_codex_non_secret_profile(&codex_raw, Some("px-2"), Some("US-1"));
        let codex_str = serde_json::to_string(&codex_profile).unwrap();
        assert!(!codex_str.contains("SECRET"));
        assert!(!codex_str.contains("access_token"));
        assert!(!codex_str.contains("refresh_token"));
        assert!(!codex_str.contains("id_token"));
        assert_eq!(codex_profile["email"], json!("gpt@example.com"));
        assert_eq!(codex_profile["plan_type"], json!("team"));
    }

    #[test]
    fn validate_account_config_rejects_invalid_fields_before_slot_creation() {
        let ok_claude = serde_json::from_value::<Map<String, Value>>(json!({
            "name": "prod-max-01",
            "subscription_expires_at": "2027-02-01",
            "active_hours": { "start": "08:00", "end": "23:00", "timezone": "Asia/Shanghai", "days": [1,2,3,4,5] },
            "max_concurrency": 4,
            "max_rpm": 12,
            "session_slots": 3,
            "quota_override": { "limit_5h": 0.9, "limit_7d": 0.85, "daily_session_limit": 42 },
            "schedule_level": 5,
            "auth_scheme": "authorization_bearer"
        }))
        .unwrap();
        assert!(validate_account_config(&ok_claude, false).is_ok());

        let bad_hours = serde_json::from_value::<Map<String, Value>>(json!({
            "active_hours": { "start": "10:00", "end": "10:00" }
        }))
        .unwrap();
        assert_eq!(
            validate_account_config(&bad_hours, false).unwrap_err().1,
            "invalid_active_hours"
        );

        let codex_with_level = serde_json::from_value::<Map<String, Value>>(json!({
            "schedule_level": 10
        }))
        .unwrap();
        assert!(validate_account_config(&codex_with_level, true).is_ok());
        assert_eq!(
            extract_patch_body(&codex_with_level, true).get("schedule_level"),
            Some(&json!(10))
        );
        for bad_level in [json!(0), json!(11), json!(3.5)] {
            let cfg = serde_json::from_value::<Map<String, Value>>(json!({
                "schedule_level": bad_level
            }))
            .unwrap();
            assert_eq!(
                validate_account_config(&cfg, true).unwrap_err().1,
                "invalid_schedule_level"
            );
        }

        let claude_with_image_limit = serde_json::from_value::<Map<String, Value>>(json!({
            "quota_override": { "daily_image_limit": 10 }
        }))
        .unwrap();
        assert_eq!(
            validate_account_config(&claude_with_image_limit, false)
                .unwrap_err()
                .1,
            "claude_image_limit_forbidden"
        );

        let claude_with_gemini_scheme = serde_json::from_value::<Map<String, Value>>(json!({
            "auth_scheme": "x_goog_api_key"
        }))
        .unwrap();
        assert_eq!(
            validate_account_config(&claude_with_gemini_scheme, false)
                .unwrap_err()
                .1,
            "invalid_auth_scheme"
        );

        let bad_schedulable = serde_json::from_value::<Map<String, Value>>(json!({
            "schedulable": "yes"
        }))
        .unwrap();
        assert_eq!(
            validate_account_config(&bad_schedulable, false)
                .unwrap_err()
                .1,
            "invalid_request"
        );

        let bad_note = serde_json::from_value::<Map<String, Value>>(json!({
            "note": 123
        }))
        .unwrap();
        assert_eq!(
            validate_account_config(&bad_note, false).unwrap_err().1,
            "invalid_note"
        );

        let low_quota = serde_json::from_value::<Map<String, Value>>(json!({
            "quota_override": { "limit_5h": 0.2 }
        }))
        .unwrap();
        assert_eq!(
            validate_account_config(&low_quota, false).unwrap_err().1,
            "invalid_quota_override"
        );
    }

    #[test]
    fn draft_store_take_verified_is_atomic_under_concurrent_double_submit() {
        use std::sync::{Arc, Barrier};

        let store = Arc::new(AuthDraftStore::default());
        let now = 1_700_000_000_000i64;
        store.insert(
            mk_draft("d-race", Some("u-1"), "admin", "anthropic", now + 60_000),
            now,
        );

        let threads = 8usize;
        let barrier = Arc::new(Barrier::new(threads));
        let mut handles = Vec::with_capacity(threads);
        for _ in 0..threads {
            let s = Arc::clone(&store);
            let b = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                b.wait();
                s.take_verified("d-race", Some("u-1"), "admin", Some("anthropic"), now)
            }));
        }
        let mut successes = 0usize;
        let mut expired = 0usize;
        for h in handles {
            match h.join().unwrap() {
                Ok(_) => successes += 1,
                Err((404, "draft_expired", _)) => expired += 1,
                Err(other) => panic!("unexpected error: {other:?}"),
            }
        }
        assert_eq!(
            successes, 1,
            "exactly one concurrent commit may consume a single-use draft"
        );
        assert_eq!(expired, threads - 1);
    }

    #[tokio::test]
    async fn account_import_http_e2e_oauth_draft_commit_patch_replay_and_rollback() {
        use crate::IntegrationDelegated;
        use crate::app::panel_app;
        use crate::config::{Env, PanelConfig};
        use crate::handlers::slots::create::SlotCreateRuntime;
        use crate::handlers::slots::credw::port::{
            CodexCredError, Grant, HelperError, ProfileEnsured, ProxyRefusal, ResolvedImportProxy,
            SlotCredRuntime,
        };
        use crate::handlers::slots::credw::refresh::admin_refresh_tests::test_lifecycle;
        use crate::handlers::slots::{ListInputs, SlotDataSource, SlotsService};
        use crate::state::PanelStateBuilder;
        use crate::store::{MemorySessions, MemorySettings, MemoryUsers};
        use async_trait::async_trait;
        use http::{Request, StatusCode};
        use http_body_util::BodyExt as _;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tower::ServiceExt as _;
        use vm2_oauth::refresh::RefreshCoordinator;
        use vm2_oauth::worker::{EgressView, WorkerExecutor};
        use vm2_slot::lifecycle::create::{BuiltRecord, Caller, RecordFactory};

        struct StubFactory {
            platform: String,
            proxy_id: Option<String>,
        }
        impl RecordFactory for StubFactory {
            fn build<'a>(
                &'a self,
                id: &'a str,
                _index: u64,
                _live: &'a [JsObject],
            ) -> vm2_slot::lifecycle::BoxFut<'a, Result<BuiltRecord, vm2_slot::lifecycle::StepError>>
            {
                let mut record = JsObject::new();
                record.set("id", id);
                record.set("platform", self.platform.as_str());
                record.set("schedulable", true);
                if let Some(ref pid) = self.proxy_id {
                    let mut p = JsObject::new();
                    p.set("id", pid.as_str());
                    p.set("url", "socks5h://127.0.0.1:1080");
                    record.set("proxy", JsValue::Object(p));
                }
                Box::pin(async move {
                    Ok(BuiltRecord {
                        record,
                        ..BuiltRecord::default()
                    })
                })
            }
        }

        struct StubCreateRt {
            supplier_checked: Arc<AtomicBool>,
        }
        #[async_trait]
        impl SlotCreateRuntime for StubCreateRt {
            async fn factory(
                &self,
                body: &JsObject,
                _caller: Caller,
            ) -> Box<dyn RecordFactory + '_> {
                let platform = body
                    .get("platform")
                    .and_then(JsValue::as_str)
                    .unwrap_or("anthropic")
                    .to_owned();
                let proxy_id = body
                    .get("proxy_id")
                    .and_then(JsValue::as_str)
                    .map(str::to_owned);
                Box::new(StubFactory { platform, proxy_id })
            }
            async fn historic_ids(&self) -> Vec<String> {
                vec![]
            }
            async fn codex_id_in_use(&self, _id: &str) -> Result<bool, String> {
                Ok(false)
            }
            fn user_vm_create_quota(&self, _id: &str) -> Option<f64> {
                None
            }
            fn afo_enabled(&self) -> bool {
                false
            }
            fn check_supplier(
                &self,
                body: &Value,
                _owner: Option<&str>,
            ) -> Result<(), (u16, String, String)> {
                if body.get("supplier_name").is_some() {
                    self.supplier_checked.store(true, Ordering::SeqCst);
                }
                Ok(())
            }
            fn apply_supplier(
                &self,
                _vm_id: &str,
                _body: &Value,
                _owner: Option<&str>,
            ) -> Option<Value> {
                None
            }
            fn exit_row(&self, _vm_id: &str, _proxy_id: &str) -> Option<Value> {
                None
            }
        }

        struct StubImportCredRt {
            refuse_slot_proxy: AtomicBool,
        }
        #[async_trait]
        impl SlotCredRuntime for StubImportCredRt {
            fn routing(&self) -> Value {
                json!({})
            }
            fn require_slot_proxy(
                &self,
                _vm: &Value,
                _body: &Value,
            ) -> Result<String, ProxyRefusal> {
                if self.refuse_slot_proxy.load(Ordering::SeqCst) {
                    return Err(ProxyRefusal {
                        status: 409,
                        message: "slot proxy blocked".into(),
                        reason: Some("proxy_required".into()),
                    });
                }
                Ok("socks5h://127.0.0.1:1080".into())
            }
            fn proxy_label(&self, _proxy_id: Option<&str>) -> Option<String> {
                Some("px-jp-01".into())
            }
            fn supplier_tag(&self, _vm_id: &str) -> Option<Value> {
                None
            }
            fn egress_view(&self, _vm: &Value) -> EgressView {
                EgressView::Explicit("socks5h://127.0.0.1:1080".into())
            }
            fn invalidate_live_credentials(&self) {}
            async fn generate_auth_url(
                &self,
                _vm_id: &str,
                _proxy_url: &str,
                _flavor: &Value,
            ) -> Result<Value, HelperError> {
                Ok(json!({
                    "auth_url": "https://claude.ai/oauth/authorize?state=test-state",
                    "session_id": "sess-claude-1"
                }))
            }
            async fn exchange_auth_code(
                &self,
                _vm: &Value,
                _session_id: &str,
                _code: &str,
            ) -> Result<Grant, HelperError> {
                Err(HelperError::new("unused", "unused"))
            }
            async fn complete_setup_token(
                &self,
                _vm_id: &str,
                _session_id: &str,
                _code: &str,
            ) -> Result<Grant, HelperError> {
                Err(HelperError::new("unused", "unused"))
            }
            async fn session_key_to_oauth(
                &self,
                _vm: &Value,
                _session_key: &str,
                _inference: bool,
            ) -> Result<Grant, HelperError> {
                Err(HelperError::new("unused", "unused"))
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
            fn kernel_supports_machine_profile(
                &self,
                _vm: &Value,
                _health: Option<&Value>,
            ) -> bool {
                false
            }
            fn write_guest_machine_id(&self, _vm_id: &str, _machine_id: &str) {}
            fn apply_official_fingerprint(&self, _vm_id: &str) {}
            async fn sync_identity_timezone(&self, _vm: &Value, _telemetry: Option<bool>) {}
            fn host_native(&self, _vm: &Value) -> bool {
                false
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
                Ok(json!({}))
            }
            fn write_kernel_config(&self, _vm: &Value, _publish: bool, _caps: Option<&Value>) {}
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
                _existing: Option<&Value>,
                _replace: Option<bool>,
            ) -> Value {
                json!({ "wrote": true })
            }
            fn host_kind(&self, _vm: &Value) -> String {
                "docker".into()
            }
            async fn host_seed_files(&self, _vm: &Value) -> Result<Value, String> {
                Ok(json!({}))
            }
            async fn host_sync_seed(&self, _vm: &Value) -> Result<Value, String> {
                Ok(json!({ "published": true }))
            }
            async fn telemetry_runtime(&self, _vm: &Value) -> Option<Value> {
                None
            }
            async fn telemetry_log(&self, _vm: &Value) -> Result<Value, String> {
                Ok(json!({}))
            }
            async fn timezone_from_proxy(&self, _vm_id: &str) -> Value {
                json!({})
            }
            async fn apply_native_telemetry(&self, _vm: &Value, _replace_env: bool) -> Value {
                json!({})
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
            fn lifecycle(&self, _call: vm2_oauth::lifecycle::TrackerCall) {}
            async fn delete_sticky(&self, _vm_id: &str) {}
            fn reset_session_state(&self, _vm_id: &str, _account_id: Option<&str>, _epoch: f64) {}
            async fn sync_config_now(&self, _reason: &str) {}
            async fn unrest_node(&self, _vm_id: &str) {}
            fn account_repo_clear_email(&self, _vm_id: &str) {}
            fn schedule_official_cc(
                &self,
                _vm_id: &str,
                _mode: &str,
                _account_uuid: Option<&str>,
                _email: Option<&str>,
            ) -> Value {
                json!({})
            }
            fn probe_usage(&self, _vm_id: &str) {}
            async fn codex_generate_auth_url(
                &self,
                _vm_id: &str,
                _proxy_url: &str,
                _body: &Value,
            ) -> Result<Value, CodexCredError> {
                Ok(json!({
                    "auth_url": "https://auth.openai.com/oauth/authorize?state=cx-state",
                    "session_id": "sess-codex-1"
                }))
            }
            async fn codex_import_credential(
                &self,
                _vm: &Value,
                _body: &Value,
                _proxy_url: &str,
                _actor: &str,
            ) -> Result<Value, CodexCredError> {
                Ok(json!({ "ok": true }))
            }
            fn resolve_import_proxy_by_id(
                &self,
                _proxy_id: Option<&str>,
            ) -> Result<ResolvedImportProxy, ProxyRefusal> {
                Ok(ResolvedImportProxy {
                    proxy_id: Some("px-jp-01".into()),
                    proxy_url: "socks5h://127.0.0.1:1080".into(),
                    proxy_hint: Some("JP-1 · 127.0.0.1:1080".into()),
                })
            }
            async fn draft_exchange_claude(
                &self,
                _draft_scope_id: &str,
                _session_id: &str,
                _code: &str,
                _proxy_url: &str,
                _flavor: &str,
            ) -> Result<Grant, HelperError> {
                Ok(Grant {
                    oauth: json!({
                        "access_token": "sk-ant-oat01-SECRET-NEVER-LEAK-THIS",
                        "refresh_token": "sk-ant-ort01-SECRET-REFRESH-NEVER-LEAK",
                        "expires_at": 1_800_000_000_000i64,
                        "email": "e2e-claude@example.com",
                        "account_uuid": "acct-e2e-1",
                        "org_uuid": "org-e2e-1",
                        "subscription_type": "max",
                        "subscription_expires_at": "2027-03-01",
                        "source": "oauth-auth-url"
                    }),
                    on_controller: true,
                    attempt: None,
                })
            }
            async fn draft_exchange_codex(
                &self,
                _draft_scope_id: &str,
                _session_id: &str,
                _code: &str,
                _proxy_url: &str,
            ) -> Result<Value, CodexCredError> {
                Ok(json!({
                    "tokens_json": {
                        "tokens": {
                            "access_token": "eyJ-CODEX-SECRET-ACCESS",
                            "refresh_token": "rt_CODEX_SECRET_REFRESH",
                            "id_token": "eyJ-CODEX-SECRET-ID"
                        }
                    },
                    "profile": {
                        "email": "e2e-codex@example.com",
                        "chatgpt_account_id": "acct-cx-e2e",
                        "chatgpt_plan_type": "pro",
                        "has_refresh": true
                    }
                }))
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "vm2-panel-account-import-e2e-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        std::fs::create_dir_all(dir.join("vms")).unwrap();

        struct StoreSlotData(Arc<vm2_slot::vm_file::VmStore>);
        #[async_trait]
        impl SlotDataSource for StoreSlotData {
            async fn records(&self) -> Vec<Value> {
                vm2_slot::vm_file::scan_vm_records(&self.0.vms_dir())
                    .0
                    .into_iter()
                    .map(|(_, o)| to_serde(&JsValue::Object(o)))
                    .collect()
            }
            async fn inputs(&self, _recs: &[Value], _detail: bool) -> ListInputs {
                ListInputs::default()
            }
        }

        let lc = test_lifecycle(&dir);
        let cred_rt = Arc::new(StubImportCredRt {
            refuse_slot_proxy: AtomicBool::new(false),
        });
        let supplier_checked = Arc::new(AtomicBool::new(false));
        let oauth = Arc::new(RefreshCoordinator::new(
            &dir,
            Arc::new(WorkerExecutor::new(&dir)),
        ));
        let mut svc = SlotsService::new(
            Arc::new(StoreSlotData(lc.deps.store.clone())),
            Arc::new(|| 1_700_000_000_000),
        )
        .with_lifecycle(lc.clone())
        .with_cred_runtime(cred_rt.clone(), oauth);
        svc.create_runtime = Some(Arc::new(StubCreateRt {
            supplier_checked: supplier_checked.clone(),
        }));

        let state = PanelStateBuilder::new(
            PanelConfig::from_env(Env::from_pairs([
                ("VM2API_API_KEY", "test-master-key"),
                ("VM2API_ADMIN_USER", "admin"),
                ("VM2API_ADMIN_PASSWORD", "test-admin-pass"),
            ])),
            Arc::new(MemorySettings::new()),
            Arc::new(MemoryUsers::new()),
            Arc::new(MemorySessions::new()),
        )
        .slots(Arc::new(svc))
        .build();
        let app = panel_app(state);

        let post_json = |app: axum::Router, uri: &str, payload: Value| {
            let uri = uri.to_owned();
            async move {
                let req = Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("content-type", "application/json")
                    .extension(IntegrationDelegated)
                    .body(Body::from(payload.to_string()))
                    .unwrap();
                let res = app.oneshot(req).await.unwrap();
                let status = res.status();
                let bytes = res.into_body().collect().await.unwrap().to_bytes();
                let text = String::from_utf8(bytes.to_vec()).unwrap();
                let val: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                (status, text, val)
            }
        };

        let (st1, _, v1) = post_json(
            app.clone(),
            "/api/panel/vms/account-import/auth-url",
            json!({ "platform": "anthropic" }),
        )
        .await;
        assert_eq!(st1, StatusCode::OK, "auth-url response: {v1}");
        let scope_id = v1["data"]["draft_scope_id"].as_str().unwrap().to_owned();
        let session_id = v1["data"]["session_id"].as_str().unwrap().to_owned();
        assert_eq!(v1["data"]["proxy_id"], json!("px-jp-01"));

        let (st2, raw2, v2) = post_json(
            app.clone(),
            "/api/panel/vms/account-import/exchange",
            json!({
                "platform": "anthropic",
                "draft_scope_id": scope_id,
                "session_id": session_id,
                "code": "auth-code-123#test-state"
            }),
        )
        .await;
        assert_eq!(st2, StatusCode::OK, "exchange response: {v2}");
        assert!(!raw2.contains("SECRET-NEVER-LEAK"));
        assert!(!raw2.contains("sk-ant-"));
        assert_eq!(
            v2["data"]["profile"]["email"],
            json!("e2e-claude@example.com")
        );
        let draft_id = v2["data"]["draft_id"].as_str().unwrap().to_owned();

        let (st3, _, v3) = post_json(
            app.clone(),
            "/api/panel/vms/account-import/commit",
            json!({
                "platform": "anthropic",
                "draft_id": draft_id,
                "create": { "platform": "anthropic", "start": false },
                "config": {
                    "name": "e2e-max-slot",
                    "supplier_name": "self-owned",
                    "note": "imported via e2e",
                    "schedulable": false,
                    "max_concurrency": 6,
                    "active_hours": { "start": "08:30", "end": "22:30", "timezone": "Asia/Tokyo", "days": [1,2,3,4,5] },
                    "quota_override": { "limit_5h": 0.9, "limit_7d": 0.85 }
                }
            }),
        )
        .await;
        assert_eq!(st3, StatusCode::OK, "commit response: {v3}");
        assert_eq!(v3["data"]["created_new"], json!(true));
        assert_eq!(v3["data"]["credential_committed"], json!(true));
        assert!(
            supplier_checked.load(Ordering::SeqCst),
            "check_supplier must inspect config_obj"
        );
        let new_vm_id = v3["data"]["vm"]["id"].as_str().unwrap().to_owned();
        let persisted_rec: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join(format!("vms/{new_vm_id}.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(persisted_rec["name"], json!("e2e-max-slot"));
        assert_eq!(persisted_rec["note"], json!("imported via e2e"));
        assert_eq!(persisted_rec["schedulable"], json!(false));
        assert_eq!(persisted_rec["policy"]["maxConcurrency"], json!(6));
        assert_eq!(persisted_rec["proxy"]["id"], json!("px-jp-01"));

        let (st_replay, _, v_replay) = post_json(
            app.clone(),
            "/api/panel/vms/account-import/commit",
            json!({
                "platform": "anthropic",
                "draft_id": draft_id,
                "config": { "schedulable": true }
            }),
        )
        .await;
        assert_eq!(st_replay, StatusCode::NOT_FOUND);
        assert_eq!(v_replay["error"]["code"], json!("draft_expired"));

        let (st_min, _, v_min) = post_json(
            app.clone(),
            "/api/panel/vms/account-import/commit",
            json!({
                "platform": "anthropic",
                "create": { "platform": "anthropic", "start": false },
                "config": { "schedulable": true }
            }),
        )
        .await;
        assert_eq!(
            st_min,
            StatusCode::OK,
            "minimal default commit response: {v_min}"
        );

        let (st_cx1, _, v_cx1) = post_json(
            app.clone(),
            "/api/panel/vms/account-import/auth-url",
            json!({ "platform": "openai" }),
        )
        .await;
        assert_eq!(st_cx1, StatusCode::OK);
        let (st_cx2, raw_cx2, v_cx2) = post_json(
            app.clone(),
            "/api/panel/vms/account-import/exchange",
            json!({
                "platform": "openai",
                "draft_scope_id": v_cx1["data"]["draft_scope_id"],
                "session_id": v_cx1["data"]["session_id"],
                "code": "cx-code-123"
            }),
        )
        .await;
        assert_eq!(st_cx2, StatusCode::OK);
        assert!(!raw_cx2.contains("CODEX-SECRET"));
        let cx_draft_id = v_cx2["data"]["draft_id"].as_str().unwrap().to_owned();

        let count_slots = || {
            vm2_slot::vm_file::scan_vm_records(&lc.deps.store.vms_dir())
                .0
                .len()
        };
        let slots_before_fail = count_slots();
        let (status, _, rejected) = post_json(
            app.clone(),
            "/api/panel/vms/account-import/commit",
            json!({
                "platform": "openai", "draft_id": cx_draft_id,
                "create": { "platform": "openai", "proxy_id": "px-other", "start": false }
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(rejected["error"]["code"], "session_proxy_mismatch");
        assert_eq!(count_slots(), slots_before_fail);
        cred_rt.refuse_slot_proxy.store(true, Ordering::SeqCst);
        let (st_cx_fail, _, v_cx_fail) = post_json(
            app.clone(),
            "/api/panel/vms/account-import/commit",
            json!({
                "platform": "openai",
                "draft_id": cx_draft_id,
                "create": { "platform": "openai", "start": false },
                "config": { "schedulable": true }
            }),
        )
        .await;
        assert_eq!(
            st_cx_fail,
            StatusCode::CONFLICT,
            "proxy refusal must fail closed: {v_cx_fail}"
        );
        assert_eq!(v_cx_fail["error"]["code"], json!("proxy_required"));
        assert_eq!(
            count_slots(),
            slots_before_fail,
            "failed new slot MUST be rolled back"
        );

        cred_rt.refuse_slot_proxy.store(false, Ordering::SeqCst);
        let (st_cx_retry, _, v_cx_retry) = post_json(
            app.clone(),
            "/api/panel/vms/account-import/commit",
            json!({
                "platform": "openai",
                "draft_id": cx_draft_id,
                "create": { "platform": "openai", "start": false },
                "config": { "schedulable": true, "max_sessions": 8 }
            }),
        )
        .await;
        assert_eq!(
            st_cx_retry,
            StatusCode::OK,
            "retried codex commit response: {v_cx_retry}"
        );
        assert_eq!(v_cx_retry["data"]["created_new"], json!(true));
        assert_eq!(v_cx_retry["data"]["credential_committed"], json!(true));
        let id = v_cx_retry["data"]["vm"]["id"].as_str().unwrap();
        for action in ["oauth/generate-auth-url", "oauth/exchange-code", "start"] {
            let (status, _, rejected) = post_json(
                app.clone(),
                &format!("/api/panel/vms/{id}/{action}"),
                json!({"expected_proxy_id":"px-other", "flavor":"codex"}),
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "{action}: {rejected}");
            assert_eq!(
                rejected["error"]["code"],
                if action == "start" {
                    "proxy_mismatch"
                } else {
                    "session_proxy_mismatch"
                }
            );
        }
        let (status, _, rejected) = post_json(
            app.clone(),
            "/api/panel/vms/import",
            json!({"vm_id":id, "type":"codex", "expected_proxy_id":"px-other"}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(rejected["error"]["code"], "session_proxy_mismatch");
        let (status, _, rejected) = post_json(app.clone(), "/api/panel/vms/account-import/exchange", json!({"platform":"openai", "target_vm_id":id, "previous_proxy_id":"px-other", "session_id":"s", "draft_scope_id":"d", "code":"code"})).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(rejected["error"]["code"], "session_proxy_mismatch");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn account_import_rejects_siwc_and_empty_commits_before_side_effects() {
        use crate::IntegrationDelegated;
        use crate::app::panel_app;
        use crate::config::{Env, PanelConfig};
        use crate::handlers::slots::create::SlotCreateRuntime;
        use crate::handlers::slots::credw::port::{
            CodexCredError, Grant, HelperError, ProfileEnsured, ProxyRefusal, ResolvedImportProxy,
            SlotCredRuntime,
        };
        use crate::handlers::slots::credw::refresh::admin_refresh_tests::test_lifecycle;
        use crate::handlers::slots::{ListInputs, SlotDataSource, SlotsService};
        use crate::state::PanelStateBuilder;
        use crate::store::{MemorySessions, MemorySettings, MemoryUsers};
        use async_trait::async_trait;
        use http::{Request, StatusCode};
        use http_body_util::BodyExt as _;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tower::ServiceExt as _;
        use vm2_oauth::refresh::RefreshCoordinator;
        use vm2_oauth::worker::{EgressView, WorkerExecutor};
        use vm2_slot::lifecycle::create::{BuiltRecord, Caller, RecordFactory};

        struct CountingFactory;
        impl RecordFactory for CountingFactory {
            fn build<'a>(
                &'a self,
                id: &'a str,
                _index: u64,
                _live: &'a [JsObject],
            ) -> vm2_slot::lifecycle::BoxFut<'a, Result<BuiltRecord, vm2_slot::lifecycle::StepError>>
            {
                let mut record = JsObject::new();
                record.set("id", id);
                record.set("platform", "openai");
                record.set("schedulable", true);
                Box::pin(async move {
                    Ok(BuiltRecord {
                        record,
                        ..BuiltRecord::default()
                    })
                })
            }
        }

        struct CountingCreateRt {
            create_calls: Arc<AtomicUsize>,
        }
        #[async_trait]
        impl SlotCreateRuntime for CountingCreateRt {
            async fn factory(
                &self,
                _body: &JsObject,
                _caller: Caller,
            ) -> Box<dyn RecordFactory + '_> {
                self.create_calls.fetch_add(1, Ordering::SeqCst);
                Box::new(CountingFactory)
            }
            async fn historic_ids(&self) -> Vec<String> {
                vec![]
            }
            async fn codex_id_in_use(&self, _id: &str) -> Result<bool, String> {
                Ok(false)
            }
            fn user_vm_create_quota(&self, _id: &str) -> Option<f64> {
                None
            }
            fn afo_enabled(&self) -> bool {
                false
            }
            fn check_supplier(
                &self,
                _body: &Value,
                _owner: Option<&str>,
            ) -> Result<(), (u16, String, String)> {
                Ok(())
            }
            fn apply_supplier(
                &self,
                _vm_id: &str,
                _body: &Value,
                _owner: Option<&str>,
            ) -> Option<Value> {
                None
            }
            fn exit_row(&self, _vm_id: &str, _proxy_id: &str) -> Option<Value> {
                None
            }
        }

        struct CountingCredRt {
            codex_auth_url_calls: AtomicUsize,
            claude_auth_url_calls: AtomicUsize,
            codex_exchange_calls: AtomicUsize,
            codex_import_calls: AtomicUsize,
        }
        #[async_trait]
        impl SlotCredRuntime for CountingCredRt {
            fn routing(&self) -> Value {
                json!({})
            }
            fn require_slot_proxy(
                &self,
                _vm: &Value,
                _body: &Value,
            ) -> Result<String, ProxyRefusal> {
                Ok("socks5h://127.0.0.1:1080".into())
            }
            fn proxy_label(&self, _proxy_id: Option<&str>) -> Option<String> {
                Some("px-jp-01".into())
            }
            fn supplier_tag(&self, _vm_id: &str) -> Option<Value> {
                None
            }
            fn egress_view(&self, _vm: &Value) -> EgressView {
                EgressView::Explicit("socks5h://127.0.0.1:1080".into())
            }
            fn invalidate_live_credentials(&self) {}
            async fn generate_auth_url(
                &self,
                _vm_id: &str,
                _proxy_url: &str,
                _flavor: &Value,
            ) -> Result<Value, HelperError> {
                self.claude_auth_url_calls.fetch_add(1, Ordering::SeqCst);
                Ok(json!({
                    "auth_url": "https://claude.ai/oauth/authorize?state=ok",
                    "session_id": "sess-claude-ok"
                }))
            }
            async fn exchange_auth_code(
                &self,
                _vm: &Value,
                _session_id: &str,
                _code: &str,
            ) -> Result<Grant, HelperError> {
                Err(HelperError::new("unused", "unused"))
            }
            async fn complete_setup_token(
                &self,
                _vm_id: &str,
                _session_id: &str,
                _code: &str,
            ) -> Result<Grant, HelperError> {
                Err(HelperError::new("unused", "unused"))
            }
            async fn session_key_to_oauth(
                &self,
                _vm: &Value,
                _session_key: &str,
                _inference: bool,
            ) -> Result<Grant, HelperError> {
                Err(HelperError::new("unused", "unused"))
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
            fn kernel_supports_machine_profile(
                &self,
                _vm: &Value,
                _health: Option<&Value>,
            ) -> bool {
                false
            }
            fn write_guest_machine_id(&self, _vm_id: &str, _machine_id: &str) {}
            fn apply_official_fingerprint(&self, _vm_id: &str) {}
            async fn sync_identity_timezone(&self, _vm: &Value, _telemetry: Option<bool>) {}
            fn host_native(&self, _vm: &Value) -> bool {
                false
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
                Ok(json!({}))
            }
            fn write_kernel_config(&self, _vm: &Value, _publish: bool, _caps: Option<&Value>) {}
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
                _existing: Option<&Value>,
                _replace: Option<bool>,
            ) -> Value {
                json!({ "wrote": true })
            }
            fn host_kind(&self, _vm: &Value) -> String {
                "docker".into()
            }
            async fn host_seed_files(&self, _vm: &Value) -> Result<Value, String> {
                Ok(json!({}))
            }
            async fn host_sync_seed(&self, _vm: &Value) -> Result<Value, String> {
                Ok(json!({ "published": true }))
            }
            async fn telemetry_runtime(&self, _vm: &Value) -> Option<Value> {
                None
            }
            async fn telemetry_log(&self, _vm: &Value) -> Result<Value, String> {
                Ok(json!({}))
            }
            async fn timezone_from_proxy(&self, _vm_id: &str) -> Value {
                json!({})
            }
            async fn apply_native_telemetry(&self, _vm: &Value, _replace_env: bool) -> Value {
                json!({})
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
            fn lifecycle(&self, _call: vm2_oauth::lifecycle::TrackerCall) {}
            async fn delete_sticky(&self, _vm_id: &str) {}
            fn reset_session_state(&self, _vm_id: &str, _account_id: Option<&str>, _epoch: f64) {}
            async fn sync_config_now(&self, _reason: &str) {}
            async fn unrest_node(&self, _vm_id: &str) {}
            fn account_repo_clear_email(&self, _vm_id: &str) {}
            fn schedule_official_cc(
                &self,
                _vm_id: &str,
                _mode: &str,
                _account_uuid: Option<&str>,
                _email: Option<&str>,
            ) -> Value {
                json!({})
            }
            fn probe_usage(&self, _vm_id: &str) {}
            async fn codex_generate_auth_url(
                &self,
                _vm_id: &str,
                _proxy_url: &str,
                body: &Value,
            ) -> Result<Value, CodexCredError> {
                self.codex_auth_url_calls.fetch_add(1, Ordering::SeqCst);
                let is_siwc = ["flavor", "type"]
                    .iter()
                    .find_map(|k| body.get(*k).and_then(Value::as_str))
                    .is_some_and(|f| f.trim().eq_ignore_ascii_case("siwc"));
                Ok(json!({
                    "auth_url": if is_siwc {
                        "https://auth.openai.com/oauth/authorize?siwc=1"
                    } else {
                        "https://auth.openai.com/oauth/authorize?state=cx-ok"
                    },
                    "session_id": if is_siwc { "sess-siwc-bypass" } else { "sess-codex-ok" }
                }))
            }
            async fn codex_import_credential(
                &self,
                _vm: &Value,
                _body: &Value,
                _proxy_url: &str,
                _actor: &str,
            ) -> Result<Value, CodexCredError> {
                self.codex_import_calls.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "ok": true }))
            }
            fn resolve_import_proxy_by_id(
                &self,
                _proxy_id: Option<&str>,
            ) -> Result<ResolvedImportProxy, ProxyRefusal> {
                Ok(ResolvedImportProxy {
                    proxy_id: Some("px-jp-01".into()),
                    proxy_url: "socks5h://127.0.0.1:1080".into(),
                    proxy_hint: Some("JP-1 · 127.0.0.1:1080".into()),
                })
            }
            async fn draft_exchange_codex(
                &self,
                _draft_scope_id: &str,
                _session_id: &str,
                _code: &str,
                _proxy_url: &str,
            ) -> Result<Value, CodexCredError> {
                self.codex_exchange_calls.fetch_add(1, Ordering::SeqCst);
                Ok(json!({
                    "tokens_json": { "tokens": { "access_token": "at", "refresh_token": "rt" } },
                    "profile": { "email": "cx@example.com", "has_refresh": true }
                }))
            }
        }

        struct EmptySlotData;
        #[async_trait]
        impl SlotDataSource for EmptySlotData {
            async fn records(&self) -> Vec<Value> {
                vec![]
            }
            async fn inputs(&self, _recs: &[Value], _detail: bool) -> ListInputs {
                ListInputs::default()
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "vm2-panel-account-import-siwc-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        std::fs::create_dir_all(dir.join("vms")).unwrap();

        let lc = test_lifecycle(&dir);
        let cred_rt = Arc::new(CountingCredRt {
            codex_auth_url_calls: AtomicUsize::new(0),
            claude_auth_url_calls: AtomicUsize::new(0),
            codex_exchange_calls: AtomicUsize::new(0),
            codex_import_calls: AtomicUsize::new(0),
        });
        let create_calls = Arc::new(AtomicUsize::new(0));
        let oauth = Arc::new(RefreshCoordinator::new(
            &dir,
            Arc::new(WorkerExecutor::new(&dir)),
        ));
        let mut svc = SlotsService::new(Arc::new(EmptySlotData), Arc::new(|| 1_700_000_000_000))
            .with_lifecycle(lc.clone())
            .with_cred_runtime(cred_rt.clone(), oauth);
        svc.create_runtime = Some(Arc::new(CountingCreateRt {
            create_calls: create_calls.clone(),
        }));

        let state = PanelStateBuilder::new(
            PanelConfig::from_env(Env::from_pairs([
                ("VM2API_API_KEY", "test-master-key"),
                ("VM2API_ADMIN_USER", "admin"),
                ("VM2API_ADMIN_PASSWORD", "test-admin-pass"),
            ])),
            Arc::new(MemorySettings::new()),
            Arc::new(MemoryUsers::new()),
            Arc::new(MemorySessions::new()),
        )
        .slots(Arc::new(svc))
        .build();
        let app = panel_app(state);

        let post_json = |app: axum::Router, uri: &'static str, payload: Value| async move {
            let req = Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .extension(IntegrationDelegated)
                .body(Body::from(payload.to_string()))
                .unwrap();
            let res = app.oneshot(req).await.unwrap();
            let status = res.status();
            let bytes = res.into_body().collect().await.unwrap().to_bytes();
            let val: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            (status, val)
        };

        for payload in [
            json!({ "platform": "openai", "flavor": "siwc" }),
            json!({ "platform": "openai", "type": "SIWC" }),
            json!({ "platform": "codex", "flavor": " siwc " }),
            json!({ "platform": "openai", "flavor": "", "type": "siwc" }),
            json!({ "platform": "anthropic", "flavor": "siwc" }),
        ] {
            let (st, v) = post_json(
                app.clone(),
                "/api/panel/vms/account-import/auth-url",
                payload.clone(),
            )
            .await;
            assert_eq!(st, StatusCode::BAD_REQUEST, "payload={payload} resp={v}");
            assert_eq!(
                v["error"]["code"],
                json!("siwc_not_supported"),
                "payload={payload} resp={v}"
            );
        }
        assert_eq!(cred_rt.codex_auth_url_calls.load(Ordering::SeqCst), 0);
        assert_eq!(cred_rt.claude_auth_url_calls.load(Ordering::SeqCst), 0);

        for payload in [
            json!({
                "platform": "openai",
                "flavor": "siwc",
                "draft_scope_id": "draft-1",
                "session_id": "sess-1",
                "code": "cb-1"
            }),
            json!({
                "platform": "openai",
                "type": "SIWC",
                "draft_scope_id": "draft-1",
                "session_id": "sess-1",
                "code": "cb-1"
            }),
        ] {
            let (st, v) = post_json(
                app.clone(),
                "/api/panel/vms/account-import/exchange",
                payload.clone(),
            )
            .await;
            assert_eq!(st, StatusCode::BAD_REQUEST, "payload={payload} resp={v}");
            assert_eq!(v["error"]["code"], json!("siwc_not_supported"));
        }
        assert_eq!(cred_rt.codex_exchange_calls.load(Ordering::SeqCst), 0);

        for payload in [
            json!({
                "platform": "openai",
                "flavor": "siwc",
                "create": { "platform": "openai", "start": false }
            }),
            json!({
                "platform": "openai",
                "create": { "platform": "openai", "flavor": "siwc", "start": false }
            }),
            json!({
                "platform": "openai",
                "create": { "platform": "openai", "start": false },
                "manual_credential": {
                    "type": "siwc",
                    "access_token": "tok-1"
                }
            }),
            json!({
                "platform": "openai",
                "create": { "platform": "openai", "start": false },
                "manual_credential": {
                    "mode": "json",
                    "auth_json": "{\"source\":\"siwc\",\"access_token\":\"tok-2\"}"
                }
            }),
            json!({
                "platform": "openai",
                "create": { "platform": "openai", "start": false },
                "manual_credential": {
                    "mode": "json",
                    "auth_json": "{\"authenticationKind\":\"siwc\",\"access_token\":\"tok-3\"}"
                }
            }),
            json!({
                "platform": "openai",
                "create": { "platform": "openai", "start": false },
                "manual_credential": {
                    "mode": "json",
                    "auth_json": { "ext_agent_host_id": "host-1", "access_token": "tok-4" }
                }
            }),
        ] {
            let (st, v) = post_json(
                app.clone(),
                "/api/panel/vms/account-import/commit",
                payload.clone(),
            )
            .await;
            assert_eq!(st, StatusCode::BAD_REQUEST, "payload={payload} resp={v}");
            assert_eq!(v["error"]["code"], json!("siwc_not_supported"));
        }
        assert_eq!(
            create_calls.load(Ordering::SeqCst),
            0,
            "SIWC commit must be rejected before creating a slot"
        );
        assert_eq!(cred_rt.codex_import_calls.load(Ordering::SeqCst), 0);

        for payload in [
            json!({}),
            json!(null),
            json!([]),
            json!({ "platform": "openai" }),
            json!({ "draft_id": "  ", "manual_credential": {}, "create": {}, "config": {} }),
            json!({ "config": { "unknown": true } }),
        ] {
            let (status, response) = post_json(
                app.clone(),
                "/api/panel/vms/account-import/commit",
                payload.clone(),
            )
            .await;
            assert_eq!(
                (
                    status,
                    create_calls.load(Ordering::SeqCst),
                    std::fs::read_dir(lc.deps.store.vms_dir()).unwrap().count(),
                ),
                (StatusCode::BAD_REQUEST, 0, 0),
                "payload={payload}"
            );
            assert_eq!(response["error"]["code"], "invalid_request");
        }

        let (st_cx, v_cx) = post_json(
            app.clone(),
            "/api/panel/vms/account-import/auth-url",
            json!({ "platform": "openai", "flavor": "codex" }),
        )
        .await;
        assert_eq!(st_cx, StatusCode::OK, "codex auth-url resp={v_cx}");
        assert_eq!(v_cx["data"]["flavor"], json!("codex"));
        assert_eq!(cred_rt.codex_auth_url_calls.load(Ordering::SeqCst), 1);

        let (st_cl, v_cl) = post_json(
            app.clone(),
            "/api/panel/vms/account-import/auth-url",
            json!({ "platform": "anthropic", "flavor": "cai" }),
        )
        .await;
        assert_eq!(st_cl, StatusCode::OK, "claude auth-url resp={v_cl}");
        assert_eq!(v_cl["data"]["flavor"], json!("cai"));
        assert_eq!(cred_rt.claude_auth_url_calls.load(Ordering::SeqCst), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
