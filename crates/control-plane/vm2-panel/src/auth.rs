//! Who is calling: panel session, master key, integration delegation, managed key.
//!
//! Ports `requireAuthAsync` (`src/server.mjs:1594-1723`), `rejectAuth` (:1444),
//! `resolveActivePanelSessionSubject` (`src/lib/core/security.mjs:1293-1323`),
//! `sessionBuyerOwner` (`src/lib/admin/crag-shop.mjs:175-192`), `panelIdentity`
//! (`src/lib/admin/panel-acl.mjs:72-81`) and `verifyPanelLogin` (`security.mjs:1328-1340`) with
//! `PanelUserStore.authenticate` / `bootstrapFromEnv` (`src/lib/admin/panel-users.mjs:198-262`).
//!
//! This module is the only place that answers 401 (the console treats any 401 as a dead session).

use crate::acl::{PanelIdentity, PanelRole, normalize_panel_role};
use crate::config::PanelAdmin;
use crate::jscompat_local::{iso_from_ms, js_string, random_uuid, truthy};
use crate::password::{hash_password, verify_password};
use crate::security::{extract_api_key, extract_panel_token, timing_safe_equal_str};
use crate::services::ManagedKeyOutcome;
use crate::state::PanelState;
use crate::store::{PanelUserRecord, SessionSubjectRow, SessionUserLookup, StoreError};
use axum::response::{IntoResponse, Response};
use http::StatusCode;
use serde_json::{Value, json};

/// How the request authenticated (`req.apiKeyKind` / session).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthKind {
    /// Panel session (`req.panelUser` set).
    Session,
    /// Master key (`apiKeyKind = 'master'`, user `master`).
    Master,
    /// Integration token delegation (`apiKeyKind = 'master'`, user `integration`).
    Integration,
    /// Managed client key (`apiKeyKind = 'managed'`); never allowed into the panel itself.
    Managed,
}

/// Request extension carrying the authenticated caller.
#[derive(Clone, Debug)]
pub struct AuthContext {
    pub scope: Option<std::sync::Arc<crate::ext::RequestScope>>,
    pub kind: AuthKind,
    /// `req.panelUser`.
    pub user: Option<String>,
    /// `req.panelRole` (raw; normalize with [`Self::identity`]).
    pub role: Option<String>,
    /// `req.panelUserId`.
    pub user_id: Option<String>,
    /// `req.panelVmCreateQuota`.
    pub vm_create_quota: Option<f64>,
    /// `req.panelBuyerOwner` (CRAG shop buyer sessions only).
    pub buyer_owner: Option<String>,
    /// The panel token that authenticated this request (empty for keys).
    pub token: String,
    /// `req.panelKeyScope`: fixed API key ids visible to a `pool_viewer` session.
    pub key_scope: Option<Vec<String>>,
}

impl AuthContext {
    pub fn master() -> Self {
        Self {
            scope: None,
            kind: AuthKind::Master,
            user: Some("master".to_owned()),
            role: Some("admin".to_owned()),
            user_id: None,
            vm_create_quota: None,
            buyer_owner: None,
            token: String::new(),
            key_scope: None,
        }
    }

    /// `req[INTEGRATION_DELEGATED]`: admin identity named `integration` (panel-routes.mjs:3073-3077).
    pub fn integration() -> Self {
        Self {
            kind: AuthKind::Integration,
            user: Some("integration".to_owned()),
            ..Self::master()
        }
    }

    /// `req.apiKeyKind` is `'master'` for both the master key and integration delegation.
    pub fn is_master_kind(&self) -> bool {
        matches!(self.kind, AuthKind::Master | AuthKind::Integration)
    }

    /// `req.apiKeyKind` is set at all (master / integration / managed).
    pub fn has_api_key_kind(&self) -> bool {
        !matches!(self.kind, AuthKind::Session)
    }

    /// `panelIdentity(req)`.
    pub fn identity(&self) -> PanelIdentity {
        if self.is_master_kind() {
            return PanelIdentity {
                user: Some("master".to_owned()),
                role: PanelRole::Admin,
                source: "master_key",
            };
        }
        PanelIdentity {
            user: self.user.clone(),
            role: self
                .scope
                .as_ref()
                .and_then(|s| s.role)
                .map(PanelRole::Extension)
                .unwrap_or_else(|| normalize_panel_role(self.role.as_deref())),
            source: "session",
        }
    }

    /// `!!req.panelUser || req.apiKeyKind === 'master'` (panel-routes.mjs:3082).
    pub fn is_panel_operator(&self) -> bool {
        self.user.as_deref().is_some_and(|u| !u.is_empty()) || self.is_master_kind()
    }
}

// ------------------------------------------------------------------------------- subjects

/// The user record fields `resolveActivePanelSessionSubject` reads.
#[derive(Clone, Debug, Default)]
pub struct SubjectRecord {
    pub id: Option<String>,
    pub role: String,
    /// `rec.enabled === false || rec.enabled === 0` -> disabled.
    pub disabled: bool,
    pub vm_create_quota: Option<f64>,
}

impl From<&PanelUserRecord> for SubjectRecord {
    fn from(r: &PanelUserRecord) -> Self {
        Self {
            id: Some(r.id.clone()),
            role: r.role.clone(),
            disabled: !r.enabled,
            vm_create_quota: Some(r.vm_create_quota),
        }
    }
}

impl From<&SessionSubjectRow> for SubjectRecord {
    fn from(r: &SessionSubjectRow) -> Self {
        Self {
            id: Some(r.id.clone()),
            role: r.role.clone(),
            disabled: !r.enabled,
            vm_create_quota: Some(r.vm_create_quota),
        }
    }
}

/// `{ user, role, userId, vmCreateQuota, isEnvAdmin }`.
#[derive(Clone, Debug, PartialEq)]
pub struct Subject {
    pub user: String,
    pub role: String,
    pub user_id: Option<String>,
    pub vm_create_quota: f64,
    pub is_env_admin: bool,
}

/// `session.user_id ?? session.buyer?.id`, kept only when `String(boundId) !== ''`.
pub fn bound_id_of(user_id: Option<&Value>, buyer: Option<&Value>) -> Option<String> {
    let bound = match user_id {
        Some(v) if !v.is_null() => Some(v),
        _ => match buyer {
            Some(Value::Object(b)) => b.get("id"),
            _ => None,
        },
    };
    let bound = bound.filter(|v| !v.is_null())?;
    let s = js_string(Some(bound));
    (!s.is_empty()).then_some(s)
}

/// `resolveActivePanelSessionSubject(session, rec, configuredAdmin)`.
pub fn resolve_active_subject(
    session_user: &str,
    session_role: Option<&str>,
    bound_id: Option<&str>,
    rec: Option<&SubjectRecord>,
    admin: &PanelAdmin,
) -> Option<Subject> {
    if session_user.is_empty() {
        return None;
    }
    let session_role = session_role.filter(|r| !r.is_empty());
    if let Some(rec) = rec {
        if rec.disabled {
            return None;
        }
        if let (Some(bound), Some(id)) = (bound_id, rec.id.as_deref()) {
            if bound != id {
                return None;
            }
        }
        let role = rec.role.clone();
        return Some(Subject {
            user: session_user.to_owned(),
            role,
            user_id: rec.id.clone(),
            vm_create_quota: rec.vm_create_quota.unwrap_or(0.0),
            is_env_admin: false,
        });
    }
    let is_env_admin = !admin.password.is_empty()
        && !admin.username.is_empty()
        && session_user == admin.username
        && session_role.is_none_or(|r| r == "admin")
        && bound_id.is_none();
    if !is_env_admin {
        return None;
    }
    Some(Subject {
        user: session_user.to_owned(),
        role: "admin".to_owned(),
        user_id: None,
        vm_create_quota: 0.0,
        is_env_admin: true,
    })
}

/// `sessionBuyerOwner(session, record, configuredAdmin)`.
pub fn session_buyer_owner(
    session_user: &str,
    buyer: Option<&Value>,
    rec: Option<(&str, bool)>,
    admin: &PanelAdmin,
) -> Option<String> {
    let buyer_obj = buyer.and_then(Value::as_object);
    if let Some((id, enabled)) = rec {
        if enabled && !id.is_empty() {
            if let Some(Value::String(bid)) = buyer_obj.and_then(|b| b.get("id")) {
                if bid == id {
                    return Some(format!("panel:{id}"));
                }
            }
        }
        return None;
    }
    let configured = matches!(
        buyer_obj.and_then(|b| b.get("configuredAdmin")),
        Some(Value::Bool(true))
    );
    if configured && !admin.password.is_empty() && session_user == admin.username {
        return Some(format!("configured-admin:{session_user}"));
    }
    None
}

// ------------------------------------------------------------------------------- responses

/// Status of a rejected/expired 2FA sign-in challenge (`TwoFactorError(..., 401)` in panel-2fa.mjs).
/// Only rendered on the public login endpoint, where a 401 is an authentication failure.
pub const CHALLENGE_REJECTED_STATUS: u16 = 401;

/// Status of a missing / unknown integration token on `/api/integration/*` (integration-tokens.mjs
/// `authenticate`: `missing_integration_token`, `invalid_integration_token`). Outside the panel
/// prefix; a genuine authentication failure of the Integration API's own credential.
pub const INTEGRATION_REJECTED_STATUS: StatusCode = StatusCode::UNAUTHORIZED;

/// The one place that turns a JSON body into a 401.
fn unauthorized_json(body: &Value) -> Response {
    let mut res = crate::response::json(StatusCode::OK, body);
    *res.status_mut() = StatusCode::UNAUTHORIZED;
    res
}

/// JSON with a status that may legitimately be 401 here (2FA challenge failures, key-store rejections).
fn json_auth_status(status: StatusCode, body: &Value) -> Response {
    if status == StatusCode::UNAUTHORIZED {
        unauthorized_json(body)
    } else {
        crate::response::json(status, body)
    }
}

fn unauthorized(code: &str, message: &str) -> Response {
    unauthorized_json(
        &json!({ "error": { "type": "authentication_error", "code": code, "message": message } }),
    )
}

/// The Integration API's own 401 (`missing_integration_token` / `invalid_integration_token`).
pub fn integration_rejected(body: &Value) -> Response {
    unauthorized_json(body)
}

/// The Pool-Share API's own 401 (`missing` / `expired` / `revoked` / `invalid` `X-Pool-Share` token).
pub(crate) fn pool_share_unauthorized(body: &Value) -> Response {
    let mut res = unauthorized_json(body);
    res.headers_mut().insert(
        http::header::CACHE_CONTROL,
        http::HeaderValue::from_static("no-store"),
    );
    res
}

/// 401 `missing_api_key`.
pub fn missing_credentials() -> Response {
    unauthorized(
        "missing_api_key",
        "Missing credentials. Login at /api/panel/login or provide Authorization Bearer token.",
    )
}

/// 401 `invalid_api_key`.
pub fn invalid_credentials() -> Response {
    unauthorized("invalid_api_key", "Invalid credentials")
}

/// 401 for `POST /api/panel/login` with a wrong username/password.
pub fn login_rejected() -> Response {
    unauthorized_json(
        &json!({ "ok": false, "error": { "message": "用户名或密码错误", "type": "auth" } }),
    )
}

/// 401 telling the client to post a TOTP code (`totp_required`), with the challenge.
pub fn totp_required(challenge: &str, expires_in: i64) -> Response {
    unauthorized_json(&json!({
        "ok": false,
        "totp_required": true,
        "challenge": challenge,
        "expires_in": expires_in,
        "error": { "message": "请输入两步验证码", "code": "totp_required", "type": "auth" },
    }))
}

/// The `twoFactorFailure` renderer; 401 only for challenge failures (`TwoFactorError.status`).
pub fn two_factor_failure(err: &crate::twofa::TwoFactorError) -> Response {
    let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::BAD_REQUEST);
    json_auth_status(
        status,
        &json!({ "ok": false, "error": { "message": err.message, "code": err.code, "type": "auth" } }),
    )
}

/// A WebSocket upgrade with a missing/expired/foreign one-time ticket (`rejectUpgrade(socket, 401)`).
pub fn ws_ticket_rejected() -> Response {
    let mut res = Response::new(axum::body::Body::empty());
    *res.status_mut() = StatusCode::UNAUTHORIZED;
    res.headers_mut().insert(
        http::header::CONNECTION,
        http::HeaderValue::from_static("close"),
    );
    res
}

fn rate_limited() -> Response {
    crate::response::json(
        StatusCode::TOO_MANY_REQUESTS,
        &json!({ "error": { "type": "rate_limit_error", "code": "gateway_rate_limit", "message": "Gateway rate limit exceeded. Retry later." } }),
    )
}

// ------------------------------------------------------------------------------- authenticate

/// `requireAuthAsync` options.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthMode {
    Standard,
    /// CRAG shop buyer: only panel sessions; `optional` = public catalogue fallback.
    Buyer {
        optional: bool,
    },
}

pub enum AuthOutcome {
    Authenticated(AuthContext),
    /// Optional buyer without a usable session: continue anonymously.
    Anonymous,
    Rejected(Response),
}

/// Request facts the authenticator needs.
pub struct AuthRequest<'a> {
    pub headers: &'a crate::node_headers::NodeHeaders,
    /// Request target as received (for `?key=` on Gemini paths).
    pub raw_url: &'a str,
    pub method: &'a str,
    pub path: &'a str,
}

/// `requireAuthAsync(req, res, { buyer, optionalBuyer })`.
pub async fn authenticate(
    state: &PanelState,
    req: &AuthRequest<'_>,
    mode: AuthMode,
    now: i64,
) -> AuthOutcome {
    let buyer_mode = matches!(mode, AuthMode::Buyer { .. });
    let optional = matches!(mode, AuthMode::Buyer { optional: true });
    let presented_api_key = extract_api_key(req.headers, req.raw_url);
    let panel_token = extract_panel_token(req.headers);
    let token = if panel_token.is_empty() {
        presented_api_key
    } else {
        panel_token
    };
    if token.is_empty() {
        if optional {
            return AuthOutcome::Anonymous;
        }
        return AuthOutcome::Rejected(missing_credentials());
    }

    match state.sessions.verify_with_subject(&token, now).await {
        Err(e) => {
            tracing::error!(error = %e, "panel session lookup failed");
            return AuthOutcome::Rejected(crate::response::internal_error());
        }
        Ok(Some(verified)) => {
            let session = verified.session;
            if !state
                .rate_limiter
                .allow(&format!("panel:{}", session.user), now)
            {
                return AuthOutcome::Rejected(rate_limited());
            }
            let rec = match verified.subject {
                SessionUserLookup::Loaded(r) => r,
                SessionUserLookup::NotLoaded => {
                    match state.users.get_by_username(&session.user).await {
                        Ok(r) => r.as_ref().map(SessionSubjectRow::from),
                        Err(e) => {
                            tracing::error!(error = %e, "panel user lookup failed");
                            return AuthOutcome::Rejected(crate::response::internal_error());
                        }
                    }
                }
            };
            let bound = session.bound_user_id();
            let subject = resolve_active_subject(
                &session.user,
                session.role.as_deref(),
                bound.as_deref(),
                rec.as_ref().map(SubjectRecord::from).as_ref(),
                &state.config.admin,
            );
            let Some(subject) = subject else {
                if optional {
                    return AuthOutcome::Anonymous;
                }
                return AuthOutcome::Rejected(invalid_credentials());
            };
            // Read-only viewer roles (`gemini_viewer` / `pool_viewer`) may only read `/api/panel/*`:
            // no `/admin/*` or protocol `/v1/*` calls.
            if crate::security::is_read_only_panel_role(&subject.role)
                && !req.path.starts_with("/api/panel/")
            {
                return AuthOutcome::Rejected(crate::response::json(
                    StatusCode::FORBIDDEN,
                    &crate::response::make_error_body("permission_error", "forbidden", "Forbidden"),
                ));
            }
            let buyer_owner = if buyer_mode {
                session_buyer_owner(
                    &session.user,
                    session.buyer.as_ref(),
                    rec.as_ref().map(|r| (r.id.as_str(), r.enabled)),
                    &state.config.admin,
                )
            } else {
                None
            };
            let scope = match state.resolve_role(&subject.role) {
                PanelRole::Unknown => return AuthOutcome::Rejected(invalid_credentials()),
                PanelRole::Extension(role) => Some(std::sync::Arc::new(crate::ext::RequestScope {
                    role: Some(role),
                    ..Default::default()
                })),
                _ => None,
            };
            return AuthOutcome::Authenticated(AuthContext {
                scope,
                kind: AuthKind::Session,
                user: Some(subject.user),
                role: Some(subject.role),
                user_id: subject.user_id,
                vm_create_quota: Some(subject.vm_create_quota),
                buyer_owner,
                token,
                key_scope: None,
            });
        }
        Ok(None) => {}
    }

    if buyer_mode {
        if optional {
            return AuthOutcome::Anonymous;
        }
        return AuthOutcome::Rejected(crate::response::json(
            StatusCode::FORBIDDEN,
            &json!({ "ok": false, "error": { "code": "shop_login_required", "message": "Sign in to the panel to access CRAG shop" } }),
        ));
    }

    if let Some(master) = state.config.api_key.as_deref() {
        if timing_safe_equal_str(&token, master) {
            if state.config.rate_capacity_explicit && !state.rate_limiter.allow(&token, now) {
                return AuthOutcome::Rejected(rate_limited());
            }
            return AuthOutcome::Authenticated(AuthContext::master());
        }
    }

    match state
        .managed_keys
        .classify(&token, req.method, req.path)
        .await
    {
        ManagedKeyOutcome::Invalid => AuthOutcome::Rejected(invalid_credentials()),
        ManagedKeyOutcome::Rejected {
            status,
            body,
            headers,
        } => {
            let mut res = json_auth_status(status, &body);
            for (k, v) in headers {
                res.headers_mut().insert(k, v);
            }
            AuthOutcome::Rejected(res)
        }
        ManagedKeyOutcome::Valid => AuthOutcome::Authenticated(AuthContext {
            scope: None,
            kind: AuthKind::Managed,
            user: None,
            role: None,
            user_id: None,
            vm_create_quota: None,
            buyer_owner: None,
            token: String::new(),
            key_scope: None,
        }),
    }
}

// ------------------------------------------------------------------------------- password login

/// `verifyPanelLogin(username, password)` result.
#[derive(Clone, Debug, PartialEq)]
pub struct LoginIdentity {
    pub username: String,
    pub role: String,
    pub id: Option<String>,
    /// `source: 'env'` for the configured env admin.
    pub from_env: bool,
}

/// The password vm2api used to ship as the factory admin credential.
///
/// It is public knowledge (README, `.env.example`, one-click installer), so it must never buy an
/// admin session on an existing install either — #4459 only stopped *new* installs from being
/// seeded with it (#4436). Recovery for an operator who is still on it is host-side and does not
/// go through this password: set a different `VM2API_ADMIN_PASSWORD` in the 0600 `.env` and
/// restart; startup then rotates the stored hash onto that value
/// (see [`bootstrap_env_admin`]).
pub const PUBLIC_DEFAULT_ADMIN_PASSWORD: &str = "123456";

/// Is this the publicly known factory password?
pub fn is_public_default_password(password: &str) -> bool {
    timing_safe_equal_str(password, PUBLIC_DEFAULT_ADMIN_PASSWORD)
}

/// `PanelUserStore.authenticate` + `verifyPanelLogin`.
///
/// On top of Node's semantics: a login that only succeeds because the account still carries the
/// public factory password is refused, whether that password lives in the DB hash or in the env
/// admin config (#4436). The caller sees the ordinary "invalid credentials" answer — the network
/// learns nothing about which deployments are still on the default — and the operator gets the
/// recovery instructions from the startup log and `docs/DEPLOY.md`.
pub async fn verify_panel_login(
    state: &PanelState,
    username: &str,
    password: &str,
    now: i64,
) -> Result<Option<LoginIdentity>, StoreError> {
    let public_default = is_public_default_password(password);
    if let Some(rec) = state.users.get_by_username(username).await? {
        if public_default && verify_password(password, Some(&rec.password_hash)) {
            warn_public_default_blocked(username);
            return Ok(None);
        }
        if rec.enabled && verify_password(password, Some(&rec.password_hash)) {
            if let Some(touched) = state
                .users
                .touch_last_login(&rec.id, &iso_from_ms(now))
                .await?
            {
                if touched.enabled {
                    return Ok(Some(LoginIdentity {
                        role: touched.role.clone(),
                        username: touched.username,
                        id: Some(touched.id),
                        from_env: false,
                    }));
                }
            }
        }
        // An existing DB user (even disabled) never falls through to the env password.
        return Ok(None);
    }
    let admin = &state.config.admin;
    if admin.password.is_empty() {
        return Ok(None);
    }
    if !timing_safe_equal_str(username, &admin.username)
        || !timing_safe_equal_str(password, &admin.password)
    {
        return Ok(None);
    }
    if public_default {
        warn_public_default_blocked(username);
        return Ok(None);
    }
    Ok(Some(LoginIdentity {
        username: admin.username.clone(),
        role: "admin".to_owned(),
        id: None,
        from_env: true,
    }))
}

/// One rate-limited log line telling the host operator how to recover; never logs the password.
fn warn_public_default_blocked(username: &str) {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    const WINDOW_SECS: u64 = 300;
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let last = LAST.load(Ordering::Relaxed);
    if now.saturating_sub(last) < WINDOW_SECS && last != 0 {
        return;
    }
    LAST.store(now, Ordering::Relaxed);
    tracing::warn!(
        user = %crate::jscompat_local::js_slice_utf16(username, 64),
        "panel login refused: this account still uses the public factory password (#4436). \
         Recover on the host: set a new VM2API_ADMIN_PASSWORD in the 0600 .env and restart \
         the panel; the stored password is rotated onto it at startup."
    );
}

/// `panelUsers.bootstrapFromEnv({ username, password })` -> the DB id of the env admin.
pub async fn bootstrap_env_admin(
    state: &PanelState,
    username: &str,
    password: &str,
    now: i64,
) -> Option<String> {
    let name = crate::jscompat_local::js_trim(username);
    if name.is_empty() || password.is_empty() {
        return None;
    }
    if let Ok(Some(existing)) = state.users.get_by_username(name).await {
        return Some(existing.id);
    }
    if !is_valid_username(name) {
        return None;
    }
    match state
        .users
        .insert_admin(
            &random_uuid(),
            name,
            &hash_password(password),
            &iso_from_ms(now),
        )
        .await
    {
        Ok(Some(rec)) => Some(rec.id),
        Ok(None) => state
            .users
            .get_by_username(name)
            .await
            .ok()
            .flatten()
            .map(|r| r.id),
        Err(e) => {
            tracing::warn!(error = %e, "env admin bootstrap failed");
            None
        }
    }
}

/// Host-side recovery for an install whose admin row still holds the public factory password.
///
/// Runs at leader startup, right after [`bootstrap_env_admin`]. When the operator has put a
/// different (non-default, non-empty) `VM2API_ADMIN_PASSWORD` in the 0600 `.env` and restarted,
/// the stored hash is rotated onto it, so the account that [`verify_panel_login`] now refuses
/// becomes usable again with the operator's own password. Only someone who can write that file
/// and restart the panel can trigger it — the old password is never the credential.
///
/// Nothing else is touched: a custom password, a disabled account, the role and every other
/// column stay as they are, and an account that is not on the factory password is left alone.
/// Returns `true` when a rotation happened.
///
/// `VM2API_ADMIN_USER` only names a username, so the row it resolves to is not necessarily the
/// administrator: an ordinary account can carry that name. The rotation therefore applies only to
/// a row whose role is `admin`, and the write re-checks both that role and the exact hash this
/// function read ([`crate::store::UserStore::compare_and_set_password_hash`]). A password set by
/// another session between the read and the write wins — recovery is skipped rather than
/// clobbering it.
pub async fn rotate_public_default_admin_password(state: &PanelState) -> bool {
    let admin = &state.config.admin;
    if admin.password.is_empty() || is_public_default_password(&admin.password) {
        return false;
    }
    let Ok(Some(rec)) = state.users.get_by_username(&admin.username).await else {
        return false;
    };
    if rec.role != "admin" {
        tracing::warn!(
            user = %crate::jscompat_local::js_slice_utf16(&admin.username, 64),
            "VM2API_ADMIN_USER names a non-admin account (#4436); leaving it untouched"
        );
        return false;
    }
    if !verify_password(PUBLIC_DEFAULT_ADMIN_PASSWORD, Some(&rec.password_hash)) {
        return false;
    }
    match state
        .users
        .compare_and_set_password_hash(
            &rec.id,
            &rec.password_hash,
            &hash_password(&admin.password),
            &iso_from_ms(state.now()),
        )
        .await
    {
        Ok(true) => {
            tracing::warn!(
                user = %crate::jscompat_local::js_slice_utf16(&admin.username, 64),
                "panel admin was still on the public factory password (#4436); rotated it onto \
                 the VM2API_ADMIN_PASSWORD from .env"
            );
            true
        }
        Ok(false) => false,
        Err(e) => {
            tracing::warn!(error = %e, "rotating the factory admin password failed");
            false
        }
    }
}

/// `USERNAME_RE = /^[a-zA-Z][a-zA-Z0-9._-]{1,31}$/`.
pub fn is_valid_username(name: &str) -> bool {
    let b = name.as_bytes();
    (2..=32).contains(&b.len())
        && b[0].is_ascii_alphabetic()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

/// Wrap a response-building error into an axum response.
pub fn reject(res: Response) -> Response {
    res.into_response()
}

/// JS truthiness helper re-exported for handlers reading claims.
pub fn claim_truthy(v: Option<&Value>) -> bool {
    truthy(v)
}

#[cfg(test)]
mod p0_auth_tests {
    use super::*;
    use crate::config::{Env, PanelConfig};
    use crate::node_headers::NodeHeaders;
    use crate::session::{NewSession, SESSION_TTL_MS};
    use crate::state::PanelStateBuilder;
    use crate::store::{
        MemorySettings, PanelUserRecord, PgSessions, PgUsers, SessionBackend, SessionRow,
        StoreError, UserStore,
    };
    use async_trait::async_trait;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};

    fn test_pg_url() -> Option<String> {
        ["VM2API_TEST_PG_URL", "TEST_PG_URL"]
            .iter()
            .find_map(|k| std::env::var(k).ok())
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    }

    fn url_with_search_path(base_url: &str, schema: &str) -> String {
        let sep = if base_url.contains('?') { '&' } else { '?' };
        format!("{base_url}{sep}options=-csearch_path%3D{schema}")
    }

    struct CountingSessionBackend {
        inner: PgSessions,
        reads: AtomicUsize,
        fail: AtomicBool,
    }

    impl CountingSessionBackend {
        fn new(pool: deadpool_postgres::Pool) -> Self {
            Self {
                inner: PgSessions::new(pool),
                reads: AtomicUsize::new(0),
                fail: AtomicBool::new(false),
            }
        }
        fn take_reads(&self) -> usize {
            self.reads.swap(0, Ordering::SeqCst)
        }
        fn set_fail(&self, v: bool) {
            self.fail.store(v, Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl SessionBackend for CountingSessionBackend {
        async fn upsert(&self, token_hash: &str, row: &SessionRow) -> Result<(), StoreError> {
            if self.fail.load(Ordering::SeqCst) {
                return Err(StoreError::Unavailable("simulated pg outage".to_owned()));
            }
            self.inner.upsert(token_hash, row).await
        }
        async fn read(&self, token_hash: &str) -> Result<Option<SessionRow>, StoreError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            if self.fail.load(Ordering::SeqCst) {
                return Err(StoreError::Unavailable("simulated pg outage".to_owned()));
            }
            self.inner.read(token_hash).await
        }
        async fn read_with_subject(
            &self,
            token_hash: &str,
        ) -> Result<Option<crate::store::SessionWithSubject>, StoreError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            if self.fail.load(Ordering::SeqCst) {
                return Err(StoreError::Unavailable("simulated pg outage".to_owned()));
            }
            self.inner.read_with_subject(token_hash).await
        }
        async fn delete(&self, token_hash: &str) -> Result<Option<String>, StoreError> {
            if self.fail.load(Ordering::SeqCst) {
                return Err(StoreError::Unavailable("simulated pg outage".to_owned()));
            }
            self.inner.delete(token_hash).await
        }
        async fn delete_user(
            &self,
            username: &str,
            except_hash: Option<&str>,
        ) -> Result<Vec<String>, StoreError> {
            if self.fail.load(Ordering::SeqCst) {
                return Err(StoreError::Unavailable("simulated pg outage".to_owned()));
            }
            self.inner.delete_user(username, except_hash).await
        }
        async fn prune(&self, now_ms: i64, limit: i64) -> Result<u64, StoreError> {
            if self.fail.load(Ordering::SeqCst) {
                return Err(StoreError::Unavailable("simulated pg outage".to_owned()));
            }
            self.inner.prune(now_ms, limit).await
        }
    }

    struct CountingUserStore {
        inner: PgUsers,
        lookups: AtomicUsize,
        fail: AtomicBool,
    }

    impl CountingUserStore {
        fn new(pool: deadpool_postgres::Pool) -> Self {
            Self {
                inner: PgUsers::new(pool),
                lookups: AtomicUsize::new(0),
                fail: AtomicBool::new(false),
            }
        }
        fn take_lookups(&self) -> usize {
            self.lookups.swap(0, Ordering::SeqCst)
        }
        fn set_fail(&self, v: bool) {
            self.fail.store(v, Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl UserStore for CountingUserStore {
        async fn get_by_username(
            &self,
            username: &str,
        ) -> Result<Option<PanelUserRecord>, StoreError> {
            self.lookups.fetch_add(1, Ordering::SeqCst);
            if self.fail.load(Ordering::SeqCst) {
                return Err(StoreError::Unavailable("simulated pg outage".to_owned()));
            }
            self.inner.get_by_username(username).await
        }
        async fn touch_last_login(
            &self,
            id: &str,
            now_iso: &str,
        ) -> Result<Option<PanelUserRecord>, StoreError> {
            self.inner.touch_last_login(id, now_iso).await
        }
        async fn insert_admin(
            &self,
            id: &str,
            username: &str,
            password_hash: &str,
            now_iso: &str,
        ) -> Result<Option<PanelUserRecord>, StoreError> {
            self.inner
                .insert_admin(id, username, password_hash, now_iso)
                .await
        }
        async fn compare_and_set_password_hash(
            &self,
            id: &str,
            expected_password_hash: &str,
            password_hash: &str,
            now_iso: &str,
        ) -> Result<bool, StoreError> {
            self.inner
                .compare_and_set_password_hash(id, expected_password_hash, password_hash, now_iso)
                .await
        }
    }

    struct PgAuthFixture {
        schema: String,
        admin_pool: deadpool_postgres::Pool,
        pool: deadpool_postgres::Pool,
        sessions: Arc<CountingSessionBackend>,
        users: Arc<CountingUserStore>,
        clock: Arc<AtomicI64>,
        state: PanelState,
    }

    impl PgAuthFixture {
        async fn setup(tag: &str) -> Option<Self> {
            let base_url = test_pg_url()?;
            let admin_pool = gateway_store::build_pg_pool(&base_url, 2).expect("admin pool");
            let schema = format!(
                "p0_auth_{tag}_{}_{}",
                std::process::id(),
                crate::jscompat_local::now_ms()
            );
            let client = admin_pool.get().await.expect("admin conn");
            client
                .batch_execute(&format!(
                    r#"CREATE SCHEMA "{schema}";
                       CREATE TABLE "{schema}".users (
                           id TEXT PRIMARY KEY,
                           email TEXT NOT NULL,
                           username TEXT NOT NULL,
                           password_hash TEXT NOT NULL,
                           role TEXT NOT NULL DEFAULT 'user',
                           balance DOUBLE PRECISION NOT NULL DEFAULT 0,
                           concurrency INTEGER NOT NULL DEFAULT 5,
                           status TEXT NOT NULL DEFAULT 'active',
                           notes TEXT NOT NULL DEFAULT '',
                           last_login_at TEXT,
                           last_active_at TEXT,
                           created_at TEXT,
                           updated_at TEXT,
                           deleted_at TEXT,
                           vm_create_quota INTEGER NOT NULL DEFAULT 0
                       );
                       CREATE UNIQUE INDEX idx_users_username_active
                           ON "{schema}".users (LOWER(username)) WHERE deleted_at IS NULL;
                       CREATE TABLE "{schema}".panel_sessions (
                           token_hash TEXT PRIMARY KEY,
                           username TEXT NOT NULL,
                           role TEXT NOT NULL,
                           user_id TEXT,
                           buyer_json TEXT,
                           expires_at TIMESTAMPTZ NOT NULL,
                           created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                           updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
                       );"#
                ))
                .await
                .expect("create auth test schema");
            drop(client);

            let schema_url = url_with_search_path(&base_url, &schema);
            let pool = gateway_store::build_pg_pool(&schema_url, 4).expect("schema pool");
            let sessions = Arc::new(CountingSessionBackend::new(pool.clone()));
            let users = Arc::new(CountingUserStore::new(pool.clone()));
            let clock = Arc::new(AtomicI64::new(1_760_000_000_000));
            let clock_ref = clock.clone();
            let config = PanelConfig::from_env(Env::from_pairs([
                ("VM2API_ADMIN_USER", "envadmin"),
                ("VM2API_ADMIN_PASSWORD", "super-secret-env-pass"),
            ]));
            let state = PanelStateBuilder::new(
                config,
                Arc::new(MemorySettings::new()),
                users.clone(),
                sessions.clone(),
            )
            .clock(Arc::new(move || clock_ref.load(Ordering::SeqCst)))
            .build();

            Some(Self {
                schema,
                admin_pool,
                pool,
                sessions,
                users,
                clock,
                state,
            })
        }

        async fn insert_user(
            &self,
            id: &str,
            username: &str,
            role: &str,
            status: &str,
            quota: i32,
            deleted_at: Option<&str>,
        ) {
            let c = self.pool.get().await.expect("conn");
            let email = format!("{id}@test.local");
            c.execute(
                "INSERT INTO users (id, email, username, password_hash, role, status, vm_create_quota, deleted_at)
                 VALUES ($1, $2, $3, 'hash', $4, $5, $6, $7)",
                &[&id, &email, &username, &role, &status, &quota, &deleted_at],
            )
            .await
            .expect("insert user");
        }

        async fn auth_request(&self, token: &str, mode: AuthMode) -> AuthOutcome {
            let mut h = http::HeaderMap::new();
            h.insert("x-panel-token", http::HeaderValue::from_str(token).unwrap());
            let headers = NodeHeaders::from_header_map(&h);
            let req = AuthRequest {
                headers: &headers,
                raw_url: "/api/panel/me",
                method: "GET",
                path: "/api/panel/me",
            };
            authenticate(&self.state, &req, mode, self.clock.load(Ordering::SeqCst)).await
        }

        fn reset_counts(&self) {
            self.sessions.take_reads();
            self.users.take_lookups();
        }

        async fn teardown(self) {
            if let Ok(c) = self.admin_pool.get().await {
                let _ = c
                    .batch_execute(&format!(
                        r#"DROP SCHEMA IF EXISTS "{}" CASCADE"#,
                        self.schema
                    ))
                    .await;
            }
        }
    }

    #[tokio::test]
    async fn p0_auth_hot_request_single_roundtrip_and_lifecycle() {
        let Some(fx) = PgAuthFixture::setup("lifecycle").await else {
            eprintln!("skip: VM2API_TEST_PG_URL not set");
            return;
        };
        let t0 = fx.clock.load(Ordering::SeqCst);

        // 1. Regular user hot request: must execute 1 SQL query (0 separate user lookups).
        fx.insert_user("u1", "alice", "user", "active", 3, None)
            .await;
        let token = fx
            .state
            .sessions
            .create(
                "alice",
                None,
                NewSession {
                    role: Some("user".to_owned()),
                    buyer: Some(json!({ "id": "u1", "username": "alice" })),
                    user_id: Some(json!("u1")),
                },
                t0,
            )
            .await;

        fx.reset_counts();
        match fx.auth_request(&token, AuthMode::Standard).await {
            AuthOutcome::Authenticated(ctx) => {
                assert_eq!(ctx.user.as_deref(), Some("alice"));
                assert_eq!(ctx.role.as_deref(), Some("user"));
                assert_eq!(ctx.user_id.as_deref(), Some("u1"));
                assert_eq!(ctx.vm_create_quota, Some(3.0));
            }
            _ => panic!("expected regular user to authenticate"),
        }
        assert_eq!(
            (fx.sessions.take_reads(), fx.users.take_lookups()),
            (1, 0),
            "hot PG session auth must use 1 joined SELECT and 0 extra UserStore lookups"
        );

        // 2. Buyer mode on regular user: still 1 SQL query and preserves buyer_owner.
        fx.reset_counts();
        match fx
            .auth_request(&token, AuthMode::Buyer { optional: false })
            .await
        {
            AuthOutcome::Authenticated(ctx) => {
                assert_eq!(ctx.buyer_owner.as_deref(), Some("panel:u1"));
            }
            _ => panic!("expected buyer session to authenticate"),
        }
        assert_eq!((fx.sessions.take_reads(), fx.users.take_lookups()), (1, 0));

        // 3. Configured env admin (no row in users): still authenticates in 1 SQL query.
        let env_token = fx
            .state
            .sessions
            .create(
                "envadmin",
                None,
                NewSession {
                    role: Some("admin".to_owned()),
                    buyer: Some(json!({ "configuredAdmin": true })),
                    user_id: None,
                },
                t0,
            )
            .await;
        fx.reset_counts();
        match fx
            .auth_request(&env_token, AuthMode::Buyer { optional: false })
            .await
        {
            AuthOutcome::Authenticated(ctx) => {
                assert_eq!(ctx.user.as_deref(), Some("envadmin"));
                assert_eq!(ctx.role.as_deref(), Some("admin"));
                assert_eq!(ctx.user_id, None);
                assert_eq!(
                    ctx.buyer_owner.as_deref(),
                    Some("configured-admin:envadmin")
                );
            }
            _ => panic!("expected configured env admin to authenticate"),
        }
        assert_eq!((fx.sessions.take_reads(), fx.users.take_lookups()), (1, 0));

        // 4. Role change in DB takes effect immediately in 1 SQL query.
        {
            let c = fx.pool.get().await.unwrap();
            c.execute("UPDATE users SET role = 'admin' WHERE id = 'u1'", &[])
                .await
                .unwrap();
        }
        fx.reset_counts();
        match fx.auth_request(&token, AuthMode::Standard).await {
            AuthOutcome::Authenticated(ctx) => {
                assert_eq!(ctx.role.as_deref(), Some("admin"));
            }
            _ => panic!("expected role-changed user to authenticate"),
        }
        assert_eq!((fx.sessions.take_reads(), fx.users.take_lookups()), (1, 0));

        // 5. Disabled user is rejected with 401 (optional buyer -> Anonymous) in 1 SQL query.
        {
            let c = fx.pool.get().await.unwrap();
            c.execute("UPDATE users SET status = 'disabled' WHERE id = 'u1'", &[])
                .await
                .unwrap();
        }
        fx.reset_counts();
        match fx.auth_request(&token, AuthMode::Standard).await {
            AuthOutcome::Rejected(res) => assert_eq!(res.status(), StatusCode::UNAUTHORIZED),
            _ => panic!("expected disabled user to be rejected with 401"),
        }
        assert_eq!((fx.sessions.take_reads(), fx.users.take_lookups()), (1, 0));
        assert!(matches!(
            fx.auth_request(&token, AuthMode::Buyer { optional: true })
                .await,
            AuthOutcome::Anonymous
        ));

        // 6. Username reuse: soft-delete u1, create new active u2 with username 'alice';
        // u1's old session (bound to u1) must be rejected with 401 in 1 SQL query.
        {
            let c = fx.pool.get().await.unwrap();
            c.execute(
                "UPDATE users SET deleted_at = '2026-12-19T00:00:00Z', status = 'active' WHERE id = 'u1'",
                &[],
            )
            .await
            .unwrap();
        }
        fx.insert_user("u2", "alice", "user", "active", 1, None)
            .await;
        fx.reset_counts();
        match fx.auth_request(&token, AuthMode::Standard).await {
            AuthOutcome::Rejected(res) => assert_eq!(res.status(), StatusCode::UNAUTHORIZED),
            _ => panic!("expected reused-username old session to be rejected with 401"),
        }
        assert_eq!((fx.sessions.take_reads(), fx.users.take_lookups()), (1, 0));

        // 7. Sliding renewal for u2 when less than half of TTL remains.
        let token_u2 = fx
            .state
            .sessions
            .create(
                "alice",
                None,
                NewSession {
                    role: Some("user".to_owned()),
                    buyer: None,
                    user_id: Some(json!("u2")),
                },
                t0,
            )
            .await;
        let t_renew = t0 + SESSION_TTL_MS / 2 + 60_000;
        fx.clock.store(t_renew, Ordering::SeqCst);
        fx.reset_counts();
        match fx.auth_request(&token_u2, AuthMode::Standard).await {
            AuthOutcome::Authenticated(ctx) => assert_eq!(ctx.user_id.as_deref(), Some("u2")),
            _ => panic!("expected u2 session to renew and authenticate"),
        }
        assert_eq!((fx.sessions.take_reads(), fx.users.take_lookups()), (1, 0));
        // Verify PG expires_at was extended to t_renew + SESSION_TTL_MS.
        let hash_u2 = crate::security::hash_key(&token_u2);
        let row_u2 = fx.sessions.inner.read(&hash_u2).await.unwrap().unwrap();
        assert_eq!(row_u2.exp_ms, t_renew + SESSION_TTL_MS);

        // 8. Expiry: advancing clock past renewed exp_ms rejects with 401 and deletes session row.
        fx.clock
            .store(t_renew + SESSION_TTL_MS + 1_000, Ordering::SeqCst);
        match fx.auth_request(&token_u2, AuthMode::Standard).await {
            AuthOutcome::Rejected(res) => assert_eq!(res.status(), StatusCode::UNAUTHORIZED),
            _ => panic!("expected expired session to be rejected"),
        }
        assert!(fx.sessions.inner.read(&hash_u2).await.unwrap().is_none());

        // 9. Revocation: revoked session rejected with 401 and subsequent call hits neg_cache (0 SQL).
        let t_now = fx.clock.load(Ordering::SeqCst);
        let token_rev = fx
            .state
            .sessions
            .create(
                "alice",
                None,
                NewSession {
                    role: Some("user".to_owned()),
                    buyer: None,
                    user_id: Some(json!("u2")),
                },
                t_now,
            )
            .await;
        assert!(fx.state.sessions.revoke(&token_rev).await);
        fx.reset_counts();
        match fx.auth_request(&token_rev, AuthMode::Standard).await {
            AuthOutcome::Rejected(res) => assert_eq!(res.status(), StatusCode::UNAUTHORIZED),
            _ => panic!("expected revoked session to be rejected"),
        }
        assert_eq!((fx.sessions.take_reads(), fx.users.take_lookups()), (1, 0));
        match fx.auth_request(&token_rev, AuthMode::Standard).await {
            AuthOutcome::Rejected(res) => assert_eq!(res.status(), StatusCode::UNAUTHORIZED),
            _ => panic!("expected neg-cached revoked session to be rejected"),
        }
        assert_eq!((fx.sessions.take_reads(), fx.users.take_lookups()), (0, 0));

        fx.teardown().await;
    }

    #[tokio::test]
    async fn p0_auth_db_outage_distinct_from_missing_user_and_recovers() {
        let Some(fx) = PgAuthFixture::setup("outage").await else {
            eprintln!("skip: VM2API_TEST_PG_URL not set");
            return;
        };
        let t0 = fx.clock.load(Ordering::SeqCst);
        fx.insert_user("u1", "bob", "user", "active", 2, None).await;
        let token = fx
            .state
            .sessions
            .create(
                "bob",
                None,
                NewSession {
                    role: Some("user".to_owned()),
                    buyer: None,
                    user_id: Some(json!("u1")),
                },
                t0,
            )
            .await;

        // 1. Simulate PG outage on an existing PG session: must return 500 (not 401)
        // and must NOT populate negative cache.
        fx.sessions.set_fail(true);
        fx.users.set_fail(true);
        match fx.auth_request(&token, AuthMode::Standard).await {
            AuthOutcome::Rejected(res) => {
                assert_eq!(
                    res.status(),
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "DB outage must return 500, never 401"
                );
            }
            _ => panic!("expected DB outage to reject with 500"),
        }

        // 2. PG recovers immediately (same timestamp t0, within 3s neg-cache window): must succeed!
        fx.sessions.set_fail(false);
        fx.users.set_fail(false);
        fx.reset_counts();
        match fx.auth_request(&token, AuthMode::Standard).await {
            AuthOutcome::Authenticated(ctx) => {
                assert_eq!(ctx.user.as_deref(), Some("bob"));
                assert_eq!(ctx.user_id.as_deref(), Some("u1"));
            }
            _ => panic!("expected immediate recovery after PG outage without neg_cache poisoning"),
        }
        assert_eq!((fx.sessions.take_reads(), fx.users.take_lookups()), (1, 0));

        // 3. Fallback session created during PG outage: returns 500 while PG still down,
        // then promotes to PG and authenticates once PG recovers.
        fx.sessions.set_fail(true);
        fx.users.set_fail(true);
        let fb_token = fx
            .state
            .sessions
            .create(
                "bob",
                None,
                NewSession {
                    role: Some("user".to_owned()),
                    buyer: None,
                    user_id: Some(json!("u1")),
                },
                t0,
            )
            .await;
        match fx.auth_request(&fb_token, AuthMode::Standard).await {
            AuthOutcome::Rejected(res) => {
                assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR)
            }
            _ => panic!("expected fallback auth during user-DB outage to return 500"),
        }
        fx.sessions.set_fail(false);
        fx.users.set_fail(false);
        match fx.auth_request(&fb_token, AuthMode::Standard).await {
            AuthOutcome::Authenticated(ctx) => assert_eq!(ctx.user_id.as_deref(), Some("u1")),
            _ => panic!("expected fallback session to promote and authenticate on recovery"),
        }
        let fb_hash = crate::security::hash_key(&fb_token);
        assert!(fx.sessions.inner.read(&fb_hash).await.unwrap().is_some());

        // 4. Contrast with missing user (DB healthy, user soft-deleted): must return 401 (not 500).
        {
            let c = fx.pool.get().await.unwrap();
            c.execute(
                "UPDATE users SET deleted_at = '2026-12-19T00:00:00Z' WHERE id = 'u1'",
                &[],
            )
            .await
            .unwrap();
        }
        match fx.auth_request(&token, AuthMode::Standard).await {
            AuthOutcome::Rejected(res) => {
                assert_eq!(
                    res.status(),
                    StatusCode::UNAUTHORIZED,
                    "missing user with healthy DB must return 401, not 500"
                );
            }
            _ => panic!("expected deleted user to reject with 401"),
        }

        fx.teardown().await;
    }
}
