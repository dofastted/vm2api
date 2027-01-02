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
mod view;
mod write;

pub use view::mask_api_key;
use view::{plain_api_key, public_key_view};
use write::{build_record, create_key, delete_key, reset_quota, rotate_key, update_key};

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

#[cfg(test)]
mod tests;
