//! Login, two-factor sign-in, logout, `/me` and self-service 2FA.
//!
//! Ports `src/lib/admin/panel-routes.mjs:2905-3038` (login guard wrapper, `grantPanelSession`,
//! `twoFactorFailure`, `POST /login`, `POST /login/totp`, `POST /logout`) and :3096-3153
//! (`GET /me`, `/2fa*`). The gate in [`crate::app`] has already authenticated `/me` and `/2fa*`
//! (both run before the RBAC check, as in Node).

use super::RequestMeta;
use crate::acl::{capabilities_for_role, me_payload, normalize_panel_role, views_for_role};
use crate::auth::{
    AuthContext, LoginIdentity, bootstrap_env_admin, login_rejected, totp_required,
    two_factor_failure, verify_panel_login,
};
use crate::body::{read_json_body, read_json_body_or_empty};
use crate::jscompat_local::{body_field, js_string, truthy};
use crate::response::{json, ok};
use crate::routes::spec::Method;
use crate::security::{
    SESSION_TTL_SECS, clear_panel_session_cookie, extract_panel_token, panel_cookie_secure,
    panel_session_cookie,
};
use crate::session::NewSession;
use crate::state::PanelState;
use crate::twofa::{CHALLENGE_TTL_MS, TwoFactorError};
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, get, post};
use http::{HeaderValue, StatusCode, header};
use serde_json::{Map, Value, json};

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![
        (Method::Post, "/api/panel/login", post(login)),
        (Method::Post, "/api/panel/login/totp", post(login_totp)),
        (Method::Post, "/api/panel/logout", post(logout)),
        (Method::Get, "/api/panel/me", get(me)),
        (Method::Get, "/api/panel/2fa", get(two_factor_status)),
        (Method::Post, "/api/panel/2fa/setup", post(two_factor_setup)),
        (
            Method::Post,
            "/api/panel/2fa/enable",
            post(two_factor_enable),
        ),
        (
            Method::Post,
            "/api/panel/2fa/disable",
            post(two_factor_disable),
        ),
        (
            Method::Post,
            "/api/panel/2fa/recovery",
            post(two_factor_recovery),
        ),
    ]
}

fn login_rate_limited(reason: &str, retry_after: i64) -> Response {
    let mut res = json(
        StatusCode::TOO_MANY_REQUESTS,
        &json!({
            "ok": false,
            "error": {
                "message": "登录尝试过于频繁，请稍后再试",
                "type": "rate_limited",
                "code": reason,
                "retry_after": retry_after,
            }
        }),
    );
    if let Ok(v) = HeaderValue::from_str(&retry_after.to_string()) {
        res.headers_mut().insert(header::RETRY_AFTER, v);
    }
    res
}

/// `grantPanelSession(authed, { password })`.
async fn grant_panel_session(
    state: &PanelState,
    meta: &RequestMeta,
    authed: &LoginIdentity,
    password: &str,
) -> Response {
    let now = state.now();
    let mut buyer_id = authed.id.clone();
    if authed.from_env && !password.is_empty() {
        buyer_id = bootstrap_env_admin(state, &authed.username, password, now).await;
    }
    let buyer = match (&buyer_id, authed.from_env) {
        (Some(id), _) => Some(json!({ "id": id })),
        (None, true) => Some(json!({ "configuredAdmin": true })),
        (None, false) => None,
    };
    let token = state
        .sessions
        .create(
            &authed.username,
            None,
            NewSession {
                role: Some(authed.role.clone()),
                buyer,
                user_id: buyer_id.map(Value::String),
            },
            now,
        )
        .await;
    let secure = panel_cookie_secure(&meta.headers, meta.encrypted, &state.config.env);
    let role = normalize_panel_role(Some(&authed.role));
    let mut res = json(
        StatusCode::OK,
        &json!({
            "ok": true,
            "token": token,
            "user": authed.username,
            "role": authed.role,
            "views": views_for_role(role),
            "capabilities": capabilities_for_role(role),
            "expires_in": SESSION_TTL_SECS,
        }),
    );
    if let Ok(v) = HeaderValue::from_str(&panel_session_cookie(&token, secure)) {
        res.headers_mut().insert(header::SET_COOKIE, v);
    }
    res
}

/// `POST /api/panel/login`.
async fn login(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let body = match read_json_body(body, 4096).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    if body.is_null() {
        // Node reads `body.username` on `null` and fails with a TypeError -> 500.
        return crate::response::internal_error();
    }
    let username = body_field(&body, &["username", "user", "u"]);
    let password = body_field(&body, &["password", "pass", "p"]);
    let ip = meta.client_ip();
    let now = state.now();
    let gate = state.login_guard.check(&ip, &username, now);
    if !gate.ok {
        return login_rate_limited(
            gate.reason.unwrap_or("ip_rate"),
            gate.retry_after.unwrap_or(60),
        );
    }
    let authed = match verify_panel_login(&state, &username, &password, now).await {
        Ok(Some(a)) => a,
        Ok(None) => {
            state.login_guard.fail(&ip, now);
            return login_rejected();
        }
        Err(e) => {
            tracing::error!(error = %e, "panel login lookup failed");
            return crate::response::internal_error();
        }
    };
    let needs_code = match state.two_factor.is_enabled(&authed.username).await {
        Ok(v) => v,
        Err(e) => return two_factor_failure(&e),
    };
    if needs_code {
        let code = body_field(&body, &["code", "totp", "otp"]);
        if code.is_empty() {
            let claims = json!({
                "role": authed.role,
                "id": authed.id,
                "source": if authed.from_env { "env" } else { "db" },
            });
            return match state
                .two_factor
                .issue_challenge(&authed.username, CHALLENGE_TTL_MS, claims, now)
                .await
            {
                Ok(ch) => totp_required(&ch.challenge, ch.expires_in),
                Err(e) => two_factor_failure(&e),
            };
        }
        if let Err(e) = state
            .two_factor
            .verify_code(&authed.username, &code, now)
            .await
        {
            state.login_guard.fail(&ip, now);
            return two_factor_failure(&e);
        }
    }
    state.login_guard.success(&ip);
    grant_panel_session(&state, &meta, &authed, &password).await
}

/// `POST /api/panel/login/totp`.
async fn login_totp(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let body = match read_json_body(body, 4096).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    if body.is_null() {
        return crate::response::internal_error();
    }
    let ip = meta.client_ip();
    let now = state.now();
    let gate = state.login_guard.check(&ip, "", now);
    if !gate.ok {
        return login_rate_limited(
            gate.reason.unwrap_or("ip_rate"),
            gate.retry_after.unwrap_or(60),
        );
    }
    let challenge = body_field(&body, &["challenge", "token"]);
    let opened = match state.two_factor.consume_challenge(&challenge, now).await {
        Ok(o) => o,
        Err(e) => {
            state.login_guard.fail(&ip, now);
            return two_factor_failure(&e);
        }
    };
    // Re-read the account: a role change or a disable since the password step wins.
    let fresh = match state.users.get_by_username(&opened.username).await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(error = %e, "panel user lookup failed");
            return crate::response::internal_error();
        }
    };
    if fresh.as_ref().is_some_and(|f| !f.enabled) {
        return json(
            StatusCode::FORBIDDEN,
            &json!({ "ok": false, "error": { "message": "账号已停用", "code": "user_disabled", "type": "auth" } }),
        );
    }
    let code = body_field(&body, &["code", "totp", "otp"]);
    if let Err(e) = state
        .two_factor
        .verify_code(&opened.username, &code, now)
        .await
    {
        state.login_guard.fail(&ip, now);
        return two_factor_failure(&e);
    }
    state.login_guard.success(&ip);
    let claim = |k: &str| opened.claims.as_object().and_then(|o| o.get(k));
    let claim_str = |k: &str| truthy(claim(k)).then(|| js_string(claim(k)));
    let authed = LoginIdentity {
        username: fresh
            .as_ref()
            .map(|f| f.username.clone())
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| opened.username.clone()),
        role: fresh
            .as_ref()
            .map(|f| f.role.clone())
            .filter(|r| !r.is_empty())
            .or_else(|| claim_str("role"))
            .unwrap_or_else(|| "admin".to_owned()),
        id: fresh
            .as_ref()
            .map(|f| f.id.clone())
            .filter(|i| !i.is_empty())
            .or_else(|| claim_str("id")),
        from_env: fresh.is_none()
            && matches!(claim("source"), Some(Value::String(s)) if s == "env"),
    };
    grant_panel_session(&state, &meta, &authed, "").await
}

/// `POST /api/panel/logout`.
async fn logout(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let tok = extract_panel_token(&meta.headers);
    if !tok.is_empty() {
        state.sessions.revoke(&tok).await;
    }
    let secure = panel_cookie_secure(&meta.headers, meta.encrypted, &state.config.env);
    let mut res = json(StatusCode::OK, &json!({ "ok": true }));
    if let Ok(v) = HeaderValue::from_str(&clear_panel_session_cookie(secure)) {
        res.headers_mut().insert(header::SET_COOKIE, v);
    }
    res
}

/// `GET /api/panel/me`: the payload twice, top level and under `data`.
async fn me(State(state): State<PanelState>, Extension(auth): Extension<AuthContext>) -> Response {
    let identity = auth.identity();
    let quota = if auth.is_master_kind() {
        None
    } else {
        auth.vm_create_quota
    };
    let me = me_payload(&identity, quota);
    let mut payload = match serde_json::to_value(&me) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    };
    // `runningVersion = readLocalVersion(project)` (panel-routes.mjs:1313): the configured value,
    // else the one P4's release deps read at boot (P9: vm2d never set `config.version`, so the
    // console showed an empty version).
    let version = if !state.config.version.is_empty() {
        state.config.version.clone()
    } else {
        state
            .release
            .as_ref()
            .map(|r| r.running_version.clone())
            .unwrap_or_default()
    };
    payload.insert("version".into(), json!(version));
    // `...afoBackendModeStore.getView()` (`backend_mode`, `afo_mode`): the embedder's extras, else
    // the slot ops runtime that also serves `GET /api/panel/afo/mode` (P9: the console reads
    // `me.backend_mode` / `me.afo_mode` for the AFO banner and slot list; vm2d set no extras).
    let mut extras = state.me_extras.extras();
    if extras.is_empty() {
        if let Some(Value::Object(view)) = crate::handlers::slots::list::service(&state)
            .and_then(|s| s.ops_runtime.clone())
            .map(|rt| rt.afo_view())
        {
            extras = view;
        }
    }
    for (k, v) in extras {
        payload.insert(k, v);
    }
    let mut out = Map::new();
    out.insert("ok".into(), json!(true));
    for (k, v) in &payload {
        out.insert(k.clone(), v.clone());
    }
    out.insert("data".into(), Value::Object(payload));
    json(StatusCode::OK, &Value::Object(out))
}

// ------------------------------------------------------------------------------- 2FA

/// `String(req.panelUser || '')`, or the 403 Node answers without one.
///
/// Difference from Node (DIFFERENCES.md #1): only panel sessions qualify. Node's `requireAuth` sets
/// `panelUser = 'master'` for the master key (and `'integration'` for delegation), so Node let those
/// manage the 2FA of a DB account literally named `master`, contrary to its own comment.
pub fn two_factor_self(auth: &AuthContext) -> Option<String> {
    let session_user = match auth.kind {
        crate::auth::AuthKind::Session => auth.user.as_deref(),
        _ => None,
    };
    session_user.filter(|u| !u.is_empty()).map(str::to_owned)
}

/// The 403 for 2FA management without a panel session.
pub fn panel_session_required() -> Response {
    json(
        StatusCode::FORBIDDEN,
        &json!({ "ok": false, "error": { "code": "panel_session_required", "message": "请使用面板账号登录后再管理两步验证" } }),
    )
}

/// `reauth(body)`: changing a second factor must prove the first one again.
async fn reauth(state: &PanelState, user: &str, body: &Value) -> Result<(), TwoFactorError> {
    let password = body_field(body, &["password", "pass"]);
    if password.is_empty() {
        return Err(TwoFactorError {
            message: "请输入当前密码".to_owned(),
            code: "password_required",
            status: 400,
        });
    }
    match verify_panel_login(state, user, &password, state.now()).await {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err(TwoFactorError {
            message: "当前密码不正确".to_owned(),
            code: "password_invalid",
            status: 403,
        }),
        Err(e) => Err(TwoFactorError::foreign(e.to_string())),
    }
}

fn merged(status: &crate::twofa::TwoFactorStatus, extra: Value) -> Value {
    let mut base = match serde_json::to_value(status) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    };
    if let Value::Object(e) = extra {
        for (k, v) in e {
            base.insert(k, v);
        }
    }
    ok(Value::Object(base))
}

async fn two_factor_status(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    let Some(me) = two_factor_self(&auth) else {
        return panel_session_required();
    };
    match state.two_factor.status(&me).await {
        Ok(s) => json(
            StatusCode::OK,
            &ok(serde_json::to_value(s).unwrap_or(Value::Null)),
        ),
        Err(e) => two_factor_failure(&e),
    }
}

async fn two_factor_setup(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let Some(me) = two_factor_self(&auth) else {
        return panel_session_required();
    };
    let body = read_json_body_or_empty(body, 4096).await;
    let result = async {
        reauth(&state, &me, &body).await?;
        state
            .two_factor
            .begin_setup(&me, "vm2api", &me, state.now())
            .await
    }
    .await;
    match result {
        Ok(setup) => json(
            StatusCode::OK,
            &ok(serde_json::to_value(setup).unwrap_or(Value::Null)),
        ),
        Err(e) => two_factor_failure(&e),
    }
}

async fn two_factor_enable(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let Some(me) = two_factor_self(&auth) else {
        return panel_session_required();
    };
    let body = read_json_body_or_empty(body, 4096).await;
    let code = body_field(&body, &["code", "totp", "otp"]);
    let result = async {
        let codes = state
            .two_factor
            .confirm_setup(&me, &code, state.now())
            .await?;
        // Other sessions were opened without a second factor; make them re-authenticate.
        let keep = (!auth.token.is_empty()).then_some(auth.token.as_str());
        state.sessions.revoke_user(&me, keep).await;
        let status = state.two_factor.status(&me).await?;
        Ok::<_, TwoFactorError>(merged(&status, json!({ "recovery_codes": codes })))
    }
    .await;
    match result {
        Ok(v) => json(StatusCode::OK, &v),
        Err(e) => two_factor_failure(&e),
    }
}

async fn two_factor_disable(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let Some(me) = two_factor_self(&auth) else {
        return panel_session_required();
    };
    let body = read_json_body_or_empty(body, 4096).await;
    let result = async {
        reauth(&state, &me, &body).await?;
        let code = body_field(&body, &["code", "totp", "otp"]);
        state
            .two_factor
            .verify_code(&me, &code, state.now())
            .await?;
        state.two_factor.disable(&me).await?;
        let status = state.two_factor.status(&me).await?;
        Ok::<_, TwoFactorError>(merged(&status, json!({ "disabled": true })))
    }
    .await;
    match result {
        Ok(v) => json(StatusCode::OK, &v),
        Err(e) => two_factor_failure(&e),
    }
}

async fn two_factor_recovery(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let Some(me) = two_factor_self(&auth) else {
        return panel_session_required();
    };
    let body = read_json_body_or_empty(body, 4096).await;
    let result = async {
        reauth(&state, &me, &body).await?;
        let codes = state
            .two_factor
            .regenerate_recovery_codes(&me, state.now())
            .await?;
        let status = state.two_factor.status(&me).await?;
        Ok::<_, TwoFactorError>(merged(&status, json!({ "recovery_codes": codes })))
    }
    .await;
    match result {
        Ok(v) => json(StatusCode::OK, &v),
        Err(e) => two_factor_failure(&e),
    }
}
