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
use hmac::{Hmac, Mac};
use http::{HeaderValue, StatusCode, header};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use vm2_store::repos::api_keys::{ApiKeyRecord, ImageWrite, KeyScopePhase};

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

pub fn hash_key(secret: &str, token: &str) -> String {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(secret.as_bytes())
        .unwrap_or_else(|_| unreachable!("HMAC accepts keys of any length"));
    mac.update(token.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

fn generate_api_key() -> String {
    format!(
        "{KEY_PREFIX}{}",
        hex::encode(crate::jscompat_local::random_bytes::<32>())
    )
}

fn slice_start(s: &str, n: usize) -> String {
    crate::jscompat_local::js_slice_utf16(s, n).to_owned()
}
fn slice_end(s: &str, n: usize) -> String {
    let units: Vec<u16> = s.encode_utf16().collect();
    let start = units.len().saturating_sub(n);
    String::from_utf16_lossy(&units[start..])
}

pub fn mask_api_key(key: &str) -> String {
    if js_len(key) <= 12 {
        return format!("{}…", slice_start(key, 4));
    }
    format!("{}…{}", slice_start(key, 8), slice_end(key, 4))
}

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
        o.retain(|k, _| ApiKeyRecord::COLUMNS.contains(&k.as_str()));
    }
    serde_json::from_value(v).ok()
}

fn or_default(rec: &Value, k: &str, fallback: Value) -> Value {
    match get(rec, k) {
        None | Some(Value::Null) => fallback,
        Some(v) => v.clone(),
    }
}

fn or_zero(rec: &Value, k: &str) -> Value {
    let v = get(rec, k);
    if truthy(v) {
        v.cloned().unwrap_or(json!(0))
    } else {
        json!(0)
    }
}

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

fn index_bindings(
    bindings: &[vm2_store::repos::scheduler_pools::KeyPoolBinding],
) -> HashMap<&str, Vec<&vm2_store::repos::scheduler_pools::KeyPoolBinding>> {
    let mut index = HashMap::<&str, Vec<_>>::new();
    for binding in bindings {
        // Preserve SQL order: legacy keys fall back to the first allowed pool.
        index.entry(&binding.api_key_id).or_default().push(binding);
    }
    index
}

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
    let start = std::time::Instant::now();
    let by_key = index_bindings(&bindings);
    let projected: Vec<_> = items
        .into_iter()
        .map(|mut item| {
            let id = js_string(item.get("id"));
            let raw = raw_by_id.get(&id);
            let mine = by_key.get(id.as_str()).map(Vec::as_slice).unwrap_or_default();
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
        .collect();
    tracing::debug!(
        target: "panel_read",
        operation = "key_pool_projection",
        rows = projected.len(),
        bindings = bindings.len(),
        projection_us = start.elapsed().as_micros() as u64,
        "panel read phases"
    );
    projected
}

fn data_of(state: &PanelState) -> Result<&PanelData, NoData> {
    state.data.as_ref().ok_or(NoData)
}

fn not_found() -> Response {
    json(
        StatusCode::NOT_FOUND,
        &json!({ "ok": false, "error": { "message": "api key not found" } }),
    )
}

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

fn panel_owns_key(auth: &AuthContext, rec: &Value) -> bool {
    let owner = normalize_owner_id(get(rec, "user_id"));
    panel_owns_row(auth, rec["key_mode"] == "image_only", owner.as_deref())
}

fn panel_owns_row(auth: &AuthContext, image_only: bool, owner: Option<&str>) -> bool {
    if image_only && !image::admin(auth) {
        return false;
    }
    if is_delegated(auth) {
        return true;
    }
    let owner = owner.map(js_trim).filter(|s| !s.is_empty());
    if matches!(auth.kind, crate::auth::AuthKind::Master) {
        return owner.is_none();
    }
    let user = auth
        .user_id
        .as_deref()
        .map(js_trim)
        .filter(|s| !s.is_empty());
    user.is_some() && owner == user
}

async fn load(data: &PanelData, id: &str) -> Result<Option<Value>, Box<Response>> {
    data.store
        .api_keys()
        .get_by_id(id)
        .await
        .map(|r| r.as_ref().map(rec_json))
        .map_err(|_| Box::new(crate::response::internal_error()))
}

async fn owned(data: &PanelData, auth: &AuthContext, id: &str) -> Result<Value, Box<Response>> {
    match load(data, id).await? {
        Some(rec) if panel_owns_key(auth, &rec) => Ok(rec),
        _ => Err(Box::new(not_found())),
    }
}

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
            code:
                code @ ("image_billing_inflight"
                | "image_key_binding_conflict"
                | "image_config_conflict"),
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

fn category_text(v: Option<&Value>) -> String {
    if truthy(v) {
        js_trim(&js_string(v)).to_lowercase()
    } else {
        String::new()
    }
}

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

fn clamp_int(v: Option<&Value>, min: f64, max: f64, fallback: Value) -> Value {
    let n = to_number(v);
    if !n.is_finite() {
        return fallback;
    }
    num(n.floor().clamp(min, max))
}

fn num(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9.0e15 {
        json!(n as i64)
    } else {
        json!(n)
    }
}

fn non_neg(v: Option<&Value>) -> Value {
    let n = to_number(v);
    let n = if n.is_nan() || n == 0.0 { 0.0 } else { n };
    num(n.max(0.0))
}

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

pub fn compute_etag(v: &Value) -> String {
    let digest = Sha256::digest(stable_stringify(v).as_bytes());
    format!("\"{}\"", &hex::encode(digest)[..32])
}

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

async fn list_keys(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let data = match data_of(&state) {
        Ok(d) => d,
        Err(e) => return e.into_response(),
    };
    list_keys_with_loader(data, &auth, &meta, |data, auth, filter_owner| async move {
        build_key_list(&data, &auth, filter_owner.as_deref()).await
    })
    .await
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
        ks::normalize_key_owner_id(
            search_param(&meta.search, "owner_id")
                .map(Value::String)
                .as_ref(),
        )
    } else {
        None
    };
    let bypass = search_param(&meta.search, "refresh").as_deref() == Some("1");
    let cache_params = json!({
        "delegated": is_delegated(auth),
        "apiKeyKind": if auth.has_api_key_kind() { json!("master") } else { Value::Null },
        "role": ident.role.as_str(),
        "panelUserId": normalize_owner_id(auth.user_id.as_ref().map(|s| json!(s)).as_ref()),
        "filterOwner": filter_owner,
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

async fn build_key_list(
    data: &PanelData,
    auth: &AuthContext,
    filter_owner: Option<&str>,
) -> Result<Value, NoData> {
    let live_inflight = data.key_inflight.live_inflight_by_key();
    let rows = data
        .store
        .api_keys()
        .panel_keys(None)
        .await
        .map_err(|_| NoData)?;
    let mut legacy_names: Option<HashMap<String, String>> = None;
    let started = std::time::Instant::now();
    let mut legacy_wait = std::time::Duration::ZERO;
    let mut raw_by_id = HashMap::new();
    let mut mine = Vec::new();
    for (r, pools) in &rows {
        // Enforce ownership before serializing rows so other tenants' secrets are never materialized.
        if !panel_owns_row(auth, r.key_mode == "image_only", r.user_id.as_deref()) {
            continue;
        }
        let rec = rec_json(r);
        let mut view = public_key_view(&rec, false, data);
        if r.key_mode == "image_only" {
            image::add_policy(&mut view, r, pools);
        }
        if let Some(f) = filter_owner {
            if ks::normalize_key_owner_id(view.get("owner_id")).as_deref() != Some(f) {
                continue;
            }
        }
        let inflight = data
            .key_inflight
            .process_inflight(&r.id)
            .max(live_inflight.get(&r.id).copied().unwrap_or(0));
        view.insert("inflight".into(), json!(inflight));
        if let Some(pool) = view.get("vm_pool_id").filter(|v| truthy(Some(v))).cloned() {
            if legacy_names.is_none() {
                let mut m = HashMap::new();
                let lookup = std::time::Instant::now();
                if let Ok(pools) = data.store.vm_pools().list().await {
                    for p in pools {
                        m.insert(p.id, p.name);
                    }
                }
                legacy_names = Some(m);
                legacy_wait = lookup.elapsed();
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
    tracing::debug!(
        target: "panel_read",
        operation = "key_public_view",
        rows = rows.len(),
        matched = mine.len(),
        legacy_lookup_us = legacy_wait.as_micros() as u64,
        projection_us = started.elapsed().saturating_sub(legacy_wait).as_micros() as u64,
        "panel read phases"
    );
    let keys = enrich_with_pools(data, mine, &raw_by_id).await;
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

async fn reset_quota(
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
    match apply_update(data, &rec, &json!({ "reset_quota": true }), None).await {
        Ok(Some(updated)) => json(
            StatusCode::OK,
            &json!({ "ok": true, "item": Value::Object(public_key_view(&updated, false, data)) }),
        ),
        Ok(None) => not_found(),
        Err(e) => key_failure(e, None),
    }
}

fn prepare_key_write(
    state: &PanelState,
    data: &PanelData,
    auth: &AuthContext,
    existing: Option<&Value>,
    body: &mut Value,
    deleting: bool,
) -> Result<PanelData, KeyError> {
    let mut prepared = data.clone();
    if let Some(ext) = &state.extension
        && let Some(hook) = ext.prepare_key(
            crate::ext::KeyWriteContext {
                auth,
                existing,
                deleting,
            },
            body,
        )?
    {
        prepared.store = data.store.with_key_hook(hook);
    }
    Ok(prepared)
}

async fn delete_key(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Extension(meta): Extension<RequestMeta>,
    Path(id): Path<String>,
) -> Response {
    let data = match data_of(&state) {
        Ok(d) => d,
        Err(e) => return e.into_response(),
    };
    let current = match owned(data, &auth, &id).await {
        Ok(r) => r,
        Err(r) => return *r,
    };
    let data = match prepare_key_write(&state, data, &auth, Some(&current), &mut Value::Null, true)
    {
        Ok(d) => d,
        Err(e) => return key_failure(e, None),
    };
    let repo = data.store.api_keys();
    let deleted = if is_delegated(&auth) && current["key_mode"] == "image_only" {
        let (key, pools) = match repo.panel_keys(Some(&id)).await {
            Ok(mut keys) => match keys.pop() {
                Some(row) => row,
                None => return not_found(),
            },
            Err(_) => return key_failure(image::unavailable(), None),
        };
        let version = key.image_config_version(&pools);
        if let Err(e) = image::check_version(&state, &auth, &version, meta.headers.get("if-match"))
        {
            return key_failure(e, None);
        }
        repo.remove_with_version(&id, Some(&version)).await
    } else {
        repo.remove(&id).await
    };
    match deleted {
        Ok(true) => {}
        Ok(false) => return not_found(),
        Err(e @ vm2_store::StoreError::Rejected { .. }) => return key_failure(store_err(e), None),
        Err(_) => return crate::response::internal_error(),
    }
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
    let stored = repo
        .insert_with_bindings(&rec_t, binding.map(|b| b.allowed_pool_ids.as_slice()))
        .await
        .map_err(store_err)?
        .ok_or_else(|| KeyError::plain("insert returned no row"))?;
    Ok((stored, key))
}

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

async fn create_key(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    permissions: Option<Extension<crate::app::IntegrationPermissions>>,
    body: Body,
) -> Response {
    let data = match data_of(&state) {
        Ok(d) => d,
        Err(e) => return e.into_response(),
    };
    let scoped = scoped_data(data, permissions);
    let data = scoped.as_ref().unwrap_or(data);
    let mut body = match image::read_body(body).await {
        Ok(body) => body,
        Err(e) => return key_failure(e, None),
    };
    let prepared = match prepare_key_write(&state, data, &auth, None, &mut body, false) {
        Ok(d) => d,
        Err(e) => return key_failure(e, None),
    };
    let data = &prepared;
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

fn legacy_scope_allowed_vms(body: &Value, strict: bool) -> Option<Value> {
    if strict {
        Some(json!([]))
    } else {
        get(body, "allowed_vms").cloned()
    }
}

fn restore_member_pool_binding(scope: &mut Scope, current: &Value) {
    if truthy(get(current, "vm_pool_id")) {
        scope.vm_pool_id = get(current, "vm_pool_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        scope.allowed_vms.clear();
    }
}

async fn create_inner(
    state: &PanelState,
    data: &PanelData,
    auth: &AuthContext,
    admin: bool,
    body: &Value,
    input: &Value,
) -> Result<Response, KeyError> {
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
    if let Some(v) = legacy_scope_allowed_vms(body, strict) {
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
    let (latest, plain) =
        create_record(state, data, &Value::Object(create_in), binding.as_ref()).await?;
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
        .map(Value::Object)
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

async fn apply_update(
    data: &PanelData,
    current: &Value,
    patch: &Value,
    binding: Option<&PoolBinding>,
) -> Result<Option<Value>, KeyError> {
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
    if current["key_mode"] == "image_only" {
        let record = coerce_record(&Value::Object(rec))?;
        let updated = data
            .store
            .api_keys()
            .update_metadata(&record, p("reset_quota") == Some(&Value::Bool(true)))
            .await
            .map_err(store_err)?;
        return Ok(updated.as_ref().map(rec_json));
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
    let expected = coerce_record(current)?;
    let updated = data
        .store
        .api_keys()
        .update_with_bindings(
            &rec_t,
            reset_quota,
            binding.map(|b| b.allowed_pool_ids.as_slice()),
            Some(&expected),
        )
        .await
        .map_err(store_err)?;
    Ok(updated.as_ref().map(rec_json))
}

fn scoped_data(
    data: &PanelData,
    permissions: Option<Extension<crate::app::IntegrationPermissions>>,
) -> Option<PanelData> {
    let guard = permissions?.0.key_scope_guard?;
    Some(PanelData {
        store: data.store.with_key_scope_guard(guard),
        ..data.clone()
    })
}

async fn update_key(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Extension(meta): Extension<RequestMeta>,
    permissions: Option<Extension<crate::app::IntegrationPermissions>>,
    Path(id): Path<String>,
    body: Body,
) -> Response {
    let data = match data_of(&state) {
        Ok(d) => d,
        Err(e) => return e.into_response(),
    };
    let scoped = scoped_data(data, permissions);
    let data = scoped.as_ref().unwrap_or(data);
    // Derive the PATCH exclusively from one row + bindings snapshot. Bind both this read and
    // the dispatcher's earlier approval to the locked preimage, including for global editors.
    let mut snapshot_data;
    let (data, current, bound) = if is_delegated(&auth) {
        let (key, ids) = match data.store.api_keys().panel_keys(Some(&id)).await {
            Ok(mut rows) => match rows.pop() {
                Some(row) => row,
                None => return not_found(),
            },
            Err(_) => return crate::response::internal_error(),
        };
        let current = rec_json(&key);
        if !panel_owns_key(&auth, &current) {
            return not_found();
        }
        snapshot_data = data.clone();
        snapshot_data.store = data.store.with_key_edit_snapshot(key, ids.clone());
        (&snapshot_data, current, ids)
    } else {
        // Read before the row, so that a later change to either is noticed under the lock.
        let pools = data.store.scheduler_pools().list_bindings_by_key(&id).await;
        let Ok(pools) = pools else {
            return crate::response::internal_error();
        };
        let current = match owned(data, &auth, &id).await {
            Ok(r) => r,
            Err(r) => return *r,
        };
        let ids = pools.into_iter().map(|b| b.pool_id).collect();
        (data, current, ids)
    };
    let mut body = match image::read_body(body).await {
        Ok(body) => body,
        Err(e) => return key_failure(e, None),
    };
    let prepared = match prepare_key_write(&state, data, &auth, Some(&current), &mut body, false) {
        Ok(d) => d,
        Err(e) => return key_failure(e, None),
    };
    let data = &prepared;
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
        // Legacy quota-only USD PATCH cannot alter model or price policy.
        if !is_delegated(&auth)
            && body.as_object().is_some_and(|map| map.len() == 1)
            && body["quota"].as_f64().is_some_and(|v| v >= 0.)
            && meta.headers.get("if-match").is_none()
        {
            return match apply_update(data, &current, &body, None).await {
                Ok(Some(updated)) => {
                    data.key_list_cache.clear();
                    json(
                        StatusCode::OK,
                        &json!({"ok":true,"item":public_key_view(&updated,false,data)}),
                    )
                }
                Ok(None) => not_found(),
                Err(e) => key_failure(e, None),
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
    match update_inner(data, &auth, admin, &id, &current, &body, bound).await {
        Ok(r) => r,
        Err(e) => key_failure(e, None),
    }
}

async fn update_inner(
    data: &PanelData,
    auth: &AuthContext,
    admin: bool,
    id: &str,
    current: &Value,
    body: &Value,
    bound: Vec<String>,
) -> Result<Response, KeyError> {
    let (sched_ids, legacy_ids) = pool_exists_maps(data).await?;
    let sched_exists = |pid: &str| sched_ids.iter().any(|p| p == pid);
    let touches_binding = has_own(body, "pool_binding_mode")
        || has_own(body, "default_pool_id")
        || has_own(body, "allowed_pool_ids");
    let mut prepared;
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
    let body = if resource_edit && touches_scope {
        prepared = body.clone();
        resources::normalize(&mut prepared, admin, current, &bound, &sched_ids, false)?;
        &prepared
    } else {
        body
    };
    let binding = if resource_edit {
        (touches_binding || current["access_mode"].is_null())
            .then(|| resources::binding(body))
            .transpose()?
    } else if admin && touches_binding {
        ks::normalize_key_pool_binding_input(body, Some(current), &bound, true, &sched_exists)?
    } else {
        None
    };
    let mut input = normalize_panel_api_key_input(body, auth, admin);
    if resource_edit {
        input["user_id"] = current["user_id"].clone();
    }
    let tier = if admin {
        let mut t_in = body.as_object().cloned().unwrap_or_default();
        t_in.insert(
            "user_id".into(),
            get(current, "user_id").cloned().unwrap_or(Value::Null),
        );
        Some(ks::normalize_multi_tier_key_config(
            &Value::Object(t_in),
            true,
            Some(current),
        )?)
    } else {
        None
    };
    let effective_category = match &tier {
        Some(t) => t.category.clone(),
        None => match get(body, "category") {
            None | Some(Value::Null) => js_string(get(current, "category")),
            v => js_string(v),
        },
    };
    let eff_cat = js_trim(&effective_category).to_lowercase();
    let is_api = eff_cat == "api";
    let allows_endpoint = eff_cat == "api" || eff_cat == "all";
    if has_own(&input, "api_endpoint_id") {
        let prev = get(current, "api_endpoint_id")
            .and_then(Value::as_str)
            .map(js_trim)
            .filter(|s| !s.is_empty());
        let validated =
            validate_key_endpoint(data, get(&input, "api_endpoint_id"), allows_endpoint, prev)
                .await?;
        if let Some(o) = input.as_object_mut() {
            o.insert("api_endpoint_id".into(), json!(validated));
        }
    }
    let req_gt = ks::normalize_group_type(
        match get(body, "group_type") {
            None | Some(Value::Null) => get(current, "group_type"),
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
    if let Some(v) = legacy_scope_allowed_vms(body, strict) {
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
    let scope = ks::normalize_key_scope(&Value::Object(scope_in), true, Some(current), is_api)?;
    let vms = data.slots.list_views().await;
    let mut scope = scope;
    if let Some(sc) = scope.as_mut() {
        if !admin {
            restore_member_pool_binding(sc, current);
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
                let visible = key_scope_vms(&vms, ident.role.as_str(), auth.user_id.as_deref());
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
        let cur_tier = get(current, "permission_tier");
        let enforce = is_delegated(auth)
            || has_own(body, "permission_tier")
            || has_own(body, "owner_id")
            || has_own(body, "allowed_endpoints")
            || has_own(body, "allowed_gemini_envs")
            || has_own(body, "api_endpoint_id")
            || truthy(get(current, "owner_id"))
            || (truthy(cur_tier) && cur_tier != Some(&json!("platform")));
        if enforce {
            let mut merged = current.as_object().cloned().unwrap_or_default();
            for (k, v) in input.as_object().cloned().unwrap_or_default() {
                merged.insert(k, v);
            }
            let pick = |k: &str| -> Value {
                match get(&input, k) {
                    None | Some(Value::Null) => get(current, k).cloned().unwrap_or(Value::Null),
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
                    get(current, "vm_pool_id").cloned().unwrap_or(Value::Null)
                },
            );
            merged.insert(
                "api_endpoint_id".into(),
                if has_own(&input, "api_endpoint_id") {
                    get(&input, "api_endpoint_id")
                        .cloned()
                        .unwrap_or(Value::Null)
                } else {
                    get(current, "api_endpoint_id")
                        .cloned()
                        .unwrap_or(Value::Null)
                },
            );
            let policy = ks::key_tier_policy_from_record(Some(&Value::Object(merged)));
            let owner_scope = ks::owner_scope_from_api_key(
                policy.owner_id.as_deref(),
                get(current, "user_id"),
                &policy.permission_tier,
                auth.identity().role.as_str(),
            );
            let (endpoints, owners) =
                tokio::try_join!(api_endpoints_raw(data), gemini_owner_map(data))?;
            let default_pool = binding
                .as_ref()
                .and_then(|b| b.default_pool_id.clone())
                .or_else(|| {
                    get(current, "default_pool_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                });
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
            || truthy(get(current, "default_pool_id"))
            || truthy(get(current, "vm_pool_id"));
        (manual_change && bound).then(|| resources::legacy_binding(None, "legacy_scope"))
    };
    // The pools are written as one list. Do not undo what another edit made of it in between.
    let mut checked;
    let data = match &binding {
        Some(new) if !is_delegated(auth) => {
            let new = new.allowed_pool_ids.clone();
            let is = |now: &[String], ids: &[String]| {
                now.len() == ids.len() && now.iter().all(|id| ids.contains(id))
            };
            let guard = move |phase: KeyScopePhase, _: &ApiKeyRecord, now: &[String]| {
                !matches!(phase, KeyScopePhase::Locked) || is(now, &bound) || is(now, &new)
            };
            checked = data.clone();
            checked.store = data.store.with_key_scope_guard(std::sync::Arc::new(guard));
            &checked
        }
        _ => data,
    };
    let Some(latest) = apply_update(data, current, &input, binding.as_ref()).await? else {
        return Ok(not_found());
    };
    data.key_list_cache.clear();
    let rec_id = id.to_owned();
    let view = public_key_view(&latest, false, data);
    let raw = HashMap::from([(rec_id, latest)]);
    let item = enrich_with_pools(data, vec![view], &raw)
        .await
        .into_iter()
        .next()
        .map(Value::Object)
        .unwrap_or(Value::Null);
    Ok(json(StatusCode::OK, &json!({ "ok": true, "item": item })))
}

#[cfg(test)]
mod scope_equivalence_tests {
    use super::*;

    #[test]
    fn strict_pool_scope_drops_legacy_vm_pins() {
        let body = json!({"allowed_vms":["vm-foreign"]});
        assert_eq!(legacy_scope_allowed_vms(&body, true), Some(json!([])));
        assert_eq!(
            legacy_scope_allowed_vms(&body, false),
            Some(json!(["vm-foreign"]))
        );
    }

    #[test]
    fn member_pool_restore_drops_unvalidated_vm_pins() {
        let mut scope = Scope {
            group_type: "all".into(),
            allowed_vms: vec!["vm-foreign".into()],
            vm_pool_id: None,
        };
        restore_member_pool_binding(&mut scope, &json!({"vm_pool_id":"pool_a1b2c3d4"}));
        assert_eq!(scope.vm_pool_id.as_deref(), Some("pool_a1b2c3d4"));
        assert!(scope.allowed_vms.is_empty());
    }

    #[test]
    fn resource_scope_replaces_legacy_vm_pins() {
        let current = json!({"group_type":"openai","allowed_vms":["vm-openai-1"]});
        for mut body in [
            json!({"access_mode":"all"}),
            json!({"access_mode":"scoped","platforms":["openai"]}),
        ] {
            resources::normalize(&mut body, true, &current, &[], &[], false).unwrap();
            assert_eq!(body["allowed_vms"], json!([]));
            assert_eq!(body["group_type"], "all");
        }
        for preview in [false, true] {
            let mut mixed = json!({"access_mode":"all","allowed_vms":["vm-openai-1"]});
            let result = resources::normalize(&mut mixed, true, &current, &[], &[], preview);
            assert_eq!(result.unwrap_err().status, Some(400));
        }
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

    #[test]
    fn p1_list_owner_filter_matches_detail_for_each_scope() {
        for (kind, role) in [
            (AuthKind::Master, "admin"),
            (AuthKind::Integration, "user"),
            (AuthKind::Session, "user"),
            (AuthKind::Session, "admin"),
        ] {
            let mut auth = session_auth("actor", role, "u1");
            auth.kind = kind;
            for owner in [None, Some(""), Some(" u1 "), Some("u2"), Some("\u{feff}")] {
                for image_only in [false, true] {
                    let rec = json!({"user_id":owner,"key_mode":if image_only {"image_only"} else {"standard"}});
                    assert_eq!(
                        panel_owns_key(&auth, &rec),
                        panel_owns_row(&auth, image_only, owner)
                    );
                }
            }
        }
    }

    #[test]
    fn p1_bindings_keep_order_and_key_isolation() {
        let binding = |key: &str, pool: &str| vm2_store::repos::scheduler_pools::KeyPoolBinding {
            api_key_id: key.to_owned(),
            pool_id: pool.to_owned(),
            is_default: pool == "z",
            created_at: String::new(),
        };
        let rows = [binding("k1", "z"), binding("k2", "b"), binding("k1", "a")];
        let index = index_bindings(&rows);
        assert_eq!(index["k1"], vec![&rows[0], &rows[2]]);
        assert_eq!(index["k2"], vec![&rows[1]]);
        assert!(!index.contains_key("missing"));
    }

    #[tokio::test]
    async fn p1_peer_write_and_reconnect_invalidate_key_list() {
        let data = make_panel_data(ManualClock::new(1_760_000_000_000));
        let auth = session_auth("alice", "user", "u1");
        let meta = meta_with("", None);
        let read = || {
            list_keys_with_loader(&data, &auth, &meta, |_, _, _| async {
                Ok(key_payload("key"))
            })
        };
        assert_eq!(read_res(read().await).await.1, "miss");
        let hub = data.store.cache();
        hub.apply_remote(r#"{"origin":"peer","prefixes":["dash:other:"]}"#);
        assert_eq!(read_res(read().await).await.1, "hit");
        hub.apply_remote(r#"{"origin":"peer","prefixes":["dash:panel:"]}"#);
        assert_eq!(read_res(read().await).await.1, "miss");
        hub.clear_all_local("redis_recovered");
        assert_eq!(read_res(read().await).await.1, "miss");
    }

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
            scope: None,
            kind: AuthKind::Session,
            user: Some(user.to_owned()),
            role: Some(role.to_owned()),
            user_id: Some(user_id.to_owned()),
            vm_create_quota: Some(0.0),
            buyer_owner: None,
            token: String::new(),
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

        let (_, cs_byp, _, body_byp) = read_res(
            list_keys_with_loader(&data, &user_a, &meta_bypass, |_, _, _| async {
                Ok(key_payload("a-v3-bypass"))
            })
            .await,
        )
        .await;
        assert_eq!(cs_byp, "bypass");
        assert_eq!(body_byp["keys"][0]["id"], "a-v3-bypass");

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

    /// Every request has read the key before any of them writes it.
    #[tokio::test]
    async fn concurrent_edits_keep_each_change_and_reject_the_same_setting() {
        use crate::config::{Env, PanelConfig};
        use crate::state::PanelStateBuilder;
        use crate::store::{MemorySessions, MemorySettings, MemoryUsers};
        use axum::body::Body;
        use tower::ServiceExt as _;

        let Some(url) = gateway_store::test_pg_url() else {
            eprintln!("skip: VM2API_TEST_PG_URL not set");
            return;
        };
        let nanos = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos();
        let schema = format!("p0_keys_race_{}_{nanos}", std::process::id());
        let sep = if url.contains('?') { '&' } else { '?' };
        let url = format!("{url}{sep}options=-csearch_path%3D{schema}");
        let pool = gateway_store::build_pg_pool(&url, 8).unwrap();
        let db = pool.get().await.unwrap();
        db.batch_execute(&format!("CREATE SCHEMA {schema}"))
            .await
            .unwrap();
        vm2_store::migrations::apply_migrations(
            &gateway_store::StoreConfig {
                database_url: Some(url),
                ..Default::default()
            },
            &vm2_store::migrations::MigrateOptions {
                source: vm2_store::migrations::MigrationSource::Embedded,
                lock_scope: vm2_store::migrations::LockScope::Schema,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool.clone()),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        );
        let app = crate::app::panel_app(
            PanelStateBuilder::new(
                PanelConfig::from_env(Env::from_pairs([("KIN_API_KEY", "sk-p0-keys-master")])),
                Arc::new(MemorySettings::new()),
                Arc::new(MemoryUsers::new()),
                Arc::new(MemorySessions::new()),
            )
            .data(PanelData::new(store.clone(), Arc::new(NoSlots)))
            .build(),
        );
        let patch = |body: Value| ("PATCH", "", body);
        let disable = || patch(json!({"status":"disabled"}));
        let rename = |name: &str| patch(json!({"name":name}));
        let race = async |seed: &str, meanwhile: &str, requests: Vec<(&str, &str, Value)>| {
            db.batch_execute(&format!(
                "DELETE FROM api_key_pool_bindings; DELETE FROM api_keys;
                 INSERT INTO api_keys(id,name,key,key_hash,status,quota,quota_used,updated_at)
                 VALUES ('k','before','hmac:fixture','fixture','active',10,4,'2020-01-01');
                 {seed}"
            ))
            .await
            .unwrap();
            let holder = pool.get().await.unwrap();
            holder
                .batch_execute("BEGIN; SELECT 1 FROM api_keys WHERE id='k' FOR UPDATE")
                .await
                .unwrap();
            let pid = holder.query_one("SELECT pg_backend_pid()", &[]).await;
            let pid: i32 = pid.unwrap().get(0);
            let mut replies = Vec::new();
            for (method, action, body) in requests {
                let request = http::Request::builder()
                    .method(method)
                    .uri(format!("/api/panel/api-keys/k{action}"))
                    .header("authorization", "Bearer sk-p0-keys-master")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap();
                replies.push(tokio::spawn(app.clone().oneshot(request)));
                // Queue it behind the ones before, so that they are served in this order.
                let queued = async || {
                    let sql = "WITH RECURSIVE queue(pid) AS (SELECT $1::int UNION
                                 SELECT a.pid FROM pg_stat_activity a
                                 JOIN queue q ON q.pid = ANY(pg_blocking_pids(a.pid)))
                               SELECT count(*) - 1 FROM queue";
                    let row = db.query_one(sql, &[&pid]).await.unwrap();
                    row.get::<_, i64>(0) as usize
                };
                while !replies.last().unwrap().is_finished() && queued().await < replies.len() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
            holder
                .batch_execute(&format!("{meanwhile}; COMMIT"))
                .await
                .unwrap();
            let mut results = Vec::new();
            for reply in replies {
                let (status, _, _, body) = read_res(reply.await.unwrap().unwrap()).await;
                results.push((status.as_u16(), body["error"]["code"].clone()));
            }
            let key = store.api_keys().get_by_id("k").await.unwrap().unwrap();
            (results, key)
        };
        let ok = || (200, Value::Null);
        let conflict = || (409, json!("key_config_conflict"));

        // The key stays disabled, whichever of the two is written last.
        for requests in [
            vec![disable(), rename("new")],
            vec![rename("new"), disable()],
        ] {
            let (results, key) = race("", "", requests).await;
            assert_eq!(results, [ok(), ok()]);
            assert_eq!(key.name.as_deref(), Some("new"));
            assert_eq!(key.status.as_deref(), Some("disabled"));
        }
        // Both change the name: the second is told, instead of undoing the first.
        let (results, key) = race("", "", vec![rename("a"), rename("b")]).await;
        assert_eq!(results, [ok(), conflict()]);
        assert_eq!(key.name.as_deref(), Some("a"));
        // Who may use the key for what is checked as a whole, and edited as a whole.
        let requests = vec![
            patch(json!({"group_type":"gemini"})),
            patch(json!({"permission_tier":"tenant","owner_id":"u-b"})),
            rename("new"),
        ];
        let (results, key) = race("", "", requests).await;
        assert_eq!(results, [ok(), conflict(), ok()]);
        assert_eq!(key.group_type.as_deref(), Some("gemini"));
        assert_eq!(key.owner_id, None);
        assert_eq!(key.name.as_deref(), Some("new"));
        // So are its pools, although they are stored elsewhere.
        db.batch_execute(
            "INSERT INTO scheduler_pools(id,slug,name,created_at,updated_at)
             SELECT p,p,p,'2020-01-01','2020-01-01' FROM unnest(ARRAY['a','b','c']) p",
        )
        .await
        .unwrap();
        let pools = |ids: [&str; 2]| patch(json!({"allowed_pool_ids":ids}));
        let bound = "UPDATE api_keys SET default_pool_id='a', pool_binding_mode='strict_pool';
                     INSERT INTO api_key_pool_bindings(api_key_id,pool_id,is_default,created_at)
                     VALUES ('k','a',1,'2020-01-01')";
        let requests = vec![pools(["a", "b"]), pools(["a", "c"]), rename("new")];
        let (results, key) = race(bound, "", requests).await;
        assert_eq!(results, [ok(), conflict(), ok()]);
        assert_eq!(key.name.as_deref(), Some("new"));
        let kept = store.scheduler_pools().list_bindings_by_key("k").await;
        let kept: Vec<_> = kept.unwrap().into_iter().map(|b| b.pool_id).collect();
        assert_eq!(kept, ["a", "b"]);
        // Raising the limit frees an exhausted key, but not one disabled at the same time.
        let raise = || patch(json!({"quota_usd":100}));
        let exhausted = "UPDATE api_keys SET status='quota_exhausted', quota_used=12";
        let (results, key) = race(exhausted, "", vec![disable(), raise()]).await;
        assert_eq!(results, [ok(), ok()]);
        assert_eq!(key.status.as_deref(), Some("disabled"));
        assert_eq!(key.quota, Some(100.0));
        // A settlement in between exhausts the key. It must not refuse the edit nor lose usage.
        let settle = "UPDATE api_keys SET status='quota_exhausted', quota_used=12, requests=1,
                      updated_at='2999-01-01'";
        let reset = || ("POST", "/reset-quota", json!({}));
        for (request, status, used) in [
            (disable(), "disabled", 12.0),
            (rename("new"), "quota_exhausted", 12.0),
            (raise(), "active", 12.0),
            (reset(), "active", 0.0),
        ] {
            let (results, key) = race("", settle, vec![request]).await;
            assert_eq!(results, [ok()], "{status}");
            assert_eq!(key.status.as_deref(), Some(status));
            assert_eq!(key.quota_used, Some(used), "{status}");
            assert_eq!(key.requests, Some(1));
            assert_eq!(key.updated_at.as_deref(), Some("2999-01-01"));
        }
        db.batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn p0_admin_patch_scope_clears_pool_binding_and_invalidates_key_list_cache() {
        use crate::config::{Env, PanelConfig};
        use crate::state::PanelStateBuilder;
        use crate::store::{MemorySessions, MemorySettings, MemoryUsers};
        use axum::body::Body;
        use http::Request;
        use tower::ServiceExt as _;

        let Some(base_url) = gateway_store::test_pg_url() else {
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
        let state = PanelStateBuilder::new(
            config,
            Arc::new(MemorySettings::new()),
            Arc::new(MemoryUsers::new()),
            Arc::new(MemorySessions::new()),
        )
        .data(panel)
        .build();
        let app = crate::app::panel_app(state.clone());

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

        let (st2, cs2, _, b2) = read_res(app.clone().oneshot(get_req()).await.unwrap()).await;
        assert_eq!(st2, StatusCode::OK);
        assert_eq!(cs2, "hit");
        assert_eq!(b2["keys"][0]["pool_binding_mode"], "strict_pool");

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
        assert_eq!(serde_json::from_str::<Value>(&cached).unwrap()["v"], 4);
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
                None,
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
        assert_eq!(converted["item"]["allowed_vms"], json!([]));
        assert_eq!(converted["item"]["scope_summary"]["channel_count"], 0);
        assert_eq!(converted["item"]["scope_summary"]["account_count"], 1);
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

        use vm2_store::repos::api_keys::{KeyMutation, KeyWriteHook};
        struct Hook {
            reject: bool,
            committed: Arc<std::sync::atomic::AtomicUsize>,
        }
        impl KeyWriteHook for Hook {
            fn before_in_tx<'a>(
                &'a self,
                tx: &'a tokio_postgres::Transaction<'_>,
                op: KeyMutation,
                key: &'a ApiKeyRecord,
            ) -> vm2_store::repos::api_keys::KeyHookFuture<'a> {
                Box::pin(async move {
                    if op == KeyMutation::Update && self.reject {
                        let old = tx
                            .query_one("SELECT name FROM api_keys WHERE id=$1", &[&key.id])
                            .await?
                            .get::<_, String>(0);
                        assert_eq!(old, "prepared");
                    }
                    Ok(())
                })
            }
            fn in_tx<'a>(
                &'a self,
                tx: &'a tokio_postgres::Transaction<'_>,
                op: KeyMutation,
                key: &'a ApiKeyRecord,
            ) -> std::pin::Pin<
                Box<dyn std::future::Future<Output = vm2_store::error::Result<()>> + Send + 'a>,
            > {
                Box::pin(async move {
                    let n = tx
                        .execute(
                            "INSERT INTO ext_key_events SELECT id, name FROM api_keys WHERE id=$1",
                            &[&key.id],
                        )
                        .await?;
                    assert_eq!(n, 1);
                    if self.reject {
                        return Err(vm2_store::StoreError::rejected(
                            "policy_rejected",
                            "rejected",
                        ));
                    }
                    assert!(matches!(
                        op,
                        KeyMutation::Create | KeyMutation::Update | KeyMutation::Delete
                    ));
                    Ok(())
                })
            }
            fn after_commit(&self, _: &str, _: KeyMutation) {
                self.committed
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        struct ExtensionProbe(Arc<std::sync::atomic::AtomicUsize>);
        impl crate::ext::PanelExtension for ExtensionProbe {
            fn key_view(&self, _: &AuthContext, meta: &RequestMeta) -> Option<crate::ext::KeyView> {
                if meta.search != "?probe" {
                    return None;
                }
                Some(Box::new(|row| {
                    row["decorated"] = json!(true);
                    row["name"] == "prepared"
                }))
            }
            fn prepare_key(
                &self,
                _: crate::ext::KeyWriteContext<'_>,
                body: &mut Value,
            ) -> Result<Option<Arc<dyn KeyWriteHook>>, KeyError> {
                let reject = body["name"] == "rollback";
                if body["name"] == "prepare" {
                    body["name"] = json!("prepared");
                }
                Ok(Some(Arc::new(Hook {
                    reject,
                    committed: self.0.clone(),
                })))
            }
        }
        db.batch_execute("CREATE TABLE ext_key_events(id text, name text)")
            .await
            .unwrap();
        let commits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let state = PanelStateBuilder::new(
            PanelConfig::from_env(Env::from_pairs([("KIN_API_KEY", "sk-p0-keys-master")])),
            Arc::new(MemorySettings::new()),
            Arc::new(MemoryUsers::new()),
            Arc::new(MemorySessions::new()),
        )
        .extension(Arc::new(ExtensionProbe(commits.clone())))
        .data(PanelData::new(store.clone(), Arc::new(OneOpenAiSlot)))
        .build();
        let hooked = crate::app::panel_app(state);
        let change = |method: &str, path: &str, body: Value| {
            let req = Request::builder()
                .method(method)
                .uri(path)
                .header("authorization", "Bearer sk-p0-keys-master")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let router = hooked.clone();
            async move { read_res(router.oneshot(req).await.unwrap()).await }
        };
        let (status, _, _, created) = change(
            "POST",
            path,
            json!({"name":"prepare","access_mode":"scoped","platforms":["openai"]}),
        )
        .await;
        assert!(status.is_success(), "{}", created["error"]);
        let hook_id = created["item"]["id"].as_str().unwrap();
        let hook_path = format!("{path}/{hook_id}");
        let (_, _, _, filtered) = change("GET", &format!("{path}?probe"), json!({})).await;
        assert_eq!(filtered["total"], 1);
        assert_eq!(filtered["keys"][0]["decorated"], true);
        let (_, _, _, normal) = change("GET", path, json!({})).await;
        assert!(
            normal["keys"]
                .as_array()
                .unwrap()
                .iter()
                .all(|key| key.get("decorated").is_none())
        );
        assert!(
            !change("PATCH", &hook_path, json!({"name":"rollback"}))
                .await
                .0
                .is_success()
        );
        assert_eq!(
            store
                .api_keys()
                .get_by_id(hook_id)
                .await
                .unwrap()
                .unwrap()
                .name
                .as_deref(),
            Some("prepared")
        );
        assert!(
            change("PATCH", &hook_path, json!({"name":"updated"}))
                .await
                .0
                .is_success()
        );
        db.execute(
            "INSERT INTO request_quota_holds (op_id, api_key_id, request_id, dispatch_intent_at)
             VALUES ('req:delete', $1, 'delete', clock_timestamp())",
            &[&hook_id],
        )
        .await
        .unwrap();
        let mut gateway = admin.get().await.unwrap();
        gateway
            .batch_execute(&format!(r#"SET search_path TO "{schema}""#))
            .await
            .unwrap();
        let tx = gateway.transaction().await.unwrap();
        tx.execute(
            "SELECT pg_advisory_xact_lock(hashtextextended('vm2api:request_budget:'||$1::text,0))",
            &[&hook_id],
        )
        .await
        .unwrap();
        tx.execute(
            "SELECT 1 FROM api_keys WHERE id=$1 FOR KEY SHARE",
            &[&hook_id],
        )
        .await
        .unwrap();
        tx.execute(
            "INSERT INTO request_quota_holds (op_id, api_key_id, request_id, hold_xid)
             VALUES ('req:open', $1, 'open', pg_current_xact_id())",
            &[&hook_id],
        )
        .await
        .unwrap();
        let delete = tokio::spawn(change("DELETE", &hook_path, json!({})));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !db
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype='advisory' AND NOT granted
                     AND database=(SELECT oid FROM pg_database WHERE datname=current_database()))",
                    &[],
                )
                .await
                .unwrap()
                .get::<_, bool>(0)
            {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("removal must wait for the open reservation");
        tx.commit().await.unwrap();
        gateway.batch_execute("RESET search_path").await.unwrap();
        drop(gateway);
        let (status, _, _, deleted) = delete.await.unwrap();
        assert_eq!(status, StatusCode::OK, "{deleted}");
        assert!(store.api_keys().get_by_id(hook_id).await.unwrap().is_none());
        assert!(
            db.query_opt(
                "SELECT 1 FROM request_quota_holds WHERE api_key_id=$1",
                &[&hook_id],
            )
            .await
            .unwrap()
            .is_none()
        );
        assert_eq!(commits.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert_eq!(
            db.query_one("SELECT count(*) FROM ext_key_events", &[])
                .await
                .unwrap()
                .get::<_, i64>(0),
            3
        );

        for (id, setup, first, then) in [
            (
                "k-legacy",
                "",
                "SELECT 1 FROM api_keys WHERE id='k-legacy' FOR NO KEY UPDATE",
                "INSERT INTO request_quota_holds(op_id,api_key_id,request_id)
                 VALUES ('req:legacy','k-legacy','legacy')",
            ),
            (
                "k-settle",
                "INSERT INTO request_quota_holds(op_id,api_key_id,request_id)
                 VALUES ('req:settle','k-settle','settle')",
                "DELETE FROM request_quota_holds WHERE op_id='req:settle'",
                "UPDATE api_keys SET quota_requests_used=1 WHERE id='k-settle'",
            ),
        ] {
            db.execute(
                "INSERT INTO api_keys (id, name, key, created_at, updated_at)
                 VALUES ($1, $1, $1, $2, $2)",
                &[&id, &now_iso],
            )
            .await
            .unwrap();
            db.batch_execute(setup).await.unwrap();
            let gateway = admin.get().await.unwrap();
            gateway
                .batch_execute(&format!(r#"SET search_path TO "{schema}"; BEGIN; {first}"#))
                .await
                .unwrap();
            let pid: i32 = gateway
                .query_one("SELECT pg_backend_pid()", &[])
                .await
                .unwrap()
                .get(0);
            let remover = store.clone();
            let delete = tokio::spawn(async move { remover.api_keys().remove(id).await });
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while !db
                    .query_one(
                        "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                         WHERE $1 = ANY(pg_blocking_pids(pid)))",
                        &[&pid],
                    )
                    .await
                    .unwrap()
                    .get::<_, bool>(0)
                {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("removal must wait for the holder");
            let held = gateway.batch_execute(then).await;
            gateway
                .batch_execute("COMMIT; RESET search_path")
                .await
                .unwrap();
            let removed = delete.await.unwrap();
            assert!(held.is_ok(), "{id} holder: {held:?}");
            assert!(matches!(removed, Ok(true)), "{id} removal: {removed:?}");
        }

        db.batch_execute(
            "UPDATE api_keys SET quota_requests=3, quota_requests_used=0 WHERE id='k-strict-1';
             INSERT INTO request_quota_holds(op_id,api_key_id,request_id,owner_id,prepare_until,hold_xid)
             VALUES ('req:r1','k-strict-1','r1','gone',clock_timestamp()+interval '1 hour',pg_current_xact_id()),
                    ('req:r2','k-strict-1','r2','gone',clock_timestamp()+interval '1 hour',pg_current_xact_id()),
                    ('req:r3','k-strict-1','r3','gone',clock_timestamp()+interval '1 hour',pg_current_xact_id())",
        )
        .await
        .unwrap();
        db.batch_execute(
            "UPDATE request_quota_holds SET prepare_until=NULL, dispatch_intent_at=clock_timestamp()
              WHERE op_id IN ('req:r2','req:r3');
             UPDATE api_keys SET quota_requests_used=2 WHERE id='k-strict-1'",
        )
        .await
        .unwrap();
        let debt = "SELECT string_agg(op_id||':'||(dispatch_intent_at IS NOT NULL)::text, ',' ORDER BY op_id)
                      FROM request_quota_holds WHERE api_key_id='k-strict-1'";
        let before: String = db.query_one(debt, &[]).await.unwrap().get(0);
        assert_eq!(before, "req:r1:false,req:r2:true,req:r3:true");
        let file = std::env::temp_dir().join(format!("{schema}.pg.ndjson.gz"));
        crate::backup::dump_pg_logical_ndjson_gz(&store, &file, store.now_ms())
            .await
            .unwrap();
        crate::backup::restore_pg_logical_ndjson_gz(&store, &file)
            .await
            .unwrap();
        std::fs::remove_file(&file).unwrap();
        let after: Option<String> = db.query_one(debt, &[]).await.unwrap().get(0);
        assert_eq!(after.as_deref(), Some(before.as_str()));
        assert_eq!(
            db.execute(
                "INSERT INTO request_quota_holds(op_id,api_key_id,request_id)
                 VALUES ('req:r4','k-strict-1','r4')",
                &[],
            )
            .await
            .unwrap(),
            0
        );

        if let Ok(c) = admin.get().await {
            let _ = c
                .batch_execute(&format!(r#"DROP SCHEMA IF EXISTS "{schema}" CASCADE"#))
                .await;
        }
    }
}
