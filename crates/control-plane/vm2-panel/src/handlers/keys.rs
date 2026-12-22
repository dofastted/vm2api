//! 密钥: managed API keys (`/api/panel/api-keys*`).
//!
//! Ports `src/lib/admin/panel-routes.mjs:3639-4194` (list with SWR/ETag, stats, create, patch,
//! reveal, rotate, reset-quota, delete), `src/lib/admin/api-keys.mjs` (`maskApiKey`, `plainApiKey`,
//! `publicKeyView`, `_buildCreateRecord`, `createAsync`, `_applyUpdatePatch`, `revealAsync`,
//! `rotateAsync`, `removeAsync`), `panel-tenant.mjs:70-99` (`panelOwnsKey`,
//! `denyIfUserMissesKeyAsync`), `scheduler-pools-routes.mjs:1091` (`enrichApiKeyViewsWithPools`),
//! `cache-client.mjs:44-64` (`stableStringify`, `computeEtag`).
//!
//! Supports `oauth`, `api`, and `all` key categories and `api_endpoint_id` bindings backed by
//! `vm2_store.api_endpoints()` (aligned 1:1 with `src/lib/admin/panel-routes.mjs`). Hashing
//! (HMAC-SHA256 with the Node secret chain) and masking equal Node's.

use super::RequestMeta;
use super::jsval::{is_nullish, js_len, search_param, to_number};
use super::keyscope::{self as ks, KeyError, PoolBinding, Scope, get, has_own, normalize_owner_id};
use crate::auth::AuthContext;
use crate::body::read_finite_json_body;
use crate::jscompat_local::{js_string, js_trim, truthy};
use crate::response::json;
use crate::routes::spec::Method;
use crate::services::{NoData, PanelData};
use crate::state::PanelState;
use axum::Extension;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, delete, get as get_route, patch, post};
use gateway_store::AfoRuntimeSnapshot;
use hmac::{Hmac, Mac};
use http::{HeaderValue, StatusCode, header};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use vm2_store::repos::api_keys::{ApiKeyRecord, ImageWrite};

pub mod image;
mod resources;

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![
        (Method::Get, "/api/panel/api-keys", get_route(list_keys)),
        (Method::Post, "/api/panel/api-keys", post(create_key)),
        (
            Method::Post,
            crate::mutation::KEY_SCOPE_PREVIEW,
            post(resources::preview),
        ),
        (Method::Patch, "/api/panel/api-keys/:id", patch(update_key)),
        (
            Method::Delete,
            "/api/panel/api-keys/:id",
            delete(delete_key),
        ),
        (
            Method::Get,
            "/api/panel/api-keys/:id/stats",
            get_route(key_stats),
        ),
        (
            Method::Get,
            "/api/panel/api-endpoints",
            get_route(list_api_endpoints),
        ),
        (
            Method::Post,
            "/api/panel/api-keys/:id/reveal",
            post(reveal_key),
        ),
        (
            Method::Post,
            "/api/panel/api-keys/:id/rotate",
            post(rotate_key),
        ),
        (
            Method::Post,
            "/api/panel/api-keys/:id/reset-quota",
            post(reset_quota),
        ),
    ]
}

const KEY_PREFIX: &str = "sk-vm-";
const HASH_MARKER: &str = "hmac:";
const API_KEY_BODY_MAX: usize = 32 * 1024;

// ------------------------------------------------------------------------------- crypto

/// `ApiKeyStore.hashSecret` (api-keys.mjs:224).
pub fn hash_secret(env: &crate::config::Env) -> String {
    for k in [
        "VM2API_API_KEY_HASH_SECRET",
        "KIN_API_KEY_HASH_SECRET",
        "VM2API_DB_SECRET",
        "KIN_DB_SECRET",
        "VM2API_API_KEY",
        "KIN_API_KEY",
    ] {
        if let Some(v) = env.get(k).filter(|v| !v.is_empty()) {
            return v.to_owned();
        }
    }
    "kin-development-api-key-hash-secret".to_owned()
}

/// `ApiKeyStore._hash(token)`.
pub fn hash_key(secret: &str, token: &str) -> String {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(secret.as_bytes())
        .unwrap_or_else(|_| unreachable!("HMAC accepts keys of any length"));
    mac.update(token.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

/// `generateApiKey()`.
fn generate_api_key() -> String {
    format!(
        "{KEY_PREFIX}{}",
        hex::encode(crate::jscompat_local::random_bytes::<32>())
    )
}

/// JS `s.slice(0, n)` / `s.slice(-n)` on UTF-16 units.
fn slice_start(s: &str, n: usize) -> String {
    crate::jscompat_local::js_slice_utf16(s, n).to_owned()
}
fn slice_end(s: &str, n: usize) -> String {
    let units: Vec<u16> = s.encode_utf16().collect();
    let start = units.len().saturating_sub(n);
    String::from_utf16_lossy(&units[start..])
}

/// `maskApiKey(key)`.
pub fn mask_api_key(key: &str) -> String {
    if js_len(key) <= 12 {
        return format!("{}…", slice_start(key, 4));
    }
    format!("{}…{}", slice_start(key, 8), slice_end(key, 4))
}

// ------------------------------------------------------------------------------- records

/// The row as a JS object (`{ ...row }`; the pool's type parser turns INT8 into numbers,
/// pg-pool.mjs:22).
fn rec_json(r: &ApiKeyRecord) -> Value {
    serde_json::to_value(r).unwrap_or(Value::Null)
}

fn rec_from_json(v: &Value) -> Option<ApiKeyRecord> {
    let mut v = v.clone();
    if let Some(o) = v.as_object_mut() {
        for (k, val) in o.iter_mut() {
            if let Value::String(s) = val {
                if matches!(
                    k.as_str(),
                    "quota_requests"
                        | "quota_requests_used"
                        | "requests"
                        | "tokens_in"
                        | "tokens_out"
                        | "cache_read_tokens"
                        | "cache_creation_tokens"
                        | "group_id"
                ) {
                    if let Ok(n) = s.parse::<i64>() {
                        *val = json!(n);
                    }
                }
            }
        }
        // Keep only the columns of the record type.
        o.retain(|k, _| ApiKeyRecord::COLUMNS.contains(&k.as_str()));
    }
    serde_json::from_value(v).ok()
}

/// JS `x ?? fallback` on a record field.
fn or_default(rec: &Value, k: &str, fallback: Value) -> Value {
    match get(rec, k) {
        None | Some(Value::Null) => fallback,
        Some(v) => v.clone(),
    }
}

/// JS `x || 0`.
fn or_zero(rec: &Value, k: &str) -> Value {
    let v = get(rec, k);
    if truthy(v) {
        v.cloned().unwrap_or(json!(0))
    } else {
        json!(0)
    }
}

/// `plainApiKey(rec)`.
fn plain_api_key(rec: &Value, data: &PanelData) -> Option<String> {
    if let Some(p) = get(rec, "_plain_key").filter(|v| truthy(Some(v))) {
        return Some(js_string(Some(p)));
    }
    let secret = get(rec, "key_secret");
    if truthy(secret) {
        return match data
            .store
            .secret()
            .maybe_decrypt(secret.and_then(Value::as_str))
        {
            Ok(Some(p)) if !p.is_empty() => Some(p),
            Ok(_) => key_column_plain(rec),
            Err(_) => None,
        };
    }
    key_column_plain(rec)
}

fn key_column_plain(rec: &Value) -> Option<String> {
    let k = get(rec, "key");
    if truthy(k) && !js_string(k).starts_with(HASH_MARKER) {
        Some(js_string(k))
    } else {
        None
    }
}

/// `publicKeyView(rec, { reveal })` (without `inflight`, which is `undefined` = absent).
fn public_key_view(rec: &Value, reveal: bool, data: &PanelData) -> Map<String, Value> {
    let key_col = get(rec, "key");
    let has_inline_plain = truthy(get(rec, "_plain_key"))
        || (truthy(key_col) && !js_string(key_col).starts_with(HASH_MARKER));
    let prefix = get(rec, "key_prefix");
    let suffix = get(rec, "key_suffix");
    let mut plain: Option<String> = None;
    let masked;
    let revealable;
    if reveal || has_inline_plain || !truthy(prefix) || !truthy(suffix) {
        plain = plain_api_key(rec, data);
        masked = match &plain {
            Some(p) => mask_api_key(p),
            None => format!(
                "{}…{}",
                if truthy(prefix) {
                    js_string(prefix)
                } else {
                    KEY_PREFIX.to_owned()
                },
                if truthy(suffix) {
                    js_string(suffix)
                } else {
                    "hidden".to_owned()
                }
            ),
        };
        revealable = plain.is_some();
    } else {
        revealable = truthy(get(rec, "key_secret"));
        masked = if revealable {
            format!(
                "{}…{}",
                slice_start(&js_string(prefix), 8),
                js_string(suffix)
            )
        } else {
            format!("{}…{}", js_string(prefix), js_string(suffix))
        };
    }
    let category = match get(rec, "category").and_then(Value::as_str) {
        Some("api") => "api",
        Some("all") => "all",
        _ => "oauth",
    };
    let policy = ks::key_tier_policy_from_record(Some(rec));
    let mut o = Map::new();
    for field in ["access_mode", "platforms"] {
        o.insert(field.into(), rec[field].clone());
    }
    o.insert("id".into(), or_default(rec, "id", Value::Null));
    o.insert("name".into(), or_default(rec, "name", Value::Null));
    o.insert(
        "key".into(),
        json!(match (&plain, reveal) {
            (Some(p), true) => p.clone(),
            _ => masked,
        }),
    );
    o.insert("revealable".into(), json!(revealable));
    o.insert(
        "key_prefix".into(),
        if truthy(prefix) {
            prefix.cloned().unwrap_or(Value::Null)
        } else {
            json!(slice_start(plain.as_deref().unwrap_or(KEY_PREFIX), 10))
        },
    );
    o.insert("status".into(), or_default(rec, "status", Value::Null));
    o.insert("user_id".into(), or_default(rec, "user_id", Value::Null));
    o.insert("group_id".into(), or_default(rec, "group_id", Value::Null));
    o.insert(
        "max_concurrency".into(),
        or_default(rec, "max_concurrency", Value::Null),
    );
    o.insert(
        "quota_requests".into(),
        or_default(rec, "quota_requests", Value::Null),
    );
    o.insert(
        "quota_used".into(),
        or_default(rec, "quota_requests_used", json!(0)),
    );
    o.insert("quota_usd".into(), or_default(rec, "quota", json!(0)));
    o.insert(
        "quota_usd_used".into(),
        or_default(rec, "quota_used", json!(0)),
    );
    for k in [
        "rate_limit_5h",
        "rate_limit_1d",
        "rate_limit_7d",
        "usage_5h",
        "usage_1d",
        "usage_7d",
    ] {
        o.insert(k.into(), or_default(rec, k, json!(0)));
    }
    o.insert("rpm".into(), or_default(rec, "rpm", Value::Null));
    for k in ["expires_at", "created_at", "updated_at", "last_used_at"] {
        o.insert(k.into(), or_default(rec, k, Value::Null));
    }
    for k in ["requests", "tokens_in", "tokens_out"] {
        o.insert(k.into(), or_zero(rec, k));
    }
    o.insert("category".into(), json!(category));
    o.insert(
        "api_endpoint_id".into(),
        if category == "api" || category == "all" {
            or_default(rec, "api_endpoint_id", Value::Null)
        } else {
            Value::Null
        },
    );
    o.insert("permission_tier".into(), json!(policy.permission_tier));
    o.insert("owner_id".into(), json!(policy.owner_id));
    o.insert("allowed_endpoints".into(), json!(policy.allowed_endpoints));
    o.insert(
        "allowed_gemini_envs".into(),
        json!(policy.allowed_gemini_envs),
    );
    for (k, v) in ks::key_scope_from_record(Some(rec)) {
        o.insert(k, v);
    }
    o.insert(
        "allowed_models".into(),
        json!(ks::parse_key_allowed_models(get(rec, "allowed_models"))),
    );
    o.insert(
        "device_id_trust".into(),
        json!(normalize_device_id_trust_view(get(rec, "device_id_trust"))),
    );
    o.insert(
        "key_mode".into(),
        json!(rec["key_mode"].as_str().unwrap_or("standard")),
    );
    if rec["key_mode"] == "image_only" {
        o.insert("image_billing".into(), rec["image_billing"].clone());
    }
    o
}

fn normalize_device_id_trust_view(v: Option<&Value>) -> &'static str {
    match v.and_then(Value::as_str).map(|s| s.trim()) {
        Some(s) if s.eq_ignore_ascii_case("untrusted") => "untrusted",
        _ => "trusted",
    }
}

fn parse_device_id_trust_input(v: Option<&Value>) -> Result<&'static str, KeyError> {
    match v {
        None | Some(Value::Null) => Ok("trusted"),
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() || t.eq_ignore_ascii_case("trusted") {
                Ok("trusted")
            } else if t.eq_ignore_ascii_case("untrusted") {
                Ok("untrusted")
            } else {
                Err(KeyError::new(
                    "invalid_device_id_trust",
                    "device_id_trust 只能是 trusted 或 untrusted",
                ))
            }
        }
        Some(_) => Err(KeyError::new(
            "invalid_device_id_trust",
            "device_id_trust 只能是 trusted 或 untrusted",
        )),
    }
}

/// `enrichApiKeyViewsWithPools(db, keys, rawById)`.
async fn enrich_with_pools(
    data: &PanelData,
    items: Vec<Map<String, Value>>,
    raw_by_id: &HashMap<String, Value>,
) -> Vec<Map<String, Value>> {
    if items.is_empty() {
        return items;
    }
    let repo = data.store.scheduler_pools();
    let (Ok(pools), Ok(bindings)) = (repo.list().await, repo.list_all_bindings().await) else {
        return items;
    };
    let pool_name: HashMap<String, String> = pools.into_iter().map(|p| (p.id, p.name)).collect();
    let snapshot = data.key_snapshot.as_ref().map(|read| read());
    let roles = resources::owner_roles(data, raw_by_id).await;
    items
        .into_iter()
        .map(|mut item| {
            let id = js_string(item.get("id"));
            let raw = raw_by_id.get(&id);
            let mine: Vec<_> = bindings.iter().filter(|b| b.api_key_id == id).collect();
            let mut allowed: Vec<String> = mine.iter().map(|b| b.pool_id.clone()).collect();
            if let Some(record) = raw {
                let role = record["user_id"]
                    .as_str()
                    .and_then(|id| roles.get(id))
                    .map(String::as_str);
                let mut summary = resources::summary(record, &allowed, role, snapshot.as_ref());
                summary["pools"] = Value::Array(allowed.iter().map(|pool| {
                    json!({"id":pool,"name":pool_name.get(pool),"is_default":record["default_pool_id"] == *pool})
                }).collect());
                item.insert("scope_summary".into(),summary);
                if record["access_mode"].is_string() {
                    let priority = record["default_pool_id"]
                        .as_str()
                        .filter(|p| allowed.iter().any(|id| id == p));
                    item.insert("default_pool_id".into(), json!(priority));
                    item.insert(
                        "default_pool_name".into(),
                        json!(priority.and_then(|id| pool_name.get(id))),
                    );
                    item.insert("allowed_pool_ids".into(), json!(allowed));
                    item.insert("pool_binding_mode".into(), json!("strict_pool"));
                    return item;
                }
            }
            if item
                .get("key_mode")
                .is_some_and(|mode| mode == "image_only")
            {
                let name = item
                    .get("default_pool_id")
                    .and_then(Value::as_str)
                    .and_then(|id| pool_name.get(id));
                item.insert("default_pool_name".into(), json!(name));
                return item;
            }
            let from_binding = mine
                .iter()
                .find(|b| b.is_default)
                .map(|b| b.pool_id.clone());
            let raw_default = raw
                .and_then(|r| get(r, "default_pool_id"))
                .filter(|v| truthy(Some(v)))
                .map(|v| js_string(Some(v)));
            let item_pool = item
                .get("vm_pool_id")
                .filter(|v| truthy(Some(v)))
                .map(|v| js_string(Some(v)));
            let default_pool_id = raw_default
                .or(from_binding)
                .or(item_pool)
                .or_else(|| allowed.first().cloned());
            if let Some(d) = &default_pool_id {
                if !allowed.contains(d) {
                    allowed.insert(0, d.clone());
                }
            }
            let strict = raw.and_then(|r| get(r, "pool_binding_mode"))
                == Some(&json!("strict_pool"))
                || item.get("pool_binding_mode") == Some(&json!("strict_pool"));
            let item_pool_name = item.get("vm_pool_name").cloned().filter(|v| !v.is_null());
            let default_pool_name = match &default_pool_id {
                Some(d) => pool_name
                    .get(d)
                    .map(|n| json!(n))
                    .or(item_pool_name.clone())
                    .unwrap_or(Value::Null),
                None => Value::Null,
            };
            item.insert(
                "pool_binding_mode".into(),
                json!(if strict {
                    "strict_pool"
                } else {
                    "legacy_scope"
                }),
            );
            item.insert("default_pool_id".into(), json!(default_pool_id));
            item.insert("default_pool_name".into(), default_pool_name.clone());
            item.insert("allowed_pool_ids".into(), json!(allowed));
            let vm_pool = match item.get("vm_pool_id") {
                None | Some(Value::Null) => json!(default_pool_id),
                Some(v) => v.clone(),
            };
            item.insert("vm_pool_id".into(), vm_pool);
            let vm_pool_name = match item_pool_name {
                None => default_pool_name,
                Some(v) => v,
            };
            item.insert("vm_pool_name".into(), vm_pool_name);
            item
        })
        .collect()
}

// ------------------------------------------------------------------------------- helpers

fn data_of(state: &PanelState) -> Result<&PanelData, NoData> {
    state.data.as_ref().ok_or(NoData)
}

fn not_found() -> Response {
    json(
        StatusCode::NOT_FOUND,
        &json!({ "ok": false, "error": { "message": "api key not found" } }),
    )
}

/// `{ ok:false, error:{ code, message } }` with the code first (role gates).
fn forbidden(code: &str, message: &str) -> Response {
    json(
        StatusCode::FORBIDDEN,
        &json!({ "ok": false, "error": { "code": code, "message": message } }),
    )
}

/// The gateway validates the policy against the locked pool projection.
pub async fn save_image_policy(
    store: &vm2_store::Store,
    record: &ApiKeyRecord,
    pools: &[String],
    write: ImageWrite,
    validate: impl FnOnce(
        &ApiKeyRecord,
        &[vm2_store::repos::scheduler_pools::SchedulerPool],
    ) -> Result<(), vm2_store::StoreError>,
) -> Result<ApiKeyRecord, KeyError> {
    let binding = ks::image_pool_binding(
        record.pool_binding_mode.as_deref(),
        record.default_pool_id.as_deref(),
        pools,
    )?;
    store
        .api_keys()
        .write_image_policy(record, &binding.allowed_pool_ids, write, validate)
        .await
        .map_err(|err| {
            if !matches!(err, vm2_store::StoreError::Rejected { .. }) {
                return image::unavailable();
            }
            let err = store_err(err);
            match err.code.as_deref() {
                Some("image_key_binding_conflict" | "image_config_conflict") => {
                    err.with_status(409)
                }
                Some("image_owner_forbidden") => err.with_status(403),
                Some(
                    "invalid_image_pool_binding"
                    | "image_price_missing"
                    | "image_usage_not_supported"
                    | "image_model_unroutable"
                    | "image_pool_model_mismatch",
                ) => err.with_status(422),
                _ => err,
            }
        })
}

fn is_master_req(auth: &AuthContext) -> bool {
    auth.is_master_kind()
}

fn is_delegated(auth: &AuthContext) -> bool {
    matches!(auth.kind, crate::auth::AuthKind::Integration)
}

/// `panelOwnsKey(req, rec)`.
fn panel_owns_key(auth: &AuthContext, rec: &Value) -> bool {
    if rec["key_mode"] == "image_only" && !image::admin(auth) {
        return false;
    }
    if is_delegated(auth) {
        return true;
    }
    let owner = normalize_owner_id(get(rec, "user_id"));
    if matches!(auth.kind, crate::auth::AuthKind::Master) {
        return owner.is_none();
    }
    let user = auth
        .user_id
        .as_deref()
        .map(js_trim)
        .filter(|s| !s.is_empty());
    user.is_some() && owner.as_deref() == user
}

async fn load(data: &PanelData, id: &str) -> Result<Option<Value>, Box<Response>> {
    data.store
        .api_keys()
        .get_by_id(id)
        .await
        .map(|r| r.as_ref().map(rec_json))
        .map_err(|_| Box::new(crate::response::internal_error()))
}

/// `denyIfUserMissesKeyAsync`: the owned record, or the 404 response.
async fn owned(data: &PanelData, auth: &AuthContext, id: &str) -> Result<Value, Box<Response>> {
    match load(data, id).await? {
        Some(rec) if panel_owns_key(auth, &rec) => Ok(rec),
        _ => Err(Box::new(not_found())),
    }
}

/// `vmPoolHttpStatus(code)`.
fn vm_pool_http_status(code: Option<&str>) -> StatusCode {
    match code {
        Some("vm_pool_not_found") => StatusCode::NOT_FOUND,
        Some("gemini_inventory_unavailable") => StatusCode::SERVICE_UNAVAILABLE,
        Some(
            "vm_pool_in_use"
            | "vm_in_other_pool"
            | "vm_pool_name_taken"
            | "scheduler_pool_name_taken"
            | "scheduler_pool_slug_taken"
            | "scheduler_pool_in_use"
            | "key_config_conflict"
            | "key_exists",
        ) => StatusCode::CONFLICT,
        _ => StatusCode::BAD_REQUEST,
    }
}

fn key_failure(e: KeyError, default_code: Option<&str>) -> Response {
    let status = match e.status {
        Some(s) => StatusCode::from_u16(s).unwrap_or(StatusCode::BAD_REQUEST),
        None => vm_pool_http_status(e.code.as_deref()),
    };
    let mut err = Map::new();
    err.insert("message".into(), json!(e.message));
    match (e.code, default_code) {
        (Some(c), _) => {
            err.insert("code".into(), json!(c));
        }
        (None, Some(d)) => {
            err.insert("code".into(), json!(d));
        }
        // `{ code: e.code }` with `undefined` is dropped by JSON.stringify.
        (None, None) => {}
    }
    json(status, &json!({ "ok": false, "error": Value::Object(err) }))
}

fn store_err(e: vm2_store::StoreError) -> KeyError {
    if e.is_unique_violation() {
        return KeyError::new("key_exists", "密钥已存在").with_status(409);
    }
    match e {
        vm2_store::StoreError::Rejected {
            code: code @ ("image_billing_inflight" | "image_key_binding_conflict"),
            message,
        } => KeyError::new(code, message).with_status(409),
        vm2_store::StoreError::Rejected { code, message } => KeyError::new(code, message),
        other => {
            let code = other.sqlstate().map(str::to_owned);
            KeyError {
                code,
                message: other.to_string(),
                status: None,
            }
        }
    }
}

/// `isMixedOrApiCategory(value)` / `isApiCategory(value)`.
fn category_text(v: Option<&Value>) -> String {
    if truthy(v) {
        js_trim(&js_string(v)).to_lowercase()
    } else {
        String::new()
    }
}

/// `validateKeyEndpoint(value, allowsEndpoint, previous)` (panel-routes.mjs:1725-1738).
async fn validate_key_endpoint(
    data: &PanelData,
    value: Option<&Value>,
    allows_endpoint: bool,
    previous: Option<&str>,
) -> Result<Option<String>, KeyError> {
    if is_nullish(value) {
        return Ok(None);
    }
    let id = match value {
        Some(Value::String(s)) => js_trim(s).to_owned(),
        _ => String::new(),
    };
    if id.is_empty() || !allows_endpoint {
        return Err(KeyError::new(
            "invalid_api_endpoint_id",
            "请选择有效的 API 渠道",
        ));
    }
    if previous != Some(id.as_str()) {
        let ep = data
            .store
            .api_endpoints()
            .get_hydrated(&id)
            .await
            .map_err(store_err)?;
        if ep.is_none_or(|e| e.disabled) {
            return Err(KeyError::new(
                "api_endpoint_unavailable",
                "所选 API 渠道不存在或已停用",
            ));
        }
    }
    Ok(Some(id))
}

async fn api_endpoints_raw(data: &PanelData) -> Result<Vec<Value>, KeyError> {
    let rows = data
        .store
        .api_endpoints()
        .list_hydrated()
        .await
        .map_err(store_err)?;
    Ok(rows
        .into_iter()
        .filter_map(|ep| serde_json::to_value(ep).ok())
        .collect())
}

/// `clampInt(n, min, max, fallback)`.
fn clamp_int(v: Option<&Value>, min: f64, max: f64, fallback: Value) -> Value {
    let n = to_number(v);
    if !n.is_finite() {
        return fallback;
    }
    num(n.floor().clamp(min, max))
}

/// A JS number as JSON.
fn num(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9.0e15 {
        json!(n as i64)
    } else {
        json!(n)
    }
}

/// `Math.max(0, Number(v) || 0)`.
fn non_neg(v: Option<&Value>) -> Value {
    let n = to_number(v);
    let n = if n.is_nan() || n == 0.0 { 0.0 } else { n };
    num(n.max(0.0))
}

/// `new Date(v).toISOString()` for a body value; `Err` = `RangeError: Invalid time value`.
fn to_iso(v: &Value) -> Result<String, KeyError> {
    let invalid = || KeyError::plain("Invalid time value");
    let ms = match v {
        Value::Number(n) => n
            .as_f64()
            .filter(|f| f.is_finite())
            .map(|f| f.trunc() as i64),
        Value::String(s) => vm2_store::jscompat_local::parse_date_ms(s.trim()),
        Value::Bool(b) => Some(i64::from(*b)),
        Value::Null => Some(0),
        _ => None,
    }
    .ok_or_else(invalid)?;
    vm2_store::jscompat_local::try_iso_from_ms(ms).ok_or_else(invalid)
}

fn json_text(v: &[String]) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "[]".into())
}

/// `normalizePanelApiKeyInput(body, req)`.
fn normalize_panel_api_key_input(body: &Value, auth: &AuthContext, admin: bool) -> Value {
    let mut n = body.as_object().cloned().unwrap_or_default();
    let user_id = if is_master_req(auth) {
        Value::Null
    } else {
        json!(normalize_owner_id(
            auth.user_id.as_ref().map(|s| json!(s)).as_ref()
        ))
    };
    n.insert("user_id".into(), user_id);
    if !admin {
        for k in [
            "group_id",
            "vm_pool_id",
            "api_endpoint_id",
            "permission_tier",
            "owner_id",
            "allowed_endpoints",
            "allowed_gemini_envs",
        ] {
            n.remove(k);
        }
    }
    let has_req = has_own(body, "quota_requests");
    let has_legacy = has_own(body, "quota");
    let has_usd = has_own(body, "quota_usd");
    n.remove("quota");
    n.remove("quota_usd");
    if has_req || has_legacy {
        let v = if has_req {
            get(body, "quota_requests")
        } else {
            get(body, "quota")
        };
        n.insert("quota_requests".into(), v.cloned().unwrap_or(Value::Null));
    }
    if has_usd {
        n.insert(
            "quota".into(),
            get(body, "quota_usd").cloned().unwrap_or(Value::Null),
        );
    }
    Value::Object(n)
}

/// Slots a key may be scoped to (`keyScopeVms(req)` / `filterVmsForPanel`).
fn key_scope_vms(vms: &[Value], role: &str, user_id: Option<&str>) -> Vec<Value> {
    if role == "admin" || role == "super" {
        return vms.to_vec();
    }
    let Some(owner) = user_id.map(js_trim).filter(|s| !s.is_empty()) else {
        return Vec::new();
    };
    vms.iter()
        .filter(|vm| normalize_owner_id(get(vm, "owner_user_id")).as_deref() == Some(owner))
        .cloned()
        .collect()
}

async fn pool_exists_maps(data: &PanelData) -> Result<(Vec<String>, Vec<String>), KeyError> {
    let sched: Vec<String> = data
        .store
        .scheduler_pools()
        .list()
        .await
        .map_err(store_err)?
        .into_iter()
        .map(|p| p.id)
        .collect();
    let legacy: Vec<String> = data
        .store
        .vm_pools()
        .list()
        .await
        .map_err(store_err)?
        .into_iter()
        .map(|p| p.id)
        .collect();
    Ok((sched, legacy))
}

// ------------------------------------------------------------------------------- ETag / SWR

/// `stableStringify(value)` (cache-client.mjs:44).
pub fn stable_stringify(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(stable_stringify)
                .collect::<Vec<_>>()
                .join(",")
        ),
        Value::Object(o) => {
            let mut keys: Vec<&String> = o.keys().collect();
            keys.sort_by(|a, b| super::jsval::utf16_cmp(a, b));
            let parts: Vec<String> = keys
                .into_iter()
                .map(|k| {
                    format!(
                        "{}:{}",
                        vm2_store::jscompat_local::json_stringify(&json!(k)),
                        stable_stringify(&o[k])
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        other => vm2_store::jscompat_local::json_stringify(other),
    }
}

/// `computeEtag(value)`.
pub fn compute_etag(v: &Value) -> String {
    let digest = Sha256::digest(stable_stringify(v).as_bytes());
    format!("\"{}\"", &hex::encode(digest)[..32])
}

/// `matchesEtag(ifNoneMatch, etag)`.
fn matches_etag(inm: &str, etag: &str) -> bool {
    let raw = inm.trim();
    if raw == "*" {
        return true;
    }
    let norm = |s: &str| {
        let t = s.trim();
        t.strip_prefix("W/")
            .or_else(|| t.strip_prefix("w/"))
            .unwrap_or(t)
            .to_owned()
    };
    let target = norm(etag);
    raw.split(',').any(|c| norm(c) == target)
}

fn send_cached(meta: &RequestMeta, value: &Value, etag: &str, status: &str) -> Response {
    let inm = meta.headers.get("if-none-match").unwrap_or("");
    let mut res = if !inm.is_empty() && matches_etag(inm, etag) {
        let mut r = Response::new(Body::empty());
        *r.status_mut() = StatusCode::NOT_MODIFIED;
        r
    } else {
        json(StatusCode::OK, value)
    };
    let h = res.headers_mut();
    if let Ok(v) = HeaderValue::from_str(etag) {
        h.insert(header::ETAG, v);
    }
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-cache"),
    );
    if let Ok(v) = HeaderValue::from_str(status) {
        h.insert("x-snapshot-cache", v);
    }
    res
}

// ------------------------------------------------------------------------------- handlers

/// `GET /api/panel/api-endpoints` (panel-routes.mjs:4196) as Node answers it with no endpoint
/// (FIX1, P9b-01): API direct is gone (plan §6.1), so the endpoint store is always empty, but the
/// console's pool member tab, key page and Anthropic page read this list on load and a 404 popped
/// a "panel route not found" toast. `presets` is Node's constant `API_ENDPOINT_PRESETS`
/// (pool/api-presets.mjs:5); the `owner_user_id` filter of an empty list is empty. Every other
/// `/api/panel/api-endpoints*` route stays unregistered (404).
async fn list_api_endpoints() -> Response {
    json(
        StatusCode::OK,
        &json!({
            "ok": true,
            "items": [],
            "presets": [
                { "kind": "claude", "label": "Claude 官方", "base_url": "https://api.anthropic.com", "protocol": "anthropic" },
                { "kind": "openai", "label": "OpenAI 官方", "base_url": "https://api.openai.com", "protocol": "openai" },
                { "kind": "gemini", "label": "Gemini 官方", "base_url": "https://generativelanguage.googleapis.com", "protocol": "gemini" },
                { "kind": "custom", "label": "自定义", "base_url": "", "protocol": "anthropic" },
            ],
        }),
    )
}

/// `GET /api/panel/api-keys`.
async fn list_keys(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let data = match data_of(&state) {
        Ok(d) => d,
        Err(e) => return e.into_response(),
    };
    let (afo_user_id, afo_key_role) = afo_list_filters(&auth, &meta);
    let loader_state = state.clone();
    list_keys_with_loader(data, &auth, &meta, move |data, auth, filter_owner| {
        let state = loader_state.clone();
        let afo_user_id = afo_user_id.clone();
        let afo_key_role = afo_key_role.clone();
        async move {
            build_key_list(
                &state,
                &data,
                &auth,
                filter_owner.as_deref(),
                afo_user_id.as_deref(),
                afo_key_role.as_deref(),
            )
            .await
        }
    })
    .await
}

/// Admin-only `?afo_user_id=` / `?afo_key_role=` list filters (part of the SWR cache key).
fn afo_list_filters(auth: &AuthContext, meta: &RequestMeta) -> (Option<String>, Option<String>) {
    if auth.identity().role.as_str() != "admin" {
        return (None, None);
    }
    let user_id = search_param(&meta.search, "afo_user_id")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let key_role = search_param(&meta.search, "afo_key_role")
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    (user_id, key_role)
}

async fn list_keys_with_loader<F, Fut>(
    data: &PanelData,
    auth: &AuthContext,
    meta: &RequestMeta,
    loader_fn: F,
) -> Response
where
    F: Fn(PanelData, AuthContext, Option<String>) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<Value, NoData>> + Send + 'static,
{
    let ident = auth.identity();
    let admin = ident.role.as_str() == "admin";
    let filter_owner = if admin {
        normalize_owner_id(
            search_param(&meta.search, "owner_id")
                .map(Value::String)
                .as_ref(),
        )
    } else {
        None
    };
    let (filter_afo_user_id, filter_afo_key_role) = afo_list_filters(auth, meta);
    let bypass = search_param(&meta.search, "refresh").as_deref() == Some("1");
    let cache_params = json!({
        "delegated": is_delegated(auth),
        "apiKeyKind": if auth.has_api_key_kind() { json!("master") } else { Value::Null },
        "role": ident.role.as_str(),
        "panelUserId": normalize_owner_id(auth.user_id.as_ref().map(|s| json!(s)).as_ref()),
        "filterOwner": filter_owner,
        "filterAfoUserId": filter_afo_user_id,
        "filterAfoKeyRole": filter_afo_key_role,
    });
    let data_owned = data.clone();
    let auth_owned = auth.clone();
    let filter_owned = filter_owner.clone();
    let loader_fn = std::sync::Arc::new(loader_fn);
    let loader: crate::swr::Loader = std::sync::Arc::new(move || {
        let data = data_owned.clone();
        let auth = auth_owned.clone();
        let filter_owner = filter_owned.clone();
        let loader_fn = loader_fn.clone();
        Box::pin(async move {
            loader_fn(data, auth, filter_owner)
                .await
                .map_err(|_| "panel data unavailable".to_owned())
        })
    });
    match data
        .key_list_cache
        .swr("panel", &cache_params, loader, 5_000, 15_000, bypass)
        .await
    {
        Ok(entry) => send_cached(meta, &entry.value, &entry.etag, entry.cache_status),
        Err(_) => NoData.into_response(),
    }
}

async fn is_afo_mode_enabled(state: &PanelState) -> bool {
    if let Some(env_mode) = state.config.env.get("VM2API_BACKEND_MODE") {
        let m = env_mode.trim().to_ascii_lowercase();
        if m == "afo" {
            return true;
        }
        if m == "standalone" {
            return false;
        }
    }
    state
        .settings
        .get("afo_backend_mode")
        .await
        .ok()
        .flatten()
        .and_then(|v| {
            v.get("mode")
                .and_then(Value::as_str)
                .map(|s| s.eq_ignore_ascii_case("afo"))
        })
        .unwrap_or(false)
}

/// Live AFO supplier tags, read with the same parser the gateway uses for buyer routing.
/// `None` outside AFO mode; a failed read is an error so a pin is never accepted unchecked.
async fn afo_supplier_tags(
    state: &PanelState,
    afo_enabled: bool,
) -> Result<Option<AfoRuntimeSnapshot>, KeyError> {
    if !afo_enabled {
        return Ok(None);
    }
    let tags = state
        .settings
        .get(gateway_store::AFO_SUPPLIER_TAGS_SETTING_KEY)
        .await
        .map_err(|e| {
            KeyError::new("afo_supplier_tags_read_failed", e.to_string()).with_status(500)
        })?;
    Ok(Some(AfoRuntimeSnapshot::from_settings_values(
        None,
        None,
        tags.as_ref(),
        Some("afo"),
        None,
    )))
}

/// Policy handed to the ownership check. An AFO buyer key has a synthetic `afo-buyer:` owner that
/// never owns an environment, yet the gateway already routes it over every AFO-tagged environment
/// and intersects that set with `allowed_gemini_envs`. Pinning tagged environments therefore only
/// narrows the key, so they skip the owner comparison; every other pin is still checked.
fn ownership_policy(
    mut policy: ks::TierPolicy,
    afo_meta: Option<&Value>,
    tags: Option<&AfoRuntimeSnapshot>,
) -> ks::TierPolicy {
    let is_buyer = afo_meta
        .and_then(|m| get(m, "role"))
        .and_then(Value::as_str)
        == Some("buyer");
    if let Some(tags) = tags.filter(|_| is_buyer) {
        policy
            .allowed_gemini_envs
            .retain(|env| !tags.is_afo_tagged_gemini(env));
    }
    policy
}

fn invalidate_afo_cache(data: &PanelData) {
    data.store
        .cache()
        .invalidate(vm2_store::cache::Invalidation::prefixes(["afo:"]));
}

async fn build_key_list(
    state: &PanelState,
    data: &PanelData,
    auth: &AuthContext,
    filter_owner: Option<&str>,
    filter_afo_user_id: Option<&str>,
    filter_afo_key_role: Option<&str>,
) -> Result<Value, NoData> {
    // `liveInflightByKey` is collected before the key rows are read (panel-routes.mjs:3655).
    let live_inflight = data.key_inflight.live_inflight_by_key();
    let afo_meta_map = state
        .afo_key_meta
        .get_all_map(false)
        .await
        .map_err(|_| NoData)?;
    let rows = data
        .store
        .api_keys()
        .panel_keys(None)
        .await
        .map_err(|_| NoData)?;
    let mut legacy_names: Option<HashMap<String, String>> = None;
    let mut raw_by_id = HashMap::new();
    let mut mine = Vec::new();
    for (r, pools) in &rows {
        let rec = rec_json(r);
        if !panel_owns_key(auth, &rec) {
            continue;
        }
        let mut view = public_key_view(&rec, false, data);
        let afo_meta = afo_meta_map.get(&r.id);
        if r.key_mode == "image_only" {
            image::add_policy(&mut view, r, pools);
        }
        if let Some(f) = filter_owner {
            if normalize_owner_id(view.get("owner_id")).as_deref() != Some(f) {
                continue;
            }
        }
        if let Some(want_uid) = filter_afo_user_id {
            let got = afo_meta
                .and_then(|m| m.get("afo_user_id"))
                .and_then(Value::as_str);
            if got != Some(want_uid) {
                continue;
            }
        }
        if let Some(want_role) = filter_afo_key_role {
            let got = afo_meta.and_then(|m| m.get("role")).and_then(Value::as_str);
            if got != Some(want_role) {
                continue;
            }
        }
        // `Math.max(apiKeyStore.inflight?.get?.(rec.id) || 0, liveInflightByKey.get(rec.id) || 0)`.
        let inflight = data
            .key_inflight
            .process_inflight(&r.id)
            .max(live_inflight.get(&r.id).copied().unwrap_or(0));
        view.insert("inflight".into(), json!(inflight));
        if let Some(pool) = view.get("vm_pool_id").filter(|v| truthy(Some(v))).cloned() {
            if legacy_names.is_none() {
                let mut m = HashMap::new();
                if let Ok(pools) = data.store.vm_pools().list().await {
                    for p in pools {
                        m.insert(p.id, p.name);
                    }
                }
                legacy_names = Some(m);
            }
            let name = legacy_names
                .as_ref()
                .and_then(|m| m.get(&js_string(Some(&pool))))
                .map(|n| json!(n))
                .unwrap_or(Value::Null);
            view.insert("vm_pool_name".into(), name);
        }
        raw_by_id.insert(r.id.clone(), rec);
        mine.push(view);
    }
    let keys: Vec<Map<String, Value>> = enrich_with_pools(data, mine, &raw_by_id)
        .await
        .into_iter()
        .map(|k| {
            let id = k.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
            match crate::afo_key_meta::attach_afo_key_meta(Value::Object(k), afo_meta_map.get(&id))
            {
                Value::Object(m) => m,
                _ => Map::new(),
            }
        })
        .collect();
    let active = keys
        .iter()
        .filter(|k| k.get("status") == Some(&json!("active")))
        .count();
    Ok(json!({
        "ok": true,
        "total": keys.len(),
        "default_key_concurrency": data.effective_default_key_concurrency(),
        "active": active,
        "keys": keys.into_iter().map(Value::Object).collect::<Vec<_>>(),
    }))
}

/// `GET /api/panel/api-keys/:id/stats`.
async fn key_stats(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Path(id): Path<String>,
) -> Response {
    let data = match data_of(&state) {
        Ok(d) => d,
        Err(e) => return e.into_response(),
    };
    let rec = match owned(data, &auth, &id).await {
        Ok(r) => r,
        Err(r) => return *r,
    };
    // `requestLog?.keyUsageStats?.({ apiKeyId: id, days: 30 }) || null` (panel-routes.mjs:3730);
    // a throw leaves the route (500 `internal error`, server.mjs:3205).
    let usage = match data.key_usage.key_usage_stats(&id, 30).await {
        Ok(v) if truthy(Some(&v)) => v,
        Ok(_) => Value::Null,
        Err(e) => {
            tracing::warn!(error = %e, key = %id, "[panel] keyUsageStats failed");
            return crate::response::internal_error();
        }
    };
    let view = public_key_view(&rec, false, data);
    let raw = HashMap::from([(id.clone(), rec)]);
    let item = enrich_with_pools(data, vec![view], &raw)
        .await
        .into_iter()
        .next()
        .map(Value::Object)
        .unwrap_or(Value::Null);
    json(
        StatusCode::OK,
        &json!({ "ok": true, "item": item, "usage_stats": usage }),
    )
}

/// `POST /api/panel/api-keys/:id/reveal`.
async fn reveal_key(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Path(id): Path<String>,
) -> Response {
    let data = match data_of(&state) {
        Ok(d) => d,
        Err(e) => return e.into_response(),
    };
    let rec = match owned(data, &auth, &id).await {
        Ok(r) => r,
        Err(r) => return *r,
    };
    match plain_api_key(&rec, data) {
        None => json(
            StatusCode::CONFLICT,
            &json!({ "ok": false, "error": { "message": "该密钥只留了哈希，无法还原明文；请换新", "code": "key_not_recoverable" } }),
        ),
        Some(key) => json(
            StatusCode::OK,
            &json!({ "ok": true, "id": rec["id"], "name": rec["name"], "key": key }),
        ),
    }
}

/// `POST /api/panel/api-keys/:id/rotate`.
async fn rotate_key(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Path(id): Path<String>,
) -> Response {
    let data = match data_of(&state) {
        Ok(d) => d,
        Err(e) => return e.into_response(),
    };
    let rec = match owned(data, &auth, &id).await {
        Ok(r) => r,
        Err(r) => return *r,
    };
    let repo = data.store.api_keys();
    let key = generate_api_key();
    let key_hash = hash_key(&hash_secret(&state.config.env), &key);
    let fail = |e: KeyError| key_failure(e, Some("rotate_failed"));
    match repo.get_by_hash(&key_hash).await {
        Ok(Some(_)) => return fail(KeyError::new("key_exists", "key already exists")),
        Ok(None) => {}
        Err(e) => return fail(store_err(e)),
    }
    let mut next = rec.clone();
    let o = next.as_object_mut().expect("record object");
    o.insert("key".into(), json!(format!("{HASH_MARKER}{key_hash}")));
    o.insert("key_hash".into(), json!(key_hash));
    o.insert("key_prefix".into(), json!(slice_start(&key, 10)));
    o.insert("key_suffix".into(), json!(slice_end(&key, 4)));
    o.insert(
        "key_secret".into(),
        json!(data.store.secret().maybe_encrypt(Some(&key))),
    );
    o.insert("updated_at".into(), json!(data.store.now_iso()));
    let Some(rec_t) = rec_from_json(&next) else {
        return crate::response::internal_error();
    };
    let stored = match repo.update_key_material(&rec_t).await {
        Ok(Some(s)) => s,
        Ok(None) => return not_found(),
        Err(e) => return fail(store_err(e)),
    };
    let mut out = rec_json(&stored);
    if let Some(o) = out.as_object_mut() {
        o.insert("key".into(), json!(key));
        o.insert("_plain_key".into(), json!(key));
    }
    json(
        StatusCode::OK,
        &json!({ "ok": true, "item": Value::Object(public_key_view(&out, true, data)) }),
    )
}

/// `POST /api/panel/api-keys/:id/reset-quota`.
async fn reset_quota(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Path(id): Path<String>,
) -> Response {
    let data = match data_of(&state) {
        Ok(d) => d,
        Err(e) => return e.into_response(),
    };
    if let Err(r) = owned(data, &auth, &id).await {
        return *r;
    }
    // P1-G: Targeted column update (zeroes quota + restores quota_exhausted -> active + updated_at)
    // without rewriting unrelated metadata columns or taking a pool advisory lock!
    let now_iso = data.store.now_iso();
    match data
        .store
        .api_keys()
        .reset_quota_columns(&id, &now_iso)
        .await
        .map_err(store_err)
    {
        Ok(Some(updated)) => {
            data.key_list_cache.clear();
            let v = rec_json(&updated);
            json(
                StatusCode::OK,
                &json!({ "ok": true, "item": Value::Object(public_key_view(&v, false, data)) }),
            )
        }
        Ok(None) => not_found(),
        Err(e) => key_failure(e, None),
    }
}

/// `DELETE /api/panel/api-keys/:id`.
async fn delete_key(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Path(id): Path<String>,
) -> Response {
    let data = match data_of(&state) {
        Ok(d) => d,
        Err(e) => return e.into_response(),
    };
    if let Err(r) = owned(data, &auth, &id).await {
        return *r;
    }
    // Atomically delete api_keys row + archive afo_key_meta -> afo_key_meta_archive in one PG tx,
    // immediately publish canonical `apikey:` / `apikey:auth:` / bindings invalidations BEFORE the
    // fallible runtime refresh barrier (`P1-12`), and clear key list cache even on refresh error.
    match state
        .afo_key_meta
        .delete_key_and_archive_pg(&data.store, &id)
        .await
    {
        Ok(true) => {}
        Ok(false) => return not_found(),
        Err(e @ vm2_store::StoreError::Rejected { .. }) => return key_failure(store_err(e), None),
        Err(e) => {
            data.key_list_cache.clear();
            tracing::error!(key_id = %id, error = %e, "atomic api_key delete + afo archive failed");
            return crate::response::internal_error();
        }
    }
    data.key_list_cache.clear();
    invalidate_afo_cache(data);
    // `try { deleteBindingsForKey } catch {}`
    if let Ok(c) = data
        .store
        .scheduler_pools()
        .delete_bindings_for_key(&id)
        .await
    {
        c.publish(data.store.cache().as_ref());
    }
    json(StatusCode::OK, &json!({ "ok": true, "deleted": id }))
}

// ------------------------------------------------------------------------------- create

/// `ApiKeyStore._buildCreateRecord(input)` + `createAsync`.
fn build_record(
    state: &PanelState,
    data: &PanelData,
    input: &Value,
) -> Result<(ApiKeyRecord, String), KeyError> {
    let name_in = get(input, "name");
    let name_raw = if truthy(name_in) {
        js_string(name_in)
    } else {
        "default".into()
    };
    let name = {
        let t = slice_start(js_trim(&name_raw), 100);
        if t.is_empty() {
            "default".to_owned()
        } else {
            t
        }
    };
    let key = match get(input, "key").filter(|v| truthy(Some(v))) {
        Some(k) => js_trim(&js_string(Some(k))).to_owned(),
        None => generate_api_key(),
    };
    if js_len(&key) < 16 {
        return Err(KeyError::new("key_too_short", "key too short"));
    }
    if !key
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(KeyError::new("key_invalid", "key has invalid characters"));
    }
    let key_hash = hash_key(&hash_secret(&state.config.env), &key);
    let tier = ks::normalize_multi_tier_key_config(input, false, None)?;
    let category = tier.category.clone();
    let mut scope_in = Map::new();
    scope_in.insert(
        "group_type".into(),
        get(input, "group_type").cloned().unwrap_or(Value::Null),
    );
    if let Some(v) = get(input, "allowed_vms") {
        scope_in.insert("allowed_vms".into(), v.clone());
    }
    scope_in.insert("category".into(), json!(category));
    scope_in.insert("permission_tier".into(), json!(tier.permission_tier));
    scope_in.insert("owner_id".into(), json!(tier.owner_id));
    if has_own(input, "vm_pool_id") {
        scope_in.insert(
            "vm_pool_id".into(),
            get(input, "vm_pool_id").cloned().unwrap_or(Value::Null),
        );
    }
    let scope = ks::normalize_key_scope(&Value::Object(scope_in), false, None, category == "api")?
        .unwrap_or(Scope {
            group_type: "all".into(),
            allowed_vms: Vec::new(),
            vm_pool_id: None,
        });
    let allowed_models = ks::normalize_key_allowed_models(get(input, "allowed_models"))?;
    let device_id_trust = parse_device_id_trust_input(get(input, "device_id_trust"))?;
    let expires_at = match get(input, "expires_at").filter(|v| truthy(Some(v))) {
        Some(v) => Some(to_iso(v)?),
        None => None,
    };
    let now = data.store.now_iso();
    let default_conc = get(input, "default_concurrency")
        .cloned()
        .unwrap_or(json!(20));
    let rec = json!({
        "id": format!("key_{}", hex::encode(crate::jscompat_local::random_bytes::<6>())),
        "name": name,
        "key": format!("{HASH_MARKER}{key_hash}"),
        "key_hash": key_hash,
        "key_prefix": slice_start(&key, 10),
        "key_suffix": slice_end(&key, 4),
        "key_secret": data.store.secret().maybe_encrypt(Some(&key)),
        "status": "active",
        "max_concurrency": clamp_int(get(input, "max_concurrency"), 0.0, 128.0, default_conc),
        "quota_requests": clamp_int(get(input, "quota_requests"), 0.0, 1e9, json!(0)),
        "quota_requests_used": 0,
        "quota": non_neg(get(input, "quota")),
        "quota_used": 0,
        "rate_limit_5h": non_neg(get(input, "rate_limit_5h")),
        "rate_limit_1d": non_neg(get(input, "rate_limit_1d")),
        "rate_limit_7d": non_neg(get(input, "rate_limit_7d")),
        "user_id": or_default(input, "user_id", Value::Null),
        "group_id": or_default(input, "group_id", json!(1)),
        "rpm": clamp_int(get(input, "rpm"), 0.0, 1e6, json!(0)),
        "expires_at": expires_at,
        "created_at": now,
        "updated_at": now,
        "last_used_at": null,
        "requests": 0,
        "tokens_in": 0,
        "tokens_out": 0,
        "category": category,
        "permission_tier": tier.permission_tier,
        "owner_id": tier.owner_id,
        "allowed_endpoints": json_text(&tier.allowed_endpoints),
        "allowed_gemini_envs": json_text(&tier.allowed_gemini_envs),
        "group_type": scope.group_type,
        "allowed_vms": json_text(&scope.allowed_vms),
        "vm_pool_id": scope.vm_pool_id,
        "api_endpoint_id": if category == "api" || category == "all" { or_default(input, "api_endpoint_id", Value::Null) } else { Value::Null },
        "allowed_models": json_text(&allowed_models),
        "device_id_trust": device_id_trust,
        "key_mode": "standard",
        "pool_binding_mode": "legacy_scope",
    });
    Ok((coerce_record(&rec)?, key))
}

async fn create_record(
    state: &PanelState,
    data: &PanelData,
    input: &Value,
    binding: Option<&PoolBinding>,
) -> Result<(ApiKeyRecord, String), KeyError> {
    let (mut rec_t, key) = build_record(state, data, input)?;
    let key_hash = rec_t
        .key_hash
        .as_deref()
        .ok_or_else(|| KeyError::plain("missing key hash"))?;
    let repo = data.store.api_keys();
    let (by_hash, by_key) = tokio::join!(repo.get_by_hash(key_hash), repo.get_by_key(&key));
    if by_hash.map_err(store_err)?.is_some() || by_key.map_err(store_err)?.is_some() {
        return Err(KeyError::new("key_exists", "key already exists"));
    }
    resources::apply(&mut rec_t, input, binding)?;
    Ok((rec_t, key))
}

/// Build the typed row; values PostgreSQL would reject surface with node-pg's message.
fn coerce_record(v: &Value) -> Result<ApiKeyRecord, KeyError> {
    let int_text = |k: &str| -> Result<(), KeyError> {
        match get(v, k) {
            None | Some(Value::Null) | Some(Value::Number(_)) => Ok(()),
            Some(other) => {
                let s = js_string(Some(other));
                if s.trim().parse::<i64>().is_ok() {
                    Ok(())
                } else {
                    Err(KeyError {
                        code: Some("22P02".into()),
                        message: format!("invalid input syntax for type bigint: \"{s}\""),
                        status: None,
                    })
                }
            }
        }
    };
    int_text("group_id")?;
    let mut fixed = v.clone();
    if let Some(o) = fixed.as_object_mut() {
        if let Some(Value::String(s)) = o.get("group_id").cloned() {
            if let Ok(n) = s.trim().parse::<i64>() {
                o.insert("group_id".into(), json!(n));
            }
        }
        for k in ["max_concurrency", "rpm"] {
            if let Some(Value::Number(n)) = o.get(k).cloned() {
                if let Some(f) = n.as_f64() {
                    o.insert(k.into(), json!(f as i64));
                }
            }
        }
    }
    rec_from_json(&fixed).ok_or_else(|| KeyError::plain("invalid api key record"))
}

/// `POST /api/panel/api-keys`.
async fn create_key(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let data = match data_of(&state) {
        Ok(d) => d,
        Err(e) => return e.into_response(),
    };
    let body = match image::read_body(body).await {
        Ok(body) => body,
        Err(e) => return key_failure(e, None),
    };
    if body["key_mode"] == "image_only" {
        return image::save(&state, data, &auth, body, None)
            .await
            .unwrap_or_else(|e| key_failure(e, None));
    }
    if let Err(e) = image::standard(&body) {
        return key_failure(e, None);
    }
    let ident = auth.identity();
    let admin = ident.role.as_str() == "admin";
    let gt = get(&body, "group_type");
    if !admin && ks::normalize_group_type(gt, Some("all")).as_deref() == Some("gemini") {
        return forbidden("gemini_key_forbidden", "只有管理员可以生成 Gemini 密钥");
    }
    let non_empty = |k: &str| {
        let v = get(&body, k);
        !is_nullish(v) && !js_trim(&js_string(v)).is_empty()
    };
    let has_admin_pool = non_empty("vm_pool_id")
        || non_empty("default_pool_id")
        || get(&body, "allowed_pool_ids")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
        || get(&body, "pool_binding_mode") == Some(&json!("strict_pool"));
    if !admin && has_admin_pool {
        return forbidden("key_pool_forbidden", "只有管理员可以设置账号池");
    }
    let cat = category_text(get(&body, "category"));
    if !admin && (cat == "api" || cat == "all") {
        return forbidden("key_category_forbidden", "只有管理员可以创建 API 直连密钥");
    }
    let input = normalize_panel_api_key_input(&body, &auth, admin);
    if is_nullish(get(&input, "user_id")) && !is_master_req(&auth) {
        return forbidden("key_owner_required", "API key owner is required");
    }
    match create_inner(&state, data, &auth, admin, &body, &input).await {
        Ok(r) => r,
        Err(e) => key_failure(e, Some("create_failed")),
    }
}

fn check_afo_scope(
    body: &Value,
    current: &Value,
    existing_meta: bool,
    metadata_edit: bool,
) -> Result<(), KeyError> {
    let resource_scope = current["access_mode"].is_string()
        || has_own(body, "access_mode")
        || has_own(body, "platforms");
    if resource_scope && (existing_meta || metadata_edit || !body["afo_meta"].is_null()) {
        return Err(
            KeyError::new("afo_scope_conflict", "AFO 密钥保留原授权，不能切换资源范围")
                .with_status(409),
        );
    }
    Ok(())
}

async fn create_inner(
    state: &PanelState,
    data: &PanelData,
    auth: &AuthContext,
    admin: bool,
    body: &Value,
    input: &Value,
) -> Result<Response, KeyError> {
    let afo_enabled = is_afo_mode_enabled(state).await;
    let default_afo_uid =
        normalize_owner_id(get(body, "owner_id").or_else(|| get(input, "user_id")));
    let parsed_afo_meta =
        crate::afo_key_meta::parse_afo_key_meta_input(body, None, default_afo_uid.as_deref())
            .map_err(|e| KeyError::new(e.code, e.message).with_status(e.status))?;
    check_afo_scope(body, &Value::Null, false, parsed_afo_meta.present)?;
    if parsed_afo_meta.present && !afo_enabled {
        return Err(KeyError::new(
            "afo_mode_required",
            "afo_key_role requires backend_mode=afo",
        )
        .with_status(403));
    }
    let mut body_owned = body.clone();
    let mut input_owned = input.clone();
    if let Some(meta) = parsed_afo_meta.meta.as_ref() {
        let role = meta.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "buyer" {
            let has_pool = get(body, "vm_pool_id")
                .is_some_and(|v| !is_nullish(Some(v)) && v.as_str() != Some(""))
                || get(body, "default_pool_id")
                    .is_some_and(|v| !is_nullish(Some(v)) && v.as_str() != Some(""))
                || get(body, "allowed_pool_ids")
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty());
            if has_pool {
                return Err(KeyError::new(
                    "scope_owner_mismatch",
                    "AFO 买家密钥不能绑定平台调度池或 VM 池",
                )
                .with_status(403));
            }
            let Some(buyer_uid) = meta
                .get("afo_user_id")
                .and_then(Value::as_str)
                .and_then(crate::afo_key_meta::afo_buyer_owner_id)
            else {
                return Err(KeyError::new(
                    "key_owner_required",
                    "buyer key requires a non-empty afo_user_id",
                )
                .with_status(400));
            };
            if let Some(m) = body_owned.as_object_mut() {
                m.insert("owner_id".into(), json!(buyer_uid));
                m.insert("permission_tier".into(), json!("tenant"));
            }
            if let Some(m) = input_owned.as_object_mut() {
                m.insert("owner_id".into(), json!(buyer_uid));
                m.insert("permission_tier".into(), json!("tenant"));
            }
        }
        let has_format = has_own(body, "format");
        let has_cat =
            get(body, "category").is_some_and(|v| !is_nullish(Some(v)) && v.as_str() != Some(""));
        let (reconciled_cat, auto_sel) = crate::afo_key_meta::reconcile_afo_format_category(
            get(body, "format"),
            None,
            has_format,
            get(body, "category"),
            has_cat,
            None,
        )
        .map_err(|e| KeyError::new(e.code, e.message).with_status(e.status))?;
        if auto_sel && let Some(cat) = reconciled_cat {
            if let Some(m) = body_owned.as_object_mut() {
                m.insert("category".into(), json!(cat));
            }
            if let Some(m) = input_owned.as_object_mut() {
                m.insert("category".into(), json!(cat));
            }
        }
    }
    let body = &body_owned;
    let input = &input_owned;
    let (sched_ids, legacy_ids) = pool_exists_maps(data).await?;
    let sched_exists = |id: &str| sched_ids.iter().any(|p| p == id);
    let has_unified = has_own(body, "pool_binding_mode")
        || has_own(body, "default_pool_id")
        || has_own(body, "allowed_pool_ids");
    let mut prepared;
    let body = if !body["access_mode"].is_null() || !body["platforms"].is_null() {
        prepared = body.clone();
        resources::normalize(&mut prepared, admin, &Value::Null, &[], &sched_ids, false)?;
        &prepared
    } else {
        body
    };
    let binding: Option<PoolBinding> = if body["access_mode"].is_string() {
        Some(resources::binding(body)?)
    } else if admin && has_unified {
        ks::normalize_key_pool_binding_input(body, None, &[], false, &sched_exists)?
    } else {
        None
    };
    let user_id = get(input, "user_id").cloned().unwrap_or(Value::Null);
    let tier = if admin {
        let mut t_in = body.as_object().cloned().unwrap_or_default();
        t_in.insert("user_id".into(), user_id.clone());
        ks::normalize_multi_tier_key_config(&Value::Object(t_in), false, None)?
    } else {
        ks::TierConfig {
            permission_tier: "platform".into(),
            owner_id: None,
            category: "oauth".into(),
            allowed_endpoints: Vec::new(),
            allowed_gemini_envs: Vec::new(),
        }
    };
    let is_api = tier.category == "api";
    let allows_endpoint = tier.category == "api" || tier.category == "all";
    let req_gt = ks::normalize_group_type(get(body, "group_type"), Some("all"));
    let strict = binding
        .as_ref()
        .is_some_and(|b| b.pool_binding_mode == "strict_pool");
    let mut scope_in = Map::new();
    scope_in.insert(
        "group_type".into(),
        if strict && req_gt.as_deref() != Some("gemini") {
            json!("all")
        } else {
            get(body, "group_type").cloned().unwrap_or(Value::Null)
        },
    );
    if strict {
        scope_in.insert("allowed_vms".into(), json!([]));
    } else if let Some(v) = get(body, "allowed_vms") {
        scope_in.insert("allowed_vms".into(), v.clone());
    }
    scope_in.insert("category".into(), json!(tier.category));
    scope_in.insert("permission_tier".into(), json!(tier.permission_tier));
    scope_in.insert("owner_id".into(), json!(tier.owner_id));
    if admin {
        if let Some(b) = &binding {
            let pool = b.default_pool_id.clone().filter(|d| {
                body["access_mode"].is_null()
                    && req_gt.as_deref() != Some("gemini")
                    && ks::is_pool_id(d)
            });
            scope_in.insert("vm_pool_id".into(), json!(pool));
        } else if has_own(body, "vm_pool_id") {
            scope_in.insert(
                "vm_pool_id".into(),
                get(body, "vm_pool_id").cloned().unwrap_or(Value::Null),
            );
        }
    }
    let scope =
        ks::normalize_key_scope(&Value::Object(scope_in), false, None, is_api)?.unwrap_or(Scope {
            group_type: "all".into(),
            allowed_vms: Vec::new(),
            vm_pool_id: None,
        });
    let valid_endpoint_id =
        validate_key_endpoint(data, get(input, "api_endpoint_id"), allows_endpoint, None).await?;
    let vms = data.slots.list_views().await;
    if !is_api {
        if let Some(p) = &scope.vm_pool_id {
            if !sched_exists(p) && !legacy_ids.iter().any(|l| l == p) {
                return Err(KeyError::new("vm_pool_unknown", "账号池不存在"));
            }
        } else if binding
            .as_ref()
            .and_then(|b| b.default_pool_id.as_ref())
            .is_none()
        {
            let ident = auth.identity();
            let visible = key_scope_vms(&vms, ident.role.as_str(), auth.user_id.as_deref());
            ks::assert_vm_scope(&visible, &scope)?;
        }
    }
    let enforce = is_delegated(auth)
        || has_own(body, "permission_tier")
        || has_own(body, "owner_id")
        || !tier.allowed_endpoints.is_empty()
        || !tier.allowed_gemini_envs.is_empty()
        || valid_endpoint_id.is_some();
    if admin && enforce {
        let policy = ks::key_tier_policy_from_record(Some(&json!({
            "permission_tier": tier.permission_tier,
            "owner_id": tier.owner_id,
            "category": tier.category,
            "group_type": scope.group_type,
            "allowed_vms": scope.allowed_vms,
            "vm_pool_id": scope.vm_pool_id,
            "api_endpoint_id": valid_endpoint_id,
            "allowed_endpoints": tier.allowed_endpoints,
            "allowed_gemini_envs": tier.allowed_gemini_envs,
        })));
        let owner_scope = ks::owner_scope_from_api_key(
            policy.owner_id.as_deref(),
            Some(&user_id),
            &policy.permission_tier,
            auth.identity().role.as_str(),
        );
        let (endpoints, owners) =
            tokio::try_join!(api_endpoints_raw(data), gemini_owner_map(data))?;
        let afo_tags = afo_supplier_tags(state, afo_enabled).await?;
        let policy = ownership_policy(policy, parsed_afo_meta.meta.as_ref(), afo_tags.as_ref());
        ks::assert_key_resource_ownership(
            &vms,
            &endpoints,
            &owners,
            &policy,
            binding.as_ref().and_then(|b| b.default_pool_id.as_deref()),
            binding
                .as_ref()
                .map(|b| b.allowed_pool_ids.as_slice())
                .unwrap_or(&[]),
            &owner_scope,
        )?;
    }
    let default_conc = data.effective_default_key_concurrency();
    let mut create_in = Map::new();
    create_in.insert(
        "name".into(),
        get(body, "name").cloned().unwrap_or(Value::Null),
    );
    let custom = get(body, "key")
        .filter(|v| truthy(Some(v)))
        .or_else(|| get(body, "custom_key").filter(|v| truthy(Some(v))));
    if let Some(k) = custom {
        create_in.insert("key".into(), k.clone());
    }
    create_in.insert("category".into(), json!(tier.category));
    create_in.insert("permission_tier".into(), json!(tier.permission_tier));
    create_in.insert("owner_id".into(), json!(tier.owner_id));
    create_in.insert("api_endpoint_id".into(), json!(valid_endpoint_id));
    create_in.insert("allowed_endpoints".into(), json!(tier.allowed_endpoints));
    create_in.insert(
        "allowed_gemini_envs".into(),
        json!(tier.allowed_gemini_envs),
    );
    create_in.insert("user_id".into(), user_id);
    create_in.insert(
        "group_id".into(),
        get(input, "group_id").cloned().unwrap_or(Value::Null),
    );
    create_in.insert("group_type".into(), json!(scope.group_type));
    create_in.insert("allowed_vms".into(), json!(scope.allowed_vms));
    create_in.insert("vm_pool_id".into(), json!(scope.vm_pool_id));
    if let Some(m) = get(body, "allowed_models") {
        create_in.insert("allowed_models".into(), m.clone());
    }
    if let Some(t) = get(body, "device_id_trust") {
        create_in.insert("device_id_trust".into(), t.clone());
    }
    create_in.insert(
        "max_concurrency".into(),
        match get(body, "max_concurrency") {
            None | Some(Value::Null) => num(default_conc),
            Some(v) => v.clone(),
        },
    );
    create_in.insert("default_concurrency".into(), num(default_conc));
    for k in ["quota_requests", "quota"] {
        if let Some(v) = get(input, k) {
            create_in.insert(k.into(), v.clone());
        }
    }
    for k in ["rate_limit_5h", "rate_limit_1d", "rate_limit_7d"] {
        if let Some(v) = get(body, k) {
            create_in.insert(k.into(), v.clone());
        }
    }
    let rpm = match get(body, "rpm") {
        None | Some(Value::Null) => get(body, "rate_limit_rpm").cloned(),
        Some(v) => Some(v.clone()),
    };
    if let Some(v) = rpm {
        create_in.insert("rpm".into(), v);
    }
    let expires = if truthy(get(body, "expires_at")) {
        get(body, "expires_at").cloned()
    } else if truthy(get(body, "expires_in_days")) {
        let days = to_number(get(body, "expires_in_days"));
        let ms = data.store.now_ms() as f64 + days * 86_400_000.0;
        if !ms.is_finite() {
            return Err(KeyError::plain("Invalid time value"));
        }
        Some(json!(
            vm2_store::jscompat_local::try_iso_from_ms(ms as i64)
                .ok_or_else(|| KeyError::plain("Invalid time value"))?
        ))
    } else {
        None
    };
    if let Some(e) = expires {
        create_in.insert("expires_at".into(), e);
    }
    if body["access_mode"].is_string() {
        create_in.insert("access_mode".into(), body["access_mode"].clone());
        create_in.insert("platforms".into(), body["platforms"].clone());
    }
    let binding = binding.or_else(|| {
        scope
            .vm_pool_id
            .filter(|p| admin && scope.group_type != "gemini" && sched_exists(p))
            .map(|p| resources::legacy_binding(Some(p), "legacy_scope"))
    });
    let (rec_t, plain) =
        create_record(state, data, &Value::Object(create_in), binding.as_ref()).await?;
    let pools = data.store.scheduler_pools();
    let now_iso = data.store.now_iso();
    // P1-G: Commit key row + pool bindings + `afo_key_meta` in a single serialized PG transaction
    // so any metadata or binding error rolls back the entire creation atomically.
    let (latest, saved_afo_meta) = {
        let _meta_guard = if parsed_afo_meta.present {
            Some(state.afo_key_meta.lock_meta().await)
        } else {
            None
        };
        let mut conn = data.store.db().write().await.map_err(store_err)?;
        let tx = conn.transaction().await.map_err(|e| store_err(e.into()))?;
        if let Some(b) = &binding {
            data.store
                .api_keys()
                .acquire_pool_ref_advisory_locks_in_tx(&tx, &b.allowed_pool_ids)
                .await
                .map_err(store_err)?;
        }
        let stored = data
            .store
            .api_keys()
            .insert_in_tx(&tx, &rec_t)
            .await
            .map_err(store_err)?
            .ok_or_else(|| KeyError::plain("insert returned no row"))?;
        if let Some(b) = &binding {
            pools
                .set_key_bindings_in_tx(
                    &tx,
                    &stored.id,
                    &b.allowed_pool_ids,
                    b.default_pool_id.as_deref(),
                    Some(&b.pool_binding_mode),
                )
                .await
                .map_err(store_err)?;
        }
        let saved_afo_meta = if parsed_afo_meta.present {
            let op = match parsed_afo_meta.meta.as_ref() {
                Some(meta) => crate::afo_key_meta::AfoMetaTxOp::Set(meta),
                None => crate::afo_key_meta::AfoMetaTxOp::Remove,
            };
            state
                .afo_key_meta
                .apply_meta_in_tx(&tx, &stored.id, op, &now_iso)
                .await
                .map_err(|e| KeyError::new("afo_key_meta_persist_failed", e).with_status(500))?
        } else {
            None
        };
        tx.commit().await.map_err(|e| store_err(e.into()))?;
        (stored, saved_afo_meta)
    };
    data.store.api_keys().mark_structural_change();
    data.store
        .cache()
        .invalidate(vm2_store::cache::Invalidation::prefixes([
            "api_key_pool_bindings",
            "entity:api_key",
        ]));
    if parsed_afo_meta.present {
        state
            .afo_key_meta
            .finish_pg_mutation(&data.store, true)
            .await
            .map_err(|e| KeyError::new("afo_runtime_refresh_failed", e).with_status(500))?;
    }
    data.key_list_cache.clear();
    let mut latest_json = rec_json(&latest);
    if let Some(o) = latest_json.as_object_mut() {
        o.insert("_plain_key".into(), json!(plain));
    }
    let view = public_key_view(&latest_json, true, data);
    let raw = HashMap::from([(latest.id.clone(), rec_json(&latest))]);
    let item = enrich_with_pools(data, vec![view], &raw)
        .await
        .into_iter()
        .next()
        .map(|v| {
            crate::afo_key_meta::attach_afo_key_meta(Value::Object(v), saved_afo_meta.as_ref())
        })
        .unwrap_or(Value::Null);
    Ok(json(
        StatusCode::CREATED,
        &json!({
            "ok": true,
            "item": item,
            "note": "plaintext stays recoverable via POST /api/panel/api-keys/:id/reveal",
        }),
    ))
}

async fn gemini_owner_map(data: &PanelData) -> Result<BTreeMap<String, String>, KeyError> {
    data.store
        .gemini_owners()
        .owner_map()
        .await
        .map_err(store_err)
}

// ------------------------------------------------------------------------------- update

/// Prepare the patch before the caller's standard or image-specific write transaction.
fn apply_update(
    data: &PanelData,
    current: &Value,
    patch: &Value,
    binding: Option<&PoolBinding>,
) -> Result<(ApiKeyRecord, bool), KeyError> {
    let mut rec = current.as_object().cloned().unwrap_or_default();
    let p = |k: &str| get(patch, k);
    let set = |rec: &mut Map<String, Value>, k: &str, v: Value| {
        rec.insert(k.into(), v);
    };
    if !is_nullish(p("name")) {
        let t = slice_start(js_trim(&js_string(p("name"))), 100);
        if !t.is_empty() {
            set(&mut rec, "name", json!(t));
        }
    }
    if !is_nullish(p("status")) {
        let st = js_string(p("status")).to_lowercase();
        if st != "active" && st != "disabled" {
            return Err(KeyError::new("invalid_status", "invalid status"));
        }
        set(&mut rec, "status", json!(st));
    }
    let cur = |rec: &Map<String, Value>, k: &str| rec.get(k).cloned().unwrap_or(Value::Null);
    if !is_nullish(p("max_concurrency")) {
        let fb = cur(&rec, "max_concurrency");
        set(
            &mut rec,
            "max_concurrency",
            clamp_int(p("max_concurrency"), 0.0, 128.0, fb),
        );
    }
    if !is_nullish(p("quota_requests")) {
        let fb = cur(&rec, "quota_requests");
        set(
            &mut rec,
            "quota_requests",
            clamp_int(p("quota_requests"), 0.0, 1e9, fb),
        );
    }
    for k in ["quota", "rate_limit_5h", "rate_limit_1d", "rate_limit_7d"] {
        if !is_nullish(p(k)) {
            set(&mut rec, k, non_neg(p(k)));
        }
    }
    if !is_nullish(p("group_id")) {
        let n = to_number(p("group_id"));
        set(
            &mut rec,
            "group_id",
            if n.is_nan() || n == 0.0 {
                json!(1)
            } else {
                num(n)
            },
        );
    }
    if !is_nullish(p("user_id")) {
        set(
            &mut rec,
            "user_id",
            p("user_id").cloned().unwrap_or(Value::Null),
        );
    }
    if !is_nullish(p("rpm")) {
        let fb = cur(&rec, "rpm");
        set(&mut rec, "rpm", clamp_int(p("rpm"), 0.0, 1e6, fb));
    }
    match p("expires_at") {
        Some(Value::Null) => set(&mut rec, "expires_at", Value::Null),
        None => {}
        Some(v) => {
            let iso = to_iso(v)?;
            set(&mut rec, "expires_at", json!(iso));
        }
    }
    if p("reset_quota") == Some(&Value::Bool(true)) {
        set(&mut rec, "quota_requests_used", json!(0));
        set(&mut rec, "quota_used", json!(0));
    }
    let n = |rec: &Map<String, Value>, k: &str| -> f64 {
        match rec.get(k) {
            None | Some(Value::Null) => 0.0,
            v => to_number(v),
        }
    };
    if rec.get("status") == Some(&json!("quota_exhausted")) {
        let usd_cap = n(&rec, "quota") > 0.0 && n(&rec, "quota_used") >= n(&rec, "quota");
        let req_cap = to_number(rec.get("quota_requests")) > 0.0
            && n(&rec, "quota_requests_used") >= to_number(rec.get("quota_requests"));
        if !usd_cap && !req_cap {
            set(&mut rec, "status", json!("active"));
        }
    }
    if current["key_mode"] == "image_only" {
        let record = coerce_record(&Value::Object(rec))?;
        return Ok((record, p("reset_quota") == Some(&Value::Bool(true))));
    }
    let current_v = Value::Object(rec.clone());
    let tier = ks::normalize_multi_tier_key_config(patch, true, Some(&current_v))?;
    set(&mut rec, "category", json!(tier.category));
    set(&mut rec, "permission_tier", json!(tier.permission_tier));
    set(&mut rec, "owner_id", json!(tier.owner_id));
    set(
        &mut rec,
        "allowed_endpoints",
        json!(json_text(&tier.allowed_endpoints)),
    );
    set(
        &mut rec,
        "allowed_gemini_envs",
        json!(json_text(&tier.allowed_gemini_envs)),
    );
    if tier.category != "api" && tier.category != "all" {
        set(&mut rec, "api_endpoint_id", Value::Null);
    } else if has_own(patch, "api_endpoint_id") {
        set(
            &mut rec,
            "api_endpoint_id",
            p("api_endpoint_id").cloned().unwrap_or(Value::Null),
        );
    }
    let mut scope_in = patch.as_object().cloned().unwrap_or_default();
    scope_in.insert("category".into(), json!(tier.category));
    scope_in.insert("permission_tier".into(), json!(tier.permission_tier));
    scope_in.insert("owner_id".into(), json!(tier.owner_id));
    let current_v = Value::Object(rec.clone());
    if let Some(scope) = ks::normalize_key_scope(
        &Value::Object(scope_in),
        true,
        Some(&current_v),
        tier.category == "api",
    )? {
        set(&mut rec, "group_type", json!(scope.group_type));
        set(
            &mut rec,
            "allowed_vms",
            json!(json_text(&scope.allowed_vms)),
        );
        set(&mut rec, "vm_pool_id", json!(scope.vm_pool_id));
    }
    if has_own(patch, "allowed_models") {
        let m = ks::normalize_key_allowed_models(p("allowed_models"))?;
        set(&mut rec, "allowed_models", json!(json_text(&m)));
    }
    if has_own(patch, "device_id_trust") {
        let trust = parse_device_id_trust_input(p("device_id_trust"))?;
        set(&mut rec, "device_id_trust", json!(trust));
    }
    set(&mut rec, "updated_at", json!(data.store.now_iso()));
    let reset_quota = p("reset_quota") == Some(&Value::Bool(true));
    let mut rec_t = coerce_record(&Value::Object(rec))?;
    if patch["access_mode"].is_string()
        && !rec_t.key.starts_with(HASH_MARKER)
        && rec_t.key_secret.is_none()
    {
        rec_t.key_secret = data.store.secret().maybe_encrypt(Some(&rec_t.key));
    }
    resources::apply(&mut rec_t, patch, binding)?;
    Ok((rec_t, reset_quota))
}

/// `PATCH /api/panel/api-keys/:id`.
async fn update_key(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Extension(meta): Extension<RequestMeta>,
    Path(id): Path<String>,
    body: Body,
) -> Response {
    let data = match data_of(&state) {
        Ok(d) => d,
        Err(e) => return e.into_response(),
    };
    let current = match owned(data, &auth, &id).await {
        Ok(r) => r,
        Err(r) => return *r,
    };
    let body = match image::read_body(body).await {
        Ok(body) => body,
        Err(e) => return key_failure(e, None),
    };
    if body
        .get("key_mode")
        .is_some_and(|mode| mode != &current["key_mode"])
    {
        return key_failure(
            KeyError::new("key_mode_reissue_required", "密钥用途不可修改，请另行签发")
                .with_status(409),
            None,
        );
    }
    if current["key_mode"] == "image_only" {
        // PR3's legacy quota-only PATCH uses USD here. It cannot alter the model or price policy.
        if body.as_object().is_some_and(|map| map.len() == 1)
            && body["quota"].as_f64().is_some_and(|v| v >= 0.)
            && meta.headers.get("if-match").is_none()
        {
            let (record, reset) = match apply_update(data, &current, &body, None) {
                Ok(record) => record,
                Err(e) => return key_failure(e, None),
            };
            return match data.store.api_keys().update_metadata(&record, reset).await {
                Ok(Some(updated)) => {
                    data.key_list_cache.clear();
                    json(
                        StatusCode::OK,
                        &json!({"ok":true,"item":public_key_view(&rec_json(&updated),false,data)}),
                    )
                }
                Ok(None) => not_found(),
                Err(e) => key_failure(store_err(e), None),
            };
        }
        return image::save(
            &state,
            data,
            &auth,
            body,
            Some((&id, meta.headers.get("if-match"))),
        )
        .await
        .unwrap_or_else(|e| key_failure(e, None));
    }
    if let Err(e) = image::standard(&body) {
        return key_failure(e, None);
    }
    let ident = auth.identity();
    let admin = ident.role.as_str() == "admin";
    if !admin
        && (ks::normalize_group_type(get(&body, "group_type"), Some("all")).as_deref()
            == Some("gemini")
            || get(&current, "group_type") == Some(&json!("gemini")))
    {
        return forbidden("gemini_key_forbidden", "只有管理员可以修改 Gemini 密钥");
    }
    let non_empty = |k: &str| {
        let v = get(&body, k);
        !is_nullish(v) && !js_trim(&js_string(v)).is_empty()
    };
    let touches_binding = has_own(&body, "pool_binding_mode")
        || has_own(&body, "default_pool_id")
        || has_own(&body, "allowed_pool_ids");
    let has_admin_pool = non_empty("vm_pool_id")
        || non_empty("default_pool_id")
        || get(&body, "allowed_pool_ids")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
        || get(&body, "pool_binding_mode") == Some(&json!("strict_pool"))
        || (get(&current, "pool_binding_mode") == Some(&json!("strict_pool")) && touches_binding);
    if !admin && has_admin_pool {
        return forbidden("key_pool_forbidden", "只有管理员可以设置账号池");
    }
    let cat = category_text(get(&body, "category"));
    if !admin && (cat == "api" || cat == "all") {
        return forbidden("key_category_forbidden", "只有管理员可以创建 API 直连密钥");
    }
    match update_inner(&state, data, &auth, admin, &id, &current, &body).await {
        Ok(r) => r,
        Err(e) => key_failure(e, None),
    }
}

async fn update_inner(
    state: &PanelState,
    data: &PanelData,
    auth: &AuthContext,
    admin: bool,
    id: &str,
    initial_current: &Value,
    body: &Value,
) -> Result<Response, KeyError> {
    // Pre-fetch read-only auxiliary catalogs outside the write transaction so we never hold PG
    // row locks across separate DB pool checkouts.
    let afo_enabled = is_afo_mode_enabled(state).await;
    let (sched_ids, legacy_ids) = pool_exists_maps(data).await?;
    let sched_exists = |pid: &str| sched_ids.iter().any(|p| p == pid);
    let vms = data.slots.list_views().await;
    let (endpoints, owners) = tokio::try_join!(api_endpoints_raw(data), gemini_owner_map(data))?;
    let afo_tags = afo_supplier_tags(state, afo_enabled).await?;
    let pools = data.store.scheduler_pools();

    // P1-G: Collect candidate Level-1 `vm2api:vm_pool_ref` advisory locks BEFORE locking `api_keys`
    // (`FOR UPDATE`), ensuring strict global lock order:
    //   Level 1: vm2api:vm_pool_ref (sorted) -> Level 2: api_keys FOR UPDATE -> Level 3: afo_key_meta FOR UPDATE
    let mut pre_locked_pools: Vec<String> = Vec::new();
    for cand in [
        get(initial_current, "vm_pool_id").and_then(Value::as_str),
        get(initial_current, "default_pool_id").and_then(Value::as_str),
        get(body, "vm_pool_id").and_then(Value::as_str),
        get(body, "default_pool_id").and_then(Value::as_str),
    ] {
        if let Some(p) = cand.map(js_trim).filter(|s| !s.is_empty()) {
            pre_locked_pools.push(p.to_owned());
        }
    }
    if let Some(arr) = get(body, "allowed_pool_ids").and_then(Value::as_array) {
        for v in arr {
            if let Some(p) = v.as_str().map(js_trim).filter(|s| !s.is_empty()) {
                pre_locked_pools.push(p.to_owned());
            }
        }
    }
    pre_locked_pools.sort();
    pre_locked_pools.dedup();

    let tx_out = {
        let mut conn = data.store.db().write().await.map_err(store_err)?;
        let mut attempt = 0u8;
        loop {
            attempt += 1;
            let tx = conn.transaction().await.map_err(|e| store_err(e.into()))?;
            // Level 1: Acquire sorted pool advisory locks BEFORE locking `api_keys`.
            data.store
                .api_keys()
                .acquire_pool_ref_advisory_locks_in_tx(&tx, &pre_locked_pools)
                .await
                .map_err(store_err)?;
            // Level 2: Lock authoritative `api_keys` row directly from PG (`P1-F`).
            let Some(locked_rec) = data
                .store
                .api_keys()
                .lock_by_id_in_tx(&tx, id)
                .await
                .map_err(store_err)?
            else {
                let _ = tx.rollback().await;
                return Ok(not_found());
            };
            let current = rec_json(&locked_rec);
            // Re-verify caller ownership & non-admin RBAC against the locked authoritative PG row.
            let ident = auth.identity();
            if ident.role.as_str() != "admin" {
                let uid = auth.user_id.as_deref().unwrap_or("");
                let row_uid = get(&current, "user_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if uid.is_empty() || row_uid != uid {
                    let _ = tx.rollback().await;
                    return Ok(not_found());
                }
                if get(&current, "group_type") == Some(&json!("gemini")) {
                    let _ = tx.rollback().await;
                    return Ok(forbidden(
                        "gemini_key_forbidden",
                        "只有管理员可以修改 Gemini 密钥",
                    ));
                }
                let touches_b = has_own(body, "pool_binding_mode")
                    || has_own(body, "default_pool_id")
                    || has_own(body, "allowed_pool_ids");
                if get(&current, "pool_binding_mode") == Some(&json!("strict_pool")) && touches_b {
                    let _ = tx.rollback().await;
                    return Ok(forbidden("key_pool_forbidden", "只有管理员可以设置账号池"));
                }
            }
            // Level 3: Lock authoritative `afo_key_meta` directly from PG (`P1-F`).
            let existing_afo_meta = state
                .afo_key_meta
                .load_locked_entry_in_tx(&tx, id)
                .await
                .map_err(|e| KeyError::new("afo_key_meta_read_failed", e).with_status(500))?;

            let parsed_afo_meta = crate::afo_key_meta::parse_afo_key_meta_input(
                body,
                existing_afo_meta.as_ref(),
                normalize_owner_id(get(&current, "owner_id").or_else(|| get(&current, "user_id")))
                    .as_deref(),
            )
            .map_err(|e| KeyError::new(e.code, e.message).with_status(e.status))?;
            check_afo_scope(
                body,
                &current,
                existing_afo_meta.is_some(),
                parsed_afo_meta.present,
            )?;
            if parsed_afo_meta.present && !afo_enabled {
                let _ = tx.rollback().await;
                return Err(KeyError::new(
                    "afo_mode_required",
                    "afo_key_role requires backend_mode=afo",
                )
                .with_status(403));
            }
            let mut body_owned = body.clone();
            let effective_meta = if parsed_afo_meta.present {
                parsed_afo_meta.meta.as_ref()
            } else {
                existing_afo_meta.as_ref()
            };
            if let Some(meta) = effective_meta {
                let role = meta.get("role").and_then(Value::as_str).unwrap_or("");
                if role == "buyer" {
                    let has_pool = get(body, "vm_pool_id")
                        .is_some_and(|v| !is_nullish(Some(v)) && v.as_str() != Some(""))
                        || get(body, "default_pool_id")
                            .is_some_and(|v| !is_nullish(Some(v)) && v.as_str() != Some(""))
                        || get(body, "allowed_pool_ids")
                            .and_then(Value::as_array)
                            .is_some_and(|a| !a.is_empty());
                    if has_pool {
                        let _ = tx.rollback().await;
                        return Err(KeyError::new(
                            "scope_owner_mismatch",
                            "AFO 买家密钥不能绑定平台调度池或 VM 池",
                        )
                        .with_status(403));
                    }
                    if parsed_afo_meta.present {
                        let Some(buyer_uid) = meta
                            .get("afo_user_id")
                            .and_then(Value::as_str)
                            .and_then(crate::afo_key_meta::afo_buyer_owner_id)
                        else {
                            let _ = tx.rollback().await;
                            return Err(KeyError::new(
                                "key_owner_required",
                                "buyer key requires a non-empty afo_user_id",
                            )
                            .with_status(400));
                        };
                        if let Some(m) = body_owned.as_object_mut() {
                            m.insert("owner_id".into(), json!(buyer_uid));
                            m.insert("permission_tier".into(), json!("tenant"));
                        }
                    }
                }
                if parsed_afo_meta.present || has_own(body, "category") {
                    let has_format = has_own(body, "format");
                    let has_cat = get(body, "category")
                        .is_some_and(|v| !is_nullish(Some(v)) && v.as_str() != Some(""));
                    let (reconciled_cat, auto_sel) =
                        crate::afo_key_meta::reconcile_afo_format_category(
                            get(body, "format"),
                            existing_afo_meta
                                .as_ref()
                                .and_then(|m| m.get("format"))
                                .and_then(Value::as_str),
                            has_format,
                            get(body, "category"),
                            has_cat,
                            get(&current, "category").and_then(Value::as_str),
                        )
                        .map_err(|e| KeyError::new(e.code, e.message).with_status(e.status))?;
                    if auto_sel && let Some(cat) = reconciled_cat {
                        if let Some(m) = body_owned.as_object_mut() {
                            m.insert("category".into(), json!(cat));
                        }
                    }
                }
            }
            let body = &body_owned;
            let touches_binding = has_own(body, "pool_binding_mode")
                || has_own(body, "default_pool_id")
                || has_own(body, "allowed_pool_ids");
            let resource_edit = !body["access_mode"].is_null()
                || !body["platforms"].is_null()
                || current["access_mode"].is_string();
            let touches_scope = touches_binding
                || [
                    "access_mode",
                    "platforms",
                    "group_type",
                    "allowed_vms",
                    "vm_pool_id",
                    "category",
                    "api_endpoint_id",
                    "owner_id",
                    "permission_tier",
                    "allowed_endpoints",
                    "allowed_gemini_envs",
                ]
                .iter()
                .any(|key| has_own(body, key));
            let mut tx_cur_bindings: Vec<String> = Vec::new();
            if (admin && touches_binding) || (resource_edit && touches_scope) {
                let rows = tx
                    .query(
                        "SELECT pool_id FROM api_key_pool_bindings WHERE api_key_id = $1 ORDER BY is_default DESC, pool_id ASC",
                        &[&id],
                    )
                    .await
                    .map_err(|e| store_err(e.into()))?;
                tx_cur_bindings = rows
                    .into_iter()
                    .filter_map(|r| r.try_get::<_, String>("pool_id").ok())
                    .collect();
            }
            if resource_edit && touches_scope {
                resources::normalize(
                    &mut body_owned,
                    admin,
                    &current,
                    &tx_cur_bindings,
                    &sched_ids,
                    false,
                )?;
            }
            let body = &body_owned;
            let binding = if resource_edit {
                (touches_binding || current["access_mode"].is_null())
                    .then(|| resources::binding(body))
                    .transpose()?
            } else if admin && touches_binding {
                // P1-8: Re-check live scheduler_pools inside the locked tx so a pool deleted
                // concurrently by `force_remove` is cleanly rejected instead of causing an FK error.
                let live_rows = tx
                    .query("SELECT id FROM scheduler_pools", &[])
                    .await
                    .map_err(|e| store_err(e.into()))?;
                let live_sched_ids: Vec<String> = live_rows
                    .into_iter()
                    .filter_map(|r| r.try_get::<_, String>("id").ok())
                    .collect();
                let live_sched_exists = |pid: &str| live_sched_ids.iter().any(|p| p == pid);
                ks::normalize_key_pool_binding_input(
                    body,
                    Some(&current),
                    &tx_cur_bindings,
                    true,
                    &live_sched_exists,
                )?
            } else {
                None
            };
            let mut input = normalize_panel_api_key_input(body, auth, admin);
            if resource_edit {
                input["user_id"] = current["user_id"].clone();
                if touches_scope {
                    input["access_mode"] = body["access_mode"].clone();
                    input["platforms"] = body["platforms"].clone();
                }
            }
            let tier = if admin {
                let mut t_in = body.as_object().cloned().unwrap_or_default();
                t_in.insert(
                    "user_id".into(),
                    get(&current, "user_id").cloned().unwrap_or(Value::Null),
                );
                Some(ks::normalize_multi_tier_key_config(
                    &Value::Object(t_in),
                    true,
                    Some(&current),
                )?)
            } else {
                None
            };
            let effective_category = match &tier {
                Some(t) => t.category.clone(),
                None => match get(body, "category") {
                    None | Some(Value::Null) => js_string(get(&current, "category")),
                    v => js_string(v),
                },
            };
            let eff_cat = js_trim(&effective_category).to_lowercase();
            let is_api = eff_cat == "api";
            let allows_endpoint = eff_cat == "api" || eff_cat == "all";
            if has_own(&input, "api_endpoint_id") {
                let prev = get(&current, "api_endpoint_id")
                    .and_then(Value::as_str)
                    .map(js_trim)
                    .filter(|s| !s.is_empty());
                let validated = match get(&input, "api_endpoint_id") {
                    v if is_nullish(v) => None,
                    v => {
                        let ep_id = match v {
                            Some(Value::String(s)) => js_trim(s).to_owned(),
                            _ => String::new(),
                        };
                        if ep_id.is_empty() || !allows_endpoint {
                            return Err(KeyError::new(
                                "invalid_api_endpoint_id",
                                "请选择有效的 API 渠道",
                            ));
                        }
                        if prev != Some(ep_id.as_str()) {
                            let found = endpoints.iter().find(|e| {
                                e.get("id").and_then(Value::as_str) == Some(ep_id.as_str())
                            });
                            let disabled = found
                                .and_then(|e| e.get("disabled"))
                                .and_then(Value::as_bool)
                                .unwrap_or(true);
                            if found.is_none() || disabled {
                                return Err(KeyError::new(
                                    "api_endpoint_unavailable",
                                    "所选 API 渠道不存在或已停用",
                                ));
                            }
                        }
                        Some(ep_id)
                    }
                };
                if let Some(o) = input.as_object_mut() {
                    o.insert("api_endpoint_id".into(), json!(validated));
                }
            }
            let req_gt = ks::normalize_group_type(
                match get(body, "group_type") {
                    None | Some(Value::Null) => get(&current, "group_type"),
                    v => v,
                },
                Some("all"),
            );
            let strict = binding
                .as_ref()
                .is_some_and(|b| b.pool_binding_mode == "strict_pool");
            let mut scope_in = Map::new();
            scope_in.insert(
                "group_type".into(),
                if strict && req_gt.as_deref() != Some("gemini") {
                    json!("all")
                } else {
                    get(body, "group_type").cloned().unwrap_or(Value::Null)
                },
            );
            if strict {
                scope_in.insert("allowed_vms".into(), json!([]));
            } else if let Some(v) = get(body, "allowed_vms") {
                scope_in.insert("allowed_vms".into(), v.clone());
            }
            scope_in.insert(
                "category".into(),
                json!(if effective_category.is_empty() {
                    "oauth".to_owned()
                } else {
                    effective_category.clone()
                }),
            );
            if let Some(t) = &tier {
                scope_in.insert("permission_tier".into(), json!(t.permission_tier));
                scope_in.insert("owner_id".into(), json!(t.owner_id));
            }
            if admin {
                if let Some(b) = &binding {
                    let pool = b.default_pool_id.clone().filter(|d| {
                        !resource_edit && req_gt.as_deref() != Some("gemini") && ks::is_pool_id(d)
                    });
                    scope_in.insert("vm_pool_id".into(), json!(pool));
                } else if has_own(body, "vm_pool_id") {
                    scope_in.insert(
                        "vm_pool_id".into(),
                        get(body, "vm_pool_id").cloned().unwrap_or(Value::Null),
                    );
                }
            }
            let mut scope =
                ks::normalize_key_scope(&Value::Object(scope_in), true, Some(&current), is_api)?;
            if let Some(sc) = scope.as_mut() {
                if !admin && truthy(get(&current, "vm_pool_id")) {
                    sc.vm_pool_id = get(&current, "vm_pool_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                }
                if !is_api {
                    if let Some(p) = &sc.vm_pool_id {
                        if !sched_exists(p) && !legacy_ids.iter().any(|l| l == p) {
                            return Err(KeyError::new("vm_pool_unknown", "账号池不存在"));
                        }
                    } else if binding
                        .as_ref()
                        .and_then(|b| b.default_pool_id.as_ref())
                        .is_none()
                    {
                        let ident = auth.identity();
                        let visible =
                            key_scope_vms(&vms, ident.role.as_str(), auth.user_id.as_deref());
                        ks::assert_vm_scope(&visible, sc)?;
                    }
                }
                if let Some(o) = input.as_object_mut() {
                    o.insert("group_type".into(), json!(sc.group_type));
                    o.insert("allowed_vms".into(), json!(sc.allowed_vms));
                    o.insert("vm_pool_id".into(), json!(sc.vm_pool_id));
                }
            }
            if let Some(t) = &tier {
                if let Some(o) = input.as_object_mut() {
                    o.insert("permission_tier".into(), json!(t.permission_tier));
                    o.insert("owner_id".into(), json!(t.owner_id));
                    o.insert("category".into(), json!(t.category));
                    o.insert("allowed_endpoints".into(), json!(t.allowed_endpoints));
                    o.insert("allowed_gemini_envs".into(), json!(t.allowed_gemini_envs));
                }
                let cur_tier = get(&current, "permission_tier");
                let enforce = is_delegated(auth)
                    || has_own(body, "permission_tier")
                    || has_own(body, "owner_id")
                    || has_own(body, "allowed_endpoints")
                    || has_own(body, "allowed_gemini_envs")
                    || has_own(body, "api_endpoint_id")
                    || truthy(get(&current, "owner_id"))
                    || (truthy(cur_tier) && cur_tier != Some(&json!("platform")));
                if enforce {
                    let mut merged = current.as_object().cloned().unwrap_or_default();
                    for (k, v) in input.as_object().cloned().unwrap_or_default() {
                        merged.insert(k, v);
                    }
                    let pick = |k: &str| -> Value {
                        match get(&input, k) {
                            None | Some(Value::Null) => {
                                get(&current, k).cloned().unwrap_or(Value::Null)
                            }
                            Some(v) => v.clone(),
                        }
                    };
                    merged.insert("group_type".into(), pick("group_type"));
                    merged.insert("allowed_vms".into(), pick("allowed_vms"));
                    merged.insert(
                        "vm_pool_id".into(),
                        if has_own(&input, "vm_pool_id") {
                            get(&input, "vm_pool_id").cloned().unwrap_or(Value::Null)
                        } else {
                            get(&current, "vm_pool_id").cloned().unwrap_or(Value::Null)
                        },
                    );
                    merged.insert(
                        "api_endpoint_id".into(),
                        if has_own(&input, "api_endpoint_id") {
                            get(&input, "api_endpoint_id")
                                .cloned()
                                .unwrap_or(Value::Null)
                        } else {
                            get(&current, "api_endpoint_id")
                                .cloned()
                                .unwrap_or(Value::Null)
                        },
                    );
                    let policy = ks::key_tier_policy_from_record(Some(&Value::Object(merged)));
                    let owner_scope = ks::owner_scope_from_api_key(
                        policy.owner_id.as_deref(),
                        get(&current, "user_id"),
                        &policy.permission_tier,
                        auth.identity().role.as_str(),
                    );
                    let default_pool = binding
                        .as_ref()
                        .and_then(|b| b.default_pool_id.clone())
                        .or_else(|| {
                            get(&current, "default_pool_id")
                                .and_then(Value::as_str)
                                .map(str::to_owned)
                        });
                    let policy = ownership_policy(policy, effective_meta, afo_tags.as_ref());
                    ks::assert_key_resource_ownership(
                        &vms,
                        &endpoints,
                        &owners,
                        &policy,
                        default_pool.as_deref(),
                        binding
                            .as_ref()
                            .map(|b| b.allowed_pool_ids.as_slice())
                            .unwrap_or(&[]),
                        &owner_scope,
                    )?;
                }
            }
            let binding = if resource_edit || !admin || binding.is_some() {
                binding
            } else if has_own(body, "vm_pool_id") {
                let legacy = scope
                    .as_ref()
                    .filter(|sc| sc.group_type != "gemini")
                    .and_then(|sc| sc.vm_pool_id.clone());
                let mode = current["pool_binding_mode"]
                    .as_str()
                    .unwrap_or("legacy_scope");
                legacy
                    .as_ref()
                    .is_none_or(|id| sched_exists(id))
                    .then(|| resources::legacy_binding(legacy, mode))
            } else {
                let manual_change = scope.as_ref().is_some_and(|sc| {
                    sc.vm_pool_id.is_none()
                        && ((has_own(body, "group_type") && sc.group_type != "all")
                            || (has_own(body, "allowed_vms") && !sc.allowed_vms.is_empty()))
                });
                let bound = current["pool_binding_mode"] == "strict_pool"
                    || truthy(get(&current, "default_pool_id"))
                    || truthy(get(&current, "vm_pool_id"));
                (manual_change && bound).then(|| resources::legacy_binding(None, "legacy_scope"))
            };
            let (rec_t, reset_quota) = apply_update(data, &current, &input, binding.as_ref())?;
            // P1-G / P1-8: Collect EVERY pool touched by this tx (legacy mirror + current bindings
            // + next bindings). If ANY touched pool wasn't in our Level-1 `pre_locked_pools`,
            // rollback and retry acquiring Level-1 locks FIRST so we NEVER invert lock order!
            let mut missing_pools: Vec<String> = Vec::new();
            if let Some(pool_ref) =
                vm2_store::repos::api_keys::ApiKeysRepo::advisory_pool_ref_for(&rec_t)
                && !pre_locked_pools.iter().any(|p| p == &pool_ref)
            {
                missing_pools.push(pool_ref);
            }
            for p in &tx_cur_bindings {
                if !pre_locked_pools.iter().any(|l| l == p) {
                    missing_pools.push(p.clone());
                }
            }
            if let Some(ref b) = binding {
                for p in b.allowed_pool_ids.iter().chain(b.default_pool_id.iter()) {
                    if !pre_locked_pools.iter().any(|l| l == p) {
                        missing_pools.push(p.clone());
                    }
                }
            }
            if !missing_pools.is_empty() {
                let _ = tx.rollback().await;
                if attempt >= 5 {
                    return Err(KeyError::new(
                        "key_concurrent_modification",
                        "API key pool binding changed concurrently; please retry",
                    )
                    .with_status(409));
                }
                pre_locked_pools.extend(missing_pools);
                pre_locked_pools.sort();
                pre_locked_pools.dedup();
                continue;
            }
            let now_iso = data.store.now_iso();
            let Some(updated_rec) = data
                .store
                .api_keys()
                .update_metadata_in_tx(&tx, &rec_t, reset_quota, true)
                .await
                .map_err(store_err)?
            else {
                let _ = tx.rollback().await;
                return Ok(not_found());
            };
            let rec_id = updated_rec.id.clone();
            if let Some(b) = &binding {
                pools
                    .set_key_bindings_in_tx(
                        &tx,
                        &rec_id,
                        &b.allowed_pool_ids,
                        b.default_pool_id.as_deref(),
                        Some(&b.pool_binding_mode),
                    )
                    .await
                    .map_err(store_err)?;
            }
            let saved_afo_meta = if parsed_afo_meta.present {
                if parsed_afo_meta.clear {
                    state
                        .afo_key_meta
                        .apply_meta_in_tx(
                            &tx,
                            &rec_id,
                            crate::afo_key_meta::AfoMetaTxOp::Remove,
                            &now_iso,
                        )
                        .await
                        .map_err(|e| {
                            if e == "api_key_not_found" {
                                KeyError::new("not_found", "API key not found").with_status(404)
                            } else {
                                KeyError::new("afo_key_meta_persist_failed", e).with_status(500)
                            }
                        })?
                } else if let Some(ref meta) = parsed_afo_meta.meta {
                    state
                        .afo_key_meta
                        .apply_meta_in_tx(
                            &tx,
                            &rec_id,
                            crate::afo_key_meta::AfoMetaTxOp::Set(meta),
                            &now_iso,
                        )
                        .await
                        .map_err(|e| {
                            if e == "api_key_not_found" {
                                KeyError::new("not_found", "API key not found").with_status(404)
                            } else {
                                KeyError::new("afo_key_meta_persist_failed", e).with_status(500)
                            }
                        })?
                } else {
                    existing_afo_meta
                }
            } else {
                existing_afo_meta
            };
            tx.commit().await.map_err(|e| store_err(e.into()))?;
            break (
                rec_json(&updated_rec),
                rec_id,
                saved_afo_meta,
                parsed_afo_meta.present,
            );
        }
    };
    let (rec, rec_id, saved_afo_meta, parsed_afo_present) = tx_out;
    data.key_list_cache.clear();
    data.store.api_keys().mark_structural_change();
    data.store
        .cache()
        .invalidate(vm2_store::cache::Invalidation::prefixes([
            vm2_store::cache::APIKEY_PREFIX,
            vm2_store::cache::APIKEY_AUTH_PREFIX,
            "api_key_pool_bindings",
            "entity:api_key",
        ]));
    if parsed_afo_present {
        state
            .afo_key_meta
            .finish_pg_mutation(&data.store, true)
            .await
            .map_err(|e| KeyError::new("afo_runtime_refresh_failed", e).with_status(500))?;
    }
    let latest = load(data, &rec_id).await.ok().flatten().unwrap_or(rec);
    let view = public_key_view(&latest, false, data);
    let raw = HashMap::from([(rec_id, latest)]);
    let item = enrich_with_pools(data, vec![view], &raw)
        .await
        .into_iter()
        .next()
        .map(|v| {
            crate::afo_key_meta::attach_afo_key_meta(Value::Object(v), saved_afo_meta.as_ref())
        })
        .unwrap_or(Value::Null);
    Ok(json(StatusCode::OK, &json!({ "ok": true, "item": item })))
}

#[cfg(test)]
mod scope_equivalence_tests {
    use super::*;

    #[test]
    fn afo_scope_is_exclusive_but_limits_remain_editable() {
        let scope = json!({"access_mode":"scoped", "platforms":["openai"]});
        let quota = json!({"quota":42});
        assert!(check_afo_scope(&scope, &Value::Null, false, true).is_err());
        assert!(
            check_afo_scope(
                &json!({"access_mode":"all","afo_meta":{"role":"buyer"}}),
                &Value::Null,
                false,
                false
            )
            .is_err()
        );
        assert!(check_afo_scope(&scope, &Value::Null, true, false).is_err());
        assert!(check_afo_scope(&json!({"platforms":[]}), &Value::Null, true, false).is_err());
        assert!(check_afo_scope(&json!({"afo_key_role":"buyer"}), &scope, false, true).is_err());
        assert!(check_afo_scope(&quota, &json!({"category":"api"}), true, false).is_ok());
        assert!(check_afo_scope(&scope, &Value::Null, false, false).is_ok());
        assert!(check_afo_scope(&quota, &scope, false, false).is_ok());
    }

    #[test]
    fn legacy_scope_is_equivalent_only_when_proven() {
        let snapshot = |trusted: Value| -> scheduler_proto::ConfigSnapshot {
            let vm = json!({"node_key":"codex_vm:a","node_id":"a","node_type":"codex_vm","provider":"openai"});
            let api = json!({"node_key":"api_endpoint:p","node_id":"p","node_type":"api_endpoint","provider":"openai"});
            serde_json::from_value(json!({"nodes":[vm,api],"trusted_downgrade_pool_ids":trusted,"pools":[
                {"id":"__virtual_codex__","members":[vm]},{"id":"p1","members":[vm,api]},{"id":"p2","members":[vm]}
            ]}))
            .unwrap()
        };
        let (plain, risky) = (snapshot(json!([])), snapshot(json!(["p1"])));
        let conversion = |raw: Value, ids: &[&str], role: Option<&str>, snap| {
            let ids: Vec<String> = ids.iter().map(|s| (*s).to_owned()).collect();
            resources::summary(&raw, &ids, role, Some(snap))["conversion"].clone()
        };
        let all = json!({"group_type":"all","category":"oauth"});
        for (raw, ids, role) in [
            (all.clone(), &[][..], None),
            (json!({"group_type":"gemini"}), &[][..], None),
            (
                json!({"group_type":"all","pool_binding_mode":"strict_pool"}),
                &["p1"][..],
                None,
            ),
        ] {
            let got = conversion(raw.clone(), ids, role, &plain);
            assert_eq!(got["equivalent"], true, "{raw} {got}");
            assert!(got["reason"].is_null());
        }
        for (raw, ids, role, snap, reason) in [
            // Every current account pinned: no difference today, but new accounts are not included.
            (
                json!({"group_type":"openai","allowed_vms":["a"]}),
                &[][..],
                None,
                &plain,
                "pinned_resources",
            ),
            (
                json!({"group_type":"all","permission_tier":"resource"}),
                &[][..],
                None,
                &plain,
                "pinned_resources",
            ),
            (
                json!({"group_type":"all","category":"api"}),
                &[][..],
                None,
                &plain,
                "channel_only",
            ),
            (
                json!({"group_type":"all","user_id":"u"}),
                &[][..],
                Some("user"),
                &plain,
                "google_included",
            ),
            (
                json!({"group_type":"all","default_pool_id":"p1"}),
                &["p1", "p2"][..],
                None,
                &plain,
                "multiple_pools",
            ),
            (
                json!({"group_type":"all","pool_binding_mode":"strict_pool"}),
                &[][..],
                None,
                &plain,
                "no_resources",
            ),
            (
                json!({"group_type":"all"}),
                &["gone"][..],
                None,
                &plain,
                "pool_missing",
            ),
            (all.clone(), &[][..], None, &risky, "downgrade_channels"),
            // Tenant tier without an owner is denied everything; saving it would open the platform.
            (
                json!({"group_type":"all","permission_tier":"tenant"}),
                &[][..],
                None,
                &plain,
                "no_resources",
            ),
            (
                json!({"group_type":"all","permission_tier":"tenant","user_id":"u"}),
                &[][..],
                Some("admin"),
                &plain,
                "no_resources",
            ),
            (
                json!({"group_type":"openai","permission_tier":"tenant","user_id":"u"}),
                &[][..],
                Some("admin"),
                &plain,
                "no_resources",
            ),
        ] {
            let got = conversion(raw.clone(), ids, role, snap);
            assert_eq!(got["equivalent"], false, "{raw} {got}");
            assert_eq!(got["reason"], reason, "{raw} {got}");
            if raw["permission_tier"] == "tenant" {
                assert_eq!(got["accounts_added"], 1, "{raw} {got}");
            }
        }
        assert!(resources::summary(&all, &[], None, None)["conversion"].is_null());
    }
}

#[cfg(test)]
mod p0_keys_cache_tests {
    use super::*;
    use crate::auth::{AuthContext, AuthKind};
    use crate::node_headers::NodeHeaders;
    use crate::services::{NoSlots, PanelData};
    use http_body_util::BodyExt as _;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::sync::Notify;
    use vm2_store::time::ManualClock;

    fn make_panel_data(clock: Arc<ManualClock>) -> PanelData {
        let pool = gateway_store::build_pg_pool("postgres://localhost/unused", 2).expect("pool");
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool),
            clock,
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        );
        PanelData::new(store, Arc::new(NoSlots))
    }

    fn session_auth(user: &str, role: &str, user_id: &str) -> AuthContext {
        AuthContext {
            kind: AuthKind::Session,
            user: Some(user.to_owned()),
            role: Some(role.to_owned()),
            user_id: Some(user_id.to_owned()),
            vm_create_quota: Some(0.0),
            buyer_owner: None,
            token: String::new(),
            key_scope: None,
        }
    }

    fn meta_with(search: &str, inm: Option<&str>) -> RequestMeta {
        let mut pairs = Vec::new();
        if let Some(etag) = inm {
            pairs.push(("if-none-match", etag));
        }
        RequestMeta {
            method: "GET".to_owned(),
            path: "/api/panel/api-keys".to_owned(),
            search: search.to_owned(),
            raw_url: format!("/api/panel/api-keys{search}"),
            headers: NodeHeaders::from_pairs(pairs),
            remote_addr: Some("127.0.0.1".to_owned()),
            encrypted: false,
        }
    }

    async fn read_res(res: Response) -> (StatusCode, String, String, Value) {
        let status = res.status();
        let cache_status = res
            .headers()
            .get("x-snapshot-cache")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let etag = res
            .headers()
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        };
        (status, cache_status, etag, body)
    }

    fn key_payload(tag: &str) -> Value {
        json!({ "ok": true, "total": 1, "active": 1, "keys": [{ "id": tag, "status": "active" }] })
    }

    #[tokio::test]
    async fn p0_keys_stale_20_concurrent_returns_immediately_and_rebuilds_once() {
        let clock = ManualClock::new(1_760_000_000_000);
        let data = make_panel_data(clock.clone());
        let auth = session_auth("alice", "user", "u1");
        let meta = meta_with("", None);

        // 1. Cold miss seeds V1 and checks ETag / 304 within fresh window.
        let (st, cs, etag_v1, body) = read_res(
            list_keys_with_loader(&data, &auth, &meta, |_, _, _| async {
                Ok(key_payload("v1"))
            })
            .await,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(cs, "miss");
        assert_eq!(body["keys"][0]["id"], "v1");

        clock.advance(2_000);
        let meta_304 = meta_with("", Some(&etag_v1));
        let (st_304, cs_304, etag_304, body_304) = read_res(
            list_keys_with_loader(&data, &auth, &meta_304, |_, _, _| async {
                panic!("fresh hit must not call loader");
            })
            .await,
        )
        .await;
        assert_eq!(st_304, StatusCode::NOT_MODIFIED);
        assert_eq!(cs_304, "hit");
        assert_eq!(etag_304, etag_v1);
        assert_eq!(body_304, Value::Null);

        // 2. Advance into stale window (5s < age <= 15s) and block loader on `gate`.
        clock.advance(6_000); // age = 8_000ms
        let gate = Arc::new(Notify::new());
        let started = Arc::new(Notify::new());
        let calls = Arc::new(AtomicUsize::new(0));

        let mut set = tokio::task::JoinSet::new();
        for _ in 0..20 {
            let data_i = data.clone();
            let auth_i = auth.clone();
            let meta_i = meta.clone();
            let gate_i = gate.clone();
            let started_i = started.clone();
            let calls_i = calls.clone();
            set.spawn(async move {
                list_keys_with_loader(&data_i, &auth_i, &meta_i, move |_, _, _| {
                    let gate = gate_i.clone();
                    let started = started_i.clone();
                    let calls = calls_i.clone();
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        started.notify_waiters();
                        gate.notified().await;
                        Ok(key_payload("v2"))
                    }
                })
                .await
            });
        }

        // All 20 stale requests MUST return immediately while loader is still blocked.
        let responses = tokio::time::timeout(Duration::from_millis(500), async {
            let mut out = Vec::with_capacity(20);
            while let Some(res) = set.join_next().await {
                out.push(read_res(res.expect("task panic")).await);
            }
            out
        })
        .await
        .expect("20 stale requests must return immediately without blocking on loader");

        assert_eq!(responses.len(), 20);
        for (st, cs, etag, body) in responses {
            assert_eq!(st, StatusCode::OK);
            assert_eq!(cs, "stale");
            assert_eq!(etag, etag_v1);
            assert_eq!(body["keys"][0]["id"], "v1");
        }

        // Give the single background task a chance to start and verify loader ran exactly once.
        if calls.load(Ordering::SeqCst) == 0 {
            tokio::time::timeout(Duration::from_millis(500), started.notified())
                .await
                .expect("background rebuild must start");
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "20 concurrent stale requests must trigger exactly 1 background rebuild"
        );

        // Unblock background rebuild and verify cache advances to V2.
        gate.notify_waiters();
        for _ in 0..50 {
            if data.key_list_cache.refreshing_count() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(data.key_list_cache.refreshing_count(), 0);
        let (_, cs_next, _, body_next) = read_res(
            list_keys_with_loader(&data, &auth, &meta, |_, _, _| async {
                Ok(key_payload("unexpected"))
            })
            .await,
        )
        .await;
        assert_eq!(cs_next, "hit");
        assert_eq!(body_next["keys"][0]["id"], "v2");
    }

    #[tokio::test]
    async fn p0_keys_stale_background_cannot_overwrite_mutation_bypass_or_other_user() {
        let clock = ManualClock::new(1_760_000_000_000);
        let data = make_panel_data(clock.clone());
        let user_a = session_auth("alice", "user", "u-a");
        let user_b = session_auth("bob", "user", "u-b");
        let admin = session_auth("admin", "admin", "u-admin");
        let delegated = AuthContext::integration();
        let master = AuthContext::master();
        let meta = meta_with("", None);
        let meta_bypass = meta_with("?refresh=1", None);

        // --- Subcase 1: post-mutation (写后) ---
        let _ = list_keys_with_loader(&data, &user_a, &meta, |_, _, _| async {
            Ok(key_payload("a-v1"))
        })
        .await;
        clock.advance(8_000); // stale

        let gate_mut = Arc::new(Notify::new());
        let started_mut = Arc::new(Notify::new());
        let finished_mut = Arc::new(Notify::new());
        let (_, cs, _, body) = {
            let g = gate_mut.clone();
            let s = started_mut.clone();
            let f = finished_mut.clone();
            read_res(
                tokio::time::timeout(
                    Duration::from_millis(500),
                    list_keys_with_loader(&data, &user_a, &meta, move |_, _, _| {
                        let g = g.clone();
                        let s = s.clone();
                        let f = f.clone();
                        async move {
                            s.notify_one();
                            g.notified().await;
                            f.notify_one();
                            Ok(key_payload("a-stale-old"))
                        }
                    }),
                )
                .await
                .expect("stale request must not block"),
            )
            .await
        };
        assert_eq!(cs, "stale");
        assert_eq!(body["keys"][0]["id"], "a-v1");
        let _ = tokio::time::timeout(Duration::from_millis(500), started_mut.notified()).await;

        // Mutation invalidates the `panel` namespace, then a fresh read loads a-v2.
        data.key_list_cache.invalidate_namespace("panel");
        let (_, cs_v2, _, body_v2) = read_res(
            list_keys_with_loader(&data, &user_a, &meta, |_, _, _| async {
                Ok(key_payload("a-v2-after-write"))
            })
            .await,
        )
        .await;
        assert_eq!(cs_v2, "miss");
        assert_eq!(body_v2["keys"][0]["id"], "a-v2-after-write");

        // Now old background refresh finishes; it MUST NOT overwrite a-v2-after-write.
        gate_mut.notify_waiters();
        let _ = tokio::time::timeout(Duration::from_millis(500), finished_mut.notified()).await;
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(20)).await;

        let (_, cs_after, _, body_after) = read_res(
            list_keys_with_loader(&data, &user_a, &meta, |_, _, _| async {
                panic!("cached v2 should still be fresh");
            })
            .await,
        )
        .await;
        assert_eq!(cs_after, "hit");
        assert_eq!(
            body_after["keys"][0]["id"], "a-v2-after-write",
            "old background refresh must not overwrite post-mutation value"
        );

        // --- Subcase 2: post-bypass (强刷后 refresh=1) ---
        clock.advance(8_000); // stale again
        let gate_byp = Arc::new(Notify::new());
        let started_byp = Arc::new(Notify::new());
        let finished_byp = Arc::new(Notify::new());
        let (_, cs_s2, _, _) = {
            let g = gate_byp.clone();
            let s = started_byp.clone();
            let f = finished_byp.clone();
            read_res(
                tokio::time::timeout(
                    Duration::from_millis(500),
                    list_keys_with_loader(&data, &user_a, &meta, move |_, _, _| {
                        let g = g.clone();
                        let s = s.clone();
                        let f = f.clone();
                        async move {
                            s.notify_one();
                            g.notified().await;
                            f.notify_one();
                            Ok(key_payload("a-stale-before-bypass"))
                        }
                    }),
                )
                .await
                .expect("stale request must not block"),
            )
            .await
        };
        assert_eq!(cs_s2, "stale");
        let _ = tokio::time::timeout(Duration::from_millis(500), started_byp.notified()).await;

        // Forced refresh (refresh=1) writes a-v3-bypass.
        let (_, cs_byp, _, body_byp) = read_res(
            list_keys_with_loader(&data, &user_a, &meta_bypass, |_, _, _| async {
                Ok(key_payload("a-v3-bypass"))
            })
            .await,
        )
        .await;
        assert_eq!(cs_byp, "bypass");
        assert_eq!(body_byp["keys"][0]["id"], "a-v3-bypass");

        // Unblock old background refresh; it MUST NOT overwrite a-v3-bypass.
        gate_byp.notify_waiters();
        let _ = tokio::time::timeout(Duration::from_millis(500), finished_byp.notified()).await;
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(20)).await;

        let (_, cs_post_byp, _, body_post_byp) = read_res(
            list_keys_with_loader(&data, &user_a, &meta, |_, _, _| async {
                panic!("bypassed v3 should still be fresh");
            })
            .await,
        )
        .await;
        assert_eq!(cs_post_byp, "hit");
        assert_eq!(
            body_post_byp["keys"][0]["id"], "a-v3-bypass",
            "old background refresh must not overwrite forced refresh=1 value"
        );

        // --- Subcase 3: switch user / role / delegated / master / owner_id isolation (切换用户) ---
        clock.advance(8_000); // user_a becomes stale
        let gate_usr = Arc::new(Notify::new());
        let started_usr = Arc::new(Notify::new());
        let finished_usr = Arc::new(Notify::new());
        let _ = {
            let g = gate_usr.clone();
            let s = started_usr.clone();
            let f = finished_usr.clone();
            tokio::time::timeout(
                Duration::from_millis(500),
                list_keys_with_loader(&data, &user_a, &meta, move |_, _, _| {
                    let g = g.clone();
                    let s = s.clone();
                    let f = f.clone();
                    async move {
                        s.notify_one();
                        g.notified().await;
                        f.notify_one();
                        Ok(key_payload("a-v4-stale"))
                    }
                }),
            )
            .await
            .expect("stale request must not block")
        };
        let _ = tokio::time::timeout(Duration::from_millis(500), started_usr.notified()).await;

        // Switch to user_b, admin+owner_id, delegated, master -> all independent cache keys.
        let (_, cs_b, _, body_b) = read_res(
            list_keys_with_loader(&data, &user_b, &meta, |_, _, _| async {
                Ok(key_payload("b-v1"))
            })
            .await,
        )
        .await;
        assert_eq!(cs_b, "miss");
        assert_eq!(body_b["keys"][0]["id"], "b-v1");

        let meta_owner = meta_with("?owner_id=u-b", None);
        let (_, cs_adm_f, _, body_adm_f) = read_res(
            list_keys_with_loader(&data, &admin, &meta_owner, |_, _, f| async move {
                assert_eq!(f.as_deref(), Some("u-b"));
                Ok(key_payload("admin-filter-ub"))
            })
            .await,
        )
        .await;
        assert_eq!(cs_adm_f, "miss");
        assert_eq!(body_adm_f["keys"][0]["id"], "admin-filter-ub");

        // The admin AFO filters are part of the SWR key: a different `afo_user_id` /
        // `afo_key_role` never reuses another filter's cached list.
        for (search, id) in [
            ("?afo_user_id=afo-1", "admin-afo-1"),
            ("?afo_user_id=afo-2", "admin-afo-2"),
            ("?afo_user_id=afo-2&afo_key_role=Admin", "admin-afo-2-admin"),
        ] {
            let (_, cs, _, body) = read_res(
                list_keys_with_loader(
                    &data,
                    &admin,
                    &meta_with(search, None),
                    move |_, _, _| async move { Ok(key_payload(id)) },
                )
                .await,
            )
            .await;
            assert_eq!(cs, "miss", "{search}");
            assert_eq!(body["keys"][0]["id"], id, "{search}");
        }
        assert_eq!(
            afo_list_filters(
                &admin,
                &meta_with("?afo_user_id=%20u1%20&afo_key_role=ADMIN", None)
            ),
            (Some("u1".to_owned()), Some("admin".to_owned()))
        );
        assert_eq!(
            afo_list_filters(
                &user_a,
                &meta_with("?afo_user_id=u1&afo_key_role=admin", None)
            ),
            (None, None)
        );

        let (_, cs_del, _, body_del) = read_res(
            list_keys_with_loader(&data, &delegated, &meta, |_, _, _| async {
                Ok(key_payload("delegated-all"))
            })
            .await,
        )
        .await;
        assert_eq!(cs_del, "miss");
        assert_eq!(body_del["keys"][0]["id"], "delegated-all");

        let (_, cs_mas, _, body_mas) = read_res(
            list_keys_with_loader(&data, &master, &meta, |_, _, _| async {
                Ok(key_payload("master-unowned"))
            })
            .await,
        )
        .await;
        assert_eq!(cs_mas, "miss");
        assert_eq!(body_mas["keys"][0]["id"], "master-unowned");

        // Unblock user_a's background refresh; user_b and others must stay completely untouched.
        gate_usr.notify_waiters();
        let _ = tokio::time::timeout(Duration::from_millis(500), finished_usr.notified()).await;
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(20)).await;

        let (_, cs_b2, _, body_b2) = read_res(
            list_keys_with_loader(&data, &user_b, &meta, |_, _, _| async {
                panic!("user_b entry must stay cached and isolated");
            })
            .await,
        )
        .await;
        assert_eq!(cs_b2, "hit");
        assert_eq!(body_b2["keys"][0]["id"], "b-v1");
    }

    #[test]
    fn afo_buyer_pins_skip_owner_check_only_for_tagged_gemini_envs() {
        let tags = AfoRuntimeSnapshot::from_settings_values(
            None,
            None,
            Some(&json!({
                "gemini:g-afo": {"supplier_id": "sup-1", "external_source": "afo"},
                "gemini:g-other": {"supplier_id": "sup-1", "external_source": "manual"},
            })),
            Some("afo"),
            None,
        );
        let owners = BTreeMap::from([
            ("g-afo".to_owned(), "sup-1".to_owned()),
            ("g-other".to_owned(), "sup-1".to_owned()),
        ]);
        let check = |pins: &[&str], meta: Option<Value>, tags: Option<&AfoRuntimeSnapshot>| {
            let policy = ks::key_tier_policy_from_record(Some(&json!({
                "permission_tier": "tenant",
                "owner_id": "afo-buyer:u1",
                "category": "oauth",
                "group_type": "gemini",
                "allowed_gemini_envs": pins,
            })));
            let scope = ks::OwnerScope::User("afo-buyer:u1".into());
            let policy = ownership_policy(policy, meta.as_ref(), tags);
            ks::assert_key_resource_ownership(&[], &[], &owners, &policy, None, &[], &scope)
        };
        let buyer = || Some(json!({"role": "buyer"}));
        assert!(check(&["g-afo"], buyer(), Some(&tags)).is_ok());
        for (pins, meta, tags) in [
            (vec!["g-other"], buyer(), Some(&tags)),
            (vec!["g-unknown"], buyer(), Some(&tags)),
            (vec!["g-afo", "g-other"], buyer(), Some(&tags)),
            (
                vec!["g-afo"],
                Some(json!({"role": "supplier_self"})),
                Some(&tags),
            ),
            (vec!["g-afo"], None, Some(&tags)),
            (vec!["g-afo"], buyer(), None),
        ] {
            let err = check(&pins, meta.clone(), tags).expect_err("must stay rejected");
            assert_eq!(
                err.code.as_deref(),
                Some("scope_owner_mismatch"),
                "{pins:?} {meta:?}"
            );
        }
    }

    #[tokio::test]
    async fn p0_admin_patch_scope_clears_pool_binding_and_invalidates_key_list_cache() {
        use crate::config::{Env, PanelConfig};
        use crate::state::PanelStateBuilder;
        use crate::store::{MemorySessions, MemorySettings, MemoryUsers};
        use axum::body::Body;
        use http::Request;
        use tower::ServiceExt as _;

        let Some(base_url) = ["VM2API_TEST_PG_URL", "TEST_PG_URL"].iter().find_map(|k| {
            std::env::var(k)
                .ok()
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        }) else {
            eprintln!("skip: VM2API_TEST_PG_URL not set");
            return;
        };

        let schema = format!(
            "p0_keys_patch_inv_{}_{}",
            std::process::id(),
            crate::jscompat_local::now_ms() % 1_000_000
        );
        let admin = gateway_store::build_pg_pool(&base_url, 2).expect("admin pool");
        admin
            .get()
            .await
            .expect("admin conn")
            .batch_execute(&format!(r#"CREATE SCHEMA "{schema}""#))
            .await
            .expect("create schema");
        let sep = if base_url.contains('?') { '&' } else { '?' };
        let schema_url = format!("{base_url}{sep}options=-csearch_path%3D{schema}");
        vm2_store::migrations::apply_migrations(
            &gateway_store::StoreConfig {
                database_url: Some(schema_url.clone()),
                ..Default::default()
            },
            &vm2_store::migrations::MigrateOptions {
                source: vm2_store::migrations::MigrationSource::Embedded,
                lock_scope: vm2_store::migrations::LockScope::Schema,
                ..Default::default()
            },
        )
        .await
        .expect("migrate");

        let pool = gateway_store::build_pg_pool(&schema_url, 4).expect("pool");
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool.clone()),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        );

        let now_iso = crate::jscompat_local::iso_from_ms(store.now_ms());
        {
            let c = pool.get().await.expect("seed conn");
            c.execute(
                "INSERT INTO scheduler_pools (
                    id, slug, name, description, enabled, provider_scope, created_at, updated_at
                 ) VALUES (
                    'pool-strict-1', 'pool-strict-1', 'Strict Pool 1', '', 1, 'mixed', $1, $1
                 )",
                &[&now_iso],
            )
            .await
            .expect("seed pool");
            c.execute(
                "INSERT INTO api_keys (
                    id, name, key, status, max_concurrency, created_at, updated_at,
                    key_hash, key_prefix, key_suffix, user_id, group_type,
                    default_pool_id, vm_pool_id, pool_binding_mode
                 ) VALUES (
                    'k-strict-1', 'Strict Key', 'sk-vm-strict-0001', 'active', 10, $1, $1,
                    'hash-strict-1', 'sk-vm-', '0001', NULL, 'all',
                    'pool-strict-1', NULL, 'strict_pool'
                 )",
                &[&now_iso],
            )
            .await
            .expect("seed api_key");
            c.execute(
                "INSERT INTO api_key_pool_bindings (api_key_id, pool_id, is_default, created_at)
                 VALUES ('k-strict-1', 'pool-strict-1', 1, $1)",
                &[&now_iso],
            )
            .await
            .expect("seed api_key_pool_bindings");
        }

        struct OneOpenAiSlot;
        #[async_trait::async_trait]
        impl crate::services::SlotDirectory for OneOpenAiSlot {
            async fn list_views(&self) -> Vec<Value> {
                vec![json!({
                    "id": "vm-openai-1",
                    "platform": "openai",
                    "kind": "codex",
                    "status": "running",
                })]
            }
            async fn reclaim_assigned(&self, _owner_user_id: &str) -> Result<Vec<String>, String> {
                Ok(Vec::new())
            }
        }

        let config = PanelConfig::from_env(Env::from_pairs([
            ("KIN_API_KEY", "sk-p0-keys-master"),
            ("VM2API_BACKEND_MODE", "afo"),
            ("VM2API_ADMIN_USER", "admin"),
            ("VM2API_ADMIN_PASSWORD", "test-pass-123"),
        ]));
        let mut panel = PanelData::new(store.clone(), Arc::new(OneOpenAiSlot));
        panel.default_key_concurrency = 17.;
        panel.key_snapshot = Some(Arc::new(|| {
            let account = json!({"node_key":"codex_vm:vm-openai-1","node_id":"vm-openai-1","node_type":"codex_vm","provider":"openai"});
            let channel = json!({"node_key":"api_endpoint:paid","node_id":"paid","node_type":"api_endpoint","provider":"openai"});
            serde_json::from_value(json!({"nodes":[account,channel],"pools":[
                {"id":"__virtual_codex__","members":[account]},
                {"id":"pool-strict-1","members":[account,channel]}
            ]}))
            .unwrap()
        }));
        let settings = MemorySettings::new();
        crate::store::SettingsStore::set(
            &settings,
            "afo_supplier_tags",
            &json!({"gemini:g-afo": {"supplier_id": "sup-1", "external_source": "afo"}}),
            &now_iso,
        )
        .await
        .expect("seed supplier tags");
        let state = PanelStateBuilder::new(
            config,
            Arc::new(settings),
            Arc::new(MemoryUsers::new()),
            Arc::new(MemorySessions::new()),
        )
        .data(panel)
        .build();
        let app = crate::app::panel_app(state.clone());

        // 1. Cold GET primes key_list_cache with strict_pool binding.
        let get_req = || {
            Request::builder()
                .method("GET")
                .uri("/api/panel/api-keys")
                .header("authorization", "Bearer sk-p0-keys-master")
                .body(Body::empty())
                .unwrap()
        };
        let (st1, cs1, _, b1) = read_res(app.clone().oneshot(get_req()).await.unwrap()).await;
        assert_eq!(st1, StatusCode::OK);
        assert_eq!(cs1, "miss");
        assert_eq!(b1["keys"][0]["id"], "k-strict-1");
        assert_eq!(b1["keys"][0]["pool_binding_mode"], "strict_pool");
        assert_eq!(b1["keys"][0]["default_pool_id"], "pool-strict-1");
        assert_eq!(b1["keys"][0]["allowed_pool_ids"], json!(["pool-strict-1"]));

        // 2. Second GET confirms cache is warm (`hit`).
        let (st2, cs2, _, b2) = read_res(app.clone().oneshot(get_req()).await.unwrap()).await;
        assert_eq!(st2, StatusCode::OK);
        assert_eq!(cs2, "hit");
        assert_eq!(b2["keys"][0]["pool_binding_mode"], "strict_pool");

        // 3. Admin PATCH changes scope (`group_type: "openai"`, `allowed_vms: ["vm-openai-1"]`),
        //    hitting #4674's `update_inner` branch that clears strict pool bindings into `legacy_scope`.
        let patch_req = Request::builder()
            .method("PATCH")
            .uri("/api/panel/api-keys/k-strict-1")
            .header("authorization", "Bearer sk-p0-keys-master")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::to_vec(&json!({
                    "group_type": "openai",
                    "allowed_vms": ["vm-openai-1"],
                }))
                .unwrap(),
            ))
            .unwrap();
        let (st_p, _, _, bp) = read_res(app.clone().oneshot(patch_req).await.unwrap()).await;
        assert_eq!(st_p, StatusCode::OK, "patch response: {bp}");
        assert_eq!(bp["item"]["group_type"], "openai");
        assert_eq!(bp["item"]["allowed_vms"], json!(["vm-openai-1"]));
        assert_eq!(bp["item"]["pool_binding_mode"], "legacy_scope");
        assert!(bp["item"]["default_pool_id"].is_null());
        assert_eq!(bp["item"]["allowed_pool_ids"], json!([]));

        // 4. Immediate GET must see cache invalidated (`miss`) and fresh cleared bindings.
        let (st3, cs3, _, b3) = read_res(app.clone().oneshot(get_req()).await.unwrap()).await;
        assert_eq!(st3, StatusCode::OK);
        assert_eq!(
            cs3, "miss",
            "PATCH /api/panel/api-keys/:id must invalidate key_list_cache via panel namespace"
        );
        assert_eq!(b3["keys"][0]["id"], "k-strict-1");
        assert_eq!(b3["keys"][0]["group_type"], "openai");
        assert_eq!(b3["keys"][0]["allowed_vms"], json!(["vm-openai-1"]));
        assert_eq!(b3["keys"][0]["pool_binding_mode"], "legacy_scope");
        assert!(b3["keys"][0]["default_pool_id"].is_null());
        assert_eq!(b3["keys"][0]["allowed_pool_ids"], json!([]));
        assert_eq!(b3["keys"][0]["scope_summary"]["kind"], "legacy");
        assert_eq!(
            b3["keys"][0]["scope_summary"]["conversion"]["accounts_added"],
            0
        );

        let send = |method: &str, path: &str, input: Value| {
            let request = Request::builder()
                .method(method)
                .uri(path)
                .header("authorization", "Bearer sk-p0-keys-master")
                .header("content-type", "application/json")
                .body(Body::from(input.to_string()))
                .unwrap();
            let app = app.clone();
            async move { read_res(app.oneshot(request).await.unwrap()).await }
        };
        let path = "/api/panel/api-keys";

        // AFO buyer keys may pin AFO-tagged Gemini environments on create and update; others stay 403.
        let buyer = |envs: Value| {
            json!({
                "name": "buyer-pins", "category": "oauth", "group_type": "gemini",
                "afo_key_role": "buyer", "afo_user_id": "u1", "allowed_gemini_envs": envs,
            })
        };
        let (status, _, _, denied) = send("POST", path, buyer(json!(["g-other"]))).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{denied}");
        let (status, _, _, made) = send("POST", path, buyer(json!(["g-afo"]))).await;
        assert_eq!(status, StatusCode::CREATED, "{made}");
        assert_eq!(made["item"]["owner_id"], "afo-buyer:u1");
        assert_eq!(made["item"]["allowed_gemini_envs"], json!(["g-afo"]));
        let pinned = format!("{path}/{}", made["item"]["id"].as_str().unwrap());
        let (status, _, _, renamed) = send("PATCH", &pinned, json!({"name": "renamed"})).await;
        assert_eq!(status, StatusCode::OK, "{renamed}");
        assert_eq!(renamed["item"]["allowed_gemini_envs"], json!(["g-afo"]));
        let widen = json!({"allowed_gemini_envs": ["g-afo", "g-other"]});
        let (status, _, _, denied) = send("PATCH", &pinned, widen).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{denied}");
        let (status, _, _, _) = send("DELETE", &pinned, json!({})).await;
        assert_eq!(status, StatusCode::OK);

        let (status, _, _, _) =
            send("POST", path, json!({"access_mode":"scoped","platforms":[]})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let payload = json!({
            "access_mode":"scoped", "platforms":["google","openai"],
            "allowed_pool_ids":["pool-strict-1"],
            "rate_limit_5h":2, "rate_limit_1d":3, "rate_limit_7d":4
        });
        let (status, _, _, created) = send("POST", path, payload).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let key = &created["item"];
        assert_eq!(key["access_mode"], "scoped");
        assert_eq!(key["scope_summary"]["account_count"], 1);
        assert_eq!(key["scope_summary"]["channel_count"], 1);
        assert_eq!(key["max_concurrency"], 17);
        assert_eq!(key["platforms"], json!(["google", "openai"]));
        assert_eq!(key["allowed_pool_ids"], json!(["pool-strict-1"]));
        assert!(key["default_pool_id"].is_null());
        let id = key["id"].as_str().unwrap();
        let token = key["key"].as_str().unwrap();
        let digest = hash_key("sk-p0-keys-master", token);
        let db = pool.get().await.unwrap();
        // Exact rollback lookup from LOAD_API_KEY_PG_BY_HASH_SQL before migration 061.
        assert!(
            db.query_opt(
                "SELECT id FROM api_keys k WHERE k.key_hash = $1 AND k.deleted_at IS NULL LIMIT 1",
                &[&digest]
            )
            .await
            .unwrap()
            .is_none()
        );
        use gateway_store::{
            AuthStore, AuthStoreConfig, GatewayAuthStore, GatewayCache, StoreDatabase,
        };
        let redis_url = std::env::var("VM2API_TEST_REDIS_URL")
            .ok()
            .filter(|s| !s.is_empty());
        let cache = Arc::new(
            GatewayCache::connect(gateway_store::GatewayCacheConfig {
                key_prefix: format!("{schema}:"),
                redis_url: redis_url.clone(),
                ..Default::default()
            })
            .await,
        );
        store
            .cache()
            .bridge_gateway(cache.clone(), StoreDatabase::Postgres(pool.clone()));
        let auth = GatewayAuthStore::new(
            StoreDatabase::Postgres(pool.clone()),
            cache.clone(),
            AuthStoreConfig {
                hash_secret: Some("sk-p0-keys-master".into()),
                ..Default::default()
            },
        );
        let loaded = auth.authenticate_api_key(token).await.unwrap().unwrap();
        assert_eq!(loaded.policy_str("access_mode"), Some("scoped"));
        assert_eq!(loaded.allowed_pool_ids, ["pool-strict-1"]);
        let cache_key = format!("apikey:auth:v2:{digest}");
        let cached = cache.get_l1_raw(&cache_key).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&cached).unwrap()["v"], 3);
        assert_eq!(
            auth.authenticate_api_key(token)
                .await
                .unwrap()
                .unwrap()
                .allowed_pool_ids,
            loaded.allowed_pool_ids
        );
        assert!(Arc::ptr_eq(&cached, &cache.get_l1_raw(&cache_key).unwrap()));
        if redis_url.is_some() {
            assert!(cache.delete_l1(&cache_key));
            let before = cache.l2_hit_count();
            let hit = auth.authenticate_api_key(token).await.unwrap().unwrap();
            assert_eq!(hit.allowed_pool_ids, loaded.allowed_pool_ids);
            assert_eq!(cache.l2_hit_count(), before + 1);
        }
        let (_, _, _, default_created) = send("POST", path, json!({"access_mode":"all"})).await;
        let default_id = default_created["item"]["id"].as_str().unwrap();
        let default_token = default_created["item"]["key"].as_str().unwrap();
        let default_url = format!("{path}/{default_id}");
        let legacy_lookup = async |plain: &str| {
            let digest = hash_key("sk-p0-keys-master", plain);
            let row = db.query_opt("SELECT pool_binding_mode,category,group_type,default_pool_id FROM api_keys WHERE key_hash=$1 AND deleted_at IS NULL LIMIT 1", &[&digest]).await.unwrap()?;
            assert_eq!(row.get::<_, String>(0), "legacy_scope");
            assert_eq!(row.get::<_, String>(1), "oauth");
            assert_eq!(row.get::<_, String>(2), "all");
            assert!(row.get::<_, Option<String>>(3).is_none());
            Some(())
        };
        assert!(legacy_lookup(default_token).await.is_some());
        // Legacy JEV grants every member of a trusted downgrade pool, including channels.
        db.batch_execute(r#"INSERT INTO settings(key,value) VALUES ('risk_audit_policy','{"downgrade_pool":"pool-strict-1"}')
              ON CONFLICT(key) DO UPDATE SET value=EXCLUDED.value"#).await.unwrap();
        assert!(legacy_lookup(default_token).await.is_some());
        db.batch_execute(
            "INSERT INTO scheduler_pool_members(pool_id,node_type,node_id,created_at,updated_at)
            VALUES ('pool-strict-1','api_endpoint','paid','now','now')",
        )
        .await
        .unwrap();
        assert!(legacy_lookup(default_token).await.is_none());
        assert_eq!(
            auth.authenticate_api_key(default_token)
                .await
                .unwrap()
                .unwrap()
                .policy_str("access_mode"),
            Some("all")
        );
        db.batch_execute("DELETE FROM settings WHERE key='risk_audit_policy'")
            .await
            .unwrap();
        assert!(legacy_lookup(default_token).await.is_some());
        let user_patch = |id: &str, patch: Value| {
            update_key(
                State(state.clone()),
                Extension(session_auth("alice", "user", "u-a")),
                Extension(meta_with("", None)),
                Path(id.to_owned()),
                Body::from(patch.to_string()),
            )
        };
        db.execute(
            "UPDATE api_keys SET user_id='u-a' WHERE id IN ($1,$2)",
            &[&id, &default_id],
        )
        .await
        .unwrap();
        let renamed = user_patch(id, json!({"name":"alice"})).await;
        let (_, _, _, all) = read_res(user_patch(default_id, json!({"name":"all"})).await).await;
        assert_eq!(renamed.status(), StatusCode::OK);
        assert_eq!(all["item"]["access_mode"], "all");
        assert_eq!(all["item"]["platforms"], json!([]));
        let (_, _, _, renamed) = read_res(renamed).await;
        assert_eq!(renamed["item"]["platforms"], key["platforms"]);
        assert_eq!(renamed["item"]["allowed_pool_ids"], key["allowed_pool_ids"]);
        assert_eq!(
            user_patch(id, json!({"platforms":["openai"]}))
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
        db.execute(
            "UPDATE api_keys SET user_id=NULL WHERE id IN ($1,$2)",
            &[&id, &default_id],
        )
        .await
        .unwrap();
        let default_auth = async || {
            auth.authenticate_api_key(default_token)
                .await
                .unwrap()
                .unwrap()
        };
        assert_eq!(default_auth().await.policy_str("access_mode"), Some("all"));
        for (patch, rollback) in [
            (
                json!({"access_mode":"scoped","platforms":["openai"]}),
                false,
            ),
            (json!({"access_mode":"all"}), true),
            (json!({"allowed_pool_ids":["pool-strict-1"]}), false),
            (json!({"allowed_pool_ids":[]}), true),
        ] {
            let (status, _, _, saved) = send("PATCH", &default_url, patch).await;
            assert_eq!(status, StatusCode::OK, "{saved}");
            assert_eq!(legacy_lookup(default_token).await.is_some(), rollback);
            let fresh = default_auth().await;
            assert_eq!(
                json!(fresh.policy_str("access_mode")),
                saved["item"]["access_mode"]
            );
            assert_eq!(
                json!(fresh.allowed_pool_ids),
                saved["item"]["allowed_pool_ids"]
            );
        }
        for bind in [true, false, true] {
            store
                .scheduler_pools()
                .change_resource_binding(default_id, "pool-strict-1", bind, true)
                .await
                .unwrap()
                .publish(store.cache().as_ref());
            assert_eq!(legacy_lookup(default_token).await.is_some(), !bind);
            assert_eq!(
                default_auth().await.allowed_pool_ids.len(),
                usize::from(bind)
            );
        }
        let url = format!("{path}/{id}");
        let (status, _, _, saved) = send(
            "PATCH",
            &url,
            json!({"name":"renamed","group_id":1,"expires_at":"2030-01-01T00:00:00Z"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{saved}");
        assert_eq!(saved["item"]["name"], "renamed");
        assert_eq!(saved["item"]["platforms"], key["platforms"]);
        assert_eq!(saved["item"]["rate_limit_7d"].as_f64(), Some(4.0));
        let (status, _, _, _) =
            send("PATCH", &url, json!({"platforms":[],"allowed_pool_ids":[]})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _, _, _) = send("PATCH", &url, json!({"platforms":[]})).await;
        assert_eq!(status, StatusCode::OK);
        let pool_only = auth.authenticate_api_key(token).await.unwrap().unwrap();
        assert_eq!(pool_only.allowed_pool_ids, ["pool-strict-1"]);
        assert!(pool_only.policy_string_list("platforms").is_empty());
        store
            .scheduler_pools()
            .change_resource_binding(id, "pool-strict-1", false, false)
            .await
            .unwrap()
            .publish(store.cache().as_ref());
        let empty = auth.authenticate_api_key(token).await.unwrap().unwrap();
        assert!(empty.allowed_pool_ids.is_empty());
        assert_eq!(empty.policy_str("access_mode"), Some("scoped"));
        assert!(empty.policy_string_list("platforms").is_empty());
        store
            .scheduler_pools()
            .change_resource_binding(id, "pool-strict-1", true, true)
            .await
            .unwrap()
            .publish(store.cache().as_ref());
        db.execute("INSERT INTO scheduler_pools(id,slug,name,created_at,updated_at) VALUES('target','target','target','now','now')", &[]).await.unwrap();
        // Exercise a legacy key in the same migration as the two resource-scoped keys.
        db.batch_execute(
            "INSERT INTO api_keys(id,name,key,status,max_concurrency,created_at,updated_at,key_hash,key_prefix,key_suffix,group_type,vm_pool_id)
             VALUES ('legacy-direct','legacy','legacy-test','active',1,'now','now','legacy-test','leg','test','all','pool-strict-1')",
        ).await.unwrap();
        let pools = store.scheduler_pools();
        assert_eq!(pools.count_bound_keys("pool-strict-1").await.unwrap(), 3);
        assert!(matches!(
            pools.remove_with_options("pool-strict-1", false, None).await,
            Err(e) if e.code() == Some("scheduler_pool_in_use")
        ));
        assert!(matches!(
            pools.change_legacy_binding(id, "target", true, true, None).await,
            Err(e) if e.code() == Some("key_config_conflict")
        ));
        store
            .scheduler_pools()
            .force_remove("pool-strict-1", Some("target"))
            .await
            .unwrap()
            .publish(store.cache().as_ref());
        let after_delete = auth.authenticate_api_key(token).await.unwrap().unwrap();
        assert!(after_delete.allowed_pool_ids.is_empty());
        assert!(after_delete.default_bound_pool_id().is_none());
        assert!(legacy_lookup(token).await.is_none());
        assert!(legacy_lookup(default_token).await.is_some());
        assert!(default_auth().await.allowed_pool_ids.is_empty());
        let migrated = pools.list_bindings_by_key("legacy-direct").await.unwrap();
        assert_eq!(migrated.len(), 1);
        assert_eq!(migrated[0].pool_id, "target");
        assert!(migrated[0].is_default);
        for bind in [false, true, false] {
            let bindings = pools
                .change_legacy_binding("legacy-direct", "target", bind, true, None)
                .await
                .unwrap()
                .publish(store.cache().as_ref());
            assert_eq!(bindings.len(), usize::from(bind));
        }
        let (status, _, _, rotated) =
            send("POST", &format!("{default_url}/rotate"), json!({})).await;
        assert_eq!(status, StatusCode::OK, "{rotated}");
        assert!(
            legacy_lookup(rotated["item"]["key"].as_str().unwrap())
                .await
                .is_some()
        );
        assert!(
            auth.authenticate_api_key(default_token)
                .await
                .unwrap()
                .is_none()
        );
        let (status, _, _, converted) = send(
            "PATCH",
            "/api/panel/api-keys/k-strict-1",
            json!({"access_mode":"all"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{converted}");
        assert_eq!(converted["item"]["scope_summary"]["channel_count"], 0);
        assert_eq!(converted["item"]["scope_summary"]["account_count"], 1);
        // Scope preview: same numbers as the saved summary, owner-checked, no side effects.
        let preview = "/api/panel/api-keys/scope-preview";
        for selection in [
            json!({"access_mode":"all"}),
            json!({"access_mode":"scoped","platforms":["openai"]}),
            json!({"access_mode":"scoped","platforms":["google"]}),
            json!({"access_mode":"scoped","platforms":[],"allowed_pool_ids":["target"]}),
        ] {
            let mut query = selection.clone();
            query["key_id"] = json!(id);
            query["platforms"] = selection.get("platforms").cloned().unwrap_or(json!([]));
            query["allowed_pool_ids"] = selection
                .get("allowed_pool_ids")
                .cloned()
                .unwrap_or(json!([]));
            let (status, _, _, seen) = send("POST", preview, query.clone()).await;
            assert_eq!(status, StatusCode::OK, "{seen}");
            query.as_object_mut().unwrap().remove("key_id");
            let (status, _, _, saved) = send("PATCH", &url, query).await;
            assert_eq!(status, StatusCode::OK, "{saved}");
            for field in ["account_count", "channel_count"] {
                assert_eq!(
                    seen[field], saved["item"]["scope_summary"][field],
                    "{selection}"
                );
            }
        }
        let (status, _, _, empty) = send(
            "POST",
            preview,
            json!({"access_mode":"scoped","platforms":[]}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{empty}");
        assert_eq!(empty["account_count"], 0);
        assert_eq!(
            empty["platforms"],
            json!({"anthropic":0,"openai":1,"google":0})
        );
        let _ = read_res(app.clone().oneshot(get_req()).await.unwrap()).await;
        send("POST", preview, json!({"access_mode":"all"})).await;
        let (_, cache, _, _) = read_res(app.clone().oneshot(get_req()).await.unwrap()).await;
        assert_eq!(cache, "hit", "a preview must not clear the key list cache");
        let as_user = |input: Value| {
            resources::preview(
                State(state.clone()),
                Extension(session_auth("alice", "user", "u-a")),
                Body::from(input.to_string()),
            )
        };
        assert_eq!(
            as_user(json!({"key_id":id,"access_mode":"all"}))
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
        let (status, _, _, own) =
            read_res(as_user(json!({"access_mode":"all","owner_id":"u-b"})).await).await;
        assert_eq!(status, StatusCode::OK, "{own}");
        assert!(own["account_count"].is_null(), "unknown owner role: {own}");
        assert_eq!(own["platforms"], json!({"anthropic":null,"openai":null}));
        let reset = json!({"access_mode":"all","platforms":[],"allowed_pool_ids":[]});
        assert_eq!(send("PATCH", &url, reset).await.0, StatusCode::OK);
        // Fail after the key row has been written, inside the binding INSERT.
        db.batch_execute("ALTER TABLE api_key_pool_bindings ADD CHECK (pool_id <> 'target')")
            .await
            .unwrap();
        let fail =
            json!({"name":"must roll back", "access_mode":"all", "allowed_pool_ids":["target"]});
        assert!(!send("POST", path, fail.clone()).await.0.is_success());
        assert!(!send("PATCH", &url, fail).await.0.is_success());
        assert!(
            db.query_opt("SELECT id FROM api_keys WHERE name='must roll back'", &[])
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store
                .api_keys()
                .get_by_id(id)
                .await
                .unwrap()
                .unwrap()
                .name
                .as_deref(),
            Some("renamed")
        );

        let mut buyer = json!({"afo_key_role":"buyer", "afo_user_id":"test-buyer", "format":"api"});
        assert_eq!(
            send("PATCH", &url, buyer.clone()).await.0,
            StatusCode::CONFLICT
        );
        buyer["access_mode"] = json!("all");
        assert_eq!(
            send("POST", path, buyer.clone()).await.0,
            StatusCode::CONFLICT
        );
        buyer.as_object_mut().unwrap().remove("access_mode");
        let (status, _, _, result) = send("POST", path, buyer).await;
        assert_eq!(status, StatusCode::CREATED);
        let buyer_url = format!("{path}/{}", result["item"]["id"].as_str().unwrap());
        assert_eq!(
            send("PATCH", &buyer_url, json!({"access_mode":"all"}))
                .await
                .0,
            StatusCode::CONFLICT
        );
        let (status, _, _, saved) = send("PATCH", &buyer_url, json!({"quota_usd":42})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(saved["item"]["afo_key_role"], "buyer");
        assert_eq!(saved["item"]["category"], "api");
        assert_eq!(saved["item"]["quota_usd"].as_f64(), Some(42.0));
        assert!(saved["item"]["access_mode"].is_null());

        if let Ok(c) = admin.get().await {
            let _ = c
                .batch_execute(&format!(r#"DROP SCHEMA IF EXISTS "{schema}" CASCADE"#))
                .await;
        }
    }
}
