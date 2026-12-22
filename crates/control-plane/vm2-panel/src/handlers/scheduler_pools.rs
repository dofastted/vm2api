//! Scheduler pools — the DB-backed routes of `admin/scheduler-pools-routes.mjs`:
//!
//! * `DELETE /api/panel/pools/:id` (:1816-1859, `force` / `migrate_to_pool_id`, mirror `vm_pools`
//!   row removed);
//! * `GET|POST /api/panel/pools/:id/keys`, `DELETE /api/panel/pools/:id/keys/:keyId`
//!   (:1946-2029, strict_pool fail-closed, legacy `vm_pool_id` follow-up, Gemini keys untouched);
//! * `POST /api/panel/pools/:id/reset-machine-sticky` (:1898-1943);
//! * `GET|DELETE /api/panel/scheduler/sticky` (:2472-2575).
//!
//! Reads use PG. Deletions clear live bindings through P7 before returning.

use super::RequestMeta;
use super::p7util::deps_or_500;
use crate::body::read_json_body_or_empty;
use crate::p7::P7Deps;
use crate::response::{json, ok};
use crate::routes::spec::Method;
use crate::state::PanelState;
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::response::Response;
use axum::routing::{MethodRouter, delete, get, post};
use http::StatusCode;
use scheduler_proto::{StickyQuery, StickyScopeKind};
use serde_json::{Value, json};
use vm2_store::error::StoreError;
use vm2_store::repos::scheduler_pools::{BoundKeySummary, KeyPoolBinding, StickyFilter};

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![
        (Method::Delete, "/api/panel/pools/:id", delete(pool_delete)),
        (Method::Get, "/api/panel/pools/:id/keys", get(keys_list)),
        (Method::Post, "/api/panel/pools/:id/keys", post(keys_bind)),
        (
            Method::Delete,
            "/api/panel/pools/:id/keys/:keyId",
            delete(keys_unbind),
        ),
        (
            Method::Post,
            "/api/panel/pools/:id/reset-machine-sticky",
            post(reset_machine_sticky),
        ),
        (Method::Get, "/api/panel/scheduler/sticky", get(sticky_list)),
        (
            Method::Delete,
            "/api/panel/scheduler/sticky",
            delete(sticky_delete),
        ),
    ]
}

fn pool_not_found() -> Response {
    json(
        StatusCode::NOT_FOUND,
        &json!({ "ok": false, "error": { "code": "pool_not_found", "message": "分组池不存在" } }),
    )
}

fn key_not_found() -> Response {
    json(
        StatusCode::NOT_FOUND,
        &json!({ "ok": false, "error": { "code": "api_key_not_found", "message": "API 密钥不存在" } }),
    )
}

/// `httpStatusForPoolError(err)`.
fn pool_error_status(code: &str) -> StatusCode {
    match code {
        "scope_denied" => StatusCode::FORBIDDEN,
        "pool_not_found" | "vm_pool_not_found" => StatusCode::NOT_FOUND,
        "scheduler_pool_name_taken"
        | "scheduler_pool_slug_taken"
        | "scheduler_pool_in_use"
        | "key_config_conflict"
        | "pool_concurrent_modification"
        | "image_key_binding_conflict" => StatusCode::CONFLICT,
        _ => StatusCode::BAD_REQUEST,
    }
}

fn pool_failure(e: &StoreError, fallback: &str) -> Response {
    let code = e.code().unwrap_or("");
    json(
        pool_error_status(code),
        &json!({ "ok": false, "error": { "message": e.to_string(), "code": if code.is_empty() { fallback } else { code } } }),
    )
}

/// `decodeURIComponent(seg)`; `None` = URIError (the server's 500).
fn seg(meta: &RequestMeta, idx: usize) -> Option<String> {
    crate::jscompat_local::decode_uri_component(meta.path.split('/').nth(idx).unwrap_or(""))
}

fn query(meta: &RequestMeta, name: &str) -> Option<String> {
    url::form_urlencoded::parse(meta.search.trim_start_matches('?').as_bytes())
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.into_owned())
}

/// `x || null` for a query value / body field.
fn first_truthy(meta: &RequestMeta, body: &Value, name: &str) -> Option<String> {
    query(meta, name).filter(|s| !s.is_empty()).or_else(|| {
        body.get(name)
            .filter(|v| vm2_store::jscompat_local::truthy(v))
            .map(vm2_store::jscompat_local::to_js_string)
    })
}

fn summary_json(s: &BoundKeySummary) -> Value {
    json!({
        "api_key_id": s.api_key_id,
        "access_mode": s.access_mode,
        "platforms": s.platforms,
        "pool_id": s.pool_id,
        "name": s.name,
        "key_prefix": s.key_prefix,
        "status": s.status,
        "is_default": s.is_default,
        "pool_binding_mode": s.pool_binding_mode,
        "max_concurrency": s.max_concurrency,
        "rpm": s.rpm,
        "requests": s.requests,
    })
}

fn binding_json(b: &KeyPoolBinding) -> Value {
    json!({
        "api_key_id": b.api_key_id,
        "pool_id": b.pool_id,
        "is_default": b.is_default,
        "created_at": b.created_at,
    })
}

async fn pool_exists(deps: &P7Deps, id: &str) -> Result<bool, StoreError> {
    Ok(deps.store.scheduler_pools().get(id).await?.is_some())
}

async fn has_resource_scope(deps: &P7Deps, id: &str) -> Result<Option<bool>, StoreError> {
    let c = deps.store.db().hot().await?;
    let row = c
        .query_opt(
            "SELECT to_jsonb(k)->>'access_mode' IS NOT NULL FROM api_keys k WHERE id = $1 AND deleted_at IS NULL",
            &[&id],
        )
        .await?;
    Ok(row.map(|r| r.get(0)))
}

macro_rules! deps {
    ($state:expr) => {
        match deps_or_500(&$state) {
            Some(d) => d,
            None => return crate::p7::missing(),
        }
    };
}

macro_rules! seg_or_500 {
    ($meta:expr, $idx:expr) => {
        match seg(&$meta, $idx) {
            Some(v) => v,
            None => return crate::response::internal_error(),
        }
    };
}

macro_rules! db {
    ($e:expr) => {
        match $e {
            Ok(v) => v,
            Err(_) => return crate::response::internal_error(),
        }
    };
}

// ----------------------------------------------------------------------------- routes

/// `DELETE /api/panel/pools/:id[?force=1][&migrate_to_pool_id=]`.
async fn pool_delete(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    delegated: Option<Extension<crate::app::IntegrationDelegated>>,
    permissions: Option<Extension<crate::app::IntegrationPermissions>>,
    body: Body,
) -> Response {
    let deps = deps!(state);
    let id = seg_or_500!(meta, 4);
    let repo = deps.store.scheduler_pools();
    if !db!(pool_exists(&deps, &id).await) {
        return pool_not_found();
    }
    let body = read_json_body_or_empty(body, 16 * 1024).await;
    let fq = query(&meta, "force");
    let force = fq.as_deref() == Some("1")
        || fq.as_deref() == Some("true")
        || body.get("force") == Some(&Value::Bool(true));
    let migrate = first_truthy(&meta, &body, "migrate_to_pool_id")
        .map(|s| vm2_store::jscompat_local::js_trim(&s).to_owned())
        .filter(|s| !s.is_empty());
    let bound = db!(repo.count_bound_keys(&id).await);
    let allow_key_changes = delegated.is_none() || permissions.is_some_and(|p| p.manage_all_keys);
    if !allow_key_changes && (bound > 0 || force || migrate.is_some()) {
        return pool_failure(
            &StoreError::rejected("scope_denied", "需要 keys:write 和 keys:global 权限"),
            "delete_pool_failed",
        );
    }
    let active = db!(repo.count_active_keys(&id).await);
    if bound > 0 && !force && migrate.is_none() {
        return json(
            StatusCode::CONFLICT,
            &json!({ "ok": false, "error": {
                "code": "scheduler_pool_in_use",
                "message": format!("分组池仍有 {bound} 个绑定的 API 密钥（其中 {active} 个活跃），请先解绑/迁移或传 force=1 强制删除"),
                "keys": bound,
                "active_keys": active,
            } }),
        );
    }
    if let Some(target) = &migrate
        && (target == &id || !db!(pool_exists(&deps, target).await))
    {
        return pool_failure(
            &StoreError::rejected("invalid_migrate_target", "迁移目标分组池不存在或无效"),
            "delete_pool_failed",
        );
    }
    let deleted = match repo
        .remove_with_key_permission(&id, force, migrate.as_deref(), allow_key_changes)
        .await
    {
        Ok(c) => c.publish(deps.store.cache().as_ref()),
        Err(e) => return pool_failure(&e, "delete_pool_failed"),
    };
    deps.scheduler.config_changed("panel_pool_delete");
    if deleted && let Err(response) = revoke_pool(&deps, &id).await {
        return response;
    }
    json(
        StatusCode::OK,
        &json!({ "ok": true, "deleted": deleted, "id": id }),
    )
}

/// `GET /api/panel/pools/:id/keys`.
async fn keys_list(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let deps = deps!(state);
    let id = seg_or_500!(meta, 4);
    if !db!(pool_exists(&deps, &id).await) {
        return pool_not_found();
    }
    let keys = db!(deps
        .store
        .scheduler_pools()
        .list_bound_key_summaries_by_pool(&id)
        .await);
    json(
        StatusCode::OK,
        &ok(json!({ "pool_id": id, "keys": keys.iter().map(summary_json).collect::<Vec<_>>() })),
    )
}

/// `POST /api/panel/pools/:id/keys { api_key_id, is_default?, pool_binding_mode? }`.
async fn keys_bind(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let deps = deps!(state);
    let id = seg_or_500!(meta, 4);
    let repo = deps.store.scheduler_pools();
    if !db!(pool_exists(&deps, &id).await) {
        return pool_not_found();
    }
    let body = read_json_body_or_empty(body, 16 * 1024).await;
    let api_key_id = match body.get("api_key_id") {
        Some(v) if vm2_store::jscompat_local::truthy(v) => {
            vm2_store::jscompat_local::js_trim(&vm2_store::jscompat_local::to_js_string(v))
                .to_owned()
        }
        _ => String::new(),
    };
    if api_key_id.is_empty() {
        return json(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": { "code": "missing_api_key_id", "message": "api_key_id 不能为空" } }),
        );
    }
    let Some(scoped) = db!(has_resource_scope(&deps, &api_key_id).await) else {
        return key_not_found();
    };
    if scoped {
        let priority = body.get("is_default") == Some(&Value::Bool(true));
        return change_resource_binding(&deps, &api_key_id, &id, true, priority).await;
    }
    let priority = body.get("is_default") != Some(&Value::Bool(false));
    let mode = body
        .get("pool_binding_mode")
        .and_then(Value::as_str)
        .filter(|mode| matches!(*mode, "strict_pool" | "legacy_scope"));
    let bindings = match repo
        .change_legacy_binding(&api_key_id, &id, true, priority, mode)
        .await
    {
        Ok(c) => c.publish(deps.store.cache().as_ref()),
        Err(e) if e.code().is_some() => return pool_failure(&e, "bind_failed"),
        Err(_) => return crate::response::internal_error(),
    };
    deps.store
        .cache()
        .on_tables_mutated(&["api_key_pool_bindings", "api_keys", "scheduler_pools"]);
    deps.scheduler.config_changed("panel_pool_bind_key");
    json(
        StatusCode::OK,
        &ok(
            json!({ "pool_id": id, "api_key_id": api_key_id, "bindings": bindings.iter().map(binding_json).collect::<Vec<_>>() }),
        ),
    )
}

/// `DELETE /api/panel/pools/:id/keys/:keyId` (a strict_pool key stays strict with no pool: fail
/// closed).
async fn keys_unbind(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let deps = deps!(state);
    let id = seg_or_500!(meta, 4);
    let api_key_id = seg_or_500!(meta, 6);
    let repo = deps.store.scheduler_pools();
    if !db!(pool_exists(&deps, &id).await) {
        return pool_not_found();
    }
    let Some(scoped) = db!(has_resource_scope(&deps, &api_key_id).await) else {
        return key_not_found();
    };
    if scoped {
        return change_resource_binding(&deps, &api_key_id, &id, false, false).await;
    }
    let bindings = match repo
        .change_legacy_binding(&api_key_id, &id, false, false, None)
        .await
    {
        Ok(c) => c.publish(deps.store.cache().as_ref()),
        Err(e) if e.code().is_some() => return pool_failure(&e, "unbind_failed"),
        Err(_) => return crate::response::internal_error(),
    };
    deps.store
        .cache()
        .on_tables_mutated(&["api_key_pool_bindings", "api_keys", "scheduler_pools"]);
    deps.scheduler.config_changed("panel_pool_unbind_key");
    json(
        StatusCode::OK,
        &ok(
            json!({ "pool_id": id, "api_key_id": api_key_id, "bindings": bindings.iter().map(binding_json).collect::<Vec<_>>() }),
        ),
    )
}

async fn change_resource_binding(
    deps: &P7Deps,
    key: &str,
    pool: &str,
    bind: bool,
    priority: bool,
) -> Response {
    let bindings = match deps
        .store
        .scheduler_pools()
        .change_resource_binding(key, pool, bind, priority)
        .await
    {
        Ok(change) => change.publish(deps.store.cache().as_ref()),
        Err(error) => return pool_failure(&error, "binding_failed"),
    };
    deps.scheduler.config_changed("panel_pool_key_scope");
    json(
        StatusCode::OK,
        &ok(
            json!({"pool_id":pool,"api_key_id":key,"bindings":bindings.iter().map(binding_json).collect::<Vec<_>>()}),
        ),
    )
}

/// `parseNodeKey(nodeKey)`.
fn parse_node_key(raw: &str) -> Option<(String, String)> {
    let raw = raw.trim();
    let idx = raw.find(':')?;
    if idx == 0 || idx == raw.len() - 1 {
        return None;
    }
    Some((
        raw[..idx].trim().to_owned(),
        raw[idx + 1..].trim().to_owned(),
    ))
}

/// `POST /api/panel/pools/:id/reset-machine-sticky { node_type?, node_id?, node_key? }`.
async fn reset_machine_sticky(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let deps = deps!(state);
    let id = seg_or_500!(meta, 4);
    if !db!(pool_exists(&deps, &id).await) {
        return pool_not_found();
    }
    let body = read_json_body_or_empty(body, 16 * 1024).await;
    let field = |k: &str| {
        body.get(k)
            .filter(|v| vm2_store::jscompat_local::truthy(v))
            .map(|v| {
                vm2_store::jscompat_local::js_trim(&vm2_store::jscompat_local::to_js_string(v))
                    .to_owned()
            })
    };
    let mut node_type = field("node_type");
    let mut node_id = field("node_id");
    if node_type.is_none() && node_id.is_none() {
        if let Some(k) = body
            .get("node_key")
            .filter(|v| vm2_store::jscompat_local::truthy(v))
        {
            if let Some((t, i)) = parse_node_key(&vm2_store::jscompat_local::to_js_string(k)) {
                node_type = Some(t);
                node_id = Some(i);
            }
        }
    }
    let filter = StickyQuery {
        pool_id: Some(id.into()),
        scope_kind: Some(StickyScopeKind::Machine),
        node_key: node_type
            .zip(node_id)
            .map(|(t, i)| format!("{t}:{i}").into()),
        ..Default::default()
    };
    let cleared = match revoke(&deps, filter).await {
        Ok(count) => count,
        Err(response) => return response,
    };
    json(
        StatusCode::OK,
        &json!({ "ok": true, "cleared": cleared, "count": cleared, "data": { "cleared": cleared, "count": cleared } }),
    )
}

fn sticky_json(s: &vm2_store::repos::scheduler_pools::StickyBinding) -> Value {
    serde_json::to_value(s).unwrap_or(Value::Null)
}

/// `GET /api/panel/scheduler/sticky` (no-runtime branch: the PG table).
async fn sticky_list(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let deps = deps!(state);
    let q = |k: &str| query(&meta, k).filter(|s| !s.is_empty());
    let filter = StickyFilter {
        pool_id: q("pool_id"),
        scope_kind: q("scope_kind"),
        model_family: q("model_family"),
        identity_id: q("identity_id"),
        machine_id: q("machine_id"),
        session_id: q("session_id"),
        include_expired: query(&meta, "include_expired").as_deref() == Some("1"),
        ..Default::default()
    };
    let items = db!(deps
        .store
        .scheduler_pools()
        .query_sticky_bindings(&filter)
        .await);
    let items: Vec<Value> = items.iter().map(sticky_json).collect();
    let total = items.len();
    json(
        StatusCode::OK,
        &ok(json!({ "items": items, "bindings": items, "total": total })),
    )
}

/// `DELETE /api/panel/scheduler/sticky` (a filter, or `all`, is required).
async fn sticky_delete(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let deps = deps!(state);
    let body = read_json_body_or_empty(body, 16 * 1024).await;
    let mut fields = serde_json::Map::new();
    for name in [
        "pool_id",
        "scope_kind",
        "model_family",
        "identity_id",
        "machine_id",
        "session_id",
        "node_type",
        "node_id",
        "node_key",
    ] {
        if let Some(value) = query(&meta, name) {
            fields.insert(name.into(), Value::String(value));
        } else if let Some(value) = body.get(name) {
            if !value.is_string() {
                return json(
                    StatusCode::BAD_REQUEST,
                    &json!({"ok":false,"error":{"code":"invalid_sticky_filter","message":"粘性绑定过滤条件无效"}}),
                );
            }
            fields.insert(name.into(), value.clone());
        }
    }
    let all =
        query(&meta, "all").as_deref() == Some("1") || body.get("all") == Some(&Value::Bool(true));
    if fields.is_empty() && !all {
        return json(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": { "message": "删除粘性绑定至少需要一个过滤条件", "code": "sticky_filter_required" } }),
        );
    }
    let Ok(filter) = serde_json::from_value(Value::Object(fields)) else {
        return json(
            StatusCode::BAD_REQUEST,
            &json!({"ok":false,"error":{"code":"invalid_sticky_filter","message":"粘性绑定过滤条件无效"}}),
        );
    };
    match revoke(&deps, filter).await {
        Ok(deleted) => json(
            StatusCode::OK,
            &json!({ "ok": true, "deleted": deleted, "data": { "deleted": deleted } }),
        ),
        Err(response) => response,
    }
}

pub(super) async fn revoke_pool(deps: &P7Deps, id: &str) -> Result<usize, Response> {
    // Both callers have committed their protected-binding checks and released the PG connection.
    revoke(
        deps,
        StickyQuery {
            pool_id: Some(id.into()),
            ..Default::default()
        },
    )
    .await
}

async fn revoke(deps: &P7Deps, filter: StickyQuery) -> Result<usize, Response> {
    let result = deps.scheduler.delete_sticky(filter).await;
    deps.store
        .cache()
        .on_tables_mutated(&["scheduler_sticky_bindings"]);
    result.map_err(|code| {
        json(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({"ok":false,"error":{"code":code,"message":"调度器未确认粘性绑定撤销"}}),
        )
    })
}
