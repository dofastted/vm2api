//! PG18 reads that feed `vm2-schedcfg`'s topology builder when `kin-gateway` owns the scheduler
//! topology (`KIN_SCHEDULER_TOPOLOGY_OWNER=rust`).
//!
//! Every loader returns the exact JSON object shape the Node control plane hands to
//! `SchedulerRuntime.buildConfigSnapshot` (src/lib/scheduler/scheduler-runtime.mjs), so the
//! builder ported from Node reads the same fields:
//! - [`SchedulerPersistenceStore::load_topology_db_pools`][]: `listSchedulerPoolsPgAsync`
//!   (scheduler-pools-repo.mjs:1050, `rowToPool` + `rowToMember`, 031 `allowed_models`,
//!   032 `prompt_mask_mode` / member `prompt_mask_override`).
//! - [`SchedulerPersistenceStore::load_topology_account_snapshots`][]: `listAllSnapshotsAsync`
//!   (account-runtime-repo.mjs:191, `rowToAccount` + `mergeState` of `accounts` / `account_runtime`).
//! - [`SchedulerPersistenceStore::load_topology_api_endpoints`][]: `#queryApiEndpointsPgAsync`
//!   (scheduler-runtime.mjs:2946).
//! - [`SchedulerPersistenceStore::load_topology_codex_runtime`][]: decoded `codex_slot_runtime`
//!   rows (codex-runtime-repo.mjs) keyed by `vm_id`.
//!
//! Rows are read with `row_to_json`, so a column added by a later migration (or missing on an
//! older schema) never breaks the read; a missing table reads as empty, like Node's `.catch`.

use crate::auth::{current_time_ms, ms_to_iso};
use crate::db::StoreDatabase;
use crate::error::StoreError;
use crate::scheduler_persistence::SchedulerPersistenceStore;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};

async fn query_json_rows(
    client: &deadpool_postgres::Client,
    sql: &str,
) -> Result<Vec<Map<String, Value>>, StoreError> {
    let wrapped = format!("SELECT row_to_json(t)::text FROM ({sql}) t");
    let rows = match client.query(wrapped.as_str(), &[]).await {
        Ok(rows) => rows,
        Err(e)
            if e.as_db_error()
                .is_some_and(|db| db.code().code() == "42P01") =>
        {
            return Ok(Vec::new());
        }
        Err(e) => {
            return Err(StoreError::Database(
                e.as_db_error()
                    .map(|db| db.to_string())
                    .unwrap_or_else(|| e.to_string()),
            ));
        }
    };
    Ok(rows
        .into_iter()
        .filter_map(|r| r.try_get::<_, String>(0).ok())
        .filter_map(|s| match serde_json::from_str::<Value>(&s) {
            Ok(Value::Object(m)) => Some(m),
            _ => None,
        })
        .collect())
}

/// `Number(x)` of a PG column read through `row_to_json`: SQL NULL → `0`, numeric text parsed,
/// anything else (including a missing column, JS `undefined`) → `null` (JS `NaN`, which every
/// `clampInt` in the builder maps to its fallback, as Node does).
fn js_number(row: &Map<String, Value>, key: &str) -> Value {
    match row.get(key) {
        None => Value::Null,
        Some(Value::Null) => json!(0),
        Some(Value::Number(n)) => Value::Number(n.clone()),
        Some(Value::Bool(b)) => json!(i32::from(*b)),
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                json!(0)
            } else {
                t.parse::<f64>()
                    .ok()
                    .and_then(serde_json::Number::from_f64)
                    .map(Value::Number)
                    .unwrap_or(Value::Null)
            }
        }
        Some(_) => Value::Null,
    }
}

/// `Boolean(Number(x))`.
fn js_bool_num(row: &Map<String, Value>, key: &str) -> bool {
    js_number(row, key).as_f64().is_some_and(|x| x != 0.0)
}

/// `row.x ?? fallback` for a nullable column.
fn nullish(row: &Map<String, Value>, key: &str, fallback: Value) -> Value {
    match row.get(key) {
        None | Some(Value::Null) => fallback,
        Some(v) => v.clone(),
    }
}

/// `row.x` as-is (`undefined` for a missing column is dropped by the builder's truthiness reads).
fn raw(row: &Map<String, Value>, key: &str) -> Value {
    row.get(key).cloned().unwrap_or(Value::Null)
}

/// `parseJsonArray(raw)` (scheduler-pools-repo.mjs:154).
fn parse_json_array(v: Option<&Value>) -> Value {
    match v {
        Some(Value::Array(a)) => Value::Array(a.clone()),
        Some(Value::String(s)) if !s.trim().is_empty() => match serde_json::from_str::<Value>(s) {
            Ok(Value::Array(a)) => Value::Array(a),
            _ => json!([]),
        },
        _ => json!([]),
    }
}

/// `normalizePromptMaskMode(raw)` (scheduler-pools-repo.mjs:93).
fn normalize_prompt_mask_mode(v: Option<&Value>) -> &'static str {
    match v
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("on") => "on",
        Some("off") => "off",
        _ => "inherit",
    }
}

fn normalize_thinking_signature_replace_mode(v: Option<&Value>) -> &'static str {
    match v
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("on") => "on",
        Some("off") => "off",
        _ => "inherit",
    }
}

/// `normalizePromptMaskOverride(raw)` (scheduler-pools-repo.mjs:101).
fn normalize_prompt_mask_override(v: Option<&Value>) -> Value {
    match v
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("on") => json!("on"),
        Some("off") => json!("off"),
        _ => Value::Null,
    }
}

/// `rowToMember(row)` (scheduler-pools-repo.mjs:177).
fn row_to_member(row: &Map<String, Value>) -> Value {
    let opt_num = |k: &str| match row.get(k) {
        None | Some(Value::Null) => Value::Null,
        _ => js_number(row, k),
    };
    json!({
        "pool_id": raw(row, "pool_id"),
        "node_type": raw(row, "node_type"),
        "node_id": raw(row, "node_id"),
        "enabled": js_bool_num(row, "enabled"),
        "member_role": raw(row, "member_role"),
        "weight_tier_override": opt_num("weight_tier_override"),
        "sub_weight_override": opt_num("sub_weight_override"),
        "member_order": js_number(row, "member_order").as_f64().filter(|x| *x != 0.0).map_or(json!(0), |x| json!(x)),
        "prompt_mask_override": normalize_prompt_mask_override(row.get("prompt_mask_override")),
    })
}

pub(crate) fn valid_pool_model_rules(raw: &str) -> bool {
    serde_json::from_str::<Vec<String>>(raw)
        .is_ok_and(|ids| ids.iter().all(|id| !id.trim().is_empty()))
}

/// `rowToPool(row, members)` (scheduler-pools-repo.mjs:194): the fields `buildConfigSnapshot` reads.
fn row_to_pool(row: &Map<String, Value>, members: Vec<Value>) -> Value {
    let idle = match row.get("unbound_idle_first_window_seconds") {
        None | Some(Value::Null) => Value::Null,
        _ => js_number(row, "unbound_idle_first_window_seconds"),
    };
    let mut pool = json!({
        "id": raw(row, "id"),
        "slug": raw(row, "slug"),
        "name": raw(row, "name"),
        "enabled": js_bool_num(row, "enabled"),
        "exclusive_members": js_bool_num(row, "exclusive_members"),
        "provider_scope": raw(row, "provider_scope"),
        "plan_tags": parse_json_array(row.get("plan_tags_json")),
        "pool_role": raw(row, "pool_role"),
        "sort_order": js_number(row, "sort_order").as_f64().filter(|x| x.is_finite()).map_or(json!(0), |x| json!(x)),
        "fallback_pool_id": nullish(row, "fallback_pool_id", Value::Null),
        "allow_cross_prompt_fallback": js_bool_num(row, "allow_cross_prompt_fallback"),
        "intra_tier_strategy": raw(row, "intra_tier_strategy"),
        "session_queue_max": js_number(row, "session_queue_max"),
        "session_queue_timeout_ms": js_number(row, "session_queue_timeout_ms"),
        "queue_wait_ms": js_number(row, "queue_wait_ms"),
        "queue_max": js_number(row, "queue_max"),
        "machine_sticky_enabled": js_bool_num(row, "machine_sticky_enabled"),
        "machine_ttl_seconds": js_number(row, "machine_ttl_seconds"),
        "session_sticky_enabled": js_bool_num(row, "session_sticky_enabled"),
        "session_ttl_seconds": js_number(row, "session_ttl_seconds"),
        "session_busy_wait_ms": js_number(row, "session_busy_wait_ms"),
        "session_overflow_policy": raw(row, "session_overflow_policy"),
        "reject_foreign_session": raw(row, "reject_foreign_session"),
        "unbound_idle_first_window_seconds": idle,
        "system_prompt_mode": raw(row, "system_prompt_mode"),
        "system_prompt_preset": raw(row, "system_prompt_preset"),
        "system_prompt_text": nullish(row, "system_prompt_text", json!("")),
        "client_system_policy": raw(row, "client_system_policy"),
        "jev_profile": raw(row, "jev_profile"),
        "required_runtime_capabilities": parse_json_array(row.get("required_runtime_capabilities_json")),
        "allowed_models": parse_json_array(row.get("allowed_models_json")),
        "prompt_mask_mode": normalize_prompt_mask_mode(row.get("prompt_mask_mode")),
        "thinking_signature_replace_mode": normalize_thinking_signature_replace_mode(
            row.get("thinking_signature_replace_mode")
        ),
        "members": members,
    });
    if let Some(raw) = row.get("allowed_models_json") {
        let valid = match raw {
            Value::String(s) => valid_pool_model_rules(s),
            Value::Array(ids) => ids
                .iter()
                .all(|id| id.as_str().is_some_and(|s| !s.trim().is_empty())),
            _ => false,
        };
        if !valid {
            pool["image_model_rules_invalid"] = json!(true);
        }
    }
    pool
}

/// `{ '5h': {...}, '7d': {...}, ... }` (`DEFAULT_UNIFIED`, accounts-repo.mjs:25).
fn default_unified() -> Value {
    json!({
        "5h": { "utilization": 0, "reset": null, "status": "active" },
        "7d": { "utilization": 0, "reset": null, "status": "active" },
        "representative_claim": null,
        "overage_status": null,
        "updated_at": null,
    })
}

/// `rowToAccount(row)` (accounts-repo.mjs:33).
fn row_to_account(row: &Map<String, Value>) -> Value {
    let extra: Value = match row.get("extra") {
        Some(Value::String(s)) => serde_json::from_str(s).unwrap_or_else(|_| json!({})),
        Some(Value::Object(m)) => Value::Object(m.clone()),
        _ => json!({}),
    };
    let unified = match extra.get("unified") {
        None | Some(Value::Null) => default_unified(),
        Some(u) => u.clone(),
    };
    json!({
        "account_id": raw(row, "id"),
        "vm_id": raw(row, "vm_id"),
        "email": raw(row, "email"),
        "name": match row.get("name") { Some(Value::String(s)) if !s.is_empty() => json!(s), _ => Value::Null },
        "platform": match row.get("platform") { Some(Value::String(s)) if !s.is_empty() => json!(s), _ => json!("claude") },
        "status": match row.get("status") { Some(Value::String(s)) if !s.is_empty() => json!(s), _ => json!("active") },
        "priority": nullish(row, "priority", json!(50)),
        "schedulable": match row.get("schedulable") { None | Some(Value::Null) => true, _ => js_bool_num(row, "schedulable") },
        "max_concurrency": raw(row, "concurrency"),
        "concurrency_override": i32::from(js_bool_num(row, "concurrency_override")),
        "max_rpm": nullish(row, "max_rpm", json!(0)),
        "rpm_override": i32::from(js_bool_num(row, "rpm_override")),
        "unified": unified,
        "last_blocked": extra.get("last_blocked").cloned().unwrap_or(Value::Null),
        "last_cli_rate_limit": extra.get("last_cli_rate_limit").cloned().unwrap_or(Value::Null),
        "window_history": extra.get("window_history").cloned().unwrap_or(Value::Null),
        "created_at": nullish(row, "created_at", Value::Null),
        "updated_at": raw(row, "updated_at"),
    })
}

impl SchedulerPersistenceStore {
    async fn topology_client(&self) -> Result<deadpool_postgres::Client, StoreError> {
        let StoreDatabase::Postgres(pool) = self.db();
        pool.get()
            .await
            .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))
    }

    /// `listSchedulerPoolsPgAsync(pgPool)`: every pool in `rowToPool` shape with its members.
    pub async fn load_topology_db_pools(&self) -> Result<Vec<Value>, StoreError> {
        let client = self.topology_client().await?;
        let pools = query_json_rows(
            &client,
            "SELECT * FROM scheduler_pools ORDER BY sort_order, created_at, id",
        )
        .await?;
        let members = query_json_rows(
            &client,
            "SELECT * FROM scheduler_pool_members ORDER BY pool_id, member_order, node_type, node_id",
        )
        .await?;
        let mut by_pool: std::collections::HashMap<String, Vec<Value>> =
            std::collections::HashMap::new();
        for m in &members {
            let Some(pid) = m.get("pool_id").and_then(Value::as_str) else {
                continue;
            };
            by_pool
                .entry(pid.to_owned())
                .or_default()
                .push(row_to_member(m));
        }
        Ok(pools
            .iter()
            .map(|p| {
                let id = p.get("id").and_then(Value::as_str).unwrap_or_default();
                let members = by_pool.remove(id).unwrap_or_default();
                row_to_pool(p, members)
            })
            .collect())
    }

    /// `listAllSnapshotsAsync(pgPool)` (account-runtime-repo.mjs:191): `accounts FULL JOIN
    /// account_runtime` keyed by `accounts.id ?? account_runtime.account_id`, each entry
    /// `(key, rowToAccount(account) | null, mergeState(runtime, account) | null)`.
    pub async fn load_topology_account_snapshots(
        &self,
    ) -> Result<Vec<(String, Option<Value>, Option<Value>)>, StoreError> {
        let client = self.topology_client().await?;
        let rows = match client
            .query(
                "SELECT CASE WHEN a.id IS NULL THEN NULL ELSE row_to_json(a)::text END,
                        CASE WHEN r.account_id IS NULL THEN NULL ELSE row_to_json(r)::text END
                 FROM accounts a FULL JOIN account_runtime r ON r.account_id = a.id",
                &[],
            )
            .await
        {
            Ok(rows) => rows,
            Err(e)
                if e.as_db_error()
                    .is_some_and(|db| db.code().code() == "42P01") =>
            {
                return Ok(Vec::new());
            }
            Err(e) => {
                return Err(StoreError::Database(
                    e.as_db_error()
                        .map(|db| db.to_string())
                        .unwrap_or_else(|| e.to_string()),
                ));
            }
        };
        let parse = |s: Option<String>| -> Option<Map<String, Value>> {
            match s.and_then(|s| serde_json::from_str::<Value>(&s).ok()) {
                Some(Value::Object(m)) => Some(m),
                _ => None,
            }
        };
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let acc = parse(r.try_get::<_, Option<String>>(0).ok().flatten());
            let rt = parse(r.try_get::<_, Option<String>>(1).ok().flatten());
            let key = acc
                .as_ref()
                .and_then(|a| a.get("id"))
                .or_else(|| rt.as_ref().and_then(|r| r.get("account_id")))
                .map(value_to_key)
                .unwrap_or_default();
            if key.is_empty() {
                continue;
            }
            let state = merge_state(rt.as_ref(), acc.as_ref());
            out.push((key, acc.as_ref().map(row_to_account), state));
        }
        Ok(out)
    }

    /// `#queryApiEndpointsPgAsync(pgPool)` (scheduler-runtime.mjs:2946) in Node's `ep` shape, plus
    /// `cooldown_until_ms` (`Date.parse(cooldown_until)`) on every key entry.
    pub async fn load_topology_api_endpoints(&self) -> Result<Vec<Value>, StoreError> {
        let client = self.topology_client().await?;
        let eps = query_json_rows(
            &client,
            "SELECT * FROM api_endpoints ORDER BY priority DESC, created_at, id",
        )
        .await?;
        if eps.is_empty() {
            return Ok(Vec::new());
        }
        let keys = query_json_rows(
            &client,
            "SELECT id, endpoint_id, proxy_url, proxy_id, disabled, cooldown_until, created_at
             FROM api_endpoint_keys ORDER BY created_at, id",
        )
        .await?;
        let models = query_json_rows(
            &client,
            "SELECT id, endpoint_id, sort, upstream_name, alias, image FROM api_endpoint_models
             ORDER BY sort, id",
        )
        .await?;
        let mut keys_by_ep: std::collections::HashMap<String, Vec<Value>> =
            std::collections::HashMap::new();
        for k in &keys {
            let eid = k.get("endpoint_id").map(value_to_key).unwrap_or_default();
            let cooldown = k.get("cooldown_until").and_then(Value::as_str);
            let cooldown_ms = cooldown.and_then(crate::runtime_view::parse_timestamp_str);
            keys_by_ep.entry(eid).or_default().push(json!({
                "id": raw(k, "id"),
                "endpoint_id": raw(k, "endpoint_id"),
                "proxy_url": match k.get("proxy_url") { Some(Value::String(s)) => json!(s), _ => json!("") },
                "proxy_id": match k.get("proxy_id") { Some(Value::String(s)) => json!(s), _ => json!("") },
                "disabled": js_bool_num(k, "disabled"),
                "cooldown_until": cooldown.filter(|s| !s.is_empty()).map_or(Value::Null, |s| json!(s)),
                "cooldown_until_ms": cooldown_ms.map_or(Value::Null, |ms| json!(ms)),
            }));
        }
        let mut models_by_ep: std::collections::HashMap<String, Vec<Value>> =
            std::collections::HashMap::new();
        for m in &models {
            let eid = m.get("endpoint_id").map(value_to_key).unwrap_or_default();
            models_by_ep.entry(eid).or_default().push(json!({
                "id": raw(m, "id"),
                "endpoint_id": raw(m, "endpoint_id"),
                "sort": js_number(m, "sort").as_f64().filter(|x| x.is_finite()).map_or(json!(0), |x| json!(x)),
                "name": raw(m, "upstream_name"),
                "alias": raw(m, "alias"),
                "image": js_bool_num(m, "image"),
            }));
        }
        Ok(eps
            .iter()
            .map(|row| {
                let id = row.get("id").map(value_to_key).unwrap_or_default();
                let owner = row
                    .get("owner_user_id")
                    .map(value_to_key)
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty());
                json!({
                    "id": raw(row, "id"),
                    "name": raw(row, "name"),
                    "disabled": js_bool_num(row, "disabled"),
                    "prefix": match row.get("prefix") { Some(Value::String(s)) => json!(s), _ => json!("") },
                    "base_url": raw(row, "base_url"),
                    "disable_cooling": js_bool_num(row, "disable_cooling"),
                    "priority": js_number(row, "priority").as_f64().filter(|x| x.is_finite() && *x != 0.0).map_or(json!(0), |x| json!(x)),
                    "max_concurrency": raw(row, "max_concurrency"),
                    "kind": match row.get("kind") { Some(Value::String(s)) if !s.is_empty() => json!(s), _ => json!("custom") },
                    "protocol": match row.get("protocol") { Some(Value::String(s)) if !s.is_empty() => json!(s), _ => json!("anthropic") },
                    "owner_user_id": owner.map_or(Value::Null, Value::String),
                    "api_key_entries": keys_by_ep.remove(&id).unwrap_or_default(),
                    "models": models_by_ep.remove(&id).unwrap_or_default(),
                })
            })
            .collect())
    }

    /// `geminiOwnersRepo.ownerMap()` (gemini-owners-repo.mjs:91): `env_id -> owner_user_id`.
    pub async fn load_topology_gemini_owners(&self) -> Result<Vec<(String, String)>, StoreError> {
        let client = self.topology_client().await?;
        let rows = query_json_rows(
            &client,
            "SELECT env_id, owner_user_id FROM gemini_environment_owners",
        )
        .await?;
        Ok(rows
            .iter()
            .filter_map(|r| {
                let env = r.get("env_id").map(value_to_key)?;
                let owner = r.get("owner_user_id").map(value_to_key)?;
                (!env.is_empty() && !owner.trim().is_empty()).then_some((env, owner))
            })
            .collect())
    }

    /// Every `codex_slot_runtime` row as read from PG (`row_to_json`), keyed by `vm_id`.
    pub async fn load_topology_codex_runtime_rows(
        &self,
    ) -> Result<Vec<(String, Map<String, Value>)>, StoreError> {
        let client = self.topology_client().await?;
        let rows =
            query_json_rows(&client, "SELECT * FROM codex_slot_runtime ORDER BY vm_id").await?;
        Ok(rows
            .into_iter()
            .filter_map(|r| {
                let id = r.get("vm_id").map(value_to_key)?;
                (!id.is_empty()).then_some((id, r))
            })
            .collect())
    }

    /// `listAllCodexRuntimeAsync(pgPool)` (codex-runtime-repo.mjs:258): decoded
    /// `codex_slot_runtime` rows keyed by `vm_id`, ready for `vm2_schedcfg::TopologyInput`.
    pub async fn load_topology_codex_runtime(&self) -> Result<HashMap<String, Value>, StoreError> {
        let rows = self.load_topology_codex_runtime_rows().await?;
        let mut out = HashMap::with_capacity(rows.len());
        for (id, row) in rows {
            if let Some(decoded) = decode_codex_runtime_row(&row) {
                out.insert(id, decoded);
            }
        }
        Ok(out)
    }

    /// Active proxy rows (`SELECT * FROM proxies WHERE deleted_at IS NULL`) for `vmProxyReady`.
    pub async fn load_topology_proxies(&self) -> Result<Vec<Value>, StoreError> {
        let client = self.topology_client().await?;
        let rows =
            query_json_rows(&client, "SELECT * FROM proxies WHERE deleted_at IS NULL").await?;
        Ok(rows.into_iter().map(Value::Object).collect())
    }

    /// Today's distinct Anthropic & OpenAI/Codex session creations per `account_key`
    /// (`vm_daily_session_creations`) for `day_key` (`YYYY-MM-DD` in the daily-session gate's reset timezone).
    pub async fn load_topology_daily_sessions_used(
        &self,
        day_key: &str,
    ) -> Result<HashMap<String, u32>, StoreError> {
        let trimmed = day_key.trim();
        if trimmed.is_empty() {
            return Ok(HashMap::new());
        }
        let client = self.topology_client().await?;
        let rows = match client
            .query(TOPOLOGY_DAILY_SESSIONS_USED_SQL, &[&trimmed])
            .await
        {
            Ok(rows) => rows,
            Err(e)
                if e.as_db_error()
                    .is_some_and(|db| db.code().code() == "42P01") =>
            {
                return Ok(HashMap::new());
            }
            Err(e) => {
                return Err(StoreError::Database(
                    e.as_db_error()
                        .map(|db| db.to_string())
                        .unwrap_or_else(|| e.to_string()),
                ));
            }
        };
        let mut out = HashMap::with_capacity(rows.len());
        for row in rows {
            if let (Ok(key), Ok(used)) = (row.try_get::<_, String>(0), row.try_get::<_, i64>(1)) {
                let k = key.trim();
                if !k.is_empty() && used >= 0 {
                    out.insert(k.to_owned(), (used as u64).min(u32::MAX as u64) as u32);
                }
            }
        }
        Ok(out)
    }

    /// Today's Codex image counts per `usage_account_id` (`openai:<account id>`), or
    /// `codex_vm:<id>` for a slot without one, from `usage_logs`
    /// starting at `day_start_iso` (UTC RFC3339 start of the gate's reset-timezone day).
    pub async fn load_topology_codex_daily_images_used(
        &self,
        day_start_iso: &str,
    ) -> Result<HashMap<String, u32>, StoreError> {
        let trimmed = day_start_iso.trim();
        if trimmed.is_empty() {
            return Ok(HashMap::new());
        }
        let client = self.topology_client().await?;
        let rows = match client
            .query(TOPOLOGY_CODEX_DAILY_IMAGES_USED_SQL, &[&trimmed])
            .await
        {
            Ok(rows) => rows,
            Err(e)
                if e.as_db_error()
                    .is_some_and(|db| db.code().code() == "42P01") =>
            {
                return Ok(HashMap::new());
            }
            Err(e)
                if e.as_db_error()
                    .is_some_and(|db| db.code().code() == "42703") =>
            {
                // Older schema without `image_billing_snapshot`: fall back to row count.
                match client
                    .query(TOPOLOGY_CODEX_DAILY_IMAGES_USED_FALLBACK_SQL, &[&trimmed])
                    .await
                {
                    Ok(rows) => rows,
                    Err(e2)
                        if e2
                            .as_db_error()
                            .is_some_and(|db| matches!(db.code().code(), "42P01" | "42703")) =>
                    {
                        return Ok(HashMap::new());
                    }
                    Err(e2) => {
                        return Err(StoreError::Database(
                            e2.as_db_error()
                                .map(|db| db.to_string())
                                .unwrap_or_else(|| e2.to_string()),
                        ));
                    }
                }
            }
            Err(e) => {
                return Err(StoreError::Database(
                    e.as_db_error()
                        .map(|db| db.to_string())
                        .unwrap_or_else(|| e.to_string()),
                ));
            }
        };
        let mut out = HashMap::with_capacity(rows.len());
        for row in rows {
            if let (Ok(account), Ok(used)) = (row.try_get::<_, String>(0), row.try_get::<_, i64>(1))
            {
                let k = account.trim();
                if !k.is_empty() && used > 0 {
                    out.insert(k.to_owned(), (used as u64).min(u32::MAX as u64) as u32);
                }
            }
        }
        Ok(out)
    }

    /// Registered cluster node IDs (`cluster_nodes.id`) for offline detection when live
    /// `ClusterManager` state (`live_sources`) is not attached.
    ///
    /// Note: PG18 `cluster_nodes` stores static SSH node definitions only (no `status` column).
    /// Live cluster node reachability (`Ssh` / `Direct` / `Offline`) is owned in-memory by
    /// `vm2_cluster::manager::ClusterManager::slot_data_path` via `live_sources.cluster`.
    pub async fn load_topology_cluster_node_ids(&self) -> Result<HashSet<String>, StoreError> {
        let client = self.topology_client().await?;
        let rows = query_json_rows(&client, "SELECT id FROM cluster_nodes").await?;
        let mut out = HashSet::with_capacity(rows.len());
        for r in rows {
            let id = r.get("id").map(value_to_key).unwrap_or_default();
            if !id.is_empty() {
                out.insert(id);
            }
        }
        Ok(out)
    }

    /// Same predicate as `openai_degraded::needs_recovery`. Keep the admission bit separate.
    /// Tolerates pre-migration databases (`42P01` undefined_table / `42703` undefined_column).
    pub async fn load_topology_openai_degraded(
        &self,
    ) -> Result<Option<HashMap<String, bool>>, StoreError> {
        let client = self.topology_client().await?;
        let rows = match client
            .query(
                "SELECT vm_id, restricted FROM plugin_slot_states \
                 WHERE plugin_id = 'openai-degraded' AND (restricted OR status = 'degraded')",
                &[],
            )
            .await
        {
            Ok(rows) => rows,
            Err(e)
                if e.as_db_error()
                    .is_some_and(|db| matches!(db.code().code(), "42P01" | "42703")) =>
            {
                // An unavailable schema cannot confirm that a restriction was lifted.
                return Ok(None);
            }
            Err(e) => {
                return Err(StoreError::Database(
                    e.as_db_error()
                        .map(|db| db.to_string())
                        .unwrap_or_else(|| e.to_string()),
                ));
            }
        };
        let mut out = HashMap::with_capacity(rows.len());
        for row in rows {
            let vm_id = row
                .try_get::<_, &str>(0)
                .map_err(|e| StoreError::Database(format!("plugin_slot_states.vm_id: {e}")))?;
            let id = vm_id.trim();
            if !id.is_empty() {
                let restricted = row.try_get::<_, bool>(1).map_err(|e| {
                    StoreError::Database(format!("plugin_slot_states.restricted: {e}"))
                })?;
                out.insert(id.to_owned(), restricted);
            }
        }
        Ok(Some(out))
    }
}

const CODEX_SECRET_KEYS: &[&str] = &[
    "access_token",
    "refresh_token",
    "id_token",
    "accessToken",
    "refreshToken",
    "idToken",
];
const CODEX_FORBIDDEN_KEYS: &[&str] = &["__proto__", "constructor", "prototype"];
const CODEX_MAX_JSON_DEPTH: usize = 12;

fn sanitize_codex_json_value(val: &Value, depth: usize) -> Value {
    if depth > CODEX_MAX_JSON_DEPTH {
        return Value::Null;
    }
    match val {
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| sanitize_codex_json_value(item, depth + 1))
                .collect(),
        ),
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                if CODEX_SECRET_KEYS.contains(&k.as_str())
                    || CODEX_FORBIDDEN_KEYS.contains(&k.as_str())
                {
                    continue;
                }
                out.insert(k.clone(), sanitize_codex_json_value(v, depth + 1));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn parse_codex_json_obj(raw: Option<&Value>, fallback: Value) -> Value {
    let parsed: Option<Value> = match raw {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(Value::String(s)) => serde_json::from_str::<Value>(s).ok(),
        Some(v) => Some(v.clone()),
    };
    match parsed {
        Some(v @ Value::Object(_)) => sanitize_codex_json_value(&v, 0),
        _ => fallback,
    }
}

fn codex_clean_str(val: Option<&Value>) -> Value {
    match val {
        None | Some(Value::Null) => Value::Null,
        Some(v) => {
            let s = value_to_key(v);
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Value::Null
            } else {
                Value::String(trimmed.to_owned())
            }
        }
    }
}

fn codex_clean_pct(val: Option<&Value>) -> Value {
    let f = match val {
        None | Some(Value::Null) | Some(Value::Bool(_)) => return Value::Null,
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) if !s.trim().is_empty() => s.trim().parse::<f64>().ok(),
        _ => return Value::Null,
    };
    let Some(x) = f.filter(|x| x.is_finite() && *x >= 0.0) else {
        return Value::Null;
    };
    let rounded = ((x * 10.0).round() / 10.0).clamp(0.0, 100.0);
    serde_json::Number::from_f64(rounded)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

fn codex_clean_ms(val: Option<&Value>) -> Value {
    match val {
        None | Some(Value::Null) | Some(Value::Bool(_)) => Value::Null,
        Some(Value::Number(n)) => match n.as_f64() {
            Some(x) if x.is_finite() && x > 0.0 => json!(x.floor() as i64),
            _ => Value::Null,
        },
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                return Value::Null;
            }
            if let Ok(x) = t.parse::<f64>() {
                if x.is_finite() && x > 0.0 {
                    return json!(x.floor() as i64);
                }
            }
            crate::runtime_view::parse_timestamp_str(t)
                .filter(|ms| *ms > 0)
                .map_or(Value::Null, |ms| json!(ms))
        }
        _ => Value::Null,
    }
}

/// `decodeCodexRuntimeRow(row)` (`src/lib/db/repos/codex-runtime-repo.mjs:184`).
pub fn decode_codex_runtime_row(row: &Map<String, Value>) -> Option<Value> {
    let vm_id = row
        .get("vm_id")
        .map(value_to_key)
        .filter(|s| !s.is_empty())?;
    let pick_json = |col: &str, alt: &str| row.get(col).or_else(|| row.get(alt));
    let updated_at = match codex_clean_str(row.get("updated_at")) {
        Value::String(s) => Value::String(s),
        _ => Value::String(ms_to_iso(current_time_ms())),
    };
    Some(json!({
        "vm_id": vm_id,
        "chatgpt_account_id": codex_clean_str(row.get("chatgpt_account_id")),
        "email": codex_clean_str(row.get("email")),
        "plan_type": codex_clean_str(row.get("plan_type")),
        "chatgpt_plan_type": codex_clean_str(row.get("chatgpt_plan_type")),
        "subscription_active_until": codex_clean_str(row.get("subscription_active_until")),
        "extra": parse_codex_json_obj(pick_json("extra_json", "extra"), json!({})),
        "credits": parse_codex_json_obj(pick_json("credits_json", "credits"), Value::Null),
        "reset_credits": parse_codex_json_obj(pick_json("reset_credits_json", "reset_credits"), Value::Null),
        "window_history": parse_codex_json_obj(pick_json("window_history_json", "window_history"), Value::Null),
        "used_5h_pct": codex_clean_pct(row.get("used_5h_pct")),
        "used_7d_pct": codex_clean_pct(row.get("used_7d_pct")),
        "reset_5h_at": codex_clean_str(row.get("reset_5h_at")),
        "reset_7d_at": codex_clean_str(row.get("reset_7d_at")),
        "limited_until_ms": codex_clean_ms(row.get("limited_until_ms")),
        "temp_unschedulable_until_ms": codex_clean_ms(row.get("temp_unschedulable_until_ms")),
        "temp_unschedulable_reason": codex_clean_str(row.get("temp_unschedulable_reason")),
        "refresh_error": codex_clean_str(row.get("refresh_error")),
        "refresh_error_at": codex_clean_str(row.get("refresh_error_at")),
        "usage_updated_at": codex_clean_str(row.get("usage_updated_at")),
        "updated_at": updated_at,
    }))
}

fn value_to_key(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// `toMs(iso)`: `Date.parse` of a timestamp column (`null` when absent / unparsable).
fn to_ms(row: Option<&Map<String, Value>>, key: &str) -> Value {
    match row.and_then(|r| r.get(key)) {
        Some(Value::String(s)) => {
            crate::runtime_view::parse_timestamp_str(s).map_or(Value::Null, |ms| json!(ms))
        }
        Some(Value::Number(n)) => Value::Number(n.clone()),
        _ => Value::Null,
    }
}

/// `parse(text, fallback)` of a JSON text column.
fn parse_text(row: Option<&Map<String, Value>>, key: &str, fallback: Value) -> Value {
    match row.and_then(|r| r.get(key)) {
        Some(Value::String(s)) => serde_json::from_str(s).unwrap_or(fallback),
        Some(Value::Null) | None => fallback,
        Some(v) => v.clone(),
    }
}

/// `mergeState(rt, acc)` (account-runtime-repo.mjs:63).
fn merge_state(rt: Option<&Map<String, Value>>, acc: Option<&Map<String, Value>>) -> Option<Value> {
    if rt.is_none() && acc.is_none() {
        return None;
    }
    let pick = |r: Option<&Map<String, Value>>, k: &str| -> Option<Value> {
        r.and_then(|m| m.get(k)).filter(|v| !v.is_null()).cloned()
    };
    let num = |r: Option<&Map<String, Value>>, k: &str| -> f64 {
        match r.and_then(|m| m.get(k)) {
            Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
            Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(0.0),
            _ => 0.0,
        }
    };
    let truthy_str = |r: Option<&Map<String, Value>>, k: &str| -> Option<Value> {
        match r.and_then(|m| m.get(k)) {
            Some(Value::String(s)) if !s.is_empty() => Some(json!(s)),
            _ => None,
        }
    };
    Some(json!({
        "account_id": pick(rt, "account_id").or_else(|| pick(acc, "id")).unwrap_or(Value::Null),
        "vm_id": pick(rt, "vm_id").or_else(|| pick(acc, "vm_id")).unwrap_or(Value::Null),
        "status": truthy_str(rt, "status").unwrap_or_else(|| json!("unknown")),
        "priority": num(acc, "priority"),
        "weight": num(acc, "load_factor").max(0.0),
        "cooldown_until": to_ms(acc, "temp_unschedulable_until"),
        "cooldown_reason": truthy_str(acc, "temp_unschedulable_reason").unwrap_or(Value::Null),
        "model_states": parse_text(rt, "model_states_json", json!({})),
        "last_used_at": to_ms(acc, "last_used_at"),
        "credential_generation": num(rt, "credential_generation"),
        "refresh_status": truthy_str(rt, "refresh_status").unwrap_or(Value::Null),
        "worker_heartbeat_at": match rt.and_then(|m| m.get("worker_heartbeat_at")) {
            None | Some(Value::Null) => Value::Null,
            Some(_) => json!(num(rt, "worker_heartbeat_at")),
        },
        "worker_status": parse_text(rt, "worker_status_json", Value::Null),
        "rate_limited_at": to_ms(acc, "rate_limited_at"),
        "rate_limit_reset_at": to_ms(acc, "rate_limit_reset_at"),
        "overload_until": to_ms(acc, "overload_until"),
        "session_window_start": to_ms(acc, "session_window_start"),
        "session_window_end": to_ms(acc, "session_window_end"),
        "session_window_status": truthy_str(acc, "session_window_status").unwrap_or(Value::Null),
        "updated_at": pick(rt, "updated_at").or_else(|| pick(acc, "updated_at")).unwrap_or(Value::Null),
    }))
}

const TOPOLOGY_DAILY_SESSIONS_USED_SQL: &str =
    "SELECT account_key, COUNT(DISTINCT session_id)::bigint AS used
     FROM (
         (SELECT account_key, session_id FROM vm_daily_session_creations
          WHERE platform = 'anthropic' AND day_key = $1 ORDER BY account_key, session_id)
         UNION ALL
         (SELECT account_key, session_id FROM vm_daily_session_creations
          WHERE platform = 'openai' AND day_key = $1 ORDER BY account_key, session_id)
         ORDER BY account_key, session_id
     ) AS sessions
     GROUP BY account_key";

/// Rows of image-only keys carry `delivered_images` whatever the terminal status; the other keys
/// log `image_usage.generated_images` when a successful request made a number other than one.
/// Grouped by the account that made the images: a slot can change accounts during the day.
const TOPOLOGY_CODEX_DAILY_IMAGES_USED_SQL: &str =
    "SELECT COALESCE(NULLIF(usage_account_id, ''), 'codex_vm:' || vm_id) AS account,
            SUM(CASE
                WHEN image_billing_snapshot IS NOT NULL
                THEN COALESCE((image_billing_snapshot->>'delivered_images')::bigint, 0)
                WHEN status >= 200 AND status < 300
                THEN COALESCE(substring(image_usage from '\"generated_images\":([0-9]+)')::bigint, 1)
                ELSE 0
            END)::bigint AS used
     FROM usage_logs
     WHERE via LIKE 'codex-images%'
       AND vm_id IS NOT NULL AND vm_id <> ''
       AND created_at >= $1
     GROUP BY 1";

const TOPOLOGY_CODEX_DAILY_IMAGES_USED_FALLBACK_SQL: &str =
    "SELECT COALESCE(NULLIF(usage_account_id, ''), 'codex_vm:' || vm_id) AS account,
            COUNT(*)::bigint AS used
     FROM usage_logs
     WHERE via LIKE 'codex-images%'
       AND status >= 200 AND status < 300
       AND vm_id IS NOT NULL AND vm_id <> ''
       AND created_at >= $1
     GROUP BY 1";

#[cfg(test)]
mod daily_sessions_sql_tests {
    use super::TOPOLOGY_DAILY_SESSIONS_USED_SQL;

    #[test]
    fn image_pool_malformed_json_is_never_an_unlimited_grant() {
        for value in ["{", "null", "{}", "[false]", "[\"\"]", "[1,\"*\"]"] {
            assert!(!super::valid_pool_model_rules(value));
        }
        assert!(super::valid_pool_model_rules("[]"));
        assert!(super::valid_pool_model_rules("[\"*\"]"));
    }

    #[tokio::test]
    async fn topology_daily_sessions_sql_covers_both_anthropic_and_openai() {
        let Some(pg) = crate::db::test_pg::IsolatedPgSchema::open("dailycounts", 2).await else {
            return;
        };
        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute(include_str!(
                "../../../../migrations/018_vm_daily_session_creations.sql"
            ))
            .await
            .unwrap();
        client
            .batch_execute(
                "INSERT INTO vm_daily_session_creations VALUES
            ('anthropic','a','2026-12-31','same','v1',1),
            ('openai','a','2026-12-31','same','v2',2),
            ('openai','a','2026-12-31','other','v2',3),
            ('anthropic','a','2026-12-31','third','v1',4),
            ('anthropic','b','2026-12-31','same','v3',5),
            ('openai','b','2026-12-30','old','v3',6),
            ('google','b','2026-12-31','extra','v3',7)",
            )
            .await
            .unwrap();
        let rows = client
            .query(TOPOLOGY_DAILY_SESSIONS_USED_SQL, &[&"2026-12-31"])
            .await
            .unwrap();
        let counts: std::collections::HashMap<String, i64> =
            rows.iter().map(|row| (row.get(0), row.get(1))).collect();
        drop(client);
        pg.cleanup().await;
        assert_eq!(counts, [("a".into(), 3), ("b".into(), 1)].into());
    }

    #[test]
    fn topology_codex_daily_images_sql_scopes_successful_codex_image_rows() {
        assert!(super::TOPOLOGY_CODEX_DAILY_IMAGES_USED_SQL.contains("via LIKE 'codex-images%'"));
        assert!(super::TOPOLOGY_CODEX_DAILY_IMAGES_USED_SQL.contains("status >= 200"));
        assert!(super::TOPOLOGY_CODEX_DAILY_IMAGES_USED_FALLBACK_SQL.contains("COUNT(*)"));
    }
}
