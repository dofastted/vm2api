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
        "pool_not_found" | "vm_pool_not_found" => StatusCode::NOT_FOUND,
        "scheduler_pool_name_taken"
        | "scheduler_pool_slug_taken"
        | "scheduler_pool_in_use"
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

/// `/^pool_[a-f0-9]{8}$/`.
fn legacy_pool_id(s: Option<&str>) -> Option<String> {
    s.filter(|p| {
        p.strip_prefix("pool_").is_some_and(|h| {
            h.len() == 8
                && h.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
    })
    .map(str::to_owned)
}

async fn pool_exists(deps: &P7Deps, id: &str) -> Result<bool, StoreError> {
    Ok(deps.store.scheduler_pools().get(id).await?.is_some())
}

/// Minimal pre-tx lookup of the key's existing `default_pool_id` for Level-1 pool advisory
/// pre-locking (authoritative fields are locked and read inside the PG transaction, `P1-8`).
struct KeyFacts {
    default_pool_id: Option<String>,
}

async fn key_facts(deps: &P7Deps, id: &str) -> Result<Option<KeyFacts>, StoreError> {
    let c = deps.store.db().hot().await?;
    let row = c
        .query_opt(
            "SELECT default_pool_id FROM api_keys WHERE id = $1 AND deleted_at IS NULL",
            &[&id],
        )
        .await?;
    Ok(row.map(|r| KeyFacts {
        default_pool_id: r.get(0),
    }))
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
    if let Err(response) = revoke_pool(&deps, &id).await {
        return response;
    }
    // P1-7 (N3): Pass `force` intent directly into the locked PG transaction so a concurrent
    // `bind` OR direct legacy `vm_pool_id` reference can NEVER be silently deleted by ordinary
    // `DELETE` without `force=1` or `migrate_to_pool_id`!
    let deleted = match repo
        .remove_with_options(&id, force, migrate.as_deref())
        .await
    {
        Ok(c) => c.publish(deps.store.cache().as_ref()),
        Err(e) => return pool_failure(&e, "delete_pool_failed"),
    };
    // `db.prepare('DELETE FROM vm_pools WHERE id = ?').run(id)` (errors ignored).
    if let Ok(c) = deps.store.db().write().await {
        let _ = c
            .execute("DELETE FROM vm_pools WHERE id = $1", &[&id])
            .await;
    }
    deps.store.cache().on_tables_mutated(&[
        "scheduler_pools",
        "scheduler_pool_members",
        "api_key_pool_bindings",
        "api_keys",
        "vm_pools",
    ]);
    deps.scheduler.config_changed("panel_pool_delete");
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
    let Some(initial_key) = db!(key_facts(&deps, &api_key_id).await) else {
        return key_not_found();
    };
    let as_default = body.get("is_default") != Some(&Value::Bool(false));
    let requested_mode = match body.get("pool_binding_mode").and_then(Value::as_str) {
        Some(m @ ("strict_pool" | "legacy_scope")) => Some(m.to_owned()),
        _ => None,
    };
    // P1-8 (N4): Single PG transaction obeying canonical global lock order:
    //   Level 1: sorted `vm2api:vm_pool_ref` advisory locks
    //   Level 2: `api_keys` row (`FOR UPDATE`)
    //   Level 3: `api_key_pool_bindings` replace + legacy `vm_pool_id` mirror update
    let mut pre_locked_pools: Vec<String> = vec![id.clone()];
    if let Some(d) = initial_key
        .default_pool_id
        .as_deref()
        .filter(|s| !s.is_empty())
    {
        pre_locked_pools.push(d.to_owned());
    }
    pre_locked_pools.sort();
    pre_locked_pools.dedup();
    let Ok(mut conn) = deps.store.db().write().await else {
        return crate::response::internal_error();
    };
    let mut attempt = 0u8;
    loop {
        attempt += 1;
        let Ok(tx) = conn.transaction().await else {
            return crate::response::internal_error();
        };
        if deps
            .store
            .api_keys()
            .acquire_pool_ref_advisory_locks_in_tx(&tx, &pre_locked_pools)
            .await
            .is_err()
        {
            return crate::response::internal_error();
        }
        // P1-8: Re-verify pool still exists AFTER acquiring Level-1 pool advisory lock so a
        // concurrent `DELETE /pools/:id?force=1` returns clean 404 instead of FK violation.
        match tx
            .query_opt("SELECT id FROM scheduler_pools WHERE id = $1", &[&id])
            .await
        {
            Ok(Some(_)) => {}
            Ok(None) => {
                let _ = tx.rollback().await;
                return pool_not_found();
            }
            Err(_) => return crate::response::internal_error(),
        }
        let Ok(locked_key_opt) = deps
            .store
            .api_keys()
            .lock_by_id_in_tx(&tx, &api_key_id)
            .await
        else {
            return crate::response::internal_error();
        };
        let Some(key) = locked_key_opt else {
            let _ = tx.rollback().await;
            return key_not_found();
        };
        let Ok(b_rows) = tx
            .query(
                "SELECT pool_id, is_default FROM api_key_pool_bindings WHERE api_key_id = $1 ORDER BY is_default DESC, pool_id ASC",
                &[&api_key_id],
            )
            .await
        else {
            return crate::response::internal_error();
        };
        let existing: Vec<(String, bool)> = b_rows
            .into_iter()
            .filter_map(|r| {
                let pid: String = r.try_get("pool_id").ok()?;
                let is_def: i32 = r.try_get("is_default").unwrap_or(0);
                Some((pid, is_def != 0))
            })
            .collect();
        let mut next_allowed: Vec<String> = Vec::new();
        for p in existing.iter().map(|(p, _)| p.clone()).chain([id.clone()]) {
            if !next_allowed.contains(&p) {
                next_allowed.push(p);
            }
        }
        let cur_default = existing
            .iter()
            .find(|(_, is_def)| *is_def)
            .map(|(p, _)| p.clone())
            .or_else(|| key.default_pool_id.clone().filter(|s| !s.is_empty()));
        let next_default = if as_default {
            id.clone()
        } else {
            cur_default.unwrap_or_else(|| id.clone())
        };
        let missing_pools: Vec<String> = next_allowed
            .iter()
            .chain(std::iter::once(&next_default))
            .filter(|p| !pre_locked_pools.iter().any(|l| l == *p))
            .cloned()
            .collect();
        if !missing_pools.is_empty() {
            let _ = tx.rollback().await;
            if attempt >= 5 {
                return crate::response::internal_error();
            }
            pre_locked_pools.extend(missing_pools);
            pre_locked_pools.sort();
            pre_locked_pools.dedup();
            continue;
        }
        let mode = requested_mode.clone().unwrap_or_else(|| {
            key.pool_binding_mode
                .clone()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "strict_pool".into())
        });
        if let Err(e) = repo
            .set_key_bindings_in_tx(
                &tx,
                &api_key_id,
                &next_allowed,
                Some(&next_default),
                Some(&mode),
            )
            .await
        {
            if e.code() == Some("image_key_binding_conflict") {
                return pool_failure(&e, "bind_failed");
            }
            return crate::response::internal_error();
        }
        if key.group_type.as_deref() != Some("gemini") {
            let legacy = legacy_pool_id(Some(&next_default));
            let legacy_res = if mode == "strict_pool" {
                tx.execute(
                    "UPDATE api_keys SET vm_pool_id = $1, group_type = 'all', allowed_vms = '[]' WHERE id = $2",
                    &[&legacy, &api_key_id],
                )
                .await
            } else {
                tx.execute(
                    "UPDATE api_keys SET vm_pool_id = $1 WHERE id = $2",
                    &[&legacy, &api_key_id],
                )
                .await
            };
            if legacy_res.is_err() {
                return crate::response::internal_error();
            }
        }
        if tx.commit().await.is_err() {
            return crate::response::internal_error();
        }
        break;
    }
    drop(conn);
    deps.store.api_keys().mark_structural_change();
    deps.store
        .cache()
        .on_tables_mutated(&["api_key_pool_bindings", "api_keys", "scheduler_pools"]);
    let bindings = db!(repo.list_bindings_by_key(&api_key_id).await);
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
    let Some(initial_key) = db!(key_facts(&deps, &api_key_id).await) else {
        return key_not_found();
    };
    // P1-8 (N4): Single PG transaction obeying canonical global lock order:
    //   Level 1: sorted `vm2api:vm_pool_ref` advisory locks
    //   Level 2: `api_keys` row (`FOR UPDATE`)
    //   Level 3: `api_key_pool_bindings` replace + legacy `vm_pool_id` mirror update
    let mut pre_locked_pools: Vec<String> = vec![id.clone()];
    if let Some(d) = initial_key
        .default_pool_id
        .as_deref()
        .filter(|s| !s.is_empty())
    {
        pre_locked_pools.push(d.to_owned());
    }
    pre_locked_pools.sort();
    pre_locked_pools.dedup();
    let Ok(mut conn) = deps.store.db().write().await else {
        return crate::response::internal_error();
    };
    let mut attempt = 0u8;
    loop {
        attempt += 1;
        let Ok(tx) = conn.transaction().await else {
            return crate::response::internal_error();
        };
        if deps
            .store
            .api_keys()
            .acquire_pool_ref_advisory_locks_in_tx(&tx, &pre_locked_pools)
            .await
            .is_err()
        {
            return crate::response::internal_error();
        }
        let Ok(locked_key_opt) = deps
            .store
            .api_keys()
            .lock_by_id_in_tx(&tx, &api_key_id)
            .await
        else {
            return crate::response::internal_error();
        };
        let Some(key) = locked_key_opt else {
            let _ = tx.rollback().await;
            return key_not_found();
        };
        let Ok(b_rows) = tx
            .query(
                "SELECT pool_id FROM api_key_pool_bindings WHERE api_key_id = $1 ORDER BY is_default DESC, pool_id ASC",
                &[&api_key_id],
            )
            .await
        else {
            return crate::response::internal_error();
        };
        let remaining: Vec<String> = b_rows
            .into_iter()
            .filter_map(|r| r.try_get::<_, String>("pool_id").ok())
            .filter(|p| *p != id)
            .collect();
        let next_default = match key.default_pool_id.as_deref().filter(|s| !s.is_empty()) {
            Some(d) if d != id && remaining.iter().any(|p| p == d) => Some(d.to_owned()),
            _ => remaining.first().cloned(),
        };
        let missing_pools: Vec<String> = remaining
            .iter()
            .chain(next_default.iter())
            .filter(|p| !pre_locked_pools.iter().any(|l| l == *p))
            .cloned()
            .collect();
        if !missing_pools.is_empty() {
            let _ = tx.rollback().await;
            if attempt >= 5 {
                return crate::response::internal_error();
            }
            pre_locked_pools.extend(missing_pools);
            pre_locked_pools.sort();
            pre_locked_pools.dedup();
            continue;
        }
        let next_mode = match key.pool_binding_mode.as_deref() {
            Some("strict_pool") => "strict_pool".to_owned(),
            Some(m) if !m.is_empty() => m.to_owned(),
            _ => "legacy_scope".to_owned(),
        };
        if let Err(e) = repo
            .set_key_bindings_in_tx(
                &tx,
                &api_key_id,
                &remaining,
                next_default.as_deref(),
                Some(&next_mode),
            )
            .await
        {
            if e.code() == Some("image_key_binding_conflict") {
                return pool_failure(&e, "unbind_failed");
            }
            return crate::response::internal_error();
        }
        if key.group_type.as_deref() != Some("gemini") {
            let legacy = legacy_pool_id(next_default.as_deref());
            if tx
                .execute(
                    "UPDATE api_keys SET vm_pool_id = $1 WHERE id = $2",
                    &[&legacy, &api_key_id],
                )
                .await
                .is_err()
            {
                return crate::response::internal_error();
            }
        }
        if tx.commit().await.is_err() {
            return crate::response::internal_error();
        }
        break;
    }
    drop(conn);
    deps.store.api_keys().mark_structural_change();
    deps.store
        .cache()
        .on_tables_mutated(&["api_key_pool_bindings", "api_keys", "scheduler_pools"]);
    let bindings = db!(repo.list_bindings_by_key(&api_key_id).await);
    deps.scheduler.config_changed("panel_pool_unbind_key");
    json(
        StatusCode::OK,
        &ok(
            json!({ "pool_id": id, "api_key_id": api_key_id, "bindings": bindings.iter().map(binding_json).collect::<Vec<_>>() }),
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
    // Check protected bindings before touching live seats. Both delete transactions
    // recheck under lock. Release the shared PG connection before the P7 flush.
    let check = async {
        let mut conn = deps.store.db().write().await?;
        let tx = conn.transaction().await?;
        vm2_store::repos::scheduler_pools::check_image_pool_delete(&tx, id).await?;
        tx.commit().await?;
        Ok::<_, StoreError>(())
    };
    check
        .await
        .map_err(|e| pool_failure(&e, "delete_pool_failed"))?;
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
