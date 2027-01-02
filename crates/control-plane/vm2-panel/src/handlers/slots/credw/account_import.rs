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

mod authorization;
mod config;

use authorization::build_manual_claude_oauth;
pub use authorization::{
    auth_url, exchange, extract_claude_non_secret_profile, sanitize_codex_non_secret_profile,
};
pub use config::validate_account_config;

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
mod tests;
