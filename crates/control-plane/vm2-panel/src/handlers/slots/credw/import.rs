//! `POST /vms/import` (panel-routes.mjs:9924-10122, Claude slots): import a credential into an
//! existing slot from a Console API key, a claude.ai sessionKey (kin-oauth-auth exchange in the
//! slot), an account export (sub2api / vm2api-vm-package / credentials.json) or a raw access token,
//! then commit it with [`super::commit`].

use super::commit::{CommitArgs, commit_imported_oauth};
use super::edit::{is_sub2api_account_export, sub2api_account_to_oauth};
use super::{actor_of, commit_ctx, err, msg, ok, read_existing, st, summary};
use crate::acl::PanelRole;
use crate::auth::AuthContext;
use crate::body::read_json_body;
use crate::handlers::slots::js::{path, string_or_empty, trim, truthy};
use crate::response::json;
use crate::state::PanelState;
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use vm2_oauth::lifecycle::{CredentialLoaded, TrackerCall};
use vm2_oauth::mode::looks_like_console_api_key;
use vm2_oauth::setup_token::looks_like_official_setup_token;
use vm2_slot::json_bridge::from_serde;

fn first<'a>(body: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter()
        .find_map(|k| body.get(*k).filter(|v| truthy(Some(v))))
}

fn first_str(body: &Value, keys: &[&str]) -> String {
    first(body, keys)
        .map(|v| string_or_empty(Some(v)))
        .unwrap_or_default()
}

fn explicit_load_source(body: &Value) -> Option<String> {
    let raw = first_str(body, &["load_source", "source"]);
    let s: String = trim(&raw).chars().take(64).collect();
    (!s.is_empty()).then_some(s)
}

fn or_null(body: &Value, k: &str) -> Value {
    body.get(k)
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or(Value::Null)
}

/// `userMissesVmId(req, projectRoot, id)` (admin/panel-tenant.mjs:25).
fn user_misses(auth: &AuthContext, vm: Option<&Value>) -> bool {
    let ident = auth.identity();
    if ident.role != PanelRole::User {
        return false;
    }
    let Some(vm) = vm else {
        return true;
    };
    let owner = crate::handlers::slots::summary::normalize_owner(vm.get("owner_user_id"));
    let me = crate::handlers::slots::summary::normalize_owner(
        auth.user_id
            .as_ref()
            .map(|s| Value::String(s.clone()))
            .as_ref(),
    );
    owner != me
}

fn import_failure(code: Option<&str>, message: &str) -> Response {
    let (status, error) = vm2_oauth::oauth_auth::panel_import_error_payload(message, code);
    json(st(status), &json!({ "ok": false, "error": error }))
}

fn opt_nonempty(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn looks_like_claude_secret(s: &str) -> bool {
    let t = s.trim();
    t.as_bytes()
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"sk-ant-"))
}

/// True when the Codex import payload explicitly supplies only a refresh_token (requiring an
/// upstream OAuth token exchange via the slot's proxy before committing).
fn codex_payload_needs_rt_exchange(body: &Value) -> bool {
    let mode = first_str(body, &["mode", "import_mode"])
        .trim()
        .to_ascii_lowercase();
    if mode == "refresh_token" {
        let raw = ["auth_json", "credentials_json", "raw", "text", "data"]
            .iter()
            .find_map(|k| {
                body.get(*k)
                    .filter(|v| !v.is_null() && v.as_str() != Some(""))
            });
        if let Some(Value::String(s)) = raw {
            let line = s
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("");
            return !line.is_empty()
                && !looks_like_claude_secret(line)
                && !line.to_ascii_lowercase().starts_with("openai_api_key=");
        }
        return true;
    }
    if mode == "access_token" {
        return false;
    }
    let has_at = first(body, &["access_token", "accessToken"]).is_some();
    let has_rt = first(body, &["refresh_token", "refreshToken"]).is_some();
    if has_rt && !has_at {
        return true;
    }
    let raw = ["auth_json", "credentials_json", "raw", "text", "data"]
        .iter()
        .find_map(|k| {
            body.get(*k)
                .filter(|v| !v.is_null() && v.as_str() != Some(""))
        });
    let parsed_owned: Option<Value> = match raw {
        Some(Value::String(s)) => serde_json::from_str::<Value>(s.trim()).ok(),
        Some(v) if v.is_object() || v.is_array() => Some(v.clone()),
        _ => None,
    };
    if let Some(doc) = parsed_owned {
        let mut has_access = false;
        let mut has_refresh = false;
        let mut stack = vec![&doc];
        let mut steps = 0usize;
        while let Some(cur) = stack.pop() {
            steps += 1;
            if steps > 1024 {
                break;
            }
            match cur {
                Value::Array(arr) => stack.extend(arr.iter()),
                Value::Object(map) => {
                    for (k, v) in map {
                        match k.as_str() {
                            "access_token" | "accessToken" if opt_nonempty(Some(v)).is_some() => {
                                has_access = true;
                            }
                            "refresh_token" | "refreshToken" if opt_nonempty(Some(v)).is_some() => {
                                has_refresh = true;
                            }
                            _ if v.is_object() || v.is_array() => stack.push(v),
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        return has_refresh && !has_access;
    }
    false
}

/// `deriveCredentialKey({ provider: 'openai', chatgptAccountId, email, secretMaterial })`.
fn derive_codex_credential_key(
    vm_id: &str,
    chatgpt_account_id: Option<&str>,
    email: Option<&str>,
    body: &Value,
) -> String {
    if let Some(acct) = chatgpt_account_id.map(str::trim).filter(|s| !s.is_empty()) {
        return format!("openai:{acct}");
    }
    if let Some(e) = email.map(str::trim).filter(|s| !s.is_empty()) {
        return format!("openai:email:{}", e.to_ascii_lowercase());
    }
    let secret = [
        "refresh_token",
        "refreshToken",
        "access_token",
        "accessToken",
        "raw",
        "text",
        "data",
        "auth_json",
    ]
    .iter()
    .find_map(|k| opt_nonempty(body.get(*k)));
    if let Some(sec) = secret {
        let digest = Sha256::digest(sec.as_bytes());
        let hex: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
        return format!("openai:tok:{hex}");
    }
    format!("openai:slot:{vm_id}")
}

/// Post-commit bookkeeping shared by `POST /vms/import` and `POST /vms/:id/oauth/exchange-code`
/// for Codex slots: ensures slot code/seq, syncs slot metadata, emits `CredentialLoaded`,
/// clears auth cooldowns, invalidates live credentials, and attaches supplier tag.
#[allow(clippy::too_many_arguments)]
pub(super) fn finalize_codex_credential_commit(
    cx: &super::commit::CommitCtx,
    vm_id: &str,
    existing: &Value,
    body: &Value,
    proxy_url: &str,
    actor: String,
    load_source: String,
    data: &mut Value,
) {
    let mut latest_vm = read_existing(cx, vm_id).unwrap_or_else(|| existing.clone());
    let email = opt_nonempty(path(Some(&latest_vm), &["codex", "email"])).or_else(|| {
        data.get("vm")
            .and_then(|v| opt_nonempty(path(Some(v), &["codex", "email"])))
            .or_else(|| data.get("vm").and_then(|v| opt_nonempty(v.get("email"))))
    });
    let chatgpt_account_id = opt_nonempty(path(Some(&latest_vm), &["codex", "chatgpt_account_id"]))
        .or_else(|| {
            data.get("vm")
                .and_then(|v| opt_nonempty(path(Some(v), &["codex", "chatgpt_account_id"])))
        });
    let display_name = opt_nonempty(latest_vm.get("name"));
    let ensured_slot = cx
        .rt
        .ensure_slot(vm_id, email.as_deref(), display_name.as_deref());
    let ensured_code = ensured_slot
        .as_ref()
        .and_then(|s| opt_nonempty(s.get("slot_code")));
    let ensured_seq = ensured_slot
        .as_ref()
        .and_then(|s| s.get("slot_seq"))
        .filter(|v| !v.is_null())
        .cloned();
    if let Some(ref code) = ensured_code {
        let cur_code = opt_nonempty(latest_vm.get("slot_code"));
        let cur_seq = latest_vm.get("slot_seq");
        let seq_changed = ensured_seq.as_ref().is_some_and(|s| cur_seq != Some(s));
        if cur_code.as_deref() != Some(code.as_str()) || seq_changed {
            if let Some(m) = latest_vm.as_object_mut() {
                m.insert("slot_code".into(), json!(code));
                if let Some(ref seq) = ensured_seq {
                    m.insert("slot_seq".into(), seq.clone());
                }
            }
            let _ = cx.write(vm_id, &latest_vm);
            if let Some(vm_obj) = data.get_mut("vm").and_then(Value::as_object_mut) {
                vm_obj.insert("slot_code".into(), json!(code));
                if let Some(ref seq) = ensured_seq {
                    vm_obj.insert("slot_seq".into(), seq.clone());
                }
            }
        }
    }
    cx.rt
        .sync_slot_metadata(vm_id, email.as_deref(), email.is_none());
    let cred_key =
        derive_codex_credential_key(vm_id, chatgpt_account_id.as_deref(), email.as_deref(), body);
    cx.rt
        .lifecycle(TrackerCall::CredentialLoaded(CredentialLoaded {
            slot_id: vm_id.to_owned(),
            provider: "openai".into(),
            credential_key: cred_key,
            auth_method: "oauth".into(),
            external_account_id: chatgpt_account_id.clone(),
            email: email.clone(),
            owner_user_id: opt_nonempty(latest_vm.get("owner_user_id")),
            load_source: Some(load_source),
            actor: Some(actor),
            slot_code: ensured_code.or_else(|| opt_nonempty(latest_vm.get("slot_code"))),
            healthy: latest_vm.get("schedulable") != Some(&json!(false)),
        }));
    let acct_for_cd = chatgpt_account_id.unwrap_or_else(|| vm_id.to_owned());
    cx.rt.clear_auth_cooldowns(vm_id, &acct_for_cd);
    cx.rt.invalidate_live_credentials();

    let tag = cx.rt.supplier_tag(vm_id);
    if let Some(vm_v) = data.get("vm").cloned() {
        if let Some(m) = data.as_object_mut() {
            m.insert(
                "vm".into(),
                super::super::lifecycle::attach_supplier(vm_v, tag.as_ref()),
            );
            m.entry("proxy_used".to_owned())
                .or_insert_with(|| json!(!proxy_url.is_empty()));
        }
    }
}

/// `POST /api/panel/vms/import`.
pub async fn import(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let cx = match commit_ctx(&state) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let body = match read_json_body(body, 1024 * 1024).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let session_key = first_str(&body, &["sessionKey", "session_key", "sid"]);
    let access_token = first_str(&body, &["access_token", "token"]);
    let api_key_raw = first_str(&body, &["api_key", "apiKey"]);
    let requested = first_str(&body, &["type", "credential_mode", "scope"]).to_lowercase();
    let vm_id = first(&body, &["vm_id", "id"]).map(|v| string_or_empty(Some(v)));
    let export_doc = [body.get("sub2api"), body.get("account"), Some(&body)]
        .into_iter()
        .flatten()
        .find(|c| is_sub2api_account_export(Some(c), 0))
        .cloned();
    let Some(vm_id) = vm_id else {
        return msg(400, "vm_id required (先创建虚拟机)");
    };
    let existing = read_existing(&cx, &vm_id);
    if existing.is_none() || user_misses(&auth, existing.as_ref()) {
        return msg(404, "vm not found, 请先创建种子虚拟机");
    }
    let mut existing = existing.unwrap_or_default();
    if vm2_slot::kind::is_codex_vm(&from_serde(&existing)) {
        let key_probe = [&api_key_raw, &session_key, &access_token]
            .into_iter()
            .find(|s| !s.is_empty())
            .cloned()
            .unwrap_or_default();
        if looks_like_claude_secret(&key_probe) {
            return err(
                400,
                "credential_kind_mismatch",
                "不能导入 Claude 凭证。GPT 槽需要 ChatGPT/Codex OAuth。",
            );
        }
        if requested == "apikey" || requested == "console" {
            return err(
                400,
                "not_oauth_account",
                "OPENAI_API_KEY 客户端配置不是 OAuth 账号。请导入 auth.json / AT / RT。",
            );
        }
        let proxy_res = cx.rt.require_slot_proxy(&existing, &body);
        if codex_payload_needs_rt_exchange(&body) {
            if let Err(r) = &proxy_res {
                let code = r.reason.as_deref().unwrap_or("proxy_required");
                return err(r.status, code, &r.message);
            }
        }
        let proxy_url = proxy_res.unwrap_or_default();
        let actor = actor_of(&auth);
        return match cx
            .rt
            .codex_import_credential(&existing, &body, &proxy_url, &actor)
            .await
        {
            Ok(mut data) => {
                let load_source = first_str(&body, &["mode", "import_mode"]);
                let load_source = if load_source.trim().is_empty() {
                    "codex_import".to_owned()
                } else {
                    load_source.trim().to_owned()
                };
                finalize_codex_credential_commit(
                    &cx,
                    &vm_id,
                    &existing,
                    &body,
                    &proxy_url,
                    actor,
                    load_source,
                    &mut data,
                );
                ok(data)
            }
            Err(e) => {
                if let Some(data) = e.data {
                    json(
                        st(e.status),
                        &json!({ "ok": false, "error": { "code": e.code, "message": e.message }, "data": data }),
                    )
                } else {
                    err(e.status, &e.code, &e.message)
                }
            }
        };
    }
    let key_probe = [&api_key_raw, &session_key, &access_token]
        .into_iter()
        .find(|s| !s.is_empty())
        .cloned()
        .unwrap_or_default();
    let wants_api_key = looks_like_console_api_key(Some(&json!(key_probe)))
        || requested == "apikey"
        || requested == "console";
    let has_export = export_doc.is_some();
    if !wants_api_key && session_key.is_empty() && !has_export && access_token.is_empty() {
        return msg(400, "sessionKey or access_token required");
    }
    let proxy_url = match cx.rt.require_slot_proxy(&existing, &body) {
        Ok(u) => u,
        Err(r) => {
            let code = r.reason.as_deref().unwrap_or("proxy_required");
            return err(r.status, code, &r.message);
        }
    };
    let scope_inference = string_or_empty(body.get("scope")).to_lowercase() == "inference";
    let inference = matches!(
        requested.as_str(),
        "inference" | "setup-token" | "setup_token"
    ) || scope_inference;
    let mut from_vm = false;
    let mut attempt = None;
    let mut oauth = if wants_api_key
        && (!api_key_raw.is_empty()
            || !session_key.is_empty()
            || !access_token.is_empty()
            || export_doc.is_none())
    {
        let key = trim(&key_probe).to_owned();
        if !looks_like_console_api_key(Some(&json!(key))) {
            return msg(400, "需要 sk-ant-api03-… Console API Key");
        }
        let mut o = Map::new();
        o.insert("type".into(), json!("apikey"));
        o.insert("mode".into(), json!("apikey"));
        o.insert("api_key".into(), json!(key));
        o.insert("access_token".into(), json!(key));
        o.insert(
            "base_url".into(),
            first(&body, &["base_url", "baseUrl"])
                .cloned()
                .unwrap_or(json!("https://api.anthropic.com")),
        );
        o.insert("source".into(), json!("console-api-key"));
        if let Some(s) = first(&body, &["auth_scheme", "authScheme"]) {
            o.insert("auth_scheme".into(), s.clone());
        }
        Value::Object(o)
    } else if !session_key.is_empty() {
        let grant = match cx
            .rt
            .session_key_to_oauth(&existing, trim(&session_key), inference)
            .await
        {
            Ok(g) => g,
            Err(e) => return import_failure(e.code.as_deref(), &e.message),
        };
        from_vm = !grant.on_controller;
        attempt = grant.attempt;
        let mut o = grant.oauth;
        if inference && let Some(m) = o.as_object_mut() {
            m.insert("type".into(), json!("setup-token"));
            m.insert("mode".into(), json!("setup-token"));
            m.insert("oauth_registration".into(), json!("console"));
        }
        o
    } else if let Some(doc) = &export_doc {
        sub2api_account_to_oauth(doc, &existing, cx.now())
    } else if !access_token.is_empty() {
        let mut o = Map::new();
        o.insert("access_token".into(), json!(trim(&access_token)));
        o.insert("refresh_token".into(), or_null(&body, "refresh_token"));
        o.insert("expires_at".into(), or_null(&body, "expires_at"));
        o.insert("email".into(), or_null(&body, "email"));
        o.insert("account_uuid".into(), or_null(&body, "account_uuid"));
        o.insert("org_uuid".into(), or_null(&body, "org_uuid"));
        o.insert(
            "scope".into(),
            body.get("scope")
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or(if inference {
                    json!("user:inference")
                } else {
                    Value::Null
                }),
        );
        let source = |d: &str| {
            body.get("source")
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or(json!(d))
        };
        o.insert(
            "source".into(),
            source(if inference {
                "claude-setup-token"
            } else {
                "access-token"
            }),
        );
        let rt_text = string_or_empty(body.get("refresh_token").filter(|v| truthy(Some(v))));
        if looks_like_official_setup_token(&access_token)
            || (inference && trim(&rt_text).is_empty())
        {
            o.insert("type".into(), json!("official-setup-token"));
            o.insert("mode".into(), json!("official-setup-token"));
            o.insert("refresh_token".into(), json!(""));
            o.insert("scope".into(), json!("user:inference"));
            o.insert("source".into(), source("claude-setup-token"));
            if !truthy(o.get("expires_at")) {
                o.insert(
                    "expires_at".into(),
                    json!(cx.now() + 365 * 24 * 60 * 60 * 1000),
                );
            }
        } else if inference {
            o.insert("type".into(), json!("setup-token"));
            o.insert("mode".into(), json!("setup-token"));
        }
        Value::Object(o)
    } else {
        return msg(400, "sessionKey or access_token required");
    };
    if let Some(s) = first(&body, &["auth_scheme", "authScheme"]) {
        if let Some(m) = oauth.as_object_mut() {
            m.insert("auth_scheme".into(), s.clone());
        }
    }
    if let Some(src) = explicit_load_source(&body) {
        if let Some(m) = oauth.as_object_mut() {
            m.insert("source".into(), json!(src));
        }
    }
    if truthy(oauth.get("access_token"))
        && !wants_api_key
        && (!from_vm || (!truthy(oauth.get("email")) && !proxy_url.is_empty()))
    {
        oauth = cx.rt.enrich_identity(oauth, &proxy_url).await;
    }
    let source = oauth
        .get("source")
        .filter(|v| truthy(Some(v)))
        .map(|v| string_or_empty(Some(v)))
        .unwrap_or_else(|| "sessionKey-cookie-auth".into());
    let committed = commit_imported_oauth(
        &cx,
        &mut existing,
        CommitArgs {
            vm_id: vm_id.clone(),
            oauth,
            source: source.clone(),
            name: body.get("name").cloned(),
            skip_official_cc: false,
            actor: actor_of(&auth),
            load_source: source,
            attempt,
            from_native_login: false,
            force_overwrite: truthy(body.get("force_overwrite")),
            allow_duplicate_refresh: truthy(body.get("allow_duplicate_refresh")),
        },
    )
    .await;
    if !committed.ok {
        return json(
            st(committed.status.unwrap_or(502)),
            &json!({ "ok": false, "error": committed.error }),
        );
    }
    let tag = cx.rt.supplier_tag(&vm_id);
    let vm = super::super::lifecycle::attach_supplier(summary(&cx, &existing), tag.as_ref());
    let mut d = Map::new();
    d.insert("vm".into(), vm);
    d.insert("proxy_used".into(), json!(!proxy_url.is_empty()));
    if let Some(e) = path(Some(&existing), &["claude", "email"]) {
        d.insert("oauth_email".into(), e.clone());
    }
    if let Some(h) = path(Some(&existing), &["claude", "has_refresh"]) {
        d.insert("has_refresh".into(), h.clone());
    }
    d.insert(
        "official_cc_bootstrap".into(),
        if truthy(Some(&committed.official_cc_bootstrap)) {
            committed.official_cc_bootstrap
        } else {
            Value::Null
        },
    );
    if let Some(t) = committed.telemetry_error {
        d.insert("telemetry_error".into(), t);
    }
    if let Some(w) = committed.dual_write_warning {
        d.insert("dual_write_warning".into(), w);
    }
    ok(Value::Object(d))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_payload_needs_rt_exchange_distinguishes_at_rt_and_rejected_inputs() {
        assert!(codex_payload_needs_rt_exchange(&json!({
            "mode": "refresh_token",
            "raw": "rt_only_token"
        })));
        assert!(!codex_payload_needs_rt_exchange(&json!({
            "mode": "refresh_token",
            "raw": "sk-ant-oat01-claude"
        })));
        assert!(!codex_payload_needs_rt_exchange(&json!({
            "mode": "access_token",
            "raw": "eyJ_at_token"
        })));
        assert!(codex_payload_needs_rt_exchange(&json!({
            "auth_json": "{\"tokens\":{\"refresh_token\":\"rt_only\"}}"
        })));
        assert!(!codex_payload_needs_rt_exchange(&json!({
            "auth_json": "{\"tokens\":{\"access_token\":\"at_ok\",\"refresh_token\":\"rt_ok\"}}"
        })));
        assert!(!codex_payload_needs_rt_exchange(&json!({
            "OPENAI_API_KEY": "sk-proj-not-oauth"
        })));
    }

    #[test]
    fn derive_codex_credential_key_matches_node_precedence() {
        assert_eq!(
            derive_codex_credential_key(
                "vm-1",
                Some("acct-123"),
                Some("User@Example.com"),
                &json!({})
            ),
            "openai:acct-123"
        );
        assert_eq!(
            derive_codex_credential_key("vm-1", None, Some("User@Example.com"), &json!({})),
            "openai:email:user@example.com"
        );
        let tok_key = derive_codex_credential_key(
            "vm-1",
            None,
            None,
            &json!({ "refresh_token": "rt-secret" }),
        );
        assert!(tok_key.starts_with("openai:tok:") && tok_key.len() == "openai:tok:".len() + 16);
        assert_eq!(
            derive_codex_credential_key("vm-1", None, None, &json!({})),
            "openai:slot:vm-1"
        );
    }

    #[test]
    fn explicit_load_source_prefers_load_source_then_source_and_trims() {
        assert_eq!(
            explicit_load_source(&json!({"load_source": " afo-second-link ", "source": "other"})),
            Some("afo-second-link".into())
        );
        assert_eq!(
            explicit_load_source(&json!({"source": "afo-second-token"})),
            Some("afo-second-token".into())
        );
        assert_eq!(explicit_load_source(&json!({"source": "   "})), None);
        assert_eq!(explicit_load_source(&json!({})), None);
        let long = "x".repeat(80);
        assert_eq!(
            explicit_load_source(&json!({"load_source": long}))
                .unwrap()
                .len(),
            64
        );
    }

    #[test]
    fn looks_like_claude_secret_matches_case_insensitively() {
        assert!(looks_like_claude_secret("sk-ant-api03-xxx"));
        assert!(looks_like_claude_secret("SK-ANT-OAT01-xxx"));
        assert!(looks_like_claude_secret("  sk-ant-sid01-xxx "));
        assert!(!looks_like_claude_secret("eyJhbGciOiJSUzI1NiJ9"));
        assert!(!looks_like_claude_secret("rt_valid_token"));
    }

    #[test]
    fn looks_like_claude_secret_utf8_multibyte_does_not_panic() {
        assert!(!looks_like_claude_secret("中文密钥测试"));
        assert!(looks_like_claude_secret("sk-ant-api03-test"));
    }
}
