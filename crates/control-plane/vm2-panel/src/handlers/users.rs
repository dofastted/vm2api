//! 用户/租户: panel operator accounts and the admin user/slot directory.
//!
//! Ports `src/lib/admin/panel-routes.mjs:3454-3567` (`GET/POST /users`, `GET /users/vms`,
//! `PATCH/DELETE /users/:id`, `DELETE /users/:id/2fa`), `src/lib/admin/panel-users.mjs`
//! (`PanelUserStore.createAsync/updateAsync/removeAsync`, validation, `publicUserView`) and
//! `src/lib/admin/user-vm-directory.mjs`. Every route here is admin-only; the gate has already
//! applied auth and RBAC. Rows go through `vm2_store::repos::users::UsersRepo` (Node's SQL).

use super::RequestMeta;
use super::jsval::{
    is_integer, is_nullish, js_len, locale_compare, math_round, search_param, string_or_empty,
    to_number, utf16_cmp,
};
use crate::auth::AuthContext;
use crate::body::read_json_body;
use crate::jscompat_local::{js_string, js_trim, random_uuid, truthy};
use crate::response::{json, ok};
use crate::routes::spec::Method;
use crate::security::extract_panel_token;
use crate::services::NoData;
use crate::state::PanelState;
use axum::Extension;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, delete, get, patch, post};
use http::StatusCode;
use regex::Regex;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::LazyLock;
use vm2_store::repos::users::{UserInput, UserRecord};

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![
        (Method::Get, "/api/panel/users", get(list_users)),
        (Method::Post, "/api/panel/users", post(create_user)),
        (Method::Get, "/api/panel/users/vms", get(user_vm_directory)),
        (Method::Patch, "/api/panel/users/:id", patch(update_user)),
        (Method::Delete, "/api/panel/users/:id", delete(delete_user)),
        (
            Method::Delete,
            "/api/panel/users/:id/2fa",
            delete(reset_user_two_factor),
        ),
    ]
}

// ------------------------------------------------------------------------------- validation

/// A `PanelUserStore` rejection (`err.code`, `err.message`).
#[derive(Debug)]
struct UserError {
    code: &'static str,
    message: String,
}

impl UserError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

const USER_CONCURRENCY_MAX: i64 = 1000;
static USERNAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-zA-Z][a-zA-Z0-9._-]{1,31}$").expect("username regex"));

/// `normalizeRole(role)`.
pub fn normalize_role(role: &str) -> String {
    let r = js_trim(role).to_lowercase();
    match r.as_str() {
        "viewer" | "readonly" | "普通" => "user".into(),
        "管理员" => "admin".into(),
        _ => r,
    }
}

fn assert_username(v: Option<&Value>) -> Result<String, UserError> {
    // `String(username || '').trim()`
    let name = if truthy(v) {
        js_trim(&js_string(v)).to_owned()
    } else {
        String::new()
    };
    // `$` in a JS regex without the `m` flag only matches at the very end.
    if !USERNAME_RE.is_match(&name) || name.ends_with('\n') {
        return Err(UserError::new(
            "invalid_username",
            "用户名为 2–32 位，需字母开头，仅字母数字 . _ -",
        ));
    }
    Ok(name)
}

fn assert_password(v: Option<&Value>) -> Result<String, UserError> {
    let pass = string_or_empty(v);
    if js_len(&pass) < 8 {
        return Err(UserError::new("invalid_password", "密码至少 8 位"));
    }
    if js_len(&pass) > 128 {
        return Err(UserError::new("invalid_password", "密码过长"));
    }
    Ok(pass)
}

fn assert_concurrency(v: Option<&Value>) -> Result<i64, UserError> {
    match is_integer(v) {
        Some(n) if (0..=USER_CONCURRENCY_MAX).contains(&n) => Ok(n),
        _ => Err(UserError::new(
            "invalid_concurrency",
            "并发须为 0–1000 的整数（0 表示不限）",
        )),
    }
}

fn assert_role(v: Option<&Value>) -> Result<String, UserError> {
    let r = normalize_role(&string_or_empty_falsy(v));
    if matches!(
        r.as_str(),
        "admin" | "super" | "user" | "gemini_viewer" | "pool_viewer"
    ) {
        Ok(r)
    } else {
        Err(UserError::new(
            "invalid_role",
            "角色必须是 admin / super / user / gemini_viewer / pool_viewer",
        ))
    }
}

fn string_or_empty_falsy(v: Option<&Value>) -> String {
    super::jsval::string_or_empty_falsy(v)
}

/// `clampVmCreateQuota(value, fallback)` (resource-owner.mjs:84).
pub fn clamp_vm_create_quota(v: Option<&Value>, fallback: f64) -> f64 {
    let n = to_number(v);
    if !n.is_finite() {
        return fallback;
    }
    math_round(n).clamp(0.0, 100.0)
}

/// `publicUserView(rec)`.
pub fn public_user_view(rec: &UserRecord) -> Value {
    json!({
        "id": rec.id,
        "username": rec.username,
        "role": rec.role,
        "enabled": rec.enabled,
        "vm_create_quota": rec.vm_create_quota.clamp(0, 100),
        "concurrency": rec.concurrency,
        "created_at": rec.created_at,
        "updated_at": rec.updated_at,
        "last_login_at": rec.last_login_at.as_deref().filter(|s| !s.is_empty()),
    })
}

fn input_from(rec: &UserRecord) -> UserInput {
    UserInput {
        id: rec.id.clone(),
        email: Some(rec.email.clone()),
        username: rec.username.clone(),
        password_hash: Some(rec.password_hash.clone()),
        role: Some(rec.role.clone()),
        balance: Some(rec.balance),
        concurrency: Some(rec.concurrency),
        vm_create_quota: Some(rec.vm_create_quota),
        status: Some(rec.status.clone()),
        enabled: Some(rec.enabled),
        notes: Some(rec.notes.clone()),
        last_login_at: rec.last_login_at.clone(),
        last_active_at: rec.last_active_at.clone(),
        created_at: rec.created_at.clone(),
        updated_at: rec.updated_at.clone(),
    }
}

fn store_failure(e: impl std::fmt::Display, code: &'static str) -> Response {
    json(
        StatusCode::BAD_REQUEST,
        &json!({ "ok": false, "error": { "message": e.to_string(), "code": code } }),
    )
}

fn user_failure(status: StatusCode, e: UserError) -> Response {
    json(
        status,
        &json!({ "ok": false, "error": { "message": e.message, "code": e.code } }),
    )
}

fn services(state: &PanelState) -> Result<&crate::services::PanelData, NoData> {
    state.data.as_ref().ok_or(NoData)
}

/// `readBody(req, 8192).catch(() => ({}))`.
async fn read_body_or_empty(body: Body) -> Value {
    read_json_body(body, 8192)
        .await
        .unwrap_or_else(|_| Value::Object(Map::new()))
}

/// `body.<key>` the way JS reads a property of any parsed JSON value (`null` throws in Node).
fn prop<'a>(body: &'a Value, key: &str) -> Option<&'a Value> {
    body.as_object().and_then(|o| o.get(key))
}

/// `body.a || body.b` (first truthy, else the last operand).
fn either<'a>(body: &'a Value, a: &str, b: &str) -> Option<&'a Value> {
    let first = prop(body, a);
    if truthy(first) { first } else { prop(body, b) }
}

/// `TypeError` text V8 gives for `null.<key>`.
fn null_read(key: &str) -> String {
    format!("Cannot read properties of null (reading '{key}')")
}

// ------------------------------------------------------------------------------- handlers

/// `GET /api/panel/users`.
async fn list_users(State(state): State<PanelState>) -> Response {
    let svc = match services(&state) {
        Ok(s) => s,
        Err(r) => return r.into_response(),
    };
    let rows = match svc.store.users().list().await {
        Ok(r) => r,
        Err(_) => return crate::response::internal_error(),
    };
    // `twoFactorEnabledForAsync`: one scan of `panel_2fa:%`, enabled && secret.
    let enabled = match two_factor_enabled_keys(svc).await {
        Ok(k) => k,
        Err(_) => return crate::response::internal_error(),
    };
    let items: Vec<Value> = rows
        .iter()
        .map(|r| {
            let mut v = public_user_view(r);
            let name = js_trim(&r.username);
            let on = !name.is_empty() && enabled.contains(&crate::twofa::two_factor_key(name));
            if let Some(o) = v.as_object_mut() {
                o.insert("two_factor".into(), Value::Bool(on));
            }
            v
        })
        .collect();
    json(StatusCode::OK, &ok(json!({ "items": items })))
}

async fn two_factor_enabled_keys(
    svc: &crate::services::PanelData,
) -> Result<HashSet<String>, vm2_store::StoreError> {
    let rows = svc.store.settings().two_factor_rows().await?;
    let mut out = HashSet::new();
    for (key, raw) in rows {
        let Some(raw) = raw.filter(|s| !s.is_empty()) else {
            continue;
        };
        if let Ok(Value::Object(rec)) = serde_json::from_str::<Value>(&raw) {
            if truthy(rec.get("enabled")) && truthy(rec.get("secret")) {
                out.insert(key);
            }
        }
    }
    Ok(out)
}

/// `POST /api/panel/users`.
async fn create_user(State(state): State<PanelState>, body: Body) -> Response {
    let svc = match services(&state) {
        Ok(s) => s,
        Err(r) => return r.into_response(),
    };
    let body = read_body_or_empty(body).await;
    if body.is_null() {
        return store_failure(null_read("username"), "create_failed");
    }
    match create(svc, &body).await {
        Ok(rec) => json(
            StatusCode::CREATED,
            &ok(json!({ "item": public_user_view(&rec) })),
        ),
        Err(e) => {
            let status = if e.code == "username_exists" {
                StatusCode::CONFLICT
            } else {
                StatusCode::BAD_REQUEST
            };
            user_failure(status, e)
        }
    }
}

async fn create(svc: &crate::services::PanelData, body: &Value) -> Result<UserRecord, UserError> {
    let username = either(body, "username", "user");
    let password = either(body, "password", "pass");
    let role_in = prop(body, "role");
    let role_value = if truthy(role_in) {
        role_in.cloned().unwrap_or(Value::Null)
    } else {
        json!("user")
    };
    let enabled = prop(body, "enabled") != Some(&Value::Bool(false));
    let name = assert_username(username)?;
    let users = svc.store.users();
    if users
        .get_by_username(&name)
        .await
        .map_err(|e| UserError::new("create_failed", e.to_string()))?
        .is_some()
    {
        return Err(UserError::new("username_exists", "用户名已存在"));
    }
    let concurrency_in = prop(body, "concurrency");
    let limit = if is_nullish(concurrency_in) {
        None
    } else {
        Some(assert_concurrency(concurrency_in)?)
    };
    let quota_in = prop(body, "vm_create_quota");
    // Destructuring default: `vm_create_quota = 0` applies only to `undefined`.
    let quota = if quota_in.is_none() {
        0.0
    } else {
        clamp_vm_create_quota(quota_in, 0.0)
    };
    let hash = crate::password::hash_password(&assert_password(password)?);
    let role = assert_role(Some(&role_value))?;
    let now = svc.store.now_iso();
    let input = UserInput {
        id: random_uuid(),
        email: None,
        username: name,
        password_hash: Some(hash),
        role: Some(role),
        balance: None,
        concurrency: limit,
        vm_create_quota: Some(quota as i64),
        status: None,
        enabled: Some(enabled),
        notes: None,
        last_login_at: None,
        last_active_at: None,
        created_at: Some(now.clone()),
        updated_at: Some(now),
    };
    match users.insert(&input).await {
        Ok(Some(rec)) => Ok(rec),
        Ok(None) => Err(UserError::new("create_failed", "insert returned no row")),
        Err(e) if e.sqlstate() == Some("23505") => {
            Err(UserError::new("username_exists", "用户名已存在"))
        }
        Err(e) => Err(UserError::new("create_failed", e.to_string())),
    }
}

/// `PATCH /api/panel/users/:id`.
async fn update_user(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Extension(meta): Extension<RequestMeta>,
    Path(id): Path<String>,
    body: Body,
) -> Response {
    let svc = match services(&state) {
        Ok(s) => s,
        Err(r) => return r.into_response(),
    };
    let body = read_body_or_empty(body).await;
    // `body || {}`
    let patch_body = if truthy(Some(&body)) {
        body.clone()
    } else {
        Value::Object(Map::new())
    };
    let users = svc.store.users();
    let before = match users.get_by_id(&id).await {
        Ok(b) => b,
        Err(e) => return store_failure(e, "update_failed"),
    };
    let rec = match update(svc, &id, &patch_body, auth.user_id.as_deref()).await {
        Ok(Some(rec)) => rec,
        Ok(None) => {
            return json(
                StatusCode::NOT_FOUND,
                &json!({ "ok": false, "error": { "message": "user not found" } }),
            );
        }
        Err(e) => {
            let status = if e.code == "last_admin" || e.code == "self_disable" {
                StatusCode::CONFLICT
            } else {
                StatusCode::BAD_REQUEST
            };
            return user_failure(status, e);
        }
    };
    // Sessions cache the role from login time, so a role or enable change must log them out.
    let changed = before
        .as_ref()
        .is_some_and(|b| b.role != rec.role || b.enabled != rec.enabled);
    if changed {
        state.sessions.revoke_user(&rec.username, None).await;
    } else if truthy(prop(&body, "password")) {
        let token = extract_panel_token(&meta.headers);
        state
            .sessions
            .revoke_user(&rec.username, Some(token.as_str()))
            .await;
    }
    json(
        StatusCode::OK,
        &ok(json!({ "item": public_user_view(&rec) })),
    )
}

/// `PanelUserStore.updateAsync(id, patch, { actorId })` + `_buildUpdatedUser`.
async fn update(
    svc: &crate::services::PanelData,
    id: &str,
    patch: &Value,
    actor_id: Option<&str>,
) -> Result<Option<UserRecord>, UserError> {
    let users = svc.store.users();
    let fail = |e: vm2_store::StoreError| UserError::new("update_failed", e.to_string());
    let Some(rec) = users.get_by_id(id).await.map_err(fail)? else {
        return Ok(None);
    };
    let role_in = prop(patch, "role");
    let enabled_in = prop(patch, "enabled");
    let needs_admin_count = (!is_nullish(role_in) && rec.role == "admin")
        || (!is_nullish(enabled_in) && rec.role == "admin" && rec.enabled);
    let enabled_admins = if needs_admin_count {
        users.count_enabled_role("admin").await.map_err(fail)?
    } else {
        2
    };
    let mut next = input_from(&rec);
    if !is_nullish(role_in) {
        let role = assert_role(role_in)?;
        if rec.role == "admin" && role != "admin" && enabled_admins <= 1 {
            return Err(UserError::new("last_admin", "不能取消最后一个管理员"));
        }
        next.role = Some(role);
    }
    if !is_nullish(enabled_in) {
        let enabled = truthy(enabled_in);
        if rec.role == "admin" && rec.enabled && !enabled && enabled_admins <= 1 {
            return Err(UserError::new("last_admin", "不能停用最后一个管理员"));
        }
        if actor_id.is_some_and(|a| !a.is_empty() && a == rec.id) && !enabled {
            return Err(UserError::new("self_disable", "不能停用当前登录账号"));
        }
        next.enabled = Some(enabled);
    }
    let password_in = prop(patch, "password");
    if !is_nullish(password_in) && !js_string(password_in).is_empty() {
        next.password_hash = Some(crate::password::hash_password(&assert_password(
            password_in,
        )?));
    }
    let quota_in = prop(patch, "vm_create_quota");
    if !is_nullish(quota_in) {
        next.vm_create_quota =
            Some(clamp_vm_create_quota(quota_in, rec.vm_create_quota as f64) as i64);
    }
    let conc_in = prop(patch, "concurrency");
    if !is_nullish(conc_in) {
        next.concurrency = Some(assert_concurrency(conc_in)?);
    }
    next.updated_at = Some(svc.store.now_iso());
    users.update(&next).await.map_err(fail)
}

/// `DELETE /api/panel/users/:id`.
async fn delete_user(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Path(id): Path<String>,
) -> Response {
    let svc = match services(&state) {
        Ok(s) => s,
        Err(r) => return r.into_response(),
    };
    let users = svc.store.users();
    let existing = match users.get_by_id(&id).await {
        Ok(e) => e,
        Err(_) => return crate::response::internal_error(),
    };
    let fail = |code: &'static str, msg: &str| {
        json(
            StatusCode::CONFLICT,
            &json!({ "ok": false, "error": { "message": msg, "code": code } }),
        )
    };
    let Some(rec) = existing else {
        return json(
            StatusCode::NOT_FOUND,
            &json!({ "ok": false, "error": { "message": "user not found" } }),
        );
    };
    if auth
        .user_id
        .as_deref()
        .is_some_and(|a| !a.is_empty() && a == rec.id)
    {
        return fail("self_delete", "不能删除当前登录账号");
    }
    if rec.role == "admin" && rec.enabled {
        match users.count_enabled_role("admin").await {
            Ok(n) if n <= 1 => return fail("last_admin", "不能删除最后一个管理员"),
            Ok(_) => {}
            Err(e) => return store_failure(e, "delete_failed"),
        }
    }
    // Validate first; a failed slot write must leave the user available for retry.
    if let Err(e) = svc.slots.reclaim_assigned(&rec.id).await {
        return store_failure(e, "delete_failed");
    }
    let removed = match users.remove(&id).await {
        Ok(r) => r,
        Err(e) => return store_failure(e, "delete_failed"),
    };
    if !removed {
        return json(
            StatusCode::NOT_FOUND,
            &json!({ "ok": false, "error": { "message": "user not found" } }),
        );
    }
    if let Err(e) = state.two_factor.disable(&rec.username).await {
        return store_failure(e.message, "delete_failed");
    }
    if !rec.username.is_empty() {
        state.sessions.revoke_user(&rec.username, None).await;
    }
    json(StatusCode::OK, &json!({ "ok": true, "deleted": id }))
}

/// `DELETE /api/panel/users/:id/2fa`.
async fn reset_user_two_factor(
    State(state): State<PanelState>,
    Path(id): Path<String>,
) -> Response {
    let svc = match services(&state) {
        Ok(s) => s,
        Err(r) => return r.into_response(),
    };
    let target = match svc.store.users().get_by_id(&id).await {
        Ok(t) => t,
        Err(_) => return crate::response::internal_error(),
    };
    let Some(target) = target else {
        return json(
            StatusCode::NOT_FOUND,
            &json!({ "ok": false, "error": { "message": "user not found", "code": "not_found" } }),
        );
    };
    let reset = match state.two_factor.disable(&target.username).await {
        Ok(r) => r,
        Err(_) => return crate::response::internal_error(),
    };
    state.sessions.revoke_user(&target.username, None).await;
    json(
        StatusCode::OK,
        &ok(json!({ "username": target.username, "reset": reset })),
    )
}

// ------------------------------------------------------------------------- user/VM directory

const USER_VM_PAGE_DEFAULT: f64 = 50.0;
const USER_VM_PAGE_MAX: f64 = 200.0;
const PLATFORM_ROW_ID: &str = "__platform__";
const VM_FIELDS: &[&str] = &[
    "id",
    "name",
    "email",
    "platform",
    "status",
    "schedulable",
    "has_token",
    "origin",
    "account_tier",
    "account_tier_source",
    "subscription_type",
    "verified_subscription",
    "rate_limit_tier",
    "plan_type",
    "chatgpt_plan_type",
];

/// `normalizeOwnerId(id)`: `String(id || '').trim() || null`.
fn normalize_owner_id(v: Option<&Value>) -> Option<String> {
    if !truthy(v) {
        return None;
    }
    let s = js_trim(&js_string(v)).to_owned();
    (!s.is_empty()).then_some(s)
}

/// `String(x || '')` for the sort keys.
fn str_or_empty(v: Option<&Value>) -> String {
    super::jsval::string_or_empty_falsy(v)
}

fn entry_name_key(e: &Map<String, Value>) -> String {
    let name = e.get("name");
    if truthy(name) {
        js_string(name)
    } else {
        js_string(e.get("id"))
    }
}

/// `parseUserVmPage(searchParams)`: `limit` 1..200 (default 50), `offset` >= 0 (JS numbers).
fn parse_user_vm_page(search: &str) -> (f64, f64) {
    let raw_limit = search_param(search, "limit");
    let raw_offset = search_param(search, "offset");
    // `Math.trunc(Number(raw)) || fallback`
    let trunc_or = |raw: Option<&str>, or: f64| -> f64 {
        let n = raw.map_or(0.0, crate::config::js_number).trunc();
        if n.is_nan() || n == 0.0 { or } else { n }
    };
    let limit = match raw_limit.as_deref() {
        None | Some("") => USER_VM_PAGE_DEFAULT,
        Some(r) => trunc_or(Some(r), 1.0).clamp(1.0, USER_VM_PAGE_MAX),
    };
    let offset = trunc_or(raw_offset.as_deref(), 0.0).max(0.0);
    (limit, offset)
}

/// A JS number as JSON (`JSON.stringify` turns non-finite values into `null`).
fn js_num(n: f64) -> Value {
    if !n.is_finite() {
        Value::Null
    } else if n.fract() == 0.0 && n.abs() < 9.0e15 {
        json!(n as i64)
    } else {
        json!(n)
    }
}

/// `buildUserVmDirectory({ users, vms, geminiOwners, q, limit, offset })`.
pub fn build_user_vm_directory(
    users: &[Value],
    vms: &[Value],
    gemini_owners: &BTreeMap<String, String>,
    q: Option<&str>,
    limit: f64,
    offset: f64,
) -> Value {
    // groupByOwner (insertion-ordered map).
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<Map<String, Value>>> = HashMap::new();
    let mut add = |owner: String, entry: Map<String, Value>| {
        if !groups.contains_key(&owner) {
            order.push(owner.clone());
        }
        groups.entry(owner).or_default().push(entry);
    };
    for vm in vms {
        let Some(o) = vm.as_object() else { continue };
        if !truthy(o.get("id")) {
            continue;
        }
        let mut entry = Map::new();
        entry.insert("kind".into(), json!("vm"));
        for key in VM_FIELDS {
            if let Some(v) = o.get(*key) {
                entry.insert((*key).into(), v.clone());
            }
        }
        let owner = normalize_owner_id(o.get("owner_user_id"))
            .unwrap_or_else(|| PLATFORM_ROW_ID.to_owned());
        add(owner, entry);
    }
    for (env_id, owner) in gemini_owners {
        let id = normalize_owner_id(Some(&Value::String(owner.clone())));
        if let (false, Some(id)) = (env_id.is_empty(), id) {
            let mut entry = Map::new();
            entry.insert("kind".into(), json!("gemini"));
            entry.insert("id".into(), json!(env_id));
            entry.insert("name".into(), json!(env_id));
            add(id, entry);
        }
    }
    for list in groups.values_mut() {
        list.sort_by(|a, b| {
            locale_compare(&entry_name_key(a), &entry_name_key(b))
                .then_with(|| locale_compare(&js_string(a.get("id")), &js_string(b.get("id"))))
        });
    }

    // buildRows
    let mut known: HashSet<String> = HashSet::new();
    let mut sorted_users: Vec<&Value> = users.iter().collect();
    sorted_users.sort_by(|a, b| {
        locale_compare(
            &str_or_empty(a.get("username")),
            &str_or_empty(b.get("username")),
        )
        .then_with(|| locale_compare(&js_string(a.get("id")), &js_string(b.get("id"))))
    });
    let mut rows: Vec<Map<String, Value>> = Vec::new();
    for u in sorted_users {
        let id = js_string(u.get("id"));
        known.insert(id.clone());
        let mut row = Map::new();
        row.insert(
            "user_id".into(),
            u.get("id").cloned().unwrap_or(Value::Null),
        );
        row.insert(
            "username".into(),
            u.get("username").cloned().unwrap_or(Value::Null),
        );
        row.insert("role".into(), u.get("role").cloned().unwrap_or(Value::Null));
        row.insert(
            "enabled".into(),
            Value::Bool(u.get("enabled") != Some(&Value::Bool(false))),
        );
        let vms = groups.get(&id).cloned().unwrap_or_default();
        row.insert(
            "vms".into(),
            Value::Array(vms.into_iter().map(Value::Object).collect()),
        );
        rows.push(row);
    }
    let mut missing: Vec<&String> = order
        .iter()
        .filter(|id| id.as_str() != PLATFORM_ROW_ID && !known.contains(*id))
        .collect();
    missing.sort_by(|a, b| utf16_cmp(a, b));
    for id in missing {
        let mut row = Map::new();
        row.insert("user_id".into(), json!(id));
        row.insert("username".into(), Value::Null);
        row.insert("missing_user".into(), Value::Bool(true));
        let vms = groups.get(id).cloned().unwrap_or_default();
        row.insert(
            "vms".into(),
            Value::Array(vms.into_iter().map(Value::Object).collect()),
        );
        rows.push(row);
    }
    if let Some(platform) = groups.get(PLATFORM_ROW_ID) {
        let mut row = Map::new();
        row.insert("user_id".into(), json!(PLATFORM_ROW_ID));
        row.insert("username".into(), Value::Null);
        row.insert("platform".into(), Value::Bool(true));
        row.insert(
            "vms".into(),
            Value::Array(platform.iter().cloned().map(Value::Object).collect()),
        );
        rows.push(row);
    }
    for row in &mut rows {
        let n = row.get("vms").and_then(Value::as_array).map_or(0, Vec::len);
        row.insert("vm_count".into(), json!(n));
    }

    let needle = js_trim(q.unwrap_or("")).to_lowercase();
    let matches = |row: &Map<String, Value>| -> bool {
        if str_or_empty(row.get("username"))
            .to_lowercase()
            .contains(&needle)
        {
            return true;
        }
        row.get("vms")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .any(|vm| {
                ["name", "id", "email"]
                    .iter()
                    .any(|k| str_or_empty(vm.get(*k)).to_lowercase().contains(&needle))
            })
    };
    let visible: Vec<Map<String, Value>> = if needle.is_empty() {
        rows
    } else {
        rows.into_iter().filter(|r| matches(r)).collect()
    };
    let total = visible.len();
    let total_vms: u64 = visible
        .iter()
        .map(|r| r.get("vm_count").and_then(Value::as_u64).unwrap_or(0))
        .sum();
    // `slice(offset, offset + limit)` with non-negative JS numbers.
    let clamp_idx = |x: f64| -> usize {
        if x.is_nan() {
            0
        } else {
            x.min(total as f64) as usize
        }
    };
    let start = clamp_idx(offset);
    let end = clamp_idx(offset + limit).max(start);
    let items: Vec<Value> = visible[start..end]
        .iter()
        .cloned()
        .map(Value::Object)
        .collect();
    json!({
        "items": items,
        "total": total,
        "total_vms": total_vms,
        "limit": js_num(limit),
        "offset": js_num(offset),
    })
}

/// `GET /api/panel/users/vms`.
async fn user_vm_directory(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let svc = match services(&state) {
        Ok(s) => s,
        Err(r) => return r.into_response(),
    };
    let (users_repo, owners_repo) = (svc.store.users(), svc.store.gemini_owners());
    let (users, owners) = tokio::join!(users_repo.list(), owners_repo.owner_map());
    let (Ok(users), Ok(owners)) = (users, owners) else {
        return crate::response::internal_error();
    };
    let users: Vec<Value> = users.iter().map(public_user_view).collect();
    let vms = svc.slots.list_views().await;
    let q = search_param(&meta.search, "q");
    let (limit, offset) = parse_user_vm_page(&meta.search);
    json(
        StatusCode::OK,
        &ok(build_user_vm_directory(
            &users,
            &vms,
            &owners,
            q.as_deref(),
            limit,
            offset,
        )),
    )
}
