//! Login, two-factor sign-in, logout, `/me` and self-service 2FA.
//!
//! Ports `src/lib/admin/panel-routes.mjs:2905-3038` (login guard wrapper, `grantPanelSession`,
//! `twoFactorFailure`, `POST /login`, `POST /login/totp`, `POST /logout`) and :3096-3153
//! (`GET /me`, `/2fa*`). The gate in [`crate::app`] has already authenticated `/me` and `/2fa*`
//! (both run before the RBAC check, as in Node).

use super::RequestMeta;
use crate::acl::{capabilities_for_role, me_payload, views_for_role};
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
    let role = state.resolve_role(&authed.role);
    if role == crate::acl::PanelRole::Unknown {
        return crate::response::json(
            StatusCode::FORBIDDEN,
            &crate::response::fail_body("forbidden", "Forbidden"),
        );
    }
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

#[cfg(test)]
mod tests {
    //! #4436: the public factory password must not buy an admin session on an existing install.
    //!
    //! Every case drives the real `POST /api/panel/login` route through [`crate::app::panel_app`]
    //! — the same gate, rate limiter, handler and session grant production uses. In-memory stores
    //! and synthetic credentials only: no database, no network, no real deployment.
    use crate::auth::{PUBLIC_DEFAULT_ADMIN_PASSWORD, rotate_public_default_admin_password};
    use crate::config::{Env, PanelConfig};
    use crate::password::{hash_password, verify_password};
    use crate::state::{PanelState, PanelStateBuilder};
    use crate::store::{MemorySessions, MemorySettings, MemoryUsers, PanelUserRecord};
    use axum::body::Body;
    use http::{Request, StatusCode};
    use http_body_util::BodyExt as _;
    use serde_json::{Value, json};
    use std::sync::Arc;
    use tower::ServiceExt as _;

    const CUSTOM: &str = "operator-chosen-passphrase";

    struct Fixture {
        state: PanelState,
        users: Arc<MemoryUsers>,
    }

    /// A panel whose env admin is `admin` with `env_password`, plus the DB rows given.
    fn fixture(env_password: &str, rows: Vec<PanelUserRecord>) -> Fixture {
        let users = Arc::new(MemoryUsers::new());
        for r in rows {
            users.upsert(r);
        }
        let config = PanelConfig::from_env(Env::from_pairs([
            ("VM2API_ADMIN_USER", "admin"),
            ("VM2API_ADMIN_PASSWORD", env_password),
        ]));
        let state = PanelStateBuilder::new(
            config,
            Arc::new(MemorySettings::new()),
            users.clone(),
            Arc::new(MemorySessions::new()),
        )
        .build();
        Fixture { state, users }
    }

    fn db_admin(password: &str) -> PanelUserRecord {
        PanelUserRecord {
            id: "u-admin".to_owned(),
            username: "admin".to_owned(),
            password_hash: hash_password(password),
            role: "admin".to_owned(),
            enabled: true,
            vm_create_quota: 0.0,
        }
    }

    /// `POST /api/panel/login` exactly as a browser sends it. Returns (status, body).
    async fn login(state: &PanelState, username: &str, password: &str) -> (StatusCode, Value) {
        // A fresh client IP per call so the login guard never masks the answer under test.
        let ip = format!("198.51.100.{}", (rand_octet() % 250) + 1);
        let req = Request::builder()
            .method("POST")
            .uri("/api/panel/login")
            .header("content-type", "application/json")
            .header("x-forwarded-for", ip)
            .body(Body::from(
                json!({ "username": username, "password": password }).to_string(),
            ))
            .expect("login request");
        let res = crate::app::panel_app(state.clone())
            .oneshot(req)
            .await
            .expect("panel app response");
        let status = res.status();
        let bytes = res
            .into_body()
            .collect()
            .await
            .expect("login body")
            .to_bytes();
        let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, body)
    }

    fn rand_octet() -> u32 {
        u32::from(crate::jscompat_local::random_bytes::<1>()[0])
    }

    fn granted(body: &Value) -> bool {
        body.get("ok") == Some(&Value::Bool(true)) && body.get("token").is_some()
    }

    // ------------------------------------------------------------------ the hole #4459 left open

    #[tokio::test]
    async fn db_admin_still_on_the_public_default_cannot_sign_in() {
        let fx = fixture("", vec![db_admin(PUBLIC_DEFAULT_ADMIN_PASSWORD)]);
        let (status, body) = login(&fx.state, "admin", PUBLIC_DEFAULT_ADMIN_PASSWORD).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "body: {body}");
        assert!(
            !granted(&body),
            "the factory password must not grant a session (#4436)"
        );
    }

    #[tokio::test]
    async fn env_admin_still_on_the_public_default_cannot_sign_in() {
        // No DB row at all: the env admin path is what answers here.
        let fx = fixture(PUBLIC_DEFAULT_ADMIN_PASSWORD, Vec::new());
        let (status, body) = login(&fx.state, "admin", PUBLIC_DEFAULT_ADMIN_PASSWORD).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "body: {body}");
        assert!(!granted(&body));
    }

    #[tokio::test]
    async fn the_default_is_refused_for_every_account_not_just_the_admin() {
        let mut rec = db_admin(PUBLIC_DEFAULT_ADMIN_PASSWORD);
        rec.id = "u-ops".to_owned();
        rec.username = "operator".to_owned();
        rec.role = "user".to_owned();
        let fx = fixture("", vec![rec]);
        let (status, body) = login(&fx.state, "operator", PUBLIC_DEFAULT_ADMIN_PASSWORD).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "body: {body}");
        assert!(!granted(&body));
    }

    #[tokio::test]
    async fn the_refusal_looks_like_any_other_wrong_password() {
        let fx = fixture("", vec![db_admin(PUBLIC_DEFAULT_ADMIN_PASSWORD)]);
        let (blocked_status, blocked) =
            login(&fx.state, "admin", PUBLIC_DEFAULT_ADMIN_PASSWORD).await;
        let (wrong_status, wrong) = login(&fx.state, "admin", "some-other-wrong-password").await;
        assert_eq!(blocked_status, wrong_status);
        assert_eq!(
            blocked, wrong,
            "the answer must not tell the network which installs are still on the default"
        );
    }

    #[tokio::test]
    async fn neither_the_response_nor_the_echoed_fields_contain_the_password() {
        let fx = fixture("", vec![db_admin(PUBLIC_DEFAULT_ADMIN_PASSWORD)]);
        let (_, body) = login(&fx.state, "admin", PUBLIC_DEFAULT_ADMIN_PASSWORD).await;
        assert!(
            !body.to_string().contains(PUBLIC_DEFAULT_ADMIN_PASSWORD),
            "a refusal must never echo the password: {body}"
        );
    }

    // ------------------------------------------------------------------------- nothing else moves

    #[tokio::test]
    async fn a_custom_db_password_still_signs_in() {
        let fx = fixture("", vec![db_admin(CUSTOM)]);
        let (status, body) = login(&fx.state, "admin", CUSTOM).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert!(granted(&body));
        assert_eq!(body["role"], json!("admin"));
    }

    #[tokio::test]
    async fn a_custom_env_password_still_signs_in() {
        let fx = fixture(CUSTOM, Vec::new());
        let (status, body) = login(&fx.state, "admin", CUSTOM).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert!(granted(&body));
        // `bootstrapFromEnv` still imports the env admin into the DB on first login.
        assert!(fx.users.get_by_username_sync("admin").is_some());
    }

    #[tokio::test]
    async fn an_empty_env_password_still_grants_nothing() {
        let fx = fixture("", Vec::new());
        let (status, _) = login(&fx.state, "admin", "").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_disabled_account_is_still_refused_and_never_falls_through_to_env() {
        let mut rec = db_admin(CUSTOM);
        rec.enabled = false;
        let fx = fixture(CUSTOM, vec![rec]);
        let (status, _) = login(&fx.state, "admin", CUSTOM).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "a disabled DB user must not be rescued by the env password"
        );
    }

    #[tokio::test]
    async fn the_db_password_still_wins_over_a_different_env_password() {
        let fx = fixture("env-side-passphrase", vec![db_admin(CUSTOM)]);
        let (db_status, _) = login(&fx.state, "admin", CUSTOM).await;
        assert_eq!(db_status, StatusCode::OK, "DB-first semantics must survive");
        let (env_status, _) = login(&fx.state, "admin", "env-side-passphrase").await;
        assert_eq!(
            env_status,
            StatusCode::UNAUTHORIZED,
            "an existing DB user never falls through to the env password"
        );
    }

    // ------------------------------------------------------------------------- host-side recovery

    #[tokio::test]
    async fn the_operator_recovers_by_setting_a_new_env_password_and_restarting() {
        // A legacy install: the DB row still hashes the factory password, so login is refused.
        let fx = fixture(CUSTOM, vec![db_admin(PUBLIC_DEFAULT_ADMIN_PASSWORD)]);
        let (before, _) = login(&fx.state, "admin", CUSTOM).await;
        assert_eq!(
            before,
            StatusCode::UNAUTHORIZED,
            "before the restart the DB hash is authoritative and still the default"
        );

        // The host admin writes a new VM2API_ADMIN_PASSWORD into the 0600 .env and restarts.
        assert!(rotate_public_default_admin_password(&fx.state).await);

        let (after, body) = login(&fx.state, "admin", CUSTOM).await;
        assert_eq!(after, StatusCode::OK, "body: {body}");
        assert!(granted(&body), "the operator is not locked out");
        let (still_blocked, _) = login(&fx.state, "admin", PUBLIC_DEFAULT_ADMIN_PASSWORD).await;
        assert_eq!(
            still_blocked,
            StatusCode::UNAUTHORIZED,
            "and the factory password is still dead"
        );
    }

    #[tokio::test]
    async fn recovery_refuses_to_rotate_onto_the_factory_password_again() {
        let fx = fixture(
            PUBLIC_DEFAULT_ADMIN_PASSWORD,
            vec![db_admin(PUBLIC_DEFAULT_ADMIN_PASSWORD)],
        );
        assert!(
            !rotate_public_default_admin_password(&fx.state).await,
            "an .env still holding the factory password must not be treated as recovery"
        );
        let (status, _) = login(&fx.state, "admin", PUBLIC_DEFAULT_ADMIN_PASSWORD).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn recovery_never_touches_an_account_the_operator_already_secured() {
        let fx = fixture("env-side-passphrase", vec![db_admin(CUSTOM)]);
        assert!(!rotate_public_default_admin_password(&fx.state).await);
        let rec = fx.users.get_by_username_sync("admin").expect("admin row");
        assert!(
            verify_password(CUSTOM, Some(&rec.password_hash)),
            "a self-chosen password must never be overwritten by a restart"
        );
    }

    #[tokio::test]
    async fn recovery_is_idempotent_across_restarts() {
        let fx = fixture(CUSTOM, vec![db_admin(PUBLIC_DEFAULT_ADMIN_PASSWORD)]);
        assert!(rotate_public_default_admin_password(&fx.state).await);
        let first = fx.users.get_by_username_sync("admin").expect("admin row");
        assert!(!rotate_public_default_admin_password(&fx.state).await);
        let second = fx.users.get_by_username_sync("admin").expect("admin row");
        assert_eq!(
            first.password_hash, second.password_hash,
            "a second restart must not re-hash or rotate anything"
        );
        let (status, _) = login(&fx.state, "admin", CUSTOM).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn recovery_leaves_the_role_and_enabled_flag_alone() {
        let mut rec = db_admin(PUBLIC_DEFAULT_ADMIN_PASSWORD);
        rec.enabled = false;
        let fx = fixture(CUSTOM, vec![rec]);
        assert!(rotate_public_default_admin_password(&fx.state).await);
        let after = fx.users.get_by_username_sync("admin").expect("admin row");
        assert_eq!(after.role, "admin");
        assert!(!after.enabled, "a disabled account stays disabled");
    }

    #[tokio::test]
    async fn recovery_does_nothing_without_a_matching_account() {
        let fx = fixture(CUSTOM, Vec::new());
        assert!(!rotate_public_default_admin_password(&fx.state).await);
    }

    /// `VM2API_ADMIN_USER` names a username, not a role. An ordinary account that happens to
    /// carry that name must not have its password rewritten by the administrator's recovery.
    #[tokio::test]
    async fn recovery_never_rewrites_a_same_named_non_admin_account() {
        let mut rec = db_admin(PUBLIC_DEFAULT_ADMIN_PASSWORD);
        rec.role = "user".to_owned();
        let fx = fixture(CUSTOM, vec![rec]);

        assert!(
            !rotate_public_default_admin_password(&fx.state).await,
            "a non-admin row is not the account this recovery is for"
        );
        let after = fx.users.get_by_username_sync("admin").expect("row");
        assert!(
            verify_password(PUBLIC_DEFAULT_ADMIN_PASSWORD, Some(&after.password_hash)),
            "the ordinary account's password must be left exactly as it was"
        );
        assert_eq!(after.role, "user", "and its role must not change either");
    }

    /// The read and the write are separate awaits. If another session sets a real password in
    /// between, that password wins: the stale rotation must not overwrite it.
    #[tokio::test]
    async fn a_password_set_between_the_read_and_the_write_is_not_clobbered() {
        let fx = fixture(CUSTOM, vec![db_admin(PUBLIC_DEFAULT_ADMIN_PASSWORD)]);
        let rec = fx.users.get_by_username_sync("admin").expect("row");

        // Another session (panel "change password") lands first.
        let mut changed = rec.clone();
        changed.password_hash = hash_password("chosen-by-the-operator");
        fx.users.upsert(changed);

        // The in-flight rotation now carries the hash it read before that change.
        let wrote = fx
            .state
            .users
            .compare_and_set_password_hash(
                &rec.id,
                &rec.password_hash,
                &hash_password(CUSTOM),
                "2026-01-01T00:00:00Z",
            )
            .await
            .expect("store call");

        assert!(!wrote, "a stale compare-and-set must not write");
        let after = fx.users.get_by_username_sync("admin").expect("row");
        assert!(
            verify_password("chosen-by-the-operator", Some(&after.password_hash)),
            "the password the operator just chose must survive"
        );
    }

    /// The role guard also lives in the write itself, not only in the caller, so a row whose
    /// role changed after it was read still cannot be rewritten.
    #[tokio::test]
    async fn compare_and_set_refuses_a_non_admin_row_on_its_own() {
        let mut rec = db_admin(PUBLIC_DEFAULT_ADMIN_PASSWORD);
        rec.role = "user".to_owned();
        let fx = fixture(CUSTOM, vec![rec.clone()]);

        let wrote = fx
            .state
            .users
            .compare_and_set_password_hash(
                &rec.id,
                &rec.password_hash,
                &hash_password(CUSTOM),
                "2026-01-01T00:00:00Z",
            )
            .await
            .expect("store call");
        assert!(!wrote, "the write itself must refuse a non-admin row");
    }

    /// The ordinary path still has to work: same row, unchanged hash, admin role.
    #[tokio::test]
    async fn compare_and_set_writes_when_the_row_is_unchanged() {
        let fx = fixture(CUSTOM, vec![db_admin(PUBLIC_DEFAULT_ADMIN_PASSWORD)]);
        let rec = fx.users.get_by_username_sync("admin").expect("row");
        assert!(
            fx.state
                .users
                .compare_and_set_password_hash(
                    &rec.id,
                    &rec.password_hash,
                    &hash_password(CUSTOM),
                    "2026-01-01T00:00:00Z",
                )
                .await
                .expect("store call")
        );
        let (status, _) = login(&fx.state, "admin", CUSTOM).await;
        assert_eq!(status, StatusCode::OK);
    }
}
