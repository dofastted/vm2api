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
        let proxy_url = match cx.rt.require_slot_proxy(&existing, &body) {
            Ok(u) => u,
            Err(r) => {
                let code = r.reason.as_deref().unwrap_or("proxy_required");
                return err(r.status, code, &r.message);
            }
        };
        let key_probe = [&api_key_raw, &session_key, &access_token]
            .into_iter()
            .find(|s| !s.is_empty())
            .cloned()
            .unwrap_or_default();
        if looks_like_console_api_key(Some(&json!(key_probe)))
            || requested == "apikey"
            || requested == "console"
        {
            return err(
                400,
                "codex_oauth_required",
                "Codex/GPT 槽只支持 ChatGPT OAuth 凭证（auth.json / refresh_token / access_token）",
            );
        }
        return match cx
            .rt
            .codex_import_credential(&existing, &body, &proxy_url, &actor_of(&auth))
            .await
        {
            Ok(mut data) => {
                let tag = cx.rt.supplier_tag(&vm_id);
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
    ok(Value::Object(d))
}
