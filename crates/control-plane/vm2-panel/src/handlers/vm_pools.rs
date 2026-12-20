//! Legacy account pools (`/api/panel/vm-pools`), mirrored into `scheduler_pools`:
//!
//! * routes — `panel-routes.mjs:3568-3640`;
//! * validation — `admin/vm-pools.mjs` (`normalizePoolName`, `normalizePoolMembers` with the
//!   Gemini Gemini members, `normalizePoolClientPolicy`, `parsePoolPatch`, `vmPoolHttpStatus`);
//! * the dual write inside the `vm_pools` transaction — `syncVmPoolToSchedulerPoolPgTx`
//!   (`scheduler-pools-routes.mjs:1140-1363`: `mapSchedulerSyncConstraint`,
//!   `buildSyncedVmPoolMembers`, `disambiguateLegacyPoolSlug`).

use super::p7util::{decode_last_segment, deps_or_500, js_string_of, utf16_len};
use crate::body::read_json_body_or_empty;
use crate::p7::P7Deps;
use crate::response::{json, ok};
use crate::routes::spec::Method;
use crate::state::PanelState;
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::response::Response;
use axum::routing::{MethodRouter, delete, get, patch, post};
use http::StatusCode;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::sync::Arc;
use vm2_store::error::StoreError;
use vm2_store::repos::HookFuture;
use vm2_store::repos::scheduler_pools::{
    default_system_prompt_mode_for_provider, slugify_pool_name,
};
use vm2_store::repos::vm_pools::{DeleteOutcome, VmPoolRecord, is_gemini_env_id};

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![
        (Method::Get, "/api/panel/vm-pools", get(list)),
        (Method::Post, "/api/panel/vm-pools", post(create)),
        (Method::Patch, "/api/panel/vm-pools/:id", patch(update)),
        (Method::Delete, "/api/panel/vm-pools/:id", delete(remove)),
    ]
}

const NAME_MAX: usize = 40;
const POOL_CLIENT_POLICIES: &[&str] = &["off", "claude_code", "claude_code_or_omp"];

/// A thrown `Object.assign(new Error(message), { code })`.
#[derive(Debug)]
struct PoolErr {
    code: String,
    message: String,
}

impl PoolErr {
    fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            message: message.into(),
        }
    }
}

impl From<StoreError> for PoolErr {
    fn from(e: StoreError) -> Self {
        Self {
            code: e.code().unwrap_or("").to_owned(),
            message: e.to_string(),
        }
    }
}

/// `vmPoolHttpStatus(code)`.
pub fn vm_pool_http_status(code: &str) -> StatusCode {
    match code {
        "vm_pool_not_found" => StatusCode::NOT_FOUND,
        "gemini_inventory_unavailable" => StatusCode::SERVICE_UNAVAILABLE,
        "vm_pool_in_use"
        | "vm_in_other_pool"
        | "vm_pool_name_taken"
        | "scheduler_pool_name_taken"
        | "scheduler_pool_slug_taken"
        | "scheduler_pool_in_use"
        | "image_key_binding_conflict"
        | "key_exists" => StatusCode::CONFLICT,
        _ => StatusCode::BAD_REQUEST,
    }
}

fn fail(e: &PoolErr, fallback: &str) -> Response {
    let code = if e.code.is_empty() { fallback } else { &e.code };
    json(
        vm_pool_http_status(&e.code),
        &json!({ "ok": false, "error": { "message": e.message, "code": code } }),
    )
}

/// `normalizePoolName(value)`.
fn normalize_pool_name(value: Option<&Value>) -> Result<String, PoolErr> {
    let raw = match value {
        None | Some(Value::Null) => String::new(),
        Some(v) => js_string_of(v),
    };
    let name = vm2_store::jscompat_local::js_trim(&raw).to_owned();
    if name.is_empty() || utf16_len(&name) > NAME_MAX {
        return Err(PoolErr::new(
            "invalid_vm_pool_name",
            format!("账号池名称需要 1–{NAME_MAX} 个字符"),
        ));
    }
    Ok(name)
}

/// `normalizePoolMembers(value, vms, { geminiEnvIds, keepIds })`; `Ok(None)` for `null`/absent.
fn normalize_pool_members(
    value: Option<&Value>,
    known: &HashSet<String>,
    gemini: Option<&HashSet<String>>,
    keep: &HashSet<String>,
) -> Result<Option<Vec<String>>, PoolErr> {
    let arr = match value {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Array(a)) => a,
        Some(_) => {
            return Err(PoolErr::new("invalid_vm_pool_members", "vm_ids 必须是数组"));
        }
    };
    let mut ids: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for item in arr {
        // String(item || '').trim()
        let s = if vm2_store::jscompat_local::truthy(item) {
            js_string_of(item)
        } else {
            String::new()
        };
        let id = vm2_store::jscompat_local::js_trim(&s).to_owned();
        if id.is_empty() || seen.contains(&id) {
            continue;
        }
        if !known.contains(&id) {
            if is_gemini_env_id(&id) {
                if let Some(g) = gemini {
                    if !g.contains(&id) && keep.contains(&id) {
                        continue;
                    }
                }
                let missing = match gemini {
                    Some(g) => !g.contains(&id),
                    None => !keep.contains(&id),
                };
                if missing {
                    return Err(match gemini {
                        Some(_) => {
                            PoolErr::new("vm_pool_vm_unknown", format!("Gemini 账号 {id} 不存在"))
                        }
                        None => PoolErr::new(
                            "gemini_inventory_unavailable",
                            "暂时无法核对 Gemini 账号，请稍后再试",
                        ),
                    });
                }
            } else {
                return Err(PoolErr::new(
                    "vm_pool_vm_unknown",
                    format!("槽位 {id} 不存在"),
                ));
            }
        }
        seen.insert(id.clone());
        ids.push(id);
    }
    Ok(Some(ids))
}

/// `normalizePoolClientPolicy(value)`.
fn normalize_pool_client_policy(value: Option<&Value>) -> Result<Option<String>, PoolErr> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.is_empty() => Ok(None),
        Some(Value::String(s)) if POOL_CLIENT_POLICIES.contains(&s.as_str()) => Ok(Some(s.clone())),
        Some(_) => Err(PoolErr::new(
            "invalid_vm_pool_client_policy",
            "claude_client_policy 只能是 null、off、claude_code 或 claude_code_or_omp",
        )),
    }
}

/// `geminiEnvIdsForPools(body?.vm_ids)`: asked only when a submitted member looks like a Gemini id.
async fn gemini_ids_for(deps: &P7Deps, vm_ids: Option<&Value>) -> Option<HashSet<String>> {
    let arr = vm_ids?.as_array()?;
    if !arr.iter().any(|v| v.as_str().is_some_and(is_gemini_env_id)) {
        return None;
    }
    let list = deps.gemini.env_ids().await?;
    Some(list.into_iter().filter(|id| is_gemini_env_id(id)).collect())
}

fn known_ids(vms: &[Value]) -> HashSet<String> {
    vms.iter()
        .filter_map(|vm| vm.get("id"))
        .filter(|v| vm2_store::jscompat_local::truthy(v))
        .map(js_string_of)
        .collect()
}

fn as_object(body: &Value) -> Map<String, Value> {
    body.as_object().cloned().unwrap_or_default()
}

fn pool_json(p: &VmPoolRecord) -> Value {
    json!({
        "id": p.id,
        "name": p.name,
        "enabled": p.enabled,
        "claude_client_policy": p.claude_client_policy,
        "vm_ids": p.vm_ids,
        "created_at": p.created_at,
        "updated_at": p.updated_at,
    })
}

// ----------------------------------------------------------------------------- scheduler mirror

/// `mapSchedulerSyncConstraint(error, { op })`.
fn map_scheduler_sync_constraint(e: StoreError, remove: bool) -> StoreError {
    let Some(code) = e.sqlstate().map(str::to_owned) else {
        return e;
    };
    let message = e.to_string();
    let detail = format!("{message} {}", e.constraint().unwrap_or(""));
    let lower_msg = message.to_lowercase();
    let lower_detail = detail.to_lowercase();
    if code == "23505" || lower_msg.contains("unique") || lower_msg.contains("duplicate key") {
        if lower_detail.contains("idx_sched_pools_slug") || lower_detail.contains("slug") {
            return StoreError::rejected("scheduler_pool_slug_taken", "分组池标识 slug 已存在");
        }
        if lower_detail.contains("idx_sched_pools_name") || lower_detail.contains("name") {
            return StoreError::rejected("scheduler_pool_name_taken", "分组池名称已存在");
        }
    }
    if (code == "23503" || lower_msg.contains("foreign key"))
        && (remove
            || lower_detail.contains("api_key_pool_bindings")
            || lower_detail.contains("pool_id"))
    {
        return StoreError::rejected(
            "scheduler_pool_in_use",
            "分组池仍有绑定的 API 密钥，无法删除",
        );
    }
    e
}

/// `isCodexVm(vm)`: GPT slots are not part of the Rust rewrite; only the recorded kind is read.
fn is_codex_vm(vm: &Value) -> bool {
    let s = |k: &str| vm.get(k).and_then(Value::as_str).unwrap_or("");
    s("platform") == "openai"
        || s("kind") == "codex"
        || vm.get("codex_kernel") == Some(&Value::Bool(true))
}

/// `disambiguateLegacyPoolSlug(baseSlug, poolId, isTaken)`.
fn disambiguate_legacy_pool_slug(base: &str, pool_id: &str, taken: &HashSet<String>) -> String {
    let is_taken = |c: &str| taken.contains(&c.to_lowercase());
    if !is_taken(base) {
        return base.to_owned();
    }
    let lower = pool_id.to_lowercase();
    let stripped = lower.strip_prefix("pool_").unwrap_or(&lower);
    let cleaned: String = stripped
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '_' || *c == '-')
        .collect();
    let chars: Vec<char> = cleaned.chars().collect();
    let suffix: String = chars[chars.len().saturating_sub(12)..].iter().collect();
    if !suffix.is_empty() {
        let with_id = format!("{base}-{suffix}");
        if !is_taken(&with_id) {
            return with_id;
        }
    }
    let mut i = 2;
    loop {
        let candidate = format!("{base}-{i}");
        if !is_taken(&candidate) {
            return candidate;
        }
        i += 1;
    }
}

struct MemberRow {
    node_type: String,
    node_id: String,
    enabled: i32,
    member_role: String,
    weight_tier_override: Option<i32>,
    sub_weight_override: Option<i32>,
    member_order: i32,
    created_at: Option<String>,
}

/// `syncVmPoolToSchedulerPoolPgTx(client, 'upsert', pool, vms)`.
async fn sync_upsert(
    tx: &tokio_postgres::Transaction<'_>,
    pool: &VmPoolRecord,
    vms: &[Value],
    now: &str,
) -> Result<Vec<String>, StoreError> {
    let existing = tx
        .query_opt(
            "SELECT id FROM scheduler_pools WHERE id = $1 FOR UPDATE",
            &[&pool.id],
        )
        .await?;
    let trimmed = vm2_store::jscompat_local::js_trim(&pool.name).to_owned();
    let enabled_int: i32 = i32::from(pool.enabled);
    if existing.is_none() {
        let base = slugify_pool_name(&trimmed, &pool.id);
        let like = format!("{base}-%");
        let taken: HashSet<String> = tx
            .query(
                "SELECT LOWER(slug) AS slug FROM scheduler_pools WHERE LOWER(slug) = LOWER($1) OR LOWER(slug) LIKE LOWER($2)",
                &[&base, &like],
            )
            .await?
            .iter()
            .map(|r| r.get::<_, Option<String>>(0).unwrap_or_default().to_lowercase())
            .collect();
        let slug = disambiguate_legacy_pool_slug(&base, &pool.id, &taken);
        let created = if pool.created_at.is_empty() {
            now
        } else {
            &pool.created_at
        };
        let updated = if pool.updated_at.is_empty() {
            now
        } else {
            &pool.updated_at
        };
        tx.execute(
            "INSERT INTO scheduler_pools (\n           id, slug, name, enabled, provider_scope, intra_tier_strategy, system_prompt_mode, created_at, updated_at\n         ) VALUES ($1, $2, $3, $4, 'anthropic', 'inherit', $5, $6, $7)",
            &[
                &pool.id,
                &slug,
                &trimmed,
                &enabled_int,
                &default_system_prompt_mode_for_provider("anthropic"),
                &created,
                &updated,
            ],
        )
        .await?;
    } else {
        tx.execute(
            "UPDATE scheduler_pools SET name = $1, enabled = $2, config_version = config_version + 1, updated_at = $3 WHERE id = $4",
            &[&trimmed, &enabled_int, &now, &pool.id],
        )
        .await?;
    }
    // `Array.isArray(pool.vm_ids)` always holds for a repo record.
    let rows = tx
        .query(
            "SELECT node_type, node_id, enabled, member_role, weight_tier_override, sub_weight_override, member_order, created_at FROM scheduler_pool_members WHERE pool_id = $1 ORDER BY member_order, node_type, node_id",
            &[&pool.id],
        )
        .await?;
    let existing: Vec<MemberRow> = rows
        .iter()
        .map(|r| MemberRow {
            node_type: r.get(0),
            node_id: r.get(1),
            enabled: r.get(2),
            member_role: r.get(3),
            weight_tier_override: r.get(4),
            sub_weight_override: r.get(5),
            member_order: r.get(6),
            created_at: r.get(7),
        })
        .collect();
    let merged = build_synced_vm_pool_members(existing, &pool.vm_ids, vms);
    tx.execute(
        "DELETE FROM scheduler_pool_members WHERE pool_id = $1",
        &[&pool.id],
    )
    .await?;
    for m in &merged {
        let created = m.created_at.clone().unwrap_or_else(|| now.to_owned());
        tx.execute(
            "INSERT INTO scheduler_pool_members (\n             pool_id, node_type, node_id, enabled, member_role,\n             weight_tier_override, sub_weight_override, member_order, created_at, updated_at\n           ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
            &[
                &pool.id,
                &m.node_type,
                &m.node_id,
                &i32::from(m.enabled != 0),
                &(if m.member_role.is_empty() { "active".to_owned() } else { m.member_role.clone() }),
                &m.weight_tier_override,
                &m.sub_weight_override,
                &m.member_order,
                &created,
                &now,
            ],
        )
        .await?;
    }
    Ok(vec![
        "scheduler_pools".to_owned(),
        "scheduler_pool_members".to_owned(),
    ])
}

/// `buildSyncedVmPoolMembers(existingMembers, vmIds, vms)`.
fn build_synced_vm_pool_members(
    existing: Vec<MemberRow>,
    vm_ids: &[String],
    vms: &[Value],
) -> Vec<MemberRow> {
    let is_vm = |t: &str| t == "claude_vm" || t == "codex_vm";
    let (vm_rows, non_vm): (Vec<MemberRow>, Vec<MemberRow>) =
        existing.into_iter().partition(|m| is_vm(&m.node_type));
    let mut prev_by_vm: std::collections::HashMap<String, MemberRow> =
        std::collections::HashMap::new();
    for m in vm_rows {
        // `new Map(...)`: a later entry with the same key wins.
        prev_by_vm.insert(m.node_id.clone(), m);
    }
    let mut out: Vec<MemberRow> = Vec::new();
    for (idx, vm_id) in vm_ids.iter().filter(|id| !is_gemini_env_id(id)).enumerate() {
        let prev = prev_by_vm.get(vm_id);
        let vm = vms
            .iter()
            .rev()
            .find(|v| v.get("id").and_then(Value::as_str) == Some(vm_id.as_str()));
        let node_type = match (vm, prev) {
            (Some(v), _) => {
                if is_codex_vm(v) {
                    "codex_vm".to_owned()
                } else {
                    "claude_vm".to_owned()
                }
            }
            (None, Some(p)) => p.node_type.clone(),
            (None, None) => "claude_vm".to_owned(),
        };
        out.push(MemberRow {
            node_type,
            node_id: vm_id.clone(),
            enabled: prev.map_or(1, |p| i32::from(p.enabled != 0)),
            member_role: prev.map_or_else(|| "active".to_owned(), |p| p.member_role.clone()),
            weight_tier_override: prev.and_then(|p| p.weight_tier_override),
            sub_weight_override: prev.and_then(|p| p.sub_weight_override),
            member_order: prev.map_or(idx as i32, |p| p.member_order),
            created_at: prev
                .and_then(|p| p.created_at.clone())
                .filter(|s| !s.is_empty()),
        });
    }
    out.extend(non_vm);
    out
}

/// `syncVmPoolToSchedulerPoolPgTx(client, 'delete', { id })`.
async fn sync_delete(
    tx: &tokio_postgres::Transaction<'_>,
    id: &str,
) -> Result<Vec<String>, StoreError> {
    if tx
        .query_opt(
            "SELECT id FROM scheduler_pools WHERE id = $1 FOR UPDATE",
            &[&id],
        )
        .await?
        .is_none()
    {
        return Ok(Vec::new());
    }
    vm2_store::repos::scheduler_pools::check_image_pool_delete(tx, id).await?;
    let bound = tx
        .query(
            "SELECT api_key_id, is_default FROM api_key_pool_bindings WHERE pool_id = $1 ORDER BY is_default DESC, api_key_id",
            &[&id],
        )
        .await?;
    tx.execute(
        "DELETE FROM api_key_pool_bindings WHERE pool_id = $1",
        &[&id],
    )
    .await?;
    for row in &bound {
        let key_id: String = row.get(0);
        let is_default: i32 = row.get(1);
        if is_default == 0 {
            continue;
        }
        let next_default: Option<String> = tx
            .query_opt(
                "SELECT pool_id FROM api_key_pool_bindings WHERE api_key_id = $1 ORDER BY is_default DESC, pool_id LIMIT 1",
                &[&key_id],
            )
            .await?
            .map(|r| r.get(0));
        if let Some(nd) = next_default.as_ref() {
            tx.execute(
                "UPDATE api_key_pool_bindings SET is_default = 1 WHERE api_key_id = $1 AND pool_id = $2",
                &[&key_id, nd],
            )
            .await?;
        }
        let next_legacy = next_default.clone().filter(|p| is_legacy_pool_id(p));
        tx.execute(
            "UPDATE api_keys SET default_pool_id = $1, vm_pool_id = CASE WHEN group_type = 'gemini' THEN vm_pool_id ELSE $2 END WHERE id = $3",
            &[&next_default, &next_legacy, &key_id],
        )
        .await?;
    }
    tx.execute(
        "UPDATE scheduler_pools SET fallback_pool_id = NULL WHERE fallback_pool_id = $1",
        &[&id],
    )
    .await?;
    tx.execute(
        "WITH legacy AS (DELETE FROM scheduler_sticky_bindings WHERE pool_id = $1) DELETE FROM scheduler_seat_bindings WHERE pool_id = $1",
        &[&id],
    )
    .await?;
    tx.execute("DELETE FROM scheduler_pools WHERE id = $1", &[&id])
        .await?;
    Ok(vec![
        "scheduler_pools".to_owned(),
        "scheduler_pool_members".to_owned(),
        "api_key_pool_bindings".to_owned(),
        "api_keys".to_owned(),
        "scheduler_sticky_bindings".to_owned(),
    ])
}

/// Pins a closure to the higher-ranked [`vm2_store::repos::TxHook`] signature.
fn tx_hook<T, F>(f: F) -> F
where
    F: for<'a> Fn(&'a tokio_postgres::Transaction<'a>, &'a T) -> HookFuture<'a> + Send + Sync,
{
    f
}

/// `/^pool_[a-f0-9]{8}$/`.
fn is_legacy_pool_id(s: &str) -> bool {
    s.strip_prefix("pool_").is_some_and(|h| {
        h.len() == 8
            && h.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

// ----------------------------------------------------------------------------- routes

/// `GET /api/panel/vm-pools`.
async fn list(State(state): State<PanelState>) -> Response {
    let Some(deps) = deps_or_500(&state) else {
        return crate::p7::missing();
    };
    match deps.store.vm_pools().list().await {
        Ok(pools) => json(
            StatusCode::OK,
            &ok(json!({ "pools": pools.iter().map(pool_json).collect::<Vec<_>>() })),
        ),
        Err(_) => crate::response::internal_error(),
    }
}

/// `POST /api/panel/vm-pools`.
async fn create(State(state): State<PanelState>, body: Body) -> Response {
    let Some(deps) = deps_or_500(&state) else {
        return crate::p7::missing();
    };
    let body = read_json_body_or_empty(body, 64 * 1024).await;
    let body = as_object(&body);
    let vms = Arc::new(deps.slots.list().await);
    let gemini = gemini_ids_for(&deps, body.get("vm_ids")).await;
    let result: Result<VmPoolRecord, PoolErr> = async {
        let name = normalize_pool_name(body.get("name"))?;
        let ids = normalize_pool_members(
            body.get("vm_ids"),
            &known_ids(&vms),
            gemini.as_ref(),
            &HashSet::new(),
        )?;
        // `{ enabled = true }` then `enabled !== false`.
        let enabled = body.get("enabled") != Some(&Value::Bool(false));
        let id_values: Option<Vec<Value>> = ids.map(|v| v.into_iter().map(Value::String).collect());
        let store = deps.store.clone();
        let vms_hook = vms.clone();
        let hook = tx_hook(move |tx, created: &VmPoolRecord| {
            let vms = vms_hook.clone();
            let now = store.now_iso();
            Box::pin(async move {
                sync_upsert(tx, created, &vms, &now)
                    .await
                    .map_err(|e| map_scheduler_sync_constraint(e, false))
            })
        });
        let committed = deps
            .store
            .vm_pools()
            .insert(&name, enabled, id_values.as_deref(), Some(&hook))
            .await?;
        let pool = committed.publish(deps.store.cache().as_ref());
        pool.ok_or_else(|| PoolErr::new("", "create failed"))
    }
    .await;
    match result {
        Ok(pool) => {
            deps.scheduler.config_changed("panel_vm_pool_create");
            json(
                StatusCode::CREATED,
                &ok(json!({ "pool": pool_json(&pool) })),
            )
        }
        Err(e) => fail(&e, "create_failed"),
    }
}

/// `PATCH /api/panel/vm-pools/:id`.
async fn update(
    State(state): State<PanelState>,
    Extension(meta): Extension<super::RequestMeta>,
    body: Body,
) -> Response {
    let Some(deps) = deps_or_500(&state) else {
        return crate::p7::missing();
    };
    let Some(id) = decode_last_segment(&meta.path) else {
        return crate::response::internal_error();
    };
    let body = read_json_body_or_empty(body, 64 * 1024).await;
    let patch = as_object(&body);
    let vms = Arc::new(deps.slots.list().await);
    let gemini = gemini_ids_for(&deps, patch.get("vm_ids")).await;
    let result: Result<Option<VmPoolRecord>, PoolErr> = async {
        let repo = deps.store.vm_pools();
        let Some(pool) = repo.get(&id).await? else {
            return Ok(None);
        };
        // parsePoolPatch
        let has_name = patch.get("name").is_some_and(|v| !v.is_null());
        let has_enabled = patch.get("enabled").is_some_and(|v| !v.is_null());
        let has_vm_ids = patch.contains_key("vm_ids");
        let name = if has_name {
            Some(normalize_pool_name(patch.get("name"))?)
        } else {
            None
        };
        let enabled = if has_enabled {
            match patch.get("enabled") {
                Some(Value::Bool(b)) => Some(*b),
                _ => {
                    return Err(PoolErr::new(
                        "invalid_vm_pool_enabled",
                        "enabled 必须是布尔值",
                    ));
                }
            }
        } else {
            None
        };
        let vm_ids = if has_vm_ids {
            if !patch.get("vm_ids").is_some_and(Value::is_array) {
                return Err(PoolErr::new("invalid_vm_pool_members", "vm_ids 必须是数组"));
            }
            let keep: HashSet<String> = pool.vm_ids.iter().cloned().collect();
            normalize_pool_members(
                patch.get("vm_ids"),
                &known_ids(&vms),
                gemini.as_ref(),
                &keep,
            )?
        } else {
            None
        };
        let has_policy = patch.contains_key("claude_client_policy");
        let policy = if has_policy {
            normalize_pool_client_policy(patch.get("claude_client_policy"))?
        } else {
            None
        };
        let has_mutation = has_name || has_enabled || has_vm_ids;
        if !has_mutation && !has_policy {
            return Ok(Some(pool));
        }
        let mut next = Some(pool);
        if has_mutation {
            let id_values: Option<Vec<Value>> = vm_ids
                .as_ref()
                .map(|v| v.iter().cloned().map(Value::String).collect());
            let store = deps.store.clone();
            let vms_hook = vms.clone();
            let hook = tx_hook(move |tx, updated: &VmPoolRecord| {
                let vms = vms_hook.clone();
                let now = store.now_iso();
                Box::pin(async move {
                    sync_upsert(tx, updated, &vms, &now)
                        .await
                        .map_err(|e| map_scheduler_sync_constraint(e, false))
                })
            });
            let committed = repo
                .update(
                    &id,
                    name.as_deref(),
                    enabled,
                    id_values.as_deref(),
                    Some(&hook),
                )
                .await?;
            next = committed.publish(deps.store.cache().as_ref());
        }
        if has_policy {
            next = repo.set_client_policy(&id, policy.as_deref()).await?;
        }
        Ok(next)
    }
    .await;
    match result {
        Ok(Some(pool)) => {
            deps.scheduler.config_changed("panel_vm_pool_update");
            json(StatusCode::OK, &ok(json!({ "pool": pool_json(&pool) })))
        }
        Ok(None) => json(
            StatusCode::NOT_FOUND,
            &json!({ "ok": false, "error": { "message": "账号池不存在", "code": "vm_pool_not_found" } }),
        ),
        Err(e) => fail(&e, "update_failed"),
    }
}

/// `DELETE /api/panel/vm-pools/:id`.
async fn remove(
    State(state): State<PanelState>,
    Extension(meta): Extension<super::RequestMeta>,
) -> Response {
    let Some(deps) = deps_or_500(&state) else {
        return crate::p7::missing();
    };
    let Some(id) = decode_last_segment(&meta.path) else {
        return crate::response::internal_error();
    };
    // Reject missing and in-use pools before revoking any live bindings.
    // delete_if_unused repeats both checks under the pool reference lock.
    let repo = deps.store.vm_pools();
    match repo.get(&id).await {
        Ok(Some(_)) => {}
        Ok(None) => return delete_rejected("vm_pool_not_found", None),
        Err(e) => return fail(&PoolErr::from(e), "delete_failed"),
    }
    match repo.count_keys(&id).await {
        Ok(0) => {}
        Ok(keys) => return delete_rejected("vm_pool_in_use", Some(keys)),
        Err(e) => return fail(&PoolErr::from(e), "delete_failed"),
    }
    if let Err(response) = super::scheduler_pools::revoke_pool(&deps, &id).await {
        return response;
    }
    let hook_id = id.clone();
    let hook = tx_hook(move |tx, _out: &DeleteOutcome| {
        let id = hook_id.clone();
        Box::pin(async move {
            sync_delete(tx, &id)
                .await
                .map_err(|e| map_scheduler_sync_constraint(e, true))
        })
    });
    let result = repo.delete_if_unused(&id, Some(&hook)).await;
    match result {
        Ok(committed) => {
            let outcome = committed.publish(deps.store.cache().as_ref());
            if !outcome.ok {
                return delete_rejected(
                    outcome.error.as_deref().unwrap_or("delete_failed"),
                    outcome.keys,
                );
            }
            deps.scheduler.config_changed("panel_vm_pool_delete");
            json(StatusCode::OK, &json!({ "ok": true, "deleted": id }))
        }
        Err(e) => fail(&PoolErr::from(e), "delete_failed"),
    }
}

fn delete_rejected(code: &str, keys: Option<i64>) -> Response {
    let message = if code == "vm_pool_in_use" {
        "仍有密钥绑定该账号池"
    } else {
        "账号池不存在"
    };
    let mut err = Map::new();
    err.insert("message".into(), json!(message));
    err.insert("code".into(), json!(code));
    if let Some(k) = keys {
        err.insert("keys".into(), json!(k));
    }
    json(
        vm_pool_http_status(code),
        &json!({ "ok": false, "error": Value::Object(err) }),
    )
}
