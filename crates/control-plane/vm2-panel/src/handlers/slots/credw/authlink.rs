//! `POST /vms/:id/oauth/generate-auth-url` (panel-routes.mjs:10123) and
//! `POST /vms/:id/oauth/exchange-code` (:10207): the browser OAuth link flow. The PKCE session store
//! and the exchange (`kin-oauth-auth`, in the slot or on the controller) are vm2-oauth's, behind
//! [`super::port::SlotCredRuntime`]; the grant is committed with [`super::commit`].

use super::commit::{CommitArgs, commit_imported_oauth};
use super::port::HelperError;
use super::{actor_of, commit_ctx, err, ok, read_existing, seg4, st, summary};
use crate::auth::AuthContext;
use crate::body::read_json_body;
use crate::handlers::RequestMeta;
use crate::handlers::siwc_terms::{is_siwc_request, require_current_terms};
use crate::handlers::slots::js::{path, string_or_empty, truthy};
use crate::response::json;
use crate::state::PanelState;
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};
use std::sync::LazyLock;
use vm2_oauth::setup_token::{SETUP_TOKEN_FLAVOR, looks_like_official_setup_token};
use vm2_slot::json_bridge::from_serde;

/// `{ ok:false, error:{ message:'vm not found, 请先创建种子虚拟机' } }`.
fn seed_vm_missing() -> Response {
    super::msg(404, "vm not found, 请先创建种子虚拟机")
}

/// `normalizeOauthFlavor(raw)` (oauth/oauth-auth-url.mjs:88).
pub fn normalize_oauth_flavor(raw: &str) -> &'static str {
    let raw = if raw.is_empty() { "cai" } else { raw };
    let key = crate::handlers::slots::js::trim(raw)
        .to_lowercase()
        .replace('-', "_");
    match key.as_str() {
        "claude_code" | "cc" | "official" => "claude_code",
        "setup_token" | "inference" => "setup_token",
        _ => "cai",
    }
}

/// `a || b || ...` over body fields as a JS string (`String(x)` of the first truthy one).
fn first_str(body: &Value, keys: &[&str], default: &str) -> String {
    keys.iter()
        .find_map(|k| body.get(*k).filter(|v| truthy(Some(v))))
        .map(|v| string_or_empty(Some(v)))
        .unwrap_or_else(|| default.to_owned())
}

/// `slotProxyHint(px, label)` (panel-routes.mjs:1148).
fn slot_proxy_hint(px: &Value, label: Option<String>) -> Value {
    if !truthy(px.get("host")) {
        return Value::Null;
    }
    let mut endpoint = string_or_empty(px.get("host"));
    if truthy(px.get("port")) {
        endpoint = format!("{endpoint}:{}", string_or_empty(px.get("port")));
    }
    match label.filter(|l| !l.is_empty()) {
        Some(l) => json!(format!("{l} · {endpoint}")),
        None => json!(endpoint),
    }
}

/// `String(e.message || e).slice(0, 240)`.
fn slice240(s: &str) -> String {
    vm2_oauth::js::slice_utf16(s, 240)
}

pub(super) fn codex_err_response(e: super::port::CodexCredError) -> Response {
    if let Some(data) = e.data {
        return json(
            st(e.status),
            &json!({ "ok": false, "error": { "code": e.code, "message": slice240(&e.message) }, "data": data }),
        );
    }
    err(e.status, &e.code, &slice240(&e.message))
}

/// `POST /api/panel/vms/:id/oauth/generate-auth-url`.
pub async fn generate_auth_url(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let body = match read_json_body(body, 8 * 1024).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    if is_siwc_request(&body) {
        if let Err(response) = require_current_terms(&state, &auth).await {
            return response;
        }
    }
    let cx = match commit_ctx(&state) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let id = seg4(&meta.path);
    let Some(existing) = read_existing(&cx, &id) else {
        return seed_vm_missing();
    };
    let proxy_url = match cx.rt.require_slot_proxy(&existing, &body) {
        Ok(u) => u,
        Err(r) => return err(r.status, "proxy_required", &r.message),
    };
    if vm2_slot::kind::is_codex_vm(&from_serde(&existing)) {
        return match cx.rt.codex_generate_auth_url(&id, &proxy_url, &body).await {
            Ok(generated) => {
                let px = existing.get("proxy").cloned().unwrap_or(json!({}));
                let px = if px.is_object() { px } else { json!({}) };
                let label = cx.rt.proxy_label(px.get("id").and_then(Value::as_str));
                let mut out = generated.as_object().cloned().unwrap_or_default();
                out.insert("proxy_hint".into(), slot_proxy_hint(&px, label));
                ok(Value::Object(out))
            }
            Err(e) => codex_err_response(e),
        };
    }
    let flavor = body
        .get("flavor")
        .filter(|v| truthy(Some(v)))
        .or_else(|| body.get("type").filter(|v| truthy(Some(v))))
        .cloned()
        .unwrap_or(json!("cai"));
    if normalize_oauth_flavor(&string_or_empty(Some(&flavor))) == "claude_code" {
        return err(
            409,
            "native_login_required",
            "请使用 Claude Code 授权终端生成链接",
        );
    }
    match cx.rt.generate_auth_url(&id, &proxy_url, &flavor).await {
        Ok(generated) => {
            let px = existing.get("proxy").cloned().unwrap_or(json!({}));
            let px = if px.is_object() { px } else { json!({}) };
            let label = cx.rt.proxy_label(px.get("id").and_then(Value::as_str));
            let mut out = generated.as_object().cloned().unwrap_or_default();
            out.insert("proxy_hint".into(), slot_proxy_hint(&px, label));
            ok(Value::Object(out))
        }
        Err(e) => err(
            400,
            e.code.as_deref().unwrap_or("generate_auth_url_failed"),
            &slice240(&e.message),
        ),
    }
}

static NATIVE_SESSION: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^native-[a-f0-9]{32}$").expect("regex"));

/// The exchange's failure answer (`catch (e)` of the route).
fn exchange_failure(e: &HelperError) -> Response {
    let code = e.code.as_deref().unwrap_or("");
    if matches!(
        code,
        "session_expired" | "session_vm_mismatch" | "code_required"
    ) {
        return err(400, code, &slice240(&e.message));
    }
    let (status, error) =
        vm2_oauth::oauth_auth::panel_import_error_payload(&e.message, e.code.as_deref());
    let status = if status == 500 { 502 } else { status };
    json(st(status), &json!({ "ok": false, "error": error }))
}

/// `POST /api/panel/vms/:id/oauth/exchange-code`.
pub async fn exchange_code(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let body = match read_json_body(body, 16 * 1024).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    if is_siwc_request(&body) {
        if let Err(response) = require_current_terms(&state, &auth).await {
            return response;
        }
    }
    let cx = match commit_ctx(&state) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let id = seg4(&meta.path);
    let Some(mut existing) = read_existing(&cx, &id) else {
        return seed_vm_missing();
    };
    let proxy_url = match cx.rt.require_slot_proxy(&existing, &body) {
        Ok(u) => u,
        Err(r) => return err(r.status, "proxy_required", &r.message),
    };
    let code = first_str(
        &body,
        &["code", "auth_code", "callback", "callback_url"],
        "",
    );
    let flavor = first_str(&body, &["flavor", "type"], "");
    let session = first_str(&body, &["session_id", "sessionId"], "");
    if vm2_slot::kind::is_codex_vm(&from_serde(&existing)) {
        let actor = actor_of(&auth);
        return match cx
            .rt
            .codex_exchange_auth_code(&existing, &session, &code, &proxy_url, &body, &actor)
            .await
        {
            Ok(mut data) => {
                super::import::finalize_codex_credential_commit(
                    &cx,
                    &id,
                    &existing,
                    &body,
                    &proxy_url,
                    actor,
                    "codex_oauth".to_owned(),
                    &mut data,
                );
                ok(data)
            }
            Err(e) => codex_err_response(e),
        };
    }
    if normalize_oauth_flavor(&flavor) == "claude_code" || NATIVE_SESSION.is_match(&session) {
        return err(
            409,
            "native_login_required",
            "请在 Claude Code 授权终端提交回调",
        );
    }
    let official_code = looks_like_official_setup_token(&code);
    let grant = if official_code {
        cx.rt.complete_setup_token(&id, &session, &code).await
    } else {
        cx.rt.exchange_auth_code(&existing, &session, &code).await
    };
    let grant = match grant {
        Ok(g) => g,
        Err(e) => return exchange_failure(&e),
    };
    let from_vm = !official_code && !grant.on_controller;
    let mut oauth = grant.oauth;
    if !oauth.is_object() {
        oauth = json!({});
    }
    let oflavor = string_or_empty(oauth.get("flavor"));
    let wants_setup = normalize_oauth_flavor(&flavor) == "setup_token"
        || oflavor == "setup_token"
        || oflavor == "setup-token";
    {
        let m = oauth.as_object_mut().expect("object");
        if official_code
            || oflavor == SETUP_TOKEN_FLAVOR
            || vm2_oauth::mode::is_official_setup_token_grant(&Value::Object(m.clone()))
        {
            m.insert("type".into(), json!("official-setup-token"));
            m.insert("mode".into(), json!("official-setup-token"));
        } else if wants_setup {
            m.insert("type".into(), json!("setup-token"));
            m.insert("mode".into(), json!("setup-token"));
            m.insert("oauth_registration".into(), json!("console"));
        }
        if let Some(s) = body
            .get("auth_scheme")
            .filter(|v| truthy(Some(v)))
            .or_else(|| body.get("authScheme").filter(|v| truthy(Some(v))))
        {
            m.insert("auth_scheme".into(), s.clone());
        }
    }
    if truthy(oauth.get("access_token"))
        && (!from_vm || (!truthy(oauth.get("email")) && !proxy_url.is_empty()))
    {
        oauth = cx.rt.enrich_identity(oauth, &proxy_url).await;
    }
    let source = oauth
        .get("source")
        .filter(|v| truthy(Some(v)))
        .map(|v| string_or_empty(Some(v)))
        .unwrap_or_else(|| "oauth-auth-url".into());
    let flavor_out = oauth
        .get("flavor")
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or(Value::Null);
    let committed = commit_imported_oauth(
        &cx,
        &mut existing,
        CommitArgs {
            vm_id: id.clone(),
            oauth,
            source: source.clone(),
            name: body.get("name").cloned(),
            skip_official_cc: false,
            actor: actor_of(&auth),
            load_source: source.clone(),
            attempt: grant.attempt,
            from_native_login: false,
            force_overwrite: true,
            allow_duplicate_refresh: false,
        },
    )
    .await;
    if !committed.ok {
        return json(
            st(committed.status.unwrap_or(502)),
            &json!({ "ok": false, "error": committed.error }),
        );
    }
    let tag = cx.rt.supplier_tag(&id);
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
    d.insert("source".into(), json!(source));
    d.insert("flavor".into(), flavor_out);
    ok(Value::Object(d))
}
