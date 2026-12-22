//! Scheduler center: `scheduler_pools`, `scheduler_pool_members`, `api_key_pool_bindings`
//! (+ `api_keys.default_pool_id` / `pool_binding_mode`), `scheduler_sticky_bindings`,
//! `scheduler_node_penalties`, and the leader-only legacy backfill.
//! Port of `src/lib/db/repos/scheduler-pools-repo.mjs` (the SQLite-dialect statements as
//! translated by `pg/sql-compat.mjs`, plus the `*PgAsync` loaders).
//!
//! Node ran the multi-statement writes (`setMembers`, `forceRemove`, `setKeyBindings`,
//! `bootstrapSchedulerPools`) through the synchronous worker's single transaction; here each is
//! one explicit transaction. `update` read the row and wrote it back without a lock; here the
//! read is `SELECT … FOR UPDATE` in the same transaction so two concurrent patches cannot lose
//! each other's fields.

use super::{Committed, committed, committed_if};
use crate::Store;
use crate::error::{Result, StoreError};
use crate::jscompat_local::{js_trim, to_js_string, to_number, truthy};
use crate::loose::{Js, to_i32, to_i64};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use tokio_postgres::Row;
use tokio_postgres::types::ToSql;

pub const DEFAULT_PROVIDER_SCOPE: &str = "mixed";
pub const DEFAULT_INTRA_TIER_STRATEGY: &str = "inherit";
pub const DEFAULT_SESSION_OVERFLOW_POLICY: &str = "spill_immediately";
pub const DEFAULT_SYSTEM_PROMPT_PRESET: &str = "official_full";
pub const DEFAULT_CLIENT_SYSTEM_POLICY: &str = "prepend_pool";
pub const DEFAULT_JEV_PROFILE: &str = "inherit_global";
pub const DEFAULT_POOL_ROLE: &str = "standard";
pub const DEFAULT_PROMPT_MASK_MODE: &str = "inherit";

/// `normalizePromptMaskMode` (`on` | `off` | `inherit`, default `inherit`).
pub fn normalize_prompt_mask_mode(raw: Option<&Value>) -> String {
    let s = match raw {
        None | Some(Value::Null) => String::new(),
        Some(v) => js_trim(&to_js_string(v)).to_lowercase(),
    };
    match s.as_str() {
        "on" | "off" | "inherit" => s,
        _ => DEFAULT_PROMPT_MASK_MODE.to_string(),
    }
}

/// `normalizePromptMaskOverride` (`on` | `off` | `None`).
pub fn normalize_prompt_mask_override(raw: Option<&Value>) -> Option<String> {
    let s = match raw {
        None | Some(Value::Null) => return None,
        Some(v) => js_trim(&to_js_string(v)).to_lowercase(),
    };
    match s.as_str() {
        "on" | "off" => Some(s),
        _ => None,
    }
}

/// PG 037 `scheduler_pools.claude_client_policy` CHECK constraint validation
/// (`NULL` follows the panel default).
pub fn normalize_claude_client_policy(raw: Option<&Value>) -> Result<Option<String>> {
    let Some(v) = raw else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    let s = js_trim(&to_js_string(v)).to_string();
    if s.is_empty() {
        return Ok(None);
    }
    if super::vm_pools::CLIENT_POLICIES.contains(&s.as_str()) {
        Ok(Some(s))
    } else {
        Err(StoreError::rejected(
            "invalid_client_policy",
            format!("不支持的 claude_client_policy: {s}"),
        ))
    }
}

/// `normalizeProviderScope`.
pub fn normalize_provider_scope(scope: Option<&Value>) -> String {
    let raw = match scope {
        None | Some(Value::Null) => DEFAULT_PROVIDER_SCOPE.to_string(),
        Some(v) => js_trim(&to_js_string(v)).to_lowercase(),
    };
    if raw == "gemini" {
        return "google".to_string();
    }
    if raw.is_empty() {
        DEFAULT_PROVIDER_SCOPE.to_string()
    } else {
        raw
    }
}

/// `isPromptLockedProvider`.
pub fn is_prompt_locked_provider(scope: &str) -> bool {
    let s = normalize_provider_scope(Some(&Value::String(scope.to_string())));
    s == "openai" || s == "google"
}

/// `defaultSystemPromptModeForProvider`.
pub fn default_system_prompt_mode_for_provider(scope: &str) -> &'static str {
    if is_prompt_locked_provider(scope) {
        "passthrough"
    } else {
        "inherit_global"
    }
}

fn random_hex4() -> String {
    super::random_hex(4)
}

fn replace_runs(s: &str, keep: impl Fn(char) -> bool) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_run = false;
    for c in s.chars() {
        if keep(c) {
            out.push(c);
            in_run = false;
        } else if !in_run {
            out.push('-');
            in_run = true;
        }
    }
    out.trim_matches('-').to_string()
}

/// `slugifyPoolName(name, fallbackId)`.
pub fn slugify_pool_name(name: &str, fallback_id: &str) -> String {
    let base = replace_runs(&js_trim(name).to_lowercase(), |c| {
        c.is_ascii_lowercase() || c.is_ascii_digit()
    });
    if !base.is_empty() {
        return base;
    }
    let fb = replace_runs(&js_trim(fallback_id).to_lowercase(), |c| {
        c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-'
    });
    if !fb.is_empty() {
        return fb;
    }
    format!("pool-{}", random_hex4())
}

fn assert_prompt_policy(provider_scope: &str, mode: &str) -> Result<()> {
    if is_prompt_locked_provider(provider_scope) && mode != "passthrough" {
        return Err(StoreError::rejected(
            "pool_prompt_unsupported_provider",
            format!("provider_scope={provider_scope} 仅支持 system_prompt_mode=passthrough"),
        ));
    }
    Ok(())
}

/// `parseJsonArray`.
pub fn parse_json_array(raw: Option<&str>) -> Vec<Value> {
    let Some(raw) = raw else { return Vec::new() };
    if js_trim(raw).is_empty() {
        return Vec::new();
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Array(a)) => a,
        _ => Vec::new(),
    }
}

/// `encodeJsonStringArray(values, jsonFallback)`.
fn encode_json_string_array(values: Option<&Value>, fallback: Option<&Value>) -> String {
    if let Some(Value::Array(a)) = values {
        let strs: Vec<Value> = a.iter().map(|t| Value::String(to_js_string(t))).collect();
        return crate::jscompat_local::json_stringify(&Value::Array(strs));
    }
    if let Some(Value::String(s)) = fallback {
        return s.clone();
    }
    "[]".to_string()
}

/// `normalizeNullableIdleFirstWindow`.
fn normalize_idle_first_window(raw: Option<&Value>) -> Option<f64> {
    match raw {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(v) => {
            let n = to_number(v);
            n.is_finite().then(|| n.trunc())
        }
    }
}

fn opt_i32(v: Option<f64>) -> Result<Option<i32>> {
    v.map(to_i32).transpose()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PoolMember {
    pub pool_id: String,
    pub node_type: String,
    pub node_id: String,
    pub enabled: bool,
    pub member_role: String,
    pub weight_tier_override: Option<i64>,
    pub sub_weight_override: Option<i64>,
    pub member_order: i64,
    pub prompt_mask_override: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl PoolMember {
    fn from_row(r: &Row) -> Self {
        let prompt_mask_override = r
            .try_get::<_, Option<String>>("prompt_mask_override")
            .ok()
            .flatten()
            .and_then(|s| normalize_prompt_mask_override(Some(&Value::String(s))));
        PoolMember {
            pool_id: r.get("pool_id"),
            node_type: r.get("node_type"),
            node_id: r.get("node_id"),
            enabled: r.get::<_, i32>("enabled") != 0,
            member_role: r.get("member_role"),
            weight_tier_override: r
                .get::<_, Option<i32>>("weight_tier_override")
                .map(i64::from),
            sub_weight_override: r
                .get::<_, Option<i32>>("sub_weight_override")
                .map(i64::from),
            member_order: r.get::<_, i32>("member_order") as i64,
            prompt_mask_override,
            created_at: r.get("created_at"),
            updated_at: r.get("updated_at"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SchedulerPool {
    pub id: String,
    pub slug: String,
    pub name: String,
    pub description: String,
    pub enabled: bool,
    pub exclusive_members: bool,
    pub provider_scope: String,
    pub plan_tags: Vec<Value>,
    pub plan_tags_json: String,
    pub pool_role: String,
    pub sort_order: i64,
    pub fallback_pool_id: Option<String>,
    pub allow_cross_prompt_fallback: bool,
    pub intra_tier_strategy: String,
    pub session_queue_max: i64,
    pub session_queue_timeout_ms: i64,
    pub queue_wait_ms: i64,
    pub queue_max: i64,
    pub machine_sticky_enabled: bool,
    pub machine_ttl_seconds: i64,
    pub session_sticky_enabled: bool,
    pub session_ttl_seconds: i64,
    pub session_busy_wait_ms: i64,
    pub session_overflow_policy: String,
    pub unbound_idle_first_window_seconds: Option<i64>,
    pub system_prompt_mode: String,
    pub system_prompt_preset: String,
    pub system_prompt_text: String,
    pub client_system_policy: String,
    pub jev_profile: String,
    pub required_runtime_capabilities: Vec<Value>,
    pub required_runtime_capabilities_json: String,
    pub allowed_models: Vec<Value>,
    pub allowed_models_json: String,
    pub prompt_mask_mode: String,
    pub claude_client_policy: Option<String>,
    pub reject_foreign_session: Option<String>,
    pub config_version: i64,
    pub members: Vec<PoolMember>,
    pub created_at: String,
    pub updated_at: String,
}

impl SchedulerPool {
    fn from_row(r: &Row, members: Vec<PoolMember>) -> Self {
        let i = |c: &str| r.get::<_, i32>(c) as i64;
        let b = |c: &str| r.get::<_, i32>(c) != 0;
        let plan_tags_json: String = r.get("plan_tags_json");
        let caps_json: String = r.get("required_runtime_capabilities_json");
        let allowed_models_json: String = r
            .try_get::<_, Option<String>>("allowed_models_json")
            .ok()
            .flatten()
            .unwrap_or_else(|| "[]".to_string());
        let prompt_mask_raw: Option<String> = r
            .try_get::<_, Option<String>>("prompt_mask_mode")
            .ok()
            .flatten();
        let prompt_mask_mode =
            normalize_prompt_mask_mode(prompt_mask_raw.map(Value::String).as_ref());
        let claude_client_policy: Option<String> = r
            .try_get::<_, Option<String>>("claude_client_policy")
            .ok()
            .flatten();
        let cv: i64 = r.get("config_version");
        SchedulerPool {
            id: r.get("id"),
            slug: r.get("slug"),
            name: r.get("name"),
            description: r.get("description"),
            enabled: b("enabled"),
            exclusive_members: b("exclusive_members"),
            provider_scope: r.get("provider_scope"),
            plan_tags: parse_json_array(Some(&plan_tags_json)),
            plan_tags_json,
            pool_role: r.get("pool_role"),
            sort_order: i("sort_order"),
            fallback_pool_id: r.get("fallback_pool_id"),
            allow_cross_prompt_fallback: b("allow_cross_prompt_fallback"),
            intra_tier_strategy: r.get("intra_tier_strategy"),
            session_queue_max: i("session_queue_max"),
            session_queue_timeout_ms: i("session_queue_timeout_ms"),
            queue_wait_ms: i("queue_wait_ms"),
            queue_max: i("queue_max"),
            machine_sticky_enabled: b("machine_sticky_enabled"),
            machine_ttl_seconds: i("machine_ttl_seconds"),
            session_sticky_enabled: b("session_sticky_enabled"),
            session_ttl_seconds: i("session_ttl_seconds"),
            session_busy_wait_ms: i("session_busy_wait_ms"),
            session_overflow_policy: r.get("session_overflow_policy"),
            unbound_idle_first_window_seconds: r
                .get::<_, Option<i32>>("unbound_idle_first_window_seconds")
                .map(i64::from),
            system_prompt_mode: r.get("system_prompt_mode"),
            system_prompt_preset: r.get("system_prompt_preset"),
            system_prompt_text: r.get("system_prompt_text"),
            client_system_policy: r.get("client_system_policy"),
            jev_profile: r.get("jev_profile"),
            required_runtime_capabilities: parse_json_array(Some(&caps_json)),
            required_runtime_capabilities_json: caps_json,
            allowed_models: parse_json_array(Some(&allowed_models_json)),
            allowed_models_json,
            prompt_mask_mode,
            claude_client_policy,
            reject_foreign_session: r.try_get("reject_foreign_session").unwrap_or(None),
            config_version: if cv == 0 { 1 } else { cv },
            members,
            created_at: r.get("created_at"),
            updated_at: r.get("updated_at"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct KeyPoolBinding {
    pub api_key_id: String,
    pub pool_id: String,
    pub is_default: bool,
    pub created_at: String,
}

impl KeyPoolBinding {
    fn from_row(r: &Row) -> Self {
        KeyPoolBinding {
            api_key_id: r.get("api_key_id"),
            pool_id: r.get("pool_id"),
            is_default: r.get::<_, i32>("is_default") != 0,
            created_at: r.get("created_at"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BoundKeySummary {
    pub access_mode: Option<String>,
    pub platforms: Option<Value>,
    pub api_key_id: String,
    pub pool_id: String,
    pub name: Option<String>,
    pub key_prefix: Option<String>,
    pub status: String,
    pub is_default: bool,
    pub pool_binding_mode: String,
    pub max_concurrency: i64,
    pub rpm: i64,
    pub requests: i64,
}

impl BoundKeySummary {
    fn from_row(r: &Row) -> Self {
        let mode: String = r.get("pool_binding_mode");
        BoundKeySummary {
            access_mode: r.get("access_mode"),
            platforms: r.get("platforms"),
            api_key_id: r.get("api_key_id"),
            pool_id: r.get("pool_id"),
            name: r.get("name"),
            key_prefix: r.get("key_prefix"),
            status: r
                .get::<_, Option<String>>("status")
                .unwrap_or_else(|| "active".into()),
            is_default: r.get::<_, i32>("is_default") != 0,
            pool_binding_mode: if mode == "strict_pool" {
                mode
            } else {
                "legacy_scope".into()
            },
            max_concurrency: r.get::<_, Option<i32>>("max_concurrency").unwrap_or(0) as i64,
            rpm: r.get::<_, Option<i32>>("rpm").unwrap_or(0) as i64,
            requests: r.get::<_, Option<i64>>("requests").unwrap_or(0),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StickyBinding {
    pub scope_kind: String,
    pub pool_id: String,
    pub model_family: String,
    pub identity_id: String,
    pub node_type: String,
    pub node_id: String,
    pub machine_id: Option<String>,
    pub stood_in: bool,
    pub bound_at_ms: i64,
    pub last_seen_ms: i64,
    pub expires_at_ms: i64,
    pub hits: i64,
    pub generation: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_key: Option<String>,
}

impl StickyBinding {
    fn from_row(r: &Row) -> Self {
        let generation: i64 = r.get("generation");
        StickyBinding {
            scope_kind: r.get("scope_kind"),
            pool_id: r.get("pool_id"),
            model_family: r.get("model_family"),
            identity_id: r.get("identity_id"),
            node_type: r.get("node_type"),
            node_id: r.get("node_id"),
            machine_id: r.get("machine_id"),
            stood_in: r.get::<_, i32>("stood_in") != 0,
            bound_at_ms: r.get("bound_at_ms"),
            last_seen_ms: r.get("last_seen_ms"),
            expires_at_ms: r.get("expires_at_ms"),
            hits: r.get("hits"),
            generation: if generation == 0 { 1 } else { generation },
            node_key: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NodePenalty {
    #[serde(skip)]
    pub codex_grant: Option<gateway_store::codex_grant::CodexGrant>,
    pub node_type: String,
    pub node_id: String,
    pub model_scope: String,
    pub reason: String,
    pub cooldown_until_ms: i64,
    pub ladder_step: i64,
    pub updated_at: String,
}

impl NodePenalty {
    fn from_row(r: &Row) -> Self {
        NodePenalty {
            codex_grant: r
                .get::<_, Option<String>>("codex_grant")
                .and_then(|s| serde_json::from_str(&s).ok()),
            node_type: r.get("node_type"),
            node_id: r.get("node_id"),
            model_scope: r.get("model_scope"),
            reason: r.get("reason"),
            cooldown_until_ms: r.get("cooldown_until_ms"),
            ladder_step: r.get::<_, i32>("ladder_step") as i64,
            updated_at: r.get("updated_at"),
        }
    }
}

/// One row of PG 034 `scheduler_credential_health_states` (`listCredentialHealthStatesPgAsync`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CredentialHealthState {
    pub node_key: String,
    pub node_type: String,
    pub node_id: String,
    pub channel: String,
    pub axis: String,
    pub scope_kind: String,
    pub scope_id: String,
    pub code: String,
    pub source: String,
    pub observed_at_ms: i64,
    pub until_ms: i64,
    pub confirm_deadline_ms: i64,
    pub history_json: String,
    pub updated_at_ms: i64,
}

impl CredentialHealthState {
    fn from_row(r: &Row) -> Self {
        let node_type: String = r.get("node_type");
        let node_id: String = r.get("node_id");
        let observed_at_ms: i64 = r.get("observed_at_ms");
        let scope_kind: String = r
            .try_get::<_, Option<String>>("scope_kind")
            .ok()
            .flatten()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "account".to_string());
        let scope_id: String = r
            .try_get::<_, Option<String>>("scope_id")
            .ok()
            .flatten()
            .unwrap_or_default();
        let history_json: String = r
            .try_get::<_, Option<String>>("history_json")
            .ok()
            .flatten()
            .unwrap_or_else(|| "[]".to_string());
        CredentialHealthState {
            node_key: format!("{node_type}:{node_id}"),
            node_type,
            node_id,
            channel: r.get("channel"),
            axis: r.get("axis"),
            scope_kind,
            scope_id,
            code: r.get("code"),
            source: r.get("source"),
            observed_at_ms,
            until_ms: r.get("until_ms"),
            confirm_deadline_ms: r.get("confirm_deadline_ms"),
            history_json,
            updated_at_ms: observed_at_ms,
        }
    }
}

/// Filter of `queryStickyBindings` / `deleteStickyBindings` (`nowMs` defaults to the clock).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct StickyFilter {
    pub pool_id: Option<String>,
    pub scope_kind: Option<String>,
    pub model_family: Option<String>,
    pub identity_id: Option<String>,
    pub machine_id: Option<String>,
    pub session_id: Option<String>,
    pub node_type: Option<String>,
    pub node_id: Option<String>,
    #[serde(rename = "includeExpired")]
    pub include_expired: bool,
    #[serde(rename = "nowMs")]
    pub now_ms: Option<i64>,
    pub limit: Option<f64>,
    #[serde(rename = "allowAll")]
    pub allow_all: bool,
}

fn nonempty(v: &Option<String>) -> Option<&str> {
    v.as_deref().filter(|s| !s.is_empty())
}

/// Sticky-binding upsert entry (`upsertStickyBinding`).
#[derive(Clone, Debug, Default, Deserialize)]
pub struct StickyEntry {
    pub scope_kind: String,
    pub pool_id: String,
    pub model_family: String,
    pub identity_id: String,
    pub node_type: String,
    pub node_id: String,
    #[serde(default)]
    pub machine_id: Option<String>,
    #[serde(default, deserialize_with = "crate::loose::opt_bool")]
    pub stood_in: Option<bool>,
    #[serde(default)]
    pub bound_at_ms: Option<i64>,
    #[serde(default)]
    pub last_seen_ms: Option<i64>,
    pub expires_at_ms: i64,
    #[serde(default)]
    pub hits: Option<i64>,
    #[serde(default)]
    pub generation: Option<i64>,
}

/// Result of [`SchedulerPoolsRepo::bootstrap`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct BootstrapReport {
    pub skipped: bool,
    pub reason: Option<String>,
    pub pools: i64,
    pub members: i64,
    pub bindings: i64,
    #[serde(rename = "apiKeysUpdated")]
    pub api_keys_updated: i64,
}

const MEMBERS_BY_POOL: &str = "SELECT * FROM scheduler_pool_members WHERE pool_id = $1 ORDER BY member_order, node_type, node_id";
const BOUND_KEY_SUMMARY_SELECT: &str = "SELECT b.api_key_id, b.pool_id, b.is_default, b.created_at, k.name, k.key_prefix, \
     k.status, k.pool_binding_mode, k.max_concurrency, k.rpm, k.requests, \
     to_jsonb(k)->>'access_mode' AS access_mode, to_jsonb(k)->'platforms' AS platforms \
     FROM api_key_pool_bindings b INNER JOIN api_keys k ON k.id = b.api_key_id";
const UPDATE_KEY_DEFAULT_AND_VM_POOL: &str = "UPDATE api_keys SET default_pool_id = $1, vm_pool_id = CASE WHEN group_type = 'gemini' THEN vm_pool_id ELSE $2 END WHERE id = $3";
const POOL_TABLES: &[&str] = &["scheduler_pools", "scheduler_pool_members"];

/// `mapConstraint(error, { op })`.
fn map_constraint(e: StoreError, op_remove: bool) -> StoreError {
    let detail = e.constraint_detail().to_lowercase();
    if e.is_unique_violation() {
        if detail.contains("idx_sched_pools_slug") || detail.contains("slug") {
            return StoreError::rejected("scheduler_pool_slug_taken", "分组池标识 slug 已存在");
        }
        if detail.contains("idx_sched_pools_name") || detail.contains("name") {
            return StoreError::rejected("scheduler_pool_name_taken", "分组池名称已存在");
        }
    }
    if e.is_foreign_key_violation()
        && (op_remove || detail.contains("api_key_pool_bindings") || detail.contains("pool_id"))
    {
        return StoreError::rejected(
            "scheduler_pool_in_use",
            "分组池仍有绑定的 API 密钥，无法删除",
        );
    }
    e
}

fn image_binding_conflict() -> StoreError {
    StoreError::rejected(
        "image_key_binding_conflict",
        "生图专属密钥的账号池绑定请在密钥编辑中修改",
    )
}

async fn lock_standard_key(tx: &tokio_postgres::Transaction<'_>, id: &str) -> Result<()> {
    if tx
        .query_opt(
            "SELECT to_jsonb(k)->>'key_mode' FROM api_keys k WHERE id=$1 FOR UPDATE",
            &[&id],
        )
        .await?
        .is_some_and(|r| r.get::<_, Option<String>>(0).as_deref() == Some("image_only"))
    {
        return Err(image_binding_conflict());
    }
    Ok(())
}

/// The caller holds the pool row FOR UPDATE so a concurrent binding cannot appear
/// between the reference check and deletion (including the legacy VM pool mirror).
pub async fn check_image_pool_delete(tx: &tokio_postgres::Transaction<'_>, id: &str) -> Result<()> {
    if tx.query_opt("SELECT 1 FROM api_keys k WHERE to_jsonb(k)->>'key_mode'='image_only' AND (k.default_pool_id=$1 OR k.vm_pool_id=$1 OR EXISTS (SELECT 1 FROM api_key_pool_bindings b WHERE b.api_key_id=k.id AND b.pool_id=$1)) LIMIT 1", &[&id]).await?.is_some() {
        return Err(image_binding_conflict());
    }
    Ok(())
}

pub(super) async fn replace_bindings(
    tx: &tokio_postgres::Transaction<'_>,
    id: &str,
    pools: &[String],
    default: Option<&str>,
    now: &str,
) -> Result<()> {
    tx.execute(
        "DELETE FROM api_key_pool_bindings WHERE api_key_id = $1",
        &[&id],
    )
    .await?;
    for pid in pools {
        let is_default = i32::from(Some(pid.as_str()) == default);
        tx.execute("INSERT INTO api_key_pool_bindings (api_key_id, pool_id, is_default, created_at) VALUES ($1, $2, $3, $4)", &[&id, pid, &is_default, &now]).await?;
    }
    Ok(())
}

/// `/^pool_[a-f0-9]{8}$/`: a legacy vm_pools id mirrored into `api_keys.vm_pool_id`.
fn legacy_pool_id(pid: Option<&str>) -> Option<String> {
    let p = pid?;
    let hex = p.strip_prefix("pool_")?;
    (hex.len() == 8
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    .then(|| p.to_string())
}

type Params = Vec<Box<dyn ToSql + Sync + Send>>;

fn refs(p: &Params) -> Vec<&(dyn ToSql + Sync)> {
    p.iter()
        .map(|b| b.as_ref() as &(dyn ToSql + Sync))
        .collect()
}

pub struct SchedulerPoolsRepo {
    store: Store,
}

impl SchedulerPoolsRepo {
    pub(super) async fn lock_image_pools(
        tx: &tokio_postgres::Transaction<'_>,
        pools: &[String],
    ) -> Result<Vec<SchedulerPool>> {
        let rows = tx
            .query(
                "SELECT * FROM scheduler_pools WHERE id=ANY($1) ORDER BY id FOR UPDATE",
                &[&pools],
            )
            .await?;
        if rows.len() != pools.len() {
            return Err(StoreError::rejected(
                "invalid_image_pool_binding",
                "生图池不存在或重复",
            ));
        }
        let mut locked = Vec::with_capacity(rows.len());
        for row in rows {
            let pool_id: &str = row.get("id");
            let members = tx.query(MEMBERS_BY_POOL, &[&pool_id]).await?;
            locked.push(SchedulerPool::from_row(
                &row,
                members.iter().map(PoolMember::from_row).collect(),
            ));
        }
        Ok(locked)
    }

    pub fn new(store: Store) -> Self {
        Self { store }
    }

    // ------------------------------------------------------------------ pools

    /// `listSchedulerPoolsPgAsync` / `list()`.
    pub async fn list(&self) -> Result<Vec<SchedulerPool>> {
        let c = self.store.db().heavy().await?;
        let pools = c
            .query(
                "SELECT * FROM scheduler_pools ORDER BY sort_order, created_at, id",
                &[],
            )
            .await?;
        let members = c
            .query(
                "SELECT * FROM scheduler_pool_members ORDER BY pool_id, member_order, node_type, node_id",
                &[],
            )
            .await?;
        let mut grouped: HashMap<String, Vec<PoolMember>> = HashMap::new();
        for m in &members {
            let m = PoolMember::from_row(m);
            grouped.entry(m.pool_id.clone()).or_default().push(m);
        }
        Ok(pools
            .iter()
            .map(|r| {
                let id: String = r.get("id");
                SchedulerPool::from_row(r, grouped.remove(&id).unwrap_or_default())
            })
            .collect())
    }

    async fn get_on(
        c: &impl tokio_postgres::GenericClient,
        id: &str,
    ) -> Result<Option<SchedulerPool>> {
        let Some(row) = c
            .query_opt("SELECT * FROM scheduler_pools WHERE id = $1", &[&id])
            .await?
        else {
            return Ok(None);
        };
        let members = c.query(MEMBERS_BY_POOL, &[&id]).await?;
        Ok(Some(SchedulerPool::from_row(
            &row,
            members.iter().map(PoolMember::from_row).collect(),
        )))
    }

    pub async fn get(&self, id: &str) -> Result<Option<SchedulerPool>> {
        let c = self.store.db().hot().await?;
        Self::get_on(&**c, id).await
    }

    pub async fn get_by_slug(&self, slug: &str) -> Result<Option<SchedulerPool>> {
        let c = self.store.db().hot().await?;
        let Some(row) = c
            .query_opt(
                "SELECT * FROM scheduler_pools WHERE LOWER(slug) = LOWER($1)",
                &[&slug],
            )
            .await?
        else {
            return Ok(None);
        };
        let id: String = row.get("id");
        let members = c.query(MEMBERS_BY_POOL, &[&id]).await?;
        Ok(Some(SchedulerPool::from_row(
            &row,
            members.iter().map(PoolMember::from_row).collect(),
        )))
    }

    /// `insert(input)` (loose JS input object).
    pub async fn insert(
        &self,
        input: &Map<String, Value>,
    ) -> Result<Committed<Option<SchedulerPool>>> {
        let js = Js(input);
        let now = self.store.now_iso();
        let id = match js.get("id").filter(|v| truthy(v)) {
            Some(v) => to_js_string(v),
            None => format!("pool_{}", random_hex4()),
        };
        let name = js_trim(&js.str_or("name").unwrap_or_default()).to_string();
        let slug = match js.get("slug").filter(|v| truthy(v)) {
            Some(v) => js_trim(&to_js_string(v)).to_lowercase(),
            None => slugify_pool_name(&name, &id),
        };
        let provider_scope = normalize_provider_scope(js.get("provider_scope"));
        let mode = match js.nn("system_prompt_mode") {
            Some(v) if !js_trim(&to_js_string(v)).is_empty() => {
                js_trim(&to_js_string(v)).to_string()
            }
            _ => default_system_prompt_mode_for_provider(&provider_scope).to_string(),
        };
        assert_prompt_policy(&provider_scope, &mode)?;
        let prompt_mask_mode = if is_prompt_locked_provider(&provider_scope) {
            "off".to_string()
        } else {
            normalize_prompt_mask_mode(js.get("prompt_mask_mode"))
        };
        let claude_client_policy = normalize_claude_client_policy(js.get("claude_client_policy"))?;
        let flag = |k: &str, d: bool| -> i32 { js.nn(k).map(truthy).unwrap_or(d) as i32 };
        let num = |k: &str, d: f64| -> f64 { js.nn(k).map(to_number).unwrap_or(d) };
        let s = |k: &str, d: &str| -> String { js.str_nn(k).unwrap_or_else(|| d.to_string()) };
        let params: Params = vec![
            Box::new(id.clone()),
            Box::new(slug),
            Box::new(name),
            Box::new(s("description", "")),
            Box::new(flag("enabled", true)),
            Box::new(flag("exclusive_members", false)),
            Box::new(provider_scope),
            Box::new(encode_json_string_array(
                js.get("plan_tags"),
                js.get("plan_tags_json"),
            )),
            Box::new(s("pool_role", DEFAULT_POOL_ROLE)),
            Box::new(to_i32(num("sort_order", 0.0))?),
            Box::new(js.str_nn("fallback_pool_id")),
            Box::new(flag("allow_cross_prompt_fallback", false)),
            Box::new(s("intra_tier_strategy", DEFAULT_INTRA_TIER_STRATEGY)),
            Box::new(to_i32(num("session_queue_max", 16.0))?),
            Box::new(to_i32(num("session_queue_timeout_ms", 60000.0))?),
            Box::new(to_i32(num("queue_wait_ms", 15000.0))?),
            Box::new(to_i32(num("queue_max", 50.0))?),
            Box::new(flag("machine_sticky_enabled", true)),
            Box::new(to_i32(num("machine_ttl_seconds", 604800.0))?),
            Box::new(flag("session_sticky_enabled", true)),
            Box::new(to_i32(num("session_ttl_seconds", 86400.0))?),
            Box::new(to_i32(num("session_busy_wait_ms", 0.0))?),
            Box::new(s(
                "session_overflow_policy",
                DEFAULT_SESSION_OVERFLOW_POLICY,
            )),
            Box::new(opt_i32(normalize_idle_first_window(
                js.get("unbound_idle_first_window_seconds"),
            ))?),
            Box::new(mode),
            Box::new(s("system_prompt_preset", DEFAULT_SYSTEM_PROMPT_PRESET)),
            Box::new(s("system_prompt_text", "")),
            Box::new(s("client_system_policy", DEFAULT_CLIENT_SYSTEM_POLICY)),
            Box::new(s("jev_profile", DEFAULT_JEV_PROFILE)),
            Box::new(encode_json_string_array(
                js.get("required_runtime_capabilities"),
                js.get("required_runtime_capabilities_json"),
            )),
            Box::new(encode_json_string_array(
                js.get("allowed_models"),
                js.get("allowed_models_json"),
            )),
            Box::new(prompt_mask_mode),
            Box::new(claude_client_policy),
            Box::new(to_i64(num("config_version", 1.0))?),
            Box::new(js.str_or("created_at").unwrap_or_else(|| now.clone())),
            Box::new(js.str_or("updated_at").unwrap_or_else(|| now.clone())),
            Box::new(
                js.get("reject_foreign_session")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            ),
        ];
        let sql = "INSERT INTO scheduler_pools (id, slug, name, description, enabled, exclusive_members, provider_scope, \
             plan_tags_json, pool_role, sort_order, fallback_pool_id, allow_cross_prompt_fallback, intra_tier_strategy, \
             session_queue_max, session_queue_timeout_ms, queue_wait_ms, queue_max, machine_sticky_enabled, \
             machine_ttl_seconds, session_sticky_enabled, session_ttl_seconds, session_busy_wait_ms, \
             session_overflow_policy, unbound_idle_first_window_seconds, system_prompt_mode, system_prompt_preset, \
             system_prompt_text, client_system_policy, jev_profile, required_runtime_capabilities_json, \
             allowed_models_json, prompt_mask_mode, claude_client_policy, config_version, created_at, updated_at, reject_foreign_session) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, \
             $22, $23, $24, $25, $26, $27, $28, $29, $30, $31, $32, $33, $34, $35, $36, $37)";
        {
            let c = self.store.db().write().await?;
            c.execute(sql, &refs(&params))
                .await
                .map_err(|e| map_constraint(e.into(), false))?;
        }
        Ok(committed(self.get(&id).await?, &["scheduler_pools"]))
    }

    /// `update(id, patch)`: read under `FOR UPDATE`, merge like Node, write, bump `config_version`.
    pub async fn update(
        &self,
        id: &str,
        patch: &Map<String, Value>,
    ) -> Result<Committed<Option<SchedulerPool>>> {
        let p = Js(patch);
        let now = self.store.now_iso();
        let mut conn = self.store.db().write().await?;
        let tx = conn.transaction().await?;
        let Some(row) = tx
            .query_opt(
                "SELECT * FROM scheduler_pools WHERE id = $1 FOR UPDATE",
                &[&id],
            )
            .await?
        else {
            return Ok(Committed::new(None, super::Invalidation::none()));
        };
        let ex = SchedulerPool::from_row(&row, Vec::new());
        let provider_scope = if p.defined("provider_scope") {
            normalize_provider_scope(p.get("provider_scope"))
        } else {
            ex.provider_scope.clone()
        };
        // `patch.x !== undefined ? String(patch.x) : existing.x` (String(null) is "null").
        let s_def = |k: &str, cur: &str| -> String {
            match p.get(k) {
                Some(v) => to_js_string(v),
                None => cur.to_string(),
            }
        };
        let mode = s_def("system_prompt_mode", &ex.system_prompt_mode);
        assert_prompt_policy(&provider_scope, &mode)?;
        let s_nn =
            |k: &str, cur: &str| -> String { p.str_nn(k).unwrap_or_else(|| cur.to_string()) };
        let flag = |k: &str, cur: bool| -> i32 {
            match p.get(k) {
                Some(v) => truthy(v) as i32,
                None => cur as i32,
            }
        };
        let num = |k: &str, cur: i64| -> Result<i32> {
            match p.get(k) {
                Some(v) => to_i32(to_number(v)),
                None => Ok(cur as i32),
            }
        };
        let plan_tags_json = if p.defined("plan_tags") || p.defined("plan_tags_json") {
            encode_json_string_array(p.get("plan_tags"), p.get("plan_tags_json"))
        } else {
            ex.plan_tags_json.clone()
        };
        let caps_json = if p.defined("required_runtime_capabilities")
            || p.defined("required_runtime_capabilities_json")
        {
            encode_json_string_array(
                p.get("required_runtime_capabilities"),
                p.get("required_runtime_capabilities_json"),
            )
        } else {
            ex.required_runtime_capabilities_json.clone()
        };
        let allowed_models_json = if p.defined("allowed_models") || p.defined("allowed_models_json")
        {
            encode_json_string_array(p.get("allowed_models"), p.get("allowed_models_json"))
        } else {
            ex.allowed_models_json.clone()
        };
        let prompt_mask_mode = if is_prompt_locked_provider(&provider_scope) {
            "off".to_string()
        } else if p.defined("prompt_mask_mode") {
            normalize_prompt_mask_mode(p.get("prompt_mask_mode"))
        } else {
            normalize_prompt_mask_mode(Some(&Value::String(ex.prompt_mask_mode.clone())))
        };
        let claude_client_policy = if p.defined("claude_client_policy") {
            normalize_claude_client_policy(p.get("claude_client_policy"))?
        } else {
            ex.claude_client_policy.clone()
        };
        let fallback: Option<String> = match p.get("fallback_pool_id") {
            Some(Value::Null) => None,
            Some(v) => Some(to_js_string(v)),
            None => ex.fallback_pool_id.clone(),
        };
        let idle: Option<i32> = if p.defined("unbound_idle_first_window_seconds") {
            opt_i32(normalize_idle_first_window(
                p.get("unbound_idle_first_window_seconds"),
            ))?
        } else {
            ex.unbound_idle_first_window_seconds.map(|v| v as i32)
        };
        let params: Params = vec![
            Box::new(match p.get("slug") {
                Some(v) => js_trim(&to_js_string(v)).to_lowercase(),
                None => ex.slug.clone(),
            }),
            Box::new(match p.get("name") {
                Some(v) => js_trim(&to_js_string(v)).to_string(),
                None => ex.name.clone(),
            }),
            Box::new(s_def("description", &ex.description)),
            Box::new(flag("enabled", ex.enabled)),
            Box::new(flag("exclusive_members", ex.exclusive_members)),
            Box::new(provider_scope),
            Box::new(plan_tags_json),
            Box::new(s_nn("pool_role", &ex.pool_role)),
            Box::new(num("sort_order", ex.sort_order)?),
            Box::new(fallback),
            Box::new(flag(
                "allow_cross_prompt_fallback",
                ex.allow_cross_prompt_fallback,
            )),
            Box::new(s_nn("intra_tier_strategy", &ex.intra_tier_strategy)),
            Box::new(num("session_queue_max", ex.session_queue_max)?),
            Box::new(num(
                "session_queue_timeout_ms",
                ex.session_queue_timeout_ms,
            )?),
            Box::new(num("queue_wait_ms", ex.queue_wait_ms)?),
            Box::new(num("queue_max", ex.queue_max)?),
            Box::new(flag("machine_sticky_enabled", ex.machine_sticky_enabled)),
            Box::new(num("machine_ttl_seconds", ex.machine_ttl_seconds)?),
            Box::new(flag("session_sticky_enabled", ex.session_sticky_enabled)),
            Box::new(num("session_ttl_seconds", ex.session_ttl_seconds)?),
            Box::new(num("session_busy_wait_ms", ex.session_busy_wait_ms)?),
            Box::new(s_nn("session_overflow_policy", &ex.session_overflow_policy)),
            Box::new(idle),
            Box::new(mode),
            Box::new(s_nn("system_prompt_preset", &ex.system_prompt_preset)),
            Box::new(s_def("system_prompt_text", &ex.system_prompt_text)),
            Box::new(s_nn("client_system_policy", &ex.client_system_policy)),
            Box::new(s_nn("jev_profile", &ex.jev_profile)),
            Box::new(caps_json),
            Box::new(allowed_models_json),
            Box::new(prompt_mask_mode),
            Box::new(claude_client_policy),
            Box::new(now),
            Box::new(id.to_string()),
            Box::new(if p.defined("reject_foreign_session") {
                p.get("reject_foreign_session")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            } else {
                ex.reject_foreign_session.clone()
            }),
        ];
        let sql = "UPDATE scheduler_pools SET slug = $1, name = $2, description = $3, enabled = $4, \
             exclusive_members = $5, provider_scope = $6, plan_tags_json = $7, pool_role = $8, sort_order = $9, \
             fallback_pool_id = $10, allow_cross_prompt_fallback = $11, intra_tier_strategy = $12, \
             session_queue_max = $13, session_queue_timeout_ms = $14, queue_wait_ms = $15, queue_max = $16, \
             machine_sticky_enabled = $17, machine_ttl_seconds = $18, session_sticky_enabled = $19, \
             session_ttl_seconds = $20, session_busy_wait_ms = $21, session_overflow_policy = $22, \
             unbound_idle_first_window_seconds = $23, system_prompt_mode = $24, system_prompt_preset = $25, \
             system_prompt_text = $26, client_system_policy = $27, jev_profile = $28, \
             required_runtime_capabilities_json = $29, allowed_models_json = $30, prompt_mask_mode = $31, \
             claude_client_policy = $32, reject_foreign_session = $35, config_version = config_version + 1, updated_at = $33 \
             WHERE id = $34";
        tx.execute(sql, &refs(&params))
            .await
            .map_err(|e| map_constraint(e.into(), false))?;
        let out = Self::get_on(&*tx, id).await?;
        tx.commit().await?;
        Ok(committed(out, &["scheduler_pools"]))
    }

    /// Update PG 037 `scheduler_pools.claude_client_policy` (`None` inherits the panel default).
    pub async fn set_client_policy(
        &self,
        id: &str,
        policy: Option<&str>,
    ) -> Result<Committed<Option<SchedulerPool>>> {
        let normalized =
            normalize_claude_client_policy(policy.map(|s| Value::String(s.to_string())).as_ref())?;
        let now = self.store.now_iso();
        let n = {
            let c = self.store.db().write().await?;
            c.execute(
                "UPDATE scheduler_pools SET claude_client_policy = $1, config_version = config_version + 1, updated_at = $2 WHERE id = $3",
                &[&normalized, &now, &id],
            )
            .await?
        };
        if n == 0 {
            return Ok(Committed::new(None, super::Invalidation::none()));
        }
        Ok(committed(self.get(id).await?, &["scheduler_pools"]))
    }

    /// `remove(id)` (FK RESTRICT on bindings → `scheduler_pool_in_use`).
    pub async fn remove(&self, id: &str) -> Result<Committed<bool>> {
        let mut c = self.store.db().write().await?;
        let tx = c.transaction().await?;
        tx.query_opt(
            "SELECT id FROM scheduler_pools WHERE id=$1 FOR UPDATE",
            &[&id],
        )
        .await?;
        check_image_pool_delete(&tx, id).await?;
        let n = tx
            .execute("DELETE FROM scheduler_pools WHERE id = $1", &[&id])
            .await
            .map_err(|e| map_constraint(e.into(), true))?;
        tx.commit().await?;
        Ok(committed_if(n > 0, n > 0, POOL_TABLES))
    }

    pub async fn list_members(&self, pool_id: &str) -> Result<Vec<PoolMember>> {
        let c = self.store.db().hot().await?;
        let rows = c.query(MEMBERS_BY_POOL, &[&pool_id]).await?;
        Ok(rows.iter().map(PoolMember::from_row).collect())
    }

    /// `setMembers(poolId, members)`: replace membership and bump the pool version atomically.
    pub async fn set_members(
        &self,
        pool_id: &str,
        members: &[Map<String, Value>],
    ) -> Result<Committed<Option<SchedulerPool>>> {
        let now = self.store.now_iso();
        let mut conn = self.store.db().write().await?;
        let tx = conn.transaction().await?;
        if tx
            .query_opt(
                "SELECT id FROM scheduler_pools WHERE id = $1 FOR UPDATE",
                &[&pool_id],
            )
            .await?
            .is_none()
        {
            return Ok(Committed::new(None, super::Invalidation::none()));
        }
        tx.execute(
            "DELETE FROM scheduler_pool_members WHERE pool_id = $1",
            &[&pool_id],
        )
        .await?;
        for (i, m) in members.iter().enumerate() {
            let m = Js(m);
            let opt_num = |k: &str| -> Result<Option<i32>> {
                m.nn(k).map(|v| to_i32(to_number(v))).transpose()
            };
            let order = match m.nn("member_order") {
                Some(v) => to_i32(to_number(v))?,
                None => i as i32,
            };
            let prompt_mask_override =
                normalize_prompt_mask_override(m.get("prompt_mask_override"));
            tx.execute(
                "INSERT INTO scheduler_pool_members (pool_id, node_type, node_id, enabled, member_role, \
                 weight_tier_override, sub_weight_override, member_order, prompt_mask_override, created_at, updated_at) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
                &[
                    &pool_id,
                    &m.get("node_type").map(to_js_string).unwrap_or_else(|| "undefined".into()),
                    &m.get("node_id").map(to_js_string).unwrap_or_else(|| "undefined".into()),
                    &(m.nn("enabled").map(truthy).unwrap_or(true) as i32),
                    &m.str_nn("member_role").unwrap_or_else(|| "active".into()),
                    &opt_num("weight_tier_override")?,
                    &opt_num("sub_weight_override")?,
                    &order,
                    &prompt_mask_override,
                    &m.str_or("created_at").unwrap_or_else(|| now.clone()),
                    &now,
                ],
            )
            .await?;
        }
        tx.execute(
            "UPDATE scheduler_pools SET config_version = config_version + 1, updated_at = $1 WHERE id = $2",
            &[&now, &pool_id],
        )
        .await?;
        let out = Self::get_on(&*tx, pool_id).await?;
        tx.commit().await?;
        Ok(committed(out, POOL_TABLES))
    }

    /// `removeNode(nodeType, nodeId)`: drop a node from every pool.
    pub async fn remove_node(&self, node_type: &str, node_id: &str) -> Result<Committed<u64>> {
        let c = self.store.db().write().await?;
        let n = c
            .execute(
                "DELETE FROM scheduler_pool_members WHERE node_type = $1 AND node_id = $2",
                &[&node_type, &node_id],
            )
            .await?;
        Ok(committed_if(n, n > 0, &["scheduler_pool_members"]))
    }

    // ------------------------------------------------------------------ key bindings

    async fn bindings(&self, sql: &str, arg: Option<&str>) -> Result<Vec<KeyPoolBinding>> {
        let c = self.store.db().hot().await?;
        let rows = match arg {
            Some(a) => c.query(sql, &[&a]).await?,
            None => c.query(sql, &[]).await?,
        };
        Ok(rows.iter().map(KeyPoolBinding::from_row).collect())
    }

    pub async fn list_bindings_by_pool(&self, pool_id: &str) -> Result<Vec<KeyPoolBinding>> {
        self.bindings(
            "SELECT * FROM api_key_pool_bindings WHERE pool_id = $1 ORDER BY is_default DESC, api_key_id",
            Some(pool_id),
        )
        .await
    }

    pub async fn list_bindings_by_key(&self, api_key_id: &str) -> Result<Vec<KeyPoolBinding>> {
        self.bindings(
            "SELECT * FROM api_key_pool_bindings WHERE api_key_id = $1 ORDER BY is_default DESC, pool_id",
            Some(api_key_id),
        )
        .await
    }

    pub async fn list_all_bindings(&self) -> Result<Vec<KeyPoolBinding>> {
        self.bindings(
            "SELECT * FROM api_key_pool_bindings ORDER BY api_key_id, is_default DESC, pool_id",
            None,
        )
        .await
    }

    pub async fn list_bound_key_summaries_by_pool(
        &self,
        pool_id: &str,
    ) -> Result<Vec<BoundKeySummary>> {
        let c = self.store.db().heavy().await?;
        let rows = c
            .query(
                &format!(
                    "{BOUND_KEY_SUMMARY_SELECT} WHERE b.pool_id = $1 AND k.deleted_at IS NULL \
                     ORDER BY b.is_default DESC, k.created_at, b.api_key_id"
                ),
                &[&pool_id],
            )
            .await?;
        Ok(rows.iter().map(BoundKeySummary::from_row).collect())
    }

    pub async fn list_all_bound_key_summaries(&self) -> Result<Vec<BoundKeySummary>> {
        let c = self.store.db().heavy().await?;
        let rows = c
            .query(
                &format!(
                    "{BOUND_KEY_SUMMARY_SELECT} WHERE k.deleted_at IS NULL \
                     ORDER BY b.pool_id, b.is_default DESC, k.created_at, b.api_key_id"
                ),
                &[],
            )
            .await?;
        Ok(rows.iter().map(BoundKeySummary::from_row).collect())
    }

    async fn count(&self, sql: &str, pool_id: &str) -> Result<i64> {
        let c = self.store.db().hot().await?;
        let row = c.query_one(sql, &[&pool_id]).await?;
        Ok(row.get::<_, i64>(0))
    }

    pub async fn count_keys(&self, pool_id: &str) -> Result<i64> {
        self.count(
            "SELECT COUNT(*) AS n FROM api_key_pool_bindings WHERE pool_id = $1",
            pool_id,
        )
        .await
    }

    pub async fn count_bound_keys(&self, pool_id: &str) -> Result<i64> {
        // Older keys can reference a pool directly without a binding row.
        self.count(
            "SELECT COUNT(DISTINCT k.id) AS n FROM api_keys k \
             WHERE k.deleted_at IS NULL \
               AND ( \
                 k.default_pool_id = $1 \
                 OR k.vm_pool_id = $1 \
                 OR EXISTS (SELECT 1 FROM api_key_pool_bindings b WHERE b.api_key_id = k.id AND b.pool_id = $1) \
               )",
            pool_id,
        )
        .await
    }

    pub async fn count_active_keys(&self, pool_id: &str) -> Result<i64> {
        self.count(
            "SELECT COUNT(DISTINCT k.id) AS n FROM api_keys k \
             WHERE k.deleted_at IS NULL AND k.status = 'active' \
               AND ( \
                 k.default_pool_id = $1 \
                 OR k.vm_pool_id = $1 \
                 OR EXISTS (SELECT 1 FROM api_key_pool_bindings b WHERE b.api_key_id = k.id AND b.pool_id = $1) \
               )",
            pool_id,
        )
        .await
    }

    pub async fn delete_bindings_for_key(&self, api_key_id: &str) -> Result<Committed<u64>> {
        let mut c = self.store.db().write().await?;
        let tx = c.transaction().await?;
        lock_standard_key(&tx, api_key_id).await?;
        let n = tx
            .execute(
                "DELETE FROM api_key_pool_bindings WHERE api_key_id = $1",
                &[&api_key_id],
            )
            .await?;
        tx.commit().await?;
        Ok(committed_if(n, n > 0, &["api_key_pool_bindings"]))
    }

    /// Apply key-to-pool bindings inside a caller-managed PG transaction (P1-G atomic tx).
    pub async fn set_key_bindings_in_tx(
        &self,
        tx: &tokio_postgres::Transaction<'_>,
        api_key_id: &str,
        pool_ids: &[String],
        default_pool_id: Option<&str>,
        binding_mode: Option<&str>,
    ) -> Result<()> {
        let mut unique: Vec<String> = Vec::new();
        for p in pool_ids {
            let t = js_trim(p).to_string();
            if !t.is_empty() && !unique.contains(&t) {
                unique.push(t);
            }
        }
        let scoped: bool = tx
            .query_one(
                "SELECT access_mode IS NOT NULL FROM api_keys WHERE id=$1 FOR UPDATE",
                &[&api_key_id],
            )
            .await?
            .get(0);
        let resolved: Option<String> = match default_pool_id.filter(|d| !d.is_empty()) {
            None if scoped => None,
            Some(d) if unique.iter().any(|u| u == d) => Some(d.to_string()),
            _ => unique.first().cloned(),
        };
        let now = self.store.now_iso();
        lock_standard_key(tx, api_key_id).await?;
        replace_bindings(tx, api_key_id, &unique, resolved.as_deref(), &now).await?;
        match binding_mode {
            Some(mode) => {
                tx.execute(
                    "UPDATE api_keys SET default_pool_id = $1, pool_binding_mode = $2 WHERE id = $3",
                    &[&resolved, &mode, &api_key_id],
                )
                .await?;
            }
            None => {
                tx.execute(
                    "UPDATE api_keys SET default_pool_id = $1 WHERE id = $2",
                    &[&resolved, &api_key_id],
                )
                .await?;
            }
        }
        Ok(())
    }

    /// Apply only the requested delta under the key lock. Replacing a previously
    /// read list can resurrect a binding removed by a concurrent editor.
    pub async fn change_resource_binding(
        &self,
        key: &str,
        pool: &str,
        bind: bool,
        priority: bool,
    ) -> Result<Committed<Vec<KeyPoolBinding>>> {
        let mut conn = self.store.db().write().await?;
        let tx = conn.transaction().await?;
        if tx.query_opt("SELECT id FROM scheduler_pools WHERE id=$1 FOR SHARE", &[&pool]).await?.is_none()
            || tx.query_opt("SELECT id FROM api_keys WHERE id=$1 AND access_mode IS NOT NULL AND deleted_at IS NULL FOR UPDATE", &[&key]).await?.is_none() {
            return Err(StoreError::rejected("key_config_conflict", "密钥或分组池已更新"));
        }
        if bind {
            if priority {
                tx.execute(
                    "UPDATE api_key_pool_bindings SET is_default=0 WHERE api_key_id=$1",
                    &[&key],
                )
                .await?;
            }
            tx.execute("INSERT INTO api_key_pool_bindings(api_key_id,pool_id,is_default,created_at) VALUES($1,$2,$3,$4) ON CONFLICT(api_key_id,pool_id) DO UPDATE SET is_default=GREATEST(api_key_pool_bindings.is_default,EXCLUDED.is_default)", &[&key,&pool,&i32::from(priority),&self.store.now_iso()]).await?;
        } else {
            tx.execute(
                "DELETE FROM api_key_pool_bindings WHERE api_key_id=$1 AND pool_id=$2",
                &[&key, &pool],
            )
            .await?;
        }
        tx.execute("UPDATE api_keys SET default_pool_id=(SELECT pool_id FROM api_key_pool_bindings WHERE api_key_id=$1 AND is_default=1), updated_at=$2 WHERE id=$1", &[&key,&self.store.now_iso()]).await?;
        let rows = tx.query("SELECT * FROM api_key_pool_bindings WHERE api_key_id=$1 ORDER BY is_default DESC,pool_id", &[&key]).await?;
        tx.commit().await?;
        Ok(committed(
            rows.iter().map(KeyPoolBinding::from_row).collect(),
            &["api_key_pool_bindings", "api_keys"],
        ))
    }

    /// The single-pool panel edit must not replace a stale snapshot of the other bindings.
    /// Serialize with deletion before locking the key, then update its legacy mirror in this tx.
    pub async fn change_legacy_binding(
        &self,
        key: &str,
        pool: &str,
        bind: bool,
        priority: bool,
        requested_mode: Option<&str>,
    ) -> Result<Committed<Vec<KeyPoolBinding>>> {
        let mut conn = self.store.db().write().await?;
        let tx = conn.transaction().await?;
        if tx
            .query_opt(
                "SELECT id FROM scheduler_pools WHERE id=$1 FOR SHARE",
                &[&pool],
            )
            .await?
            .is_none()
        {
            return Err(StoreError::rejected("pool_not_found", "分组池不存在"));
        }
        let row = tx.query_opt(
            "SELECT group_type, default_pool_id, pool_binding_mode, to_jsonb(k)->>'key_mode' \
             FROM api_keys k WHERE id=$1 AND deleted_at IS NULL AND to_jsonb(k)->>'access_mode' IS NULL FOR UPDATE",
            &[&key],
        ).await?.ok_or_else(|| StoreError::rejected("key_config_conflict", "请刷新后按新范围修改分组池"))?;
        if row.get::<_, Option<&str>>(3) == Some("image_only") {
            return Err(image_binding_conflict());
        }
        let is_gemini = row.get::<_, Option<&str>>(0) == Some("gemini");
        let old_default: Option<&str> = row.get(1);
        let mode = requested_mode
            .or_else(|| row.get::<_, Option<&str>>(2).filter(|s| !s.is_empty()))
            .unwrap_or(if bind { "strict_pool" } else { "legacy_scope" });
        if bind {
            tx.execute(
                "INSERT INTO api_key_pool_bindings (api_key_id,pool_id,is_default,created_at) \
                 VALUES ($1,$2,0,$3) ON CONFLICT (api_key_id,pool_id) DO NOTHING",
                &[&key, &pool, &self.store.now_iso()],
            )
            .await?;
        } else {
            tx.execute(
                "DELETE FROM api_key_pool_bindings WHERE api_key_id=$1 AND pool_id=$2",
                &[&key, &pool],
            )
            .await?;
        }
        let preferred = if bind && priority {
            Some(pool)
        } else {
            old_default
        };
        let next: Option<String> = tx
            .query_opt(
                "SELECT pool_id FROM api_key_pool_bindings WHERE api_key_id=$1 \
             ORDER BY (pool_id=$2) DESC, is_default DESC, (pool_id=$3) DESC, pool_id LIMIT 1",
                &[&key, &preferred, &pool],
            )
            .await?
            .map(|r| r.get(0));
        tx.execute(
            "UPDATE api_key_pool_bindings SET is_default=(pool_id=$2)::int WHERE api_key_id=$1",
            &[&key, &next],
        )
        .await?;
        let legacy = legacy_pool_id(next.as_deref());
        let strict = bind && mode == "strict_pool" && !is_gemini;
        tx.execute(
            "UPDATE api_keys SET default_pool_id=$2, pool_binding_mode=$3, \
             vm_pool_id=CASE WHEN $4 THEN vm_pool_id ELSE $5 END, \
             group_type=CASE WHEN $6 THEN 'all' ELSE group_type END, \
             allowed_vms=CASE WHEN $6 THEN '[]' ELSE allowed_vms END WHERE id=$1",
            &[&key, &next, &mode, &is_gemini, &legacy, &strict],
        )
        .await?;
        let rows = tx.query(
            "SELECT * FROM api_key_pool_bindings WHERE api_key_id=$1 ORDER BY is_default DESC,pool_id",
            &[&key],
        ).await?;
        tx.commit().await?;
        Ok(committed(
            rows.iter().map(KeyPoolBinding::from_row).collect(),
            &["api_key_pool_bindings", "api_keys"],
        ))
    }

    /// `setKeyBindings(apiKeyId, poolIds, { defaultPoolId, bindingMode })`.
    pub async fn set_key_bindings(
        &self,
        api_key_id: &str,
        pool_ids: &[String],
        default_pool_id: Option<&str>,
        binding_mode: Option<&str>,
    ) -> Result<Committed<Vec<KeyPoolBinding>>> {
        let mut unique: Vec<String> = Vec::new();
        for p in pool_ids {
            let t = js_trim(p).to_string();
            if !t.is_empty() && !unique.contains(&t) {
                unique.push(t);
            }
        }
        let resolved: Option<String> = match default_pool_id.filter(|d| !d.is_empty()) {
            Some(d) if unique.iter().any(|u| u == d) => Some(d.to_string()),
            _ => unique.first().cloned(),
        };
        let now = self.store.now_iso();
        {
            let mut conn = self.store.db().write().await?;
            let tx = conn.transaction().await?;
            self.store
                .api_keys()
                .acquire_pool_ref_advisory_locks_in_tx(&tx, &unique)
                .await?;
            lock_standard_key(&tx, api_key_id).await?;
            if tx.query_opt("SELECT 1 FROM api_keys k WHERE id=$1 AND to_jsonb(k)->>'access_mode' IS NOT NULL", &[&api_key_id]).await?.is_some() {
                return Err(StoreError::rejected("key_config_conflict", "请刷新后按新范围修改分组池"));
            }
            replace_bindings(&tx, api_key_id, &unique, resolved.as_deref(), &now).await?;
            match binding_mode {
                Some(mode) => {
                    tx.execute(
                        "UPDATE api_keys SET default_pool_id = $1, pool_binding_mode = $2 WHERE id = $3",
                        &[&resolved, &mode, &api_key_id],
                    )
                    .await?
                }
                None => {
                    tx.execute(
                        "UPDATE api_keys SET default_pool_id = $1 WHERE id = $2",
                        &[&resolved, &api_key_id],
                    )
                    .await?
                }
            };
            tx.commit().await?;
        }
        Ok(committed(
            self.list_bindings_by_key(api_key_id).await?,
            &["api_key_pool_bindings", "api_keys"],
        ))
    }

    /// `forceRemove(id, { migrateToPoolId })` — forced pool deletion / migration.
    pub async fn force_remove(
        &self,
        id: &str,
        migrate_to: Option<&str>,
    ) -> Result<Committed<bool>> {
        self.remove_with_options(id, true, migrate_to).await
    }

    /// Recheck references under the pool and key locks to close the gap after the panel preflight.
    pub async fn remove_with_options(
        &self,
        id: &str,
        force: bool,
        migrate_to: Option<&str>,
    ) -> Result<Committed<bool>> {
        self.remove_with_key_permission(id, force, migrate_to, true)
            .await
    }

    pub async fn remove_with_key_permission(
        &self,
        id: &str,
        force: bool,
        migrate_to: Option<&str>,
        allow_key_changes: bool,
    ) -> Result<Committed<bool>> {
        let target = migrate_to
            .map(|t| js_trim(t).to_string())
            .filter(|t| !t.is_empty());
        let now = self.store.now_iso();
        let mut pre_locked_pools: Vec<String> = vec![id.to_owned()];
        if let Some(ref t) = target {
            pre_locked_pools.push(t.clone());
        }

        let mut conn = self.store.db().write().await?;
        let mut attempt = 0u8;
        loop {
            attempt += 1;
            let tx = conn.transaction().await?;
            // Level 1: Acquire sorted `vm2api:vm_pool_ref` advisory locks BEFORE any `api_keys`
            // or `api_key_pool_bindings` row lock so concurrent `bind`/`unbind`/`PATCH` can never
            // invert lock order with pool removal.
            self.store
                .api_keys()
                .acquire_pool_ref_advisory_locks_in_tx(&tx, &pre_locked_pools)
                .await?;

            // VM pool PATCH locks its legacy row before updating the scheduler mirror.
            tx.query_opt("SELECT id FROM vm_pools WHERE id=$1 FOR UPDATE", &[&id])
                .await?;
            let locked = tx
                .query(
                    "SELECT id FROM scheduler_pools WHERE id=$1 OR id=$2 ORDER BY id FOR UPDATE",
                    &[&id, &target],
                )
                .await?;
            if !locked.iter().any(|row| row.get::<_, &str>(0) == id) {
                let _ = tx.rollback().await;
                return Ok(Committed::new(false, super::Invalidation::none()));
            }
            if let Some(t) = &target {
                if t == id || locked.len() != 2 {
                    let _ = tx.rollback().await;
                    return Err(StoreError::rejected(
                        "invalid_migrate_target",
                        "迁移目标分组池不存在或无效",
                    ));
                }
            }

            // Collect EVERY affected `api_key_id` (bindings OR legacy/default column pointers)
            // in deterministic sorted order, then acquire Level-2 `api_keys FOR UPDATE` locks!
            let affected_rows = tx
                .query(
                    "SELECT DISTINCT api_key_id FROM ( \
                       SELECT api_key_id FROM api_key_pool_bindings WHERE pool_id = $1 \
                       UNION \
                       SELECT id AS api_key_id FROM api_keys WHERE default_pool_id = $1 OR vm_pool_id = $1 \
                     ) affected \
                     ORDER BY api_key_id ASC",
                    &[&id],
                )
                .await?;
            let affected_key_ids: Vec<String> = affected_rows
                .iter()
                .map(|r| r.get::<_, String>("api_key_id"))
                .collect();
            if !allow_key_changes && (force || target.is_some() || !affected_key_ids.is_empty()) {
                return Err(StoreError::rejected(
                    "scope_denied",
                    "需要 keys:write 和 keys:global 权限",
                ));
            }
            check_image_pool_delete(&tx, id).await?;
            if !affected_key_ids.is_empty() {
                // Level 2: Lock ALL affected `api_keys` rows in sorted `id ASC` order BEFORE
                // touching `api_key_pool_bindings` or `api_keys`!
                let _ = tx
                    .query(
                        "SELECT id FROM api_keys WHERE id = ANY($1::text[]) ORDER BY id ASC FOR UPDATE",
                        &[&affected_key_ids],
                    )
                    .await?;
            }

            // P1-7 (N3): Under Level-1 pool lock + Level-2 `api_keys FOR UPDATE`, enforce
            // ordinary (`!force && target.is_none()`) deletion conflict check across BOTH
            // `api_key_pool_bindings` AND direct `vm_pool_id`/`default_pool_id` references!
            if !force && target.is_none() {
                let ref_row = tx
                    .query_one(
                        "SELECT COUNT(DISTINCT k.id)::bigint AS total_keys, \
                                COUNT(DISTINCT CASE WHEN k.status = 'active' THEN k.id END)::bigint AS active_keys \
                         FROM api_keys k \
                         WHERE k.deleted_at IS NULL \
                           AND ( \
                             k.default_pool_id = $1 \
                             OR k.vm_pool_id = $1 \
                             OR EXISTS (SELECT 1 FROM api_key_pool_bindings b WHERE b.api_key_id = k.id AND b.pool_id = $1) \
                           )",
                        &[&id],
                    )
                    .await?;
                let live_keys: i64 = ref_row.get("total_keys");
                let active_keys: i64 = ref_row.get("active_keys");
                if live_keys > 0 {
                    let _ = tx.rollback().await;
                    return Err(StoreError::rejected(
                        "scheduler_pool_in_use",
                        format!(
                            "分组池仍有 {live_keys} 个绑定的 API 密钥（其中 {active_keys} 个活跃），请先解绑/迁移或传 force=1 强制删除"
                        ),
                    ));
                }
            }

            // Check if any affected key has another binding that will be promoted to default/vm_pool_id
            // and isn't yet in Level-1 `pre_locked_pools`; if so, rollback and retry in sorted order!
            if target.is_none() && !affected_key_ids.is_empty() {
                let other_pools = tx
                    .query(
                        "SELECT DISTINCT pool_id FROM api_key_pool_bindings \
                         WHERE api_key_id = ANY($1::text[]) AND pool_id <> $2 \
                         ORDER BY pool_id ASC",
                        &[&affected_key_ids, &id],
                    )
                    .await?;
                let mut missing: Vec<String> = Vec::new();
                for r in &other_pools {
                    let pid: String = r.get("pool_id");
                    if !pre_locked_pools.iter().any(|p| p == &pid) {
                        missing.push(pid);
                    }
                }
                if !missing.is_empty() {
                    let _ = tx.rollback().await;
                    if attempt >= 5 {
                        return Err(StoreError::rejected(
                            "pool_concurrent_modification",
                            "分组池并发变更，请重试",
                        ));
                    }
                    pre_locked_pools.extend(missing);
                    continue;
                }
            }

            // Migration is a new grant. Scoped keys lose only the source binding and must
            // never enter the legacy migration or default promotion below.
            tx.execute(
                "UPDATE api_keys k SET default_pool_id = NULL WHERE default_pool_id = $1 \
                 AND to_jsonb(k)->>'access_mode' IS NOT NULL",
                &[&id],
            )
            .await?;
            tx.execute(
                "DELETE FROM api_key_pool_bindings b USING api_keys k WHERE b.pool_id = $1 \
                 AND b.api_key_id = k.id AND to_jsonb(k)->>'access_mode' IS NOT NULL",
                &[&id],
            )
            .await?;
            let bound = tx
                .query(
                    "SELECT * FROM api_key_pool_bindings WHERE pool_id = $1 ORDER BY api_key_id ASC, is_default DESC",
                    &[&id],
                )
                .await?;
            let bound: Vec<KeyPoolBinding> = bound.iter().map(KeyPoolBinding::from_row).collect();
            let promote = "UPDATE api_key_pool_bindings SET is_default = 1 WHERE api_key_id = $1 AND pool_id = $2";
            let mut updated_keys = std::collections::HashSet::<String>::new();
            if let Some(t) = &target {
                let legacy = legacy_pool_id(Some(t));
                for b in &bound {
                    tx.execute(
                        "INSERT INTO api_key_pool_bindings (api_key_id, pool_id, is_default, created_at) VALUES ($1, $2, $3, $4) \
                         ON CONFLICT (api_key_id, pool_id) DO NOTHING",
                        &[&b.api_key_id, t, &(b.is_default as i32), &now],
                    )
                    .await?;
                    if b.is_default {
                        tx.execute(promote, &[&b.api_key_id, t]).await?;
                        tx.execute(UPDATE_KEY_DEFAULT_AND_VM_POOL, &[t, &legacy, &b.api_key_id])
                            .await?;
                        // P1-8 (N4): If a Gemini key explicitly bound to `id` also had legacy
                        // `vm_pool_id = id`, clear the dangling pointer to the deleted source pool
                        // while leaving any unrelated Gemini `vm_pool_id` untouched.
                        tx.execute(
                            "UPDATE api_keys SET vm_pool_id = NULL \
                             WHERE id = $1 AND LOWER(TRIM(COALESCE(group_type, ''))) = 'gemini' AND vm_pool_id = $2",
                            &[&b.api_key_id, &id],
                        )
                        .await?;
                        updated_keys.insert(b.api_key_id.clone());
                    }
                }
                tx.execute(
                    "DELETE FROM api_key_pool_bindings WHERE pool_id = $1",
                    &[&id],
                )
                .await?;
                // P1-8 (N4): Migrate any locked key pointing directly to `id` via `default_pool_id`
                // or legacy `vm_pool_id` — respecting `group_type`!
                // - Non-Gemini keys with legacy `vm_pool_id = id` only (no explicit binding)
                //   materialize `(kid, t, is_default=1)` and set `default_pool_id = t` BEFORE
                //   updating/clearing `vm_pool_id`.
                // - Gemini keys (`group_type = 'gemini'`) ignore legacy `vm_pool_id` fallback in
                //   both `bootstrap` and `auth/pg.rs`: NEVER promote a legacy-only Gemini key to
                //   a spurious scheduler binding on `t`, and clear dangling `vm_pool_id = id`!
                for kid in &affected_key_ids {
                    if updated_keys.contains(kid) {
                        continue;
                    }
                    let Some(krow) = tx
                        .query_opt(
                            "SELECT default_pool_id, vm_pool_id, group_type FROM api_keys k WHERE id = $1 AND to_jsonb(k)->>'access_mode' IS NULL",
                            &[kid],
                        )
                        .await?
                    else {
                        continue;
                    };
                    let cur_default: Option<String> = krow
                        .get::<_, Option<String>>("default_pool_id")
                        .map(|s| js_trim(&s).to_owned())
                        .filter(|s| !s.is_empty());
                    let cur_vm_pool: Option<String> = krow
                        .get::<_, Option<String>>("vm_pool_id")
                        .map(|s| js_trim(&s).to_owned())
                        .filter(|s| !s.is_empty());
                    let is_gemini = krow
                        .get::<_, Option<String>>("group_type")
                        .is_some_and(|g| js_trim(&g).eq_ignore_ascii_case("gemini"));
                    let has_other_default_binding = tx
                        .query_opt(
                            "SELECT pool_id FROM api_key_pool_bindings \
                             WHERE api_key_id = $1 AND is_default = 1 LIMIT 1",
                            &[kid],
                        )
                        .await?
                        .is_some();
                    let should_promote_target = cur_default.as_deref() == Some(id)
                        || (!is_gemini
                            && cur_default.is_none()
                            && cur_vm_pool.as_deref() == Some(id)
                            && !has_other_default_binding);
                    if should_promote_target {
                        tx.execute(
                            "INSERT INTO api_key_pool_bindings (api_key_id, pool_id, is_default, created_at) \
                             VALUES ($1, $2, 1, $3) \
                             ON CONFLICT (api_key_id, pool_id) DO UPDATE SET is_default = 1",
                            &[kid, t, &now],
                        )
                        .await?;
                        tx.execute(
                            "UPDATE api_key_pool_bindings SET is_default = 0 WHERE api_key_id = $1 AND pool_id <> $2",
                            &[kid, t],
                        )
                        .await?;
                        tx.execute(UPDATE_KEY_DEFAULT_AND_VM_POOL, &[t, &legacy, kid])
                            .await?;
                        if is_gemini && cur_vm_pool.as_deref() == Some(id) {
                            tx.execute(
                                "UPDATE api_keys SET vm_pool_id = NULL WHERE id = $1",
                                &[kid],
                            )
                            .await?;
                        }
                    } else if cur_vm_pool.as_deref() == Some(id) {
                        if is_gemini {
                            tx.execute(
                                "UPDATE api_keys SET vm_pool_id = NULL WHERE id = $1",
                                &[kid],
                            )
                            .await?;
                        } else {
                            let keep_legacy = legacy_pool_id(cur_default.as_deref());
                            tx.execute(
                                "UPDATE api_keys SET vm_pool_id = $1 WHERE id = $2",
                                &[&keep_legacy, kid],
                            )
                            .await?;
                        }
                    }
                }
            } else {
                tx.execute(
                    "DELETE FROM api_key_pool_bindings WHERE pool_id = $1",
                    &[&id],
                )
                .await?;
                for b in bound.iter().filter(|b| b.is_default) {
                    let next: Option<String> = tx
                        .query(
                            "SELECT * FROM api_key_pool_bindings WHERE api_key_id = $1 ORDER BY is_default DESC, pool_id ASC",
                            &[&b.api_key_id],
                        )
                        .await?
                        .first()
                        .map(|r| r.get("pool_id"));
                    if let Some(n) = &next {
                        tx.execute(promote, &[&b.api_key_id, n]).await?;
                    }
                    let legacy = legacy_pool_id(next.as_deref());
                    tx.execute(
                        UPDATE_KEY_DEFAULT_AND_VM_POOL,
                        &[&next, &legacy, &b.api_key_id],
                    )
                    .await?;
                    tx.execute(
                        "UPDATE api_keys SET vm_pool_id = NULL \
                         WHERE id = $1 AND LOWER(TRIM(COALESCE(group_type, ''))) = 'gemini' AND vm_pool_id = $2",
                        &[&b.api_key_id, &id],
                    )
                    .await?;
                    updated_keys.insert(b.api_key_id.clone());
                }
                // Clear any remaining legacy/default column references to `id` on locked keys.
                for kid in &affected_key_ids {
                    if !updated_keys.contains(kid) {
                        tx.execute(
                            "UPDATE api_keys SET \
                               default_pool_id = CASE WHEN default_pool_id = $1 THEN NULL ELSE default_pool_id END, \
                               vm_pool_id = CASE WHEN vm_pool_id = $1 THEN NULL ELSE vm_pool_id END \
                             WHERE id = $2 AND (default_pool_id = $1 OR vm_pool_id = $1)",
                            &[&id, kid],
                        )
                        .await?;
                    }
                }
            }
            tx.execute(
                "UPDATE scheduler_pools SET fallback_pool_id = NULL WHERE fallback_pool_id = $1",
                &[&id],
            )
            .await?;
            tx.execute(
                "DELETE FROM scheduler_sticky_bindings WHERE pool_id = $1",
                &[&id],
            )
            .await?;
            let n = tx
                .execute("DELETE FROM scheduler_pools WHERE id = $1", &[&id])
                .await
                .map_err(|e| map_constraint(e.into(), true))?;
            // A key writer could otherwise find the legacy mirror after the advisory lock drops.
            tx.execute("DELETE FROM vm_pools WHERE id = $1", &[&id])
                .await?;
            tx.commit().await?;
            return Ok(committed(
                n > 0,
                &[
                    "vm_pools",
                    "vm_pool_members",
                    "scheduler_pools",
                    "scheduler_pool_members",
                    "api_key_pool_bindings",
                    "api_keys",
                    "scheduler_sticky_bindings",
                ],
            ));
        }
    }

    // ------------------------------------------------------------------ sticky bindings

    /// `resetMachineStickyForPool(poolId, { nodeType, nodeId })`.
    pub async fn reset_machine_sticky_for_pool(
        &self,
        pool_id: &str,
        node: Option<(&str, &str)>,
    ) -> Result<u64> {
        let c = self.store.db().write().await?;
        Ok(match node.filter(|(t, i)| !t.is_empty() && !i.is_empty()) {
            Some((t, i)) => {
                c.execute(
                    "DELETE FROM scheduler_sticky_bindings WHERE scope_kind = 'machine' AND pool_id = $1 AND node_type = $2 AND node_id = $3",
                    &[&pool_id, &t, &i],
                )
                .await?
            }
            None => {
                c.execute(
                    "DELETE FROM scheduler_sticky_bindings WHERE scope_kind = 'machine' AND pool_id = $1",
                    &[&pool_id],
                )
                .await?
            }
        })
    }

    fn sticky_clauses(f: &StickyFilter, params: &mut Vec<String>, with_node: bool) -> Vec<String> {
        let mut clauses = Vec::new();
        let add = |params: &mut Vec<String>, v: &str| {
            params.push(v.to_string());
            format!("${}", params.len())
        };
        if let Some(v) = nonempty(&f.pool_id) {
            let ph = add(params, v);
            clauses.push(format!("pool_id = {ph}"));
        }
        if let Some(v) = nonempty(&f.scope_kind) {
            let ph = add(params, v);
            clauses.push(format!("scope_kind = {ph}"));
        }
        if let Some(v) = nonempty(&f.model_family) {
            let ph = add(params, v);
            clauses.push(format!("model_family = {ph}"));
        }
        if let Some(v) = nonempty(&f.identity_id) {
            let ph = add(params, v);
            clauses.push(format!("identity_id = {ph}"));
        }
        if let Some(v) = nonempty(&f.machine_id) {
            let p1 = add(params, v);
            let p2 = add(params, v);
            clauses.push(format!(
                "((scope_kind = 'machine' AND identity_id = {p1}) OR machine_id = {p2})"
            ));
        }
        if let Some(v) = nonempty(&f.session_id) {
            let ph = add(params, v);
            clauses.push(format!("(scope_kind = 'session' AND identity_id = {ph})"));
        }
        if with_node {
            if let Some(v) = nonempty(&f.node_type) {
                let ph = add(params, v);
                clauses.push(format!("node_type = {ph}"));
            }
            if let Some(v) = nonempty(&f.node_id) {
                let ph = add(params, v);
                clauses.push(format!("node_id = {ph}"));
            }
        }
        clauses
    }

    /// `queryStickyBindings(filter)`: newest first, capped at 1–2000 (default 500).
    pub async fn query_sticky_bindings(&self, f: &StickyFilter) -> Result<Vec<StickyBinding>> {
        let now = f.now_ms.unwrap_or_else(|| self.store.now_ms());
        let mut text: Vec<String> = Vec::new();
        let mut clauses = Vec::new();
        if !f.include_expired {
            clauses.push("expires_at_ms > $1".to_string());
        }
        let offset = usize::from(!f.include_expired);
        let mut rest = Self::sticky_clauses(f, &mut text, false);
        // Renumber the text placeholders after the optional `$1` (now).
        if offset == 1 {
            for c in rest.iter_mut() {
                *c = renumber(c, 1);
            }
        }
        clauses.append(&mut rest);
        let cap = match f.limit {
            Some(n) if n.is_finite() && n != 0.0 => n.clamp(1.0, 2000.0).trunc() as i64,
            _ => 500,
        };
        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };
        let limit_ph = offset + text.len() + 1;
        let sql = format!(
            "SELECT * FROM scheduler_sticky_bindings {where_sql} ORDER BY last_seen_ms DESC LIMIT ${limit_ph}"
        );
        let mut params: Params = Vec::new();
        if offset == 1 {
            params.push(Box::new(now));
        }
        for t in text {
            params.push(Box::new(t));
        }
        params.push(Box::new(cap));
        let c = self.store.db().heavy().await?;
        let rows = c.query(&sql, &refs(&params)).await?;
        Ok(rows
            .iter()
            .map(|r| {
                let mut s = StickyBinding::from_row(r);
                s.node_key = Some(format!("{}:{}", s.node_type, s.node_id));
                s
            })
            .collect())
    }

    /// `deleteStickyBindings(filter)` / `deleteStickyBindingsPgAsync` (a filter is required unless
    /// `allowAll`).
    pub async fn delete_sticky_bindings(&self, f: &StickyFilter) -> Result<u64> {
        let mut text = Vec::new();
        let clauses = Self::sticky_clauses(f, &mut text, true);
        if clauses.is_empty() && !f.allow_all {
            return Err(StoreError::rejected(
                "sticky_filter_required",
                "删除粘性绑定至少需要一个过滤条件",
            ));
        }
        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };
        let params: Params = text.into_iter().map(|t| Box::new(t) as _).collect();
        let c = self.store.db().write().await?;
        Ok(c.execute(
            &format!("DELETE FROM scheduler_sticky_bindings {where_sql}"),
            &refs(&params),
        )
        .await?)
    }

    /// `upsertStickyBinding(entry)`.
    pub async fn upsert_sticky_binding(&self, e: &StickyEntry) -> Result<()> {
        let now = self.store.now_ms();
        let c = self.store.db().write().await?;
        c.execute(
            "INSERT INTO scheduler_sticky_bindings (scope_kind, pool_id, model_family, identity_id, node_type, node_id, \
             machine_id, stood_in, bound_at_ms, last_seen_ms, expires_at_ms, hits, generation) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13) \
             ON CONFLICT (scope_kind, pool_id, model_family, identity_id) DO UPDATE SET \
             node_type = excluded.node_type, node_id = excluded.node_id, \
             machine_id = COALESCE(excluded.machine_id, scheduler_sticky_bindings.machine_id), \
             stood_in = excluded.stood_in, bound_at_ms = excluded.bound_at_ms, last_seen_ms = excluded.last_seen_ms, \
             expires_at_ms = excluded.expires_at_ms, hits = excluded.hits, generation = excluded.generation",
            &[
                &e.scope_kind,
                &e.pool_id,
                &e.model_family,
                &e.identity_id,
                &e.node_type,
                &e.node_id,
                &e.machine_id,
                &(e.stood_in.unwrap_or(false) as i32),
                &e.bound_at_ms.unwrap_or(now),
                &e.last_seen_ms.unwrap_or(now),
                &e.expires_at_ms,
                &e.hits.unwrap_or(0),
                &e.generation.unwrap_or(1),
            ],
        )
        .await?;
        Ok(())
    }

    /// `listLiveStickyBindings(nowMs)` (ordered) .
    pub async fn list_live_sticky_bindings(
        &self,
        now_ms: Option<i64>,
    ) -> Result<Vec<StickyBinding>> {
        let now = now_ms.unwrap_or_else(|| self.store.now_ms());
        let c = self.store.db().heavy().await?;
        let rows = c
            .query(
                "SELECT * FROM scheduler_sticky_bindings WHERE expires_at_ms > $1 ORDER BY scope_kind, pool_id, model_family, identity_id",
                &[&now],
            )
            .await?;
        Ok(rows.iter().map(StickyBinding::from_row).collect())
    }

    pub async fn delete_sticky_binding(
        &self,
        scope_kind: &str,
        pool_id: &str,
        model_family: &str,
        identity_id: &str,
    ) -> Result<bool> {
        let c = self.store.db().write().await?;
        Ok(c
            .execute(
                "DELETE FROM scheduler_sticky_bindings WHERE scope_kind = $1 AND pool_id = $2 AND model_family = $3 AND identity_id = $4",
                &[&scope_kind, &pool_id, &model_family, &identity_id],
            )
            .await?
            > 0)
    }

    pub async fn purge_expired_sticky_bindings(&self, now_ms: Option<i64>) -> Result<u64> {
        let now = now_ms.unwrap_or_else(|| self.store.now_ms());
        let c = self.store.db().write().await?;
        Ok(c.execute(
            "DELETE FROM scheduler_sticky_bindings WHERE expires_at_ms <= $1",
            &[&now],
        )
        .await?)
    }

    // ------------------------------------------------------------------ node penalties

    pub async fn list_active_node_penalties(
        &self,
        now_ms: Option<i64>,
    ) -> Result<Vec<NodePenalty>> {
        let now = now_ms.unwrap_or_else(|| self.store.now_ms());
        let c = self.store.db().hot().await?;
        let rows = c
            .query(
                &format!(
                    "{} ORDER BY node_type, node_id, model_scope",
                    gateway_store::codex_grant::ACTIVE_PENALTIES
                ),
                &[&now],
            )
            .await?;
        Ok(rows.iter().map(NodePenalty::from_row).collect())
    }

    pub async fn clear_codex_quota_penalty(
        &self,
        id: &str,
        grant: &gateway_store::codex_grant::CodexGrant,
        until: i64,
    ) -> Result<bool> {
        let mut c = self.store.db().write().await?;
        let tx = c.transaction().await?;
        if !gateway_store::codex_grant::claim_codex_grant(&tx, id, grant).await? {
            return Ok(false);
        }
        let grant_json = serde_json::json!(grant.clone().for_slot(id)).to_string();
        let deleted=tx.execute("DELETE FROM scheduler_node_penalties WHERE node_type='codex_vm' AND node_id=$1 AND model_scope='*'
            AND COALESCE(codex_penalty->>'reason',reason)='quota_exhausted'
            AND COALESCE((codex_penalty->>'cooldown_until_ms')::bigint,cooldown_until_ms)=$2
            AND codex_grant::jsonb=$3::text::jsonb",&[&id,&until,&grant_json]).await?;
        tx.commit().await?;
        Ok(deleted > 0)
    }

    pub async fn delete_node_penalties(
        &self,
        node_type: &str,
        node_id: &str,
        model_scope: Option<&str>,
        grant: &gateway_store::codex_grant::CodexGrant,
    ) -> Result<u64> {
        let mut c = self.store.db().write().await?;
        let tx = c.transaction().await?;
        if node_type == "codex_vm"
            && (grant.is_empty()
                || !gateway_store::codex_grant::claim_codex_grant(&tx, node_id, grant).await?)
        {
            return Ok(0);
        }
        let deleted = tx
            .execute(
                "DELETE FROM scheduler_node_penalties WHERE node_type=$1 AND node_id=$2
            AND ($3::text IS NULL OR model_scope=$3)
            AND (node_type<>'codex_vm' OR codex_grant::jsonb=$4::text::jsonb)",
                &[
                    &node_type,
                    &node_id,
                    &model_scope,
                    &serde_json::json!(grant.clone().for_slot(node_id)).to_string(),
                ],
            )
            .await?;
        tx.commit().await?;
        Ok(deleted)
    }

    pub async fn purge_expired_node_penalties(&self, now_ms: Option<i64>) -> Result<u64> {
        let now = now_ms.unwrap_or_else(|| self.store.now_ms());
        let c = self.store.db().write().await?;
        Ok(c.execute(
            "DELETE FROM scheduler_node_penalties WHERE COALESCE((codex_penalty->>'cooldown_until_ms')::bigint,cooldown_until_ms) <= $1",
            &[&now],
        )
        .await?)
    }

    // ------------------------------------------------------------------ credential health states (PG 034)

    /// `listCredentialHealthStatesPgAsync(pgPool, nowMs)` (PG 034).
    pub async fn list_credential_health_states(
        &self,
        now_ms: Option<i64>,
    ) -> Result<Vec<CredentialHealthState>> {
        let now = now_ms.unwrap_or_else(|| self.store.now_ms());
        let c = self.store.db().hot().await?;
        let rows = c
            .query(
                "SELECT node_type, node_id, axis, scope_kind, scope_id, channel, code, \
                 source, observed_at_ms, until_ms, confirm_deadline_ms, history_json \
                 FROM scheduler_credential_health_states \
                 WHERE source = 'model_test' OR NOT (axis = 'capacity' AND until_ms <= $1) \
                 ORDER BY node_type ASC, node_id ASC, axis ASC, scope_kind ASC, scope_id ASC",
                &[&now],
            )
            .await?;
        Ok(rows.iter().map(CredentialHealthState::from_row).collect())
    }

    /// Purge expired capacity rows in PG 034 `scheduler_credential_health_states`.
    pub async fn purge_expired_credential_health_states(&self, now_ms: Option<i64>) -> Result<u64> {
        let now = now_ms.unwrap_or_else(|| self.store.now_ms());
        let c = self.store.db().write().await?;
        Ok(c.execute(
            "DELETE FROM scheduler_credential_health_states WHERE source <> 'model_test' AND axis = 'capacity' AND until_ms <= $1",
            &[&now],
        )
        .await?)
    }

    // ------------------------------------------------------------------ bootstrap

    /// `bootstrapSchedulerPools({ isStandby })`: idempotent leader-only backfill from `vm_pools`,
    /// `vm_pool_members` and `api_keys.vm_pool_id` (fork: Gemini members are not mirrored).
    pub async fn bootstrap(&self, is_standby: bool) -> Result<Committed<BootstrapReport>> {
        if is_standby {
            return Ok(Committed::new(
                BootstrapReport {
                    skipped: true,
                    reason: Some("standby".into()),
                    ..Default::default()
                },
                super::Invalidation::none(),
            ));
        }
        let now = self.store.now_iso();
        let mut rep = BootstrapReport::default();
        let mut conn = self.store.db().write().await?;
        let tx = conn.transaction().await?;
        let existing = tx
            .query("SELECT id, slug, name FROM scheduler_pools", &[])
            .await?;
        let mut ids: HashSet<String> = existing.iter().map(|r| r.get::<_, String>(0)).collect();
        let mut used_slugs: HashSet<String> = existing
            .iter()
            .map(|r| r.get::<_, String>(1).to_lowercase())
            .collect();
        let mut used_names: HashSet<String> = existing
            .iter()
            .map(|r| r.get::<_, String>(2).to_lowercase())
            .collect();
        let legacy = tx
            .query(
                "SELECT id, name, enabled, claude_client_policy, created_at, updated_at FROM vm_pools ORDER BY created_at, id",
                &[],
            )
            .await?;
        for lp in &legacy {
            let id: String = lp.get(0);
            if ids.contains(&id) {
                continue;
            }
            let lname: String = lp.get(1);
            let slug = allocate_unique_lower(&slugify_pool_name(&lname, &id), &mut used_slugs, &id);
            let raw = {
                let base = if lname.is_empty() {
                    id.clone()
                } else {
                    lname.clone()
                };
                let t = js_trim(&base).to_string();
                if t.is_empty() { id.clone() } else { t }
            };
            let name = if used_names.contains(&raw.to_lowercase()) {
                allocate_unique_lower(&format!("{raw} ({id})"), &mut used_names, &id)
            } else {
                used_names.insert(raw.to_lowercase());
                raw
            };
            let claude_client_policy: Option<String> = lp.get(3);
            let created: String = Some(lp.get::<_, String>(4))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| now.clone());
            let updated: String = Some(lp.get::<_, String>(5))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| created.clone());
            let enabled = (lp.get::<_, i32>(2) != 0) as i32;
            let n = tx
                .execute(
                    "INSERT INTO scheduler_pools (id, slug, name, enabled, provider_scope, intra_tier_strategy, system_prompt_mode, claude_client_policy, created_at, updated_at) \
                     VALUES ($1, $2, $3, $4, 'anthropic', 'inherit', 'inherit_global', $5, $6, $7) ON CONFLICT (id) DO NOTHING",
                    &[&id, &slug, &name, &enabled, &claude_client_policy, &created, &updated],
                )
                .await?;
            if n > 0 {
                rep.pools += 1;
                ids.insert(id);
            }
        }
        let members = tx
            .query(
                "SELECT m.pool_id, m.vm_id, m.created_at FROM vm_pool_members m \
                 INNER JOIN scheduler_pools p ON p.id = m.pool_id ORDER BY m.pool_id, m.vm_id",
                &[],
            )
            .await?;
        for m in &members {
            let vm_id: String = m.get(1);
            if super::vm_pools::is_gemini_env_id(&vm_id) {
                continue;
            }
            let ts: String = Some(m.get::<_, String>(2))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| now.clone());
            let n = tx
                .execute(
                    "INSERT INTO scheduler_pool_members (pool_id, node_type, node_id, created_at, updated_at) \
                     VALUES ($1, 'claude_vm', $2, $3, $4) ON CONFLICT (pool_id, node_type, node_id) DO NOTHING",
                    &[&m.get::<_, String>(0), &vm_id, &ts, &ts],
                )
                .await?;
            rep.members += n as i64;
        }
        let keys = tx
            .query(
                "SELECT k.id, k.vm_pool_id, k.default_pool_id, k.created_at FROM api_keys k \
                 INNER JOIN scheduler_pools p ON p.id = k.vm_pool_id \
                 WHERE k.vm_pool_id IS NOT NULL AND TRIM(k.vm_pool_id) != '' AND k.deleted_at IS NULL \
                 AND (k.group_type IS NULL OR k.group_type != 'gemini') ORDER BY k.id",
                &[],
            )
            .await?;
        for k in &keys {
            let kid: String = k.get(0);
            let vm_pool_id: String = k.get(1);
            let current = k
                .get::<_, Option<String>>(2)
                .map(|s| js_trim(&s).to_string())
                .unwrap_or_default();
            if !current.is_empty() && current != vm_pool_id {
                continue;
            }
            let count: i64 = tx
                .query_one(
                    "SELECT COUNT(*) AS n FROM api_key_pool_bindings WHERE api_key_id = $1",
                    &[&kid],
                )
                .await?
                .get(0);
            if count > 0
                && tx
                    .query_opt(
                        "SELECT 1 AS ok FROM api_key_pool_bindings WHERE api_key_id = $1 AND pool_id = $2",
                        &[&kid, &vm_pool_id],
                    )
                    .await?
                    .is_none()
            {
                continue;
            }
            if count == 0 {
                let created: String = k
                    .get::<_, Option<String>>(3)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| now.clone());
                let n = tx
                    .execute(
                        "INSERT INTO api_key_pool_bindings (api_key_id, pool_id, is_default, created_at) VALUES ($1, $2, 1, $3) \
                         ON CONFLICT (api_key_id, pool_id) DO NOTHING",
                        &[&kid, &vm_pool_id, &created],
                    )
                    .await?;
                rep.bindings += n as i64;
            }
            if current.is_empty() {
                let n = tx
                    .execute(
                        "UPDATE api_keys SET default_pool_id = $1 WHERE id = $2 AND (default_pool_id IS NULL OR TRIM(default_pool_id) = '')",
                        &[&vm_pool_id, &kid],
                    )
                    .await?;
                rep.api_keys_updated += n as i64;
            }
        }
        tx.commit().await?;
        let changed = rep.pools + rep.members + rep.bindings + rep.api_keys_updated > 0;
        Ok(committed_if(
            rep,
            changed,
            &[
                "scheduler_pools",
                "scheduler_pool_members",
                "api_key_pool_bindings",
                "api_keys",
            ],
        ))
    }
}

/// Shift every `$n` placeholder in `sql` by `by`.
fn renumber(sql: &str, by: usize) -> String {
    let mut out = String::with_capacity(sql.len() + 4);
    let b = sql.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'$' {
            let start = i + 1;
            let mut j = start;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            if j > start {
                let n: usize = sql[start..j].parse().unwrap_or(0);
                out.push('$');
                out.push_str(&(n + by).to_string());
                i = j;
                continue;
            }
        }
        out.push(b[i] as char);
        i += 1;
    }
    out
}

/// `allocateUniqueLower(base, existingLowerSet, disambiguator)`.
fn allocate_unique_lower(base: &str, used: &mut HashSet<String>, disambiguator: &str) -> String {
    if used.insert(base.to_lowercase()) {
        return base.to_string();
    }
    let suffix: String = disambiguator
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '_' || *c == '-')
        .collect();
    let suffix: String = {
        let n = suffix.chars().count();
        suffix.chars().skip(n.saturating_sub(12)).collect()
    };
    if !suffix.is_empty() {
        let c = format!("{base}-{suffix}");
        if used.insert(c.to_lowercase()) {
            return c;
        }
    }
    let mut i = 2;
    loop {
        let c = format!("{base}-{i}");
        if used.insert(c.to_lowercase()) {
            return c;
        }
        i += 1;
    }
}
