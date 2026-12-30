use super::AccumulatedBillingDelta;
use crate::error::StoreError;
use crate::models::{ApiKeyAuthRecord, KeyMode, WindowQuotaState};
use compact_str::CompactString;
use scheduler_proto::PoolId;
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};

pub(super) struct AppliedBillingBatch {
    pub(super) refreshed: Vec<ApiKeyAuthRecord>,
    pub(super) refresh_failed_ids: Vec<String>,
}

fn parse_string_list(raw: Option<&str>) -> Vec<CompactString> {
    let Some(text) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Vec::new();
    };
    if text.starts_with('[') {
        if let Ok(arr) = serde_json::from_str::<Vec<String>>(text) {
            return arr
                .into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .map(CompactString::from)
                .collect();
        }
    }
    text.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(CompactString::from)
        .collect()
}

fn positive_limit(v: f64) -> Option<f64> {
    if v.is_finite() && v > 0.0 {
        Some(v)
    } else {
        None
    }
}

// Inside the lateral SELECT, unqualified policy columns resolve against api_keys
// first. Only a missing column binds to the outer legacy row. A present NULL
// key_mode must still fail validation. Avoid converting the entire key to JSON.
//
// Read `api_keys`, `api_key_pool_bindings`, and `scheduler_pools.jev_profile` in
// one single SQL statement so every table shares one atomic MVCC snapshot even in
// autocommit / READ COMMITTED calls. Concurrent billing updates advancing `xmin`
// or concurrent admin key+binding transactions can never lose bindings or mix two
// policy generations.
macro_rules! load_api_key_sql {
    ($predicate:literal, $bindings_select:literal, $bindings_join:literal, $profiles_select:literal, $profiles_join:literal) => {
        concat!(
            r#"SELECT
    k.id,
    COALESCE(k.key_hash, ''),
    k.user_id,
    COALESCE(k.status, 'active'),
    COALESCE(k.allowed_vms, '[]'),
    k.vm_pool_id,
    COALESCE(k.allowed_models, '[]'),
    COALESCE(k.quota, 0.0)::double precision,
    COALESCE(k.quota_used, 0.0)::double precision,
    COALESCE(k.rate_limit_5h, 0.0)::double precision,
    COALESCE(k.usage_5h, 0.0)::double precision,
    k.window_5h_start,
    COALESCE(k.rate_limit_1d, 0.0)::double precision,
    COALESCE(k.usage_1d, 0.0)::double precision,
    k.window_1d_start,
    COALESCE(k.rate_limit_7d, 0.0)::double precision,
    COALESCE(k.usage_7d, 0.0)::double precision,
    k.window_7d_start,
    COALESCE(k.max_concurrency, 0)::integer,
    COALESCE(k.category, 'oauth'),
    COALESCE(k.group_type, 'all'),
    COALESCE(k.group_id, 1)::bigint,
    k.expires_at,
    COALESCE(k.quota_requests, 0)::bigint,
    COALESCE(k.quota_requests_used, 0)::bigint,
    COALESCE(k.rpm, 0)::integer,
    u.status AS owner_status,
    u.role AS owner_role,
    COALESCE(g.rate_multiplier, 1.0)::double precision AS group_rate_multiplier,
    k.owner_id,
    COALESCE(k.permission_tier, 'platform'),
    k.default_pool_id,
    COALESCE(k.pool_binding_mode, 'legacy_scope'),
    COALESCE(k.allowed_endpoints, '[]'),
    COALESCE(k.allowed_gemini_envs, '[]'),
    k.api_endpoint_id,
    COALESCE(u.concurrency, 0)::integer,
    k.name,
    k.key_prefix,
    k.key_suffix,
    k.created_at,
    k.last_used_at,
    COALESCE(k.policy_trust, 'trusted'), k.policy_mode,
    k.policy_billing, k.policy_access, k.policy_platforms,"#,
            $bindings_select,
            ",",
            $profiles_select,
            r#"
 FROM (VALUES ('trusted'::text, 'standard'::text, NULL::jsonb, NULL::text, NULL::jsonb))
      AS legacy(device_id_trust, key_mode, image_billing, access_mode, platforms)
 CROSS JOIN LATERAL (
    SELECT k.*, device_id_trust AS policy_trust, key_mode AS policy_mode,
           to_jsonb(image_billing) #>> '{}' AS policy_billing, access_mode AS policy_access,
           to_jsonb(platforms) #>> '{}' AS policy_platforms
    FROM api_keys k
    WHERE "#,
            $predicate,
            r#" AND k.deleted_at IS NULL
    LIMIT 1
 ) k
 LEFT JOIN users u ON u.id = k.user_id AND u.deleted_at IS NULL
 LEFT JOIN groups g ON g.id = COALESCE(k.group_id, 1) AND g.deleted_at IS NULL"#,
            $bindings_join,
            $profiles_join
        )
    };
}

macro_rules! load_api_key_sql_variants {
    ($by_hash_base:ident, $by_id_base:ident, $by_hash_bind:ident, $by_id_bind:ident, $by_hash_prof:ident, $by_id_prof:ident, $by_hash_full:ident, $by_id_full:ident) => {
        const $by_hash_base: &str = load_api_key_sql!(
            "k.key_hash IN ($1, 'scope:' || $1)",
            " NULL::text[], NULL::integer[], NULL::text[]",
            "",
            " NULL::text, NULL::text",
            ""
        );
        const $by_id_base: &str = load_api_key_sql!(
            "k.id = $1",
            " NULL::text[], NULL::integer[], NULL::text[]",
            "",
            " NULL::text, NULL::text",
            ""
        );
        const $by_hash_bind: &str = load_api_key_sql!(
            "k.key_hash IN ($1, 'scope:' || $1)",
            " b.binding_pool_ids, b.binding_is_defaults, NULL::text[]",
            r#"
 LEFT JOIN LATERAL (
    SELECT
        array_agg(b.pool_id ORDER BY
            CASE WHEN k.policy_mode = 'image_only' OR k.policy_access IS NOT NULL
                 THEN 0 ELSE COALESCE(b.is_default::integer, 0) END DESC,
            b.pool_id) AS binding_pool_ids,
        array_agg(b.is_default::integer ORDER BY
            CASE WHEN k.policy_mode = 'image_only' OR k.policy_access IS NOT NULL
                 THEN 0 ELSE COALESCE(b.is_default::integer, 0) END DESC,
            b.pool_id) AS binding_is_defaults
    FROM api_key_pool_bindings b
    WHERE b.api_key_id = k.id
 ) b ON TRUE"#,
            " NULL::text, NULL::text",
            ""
        );
        const $by_id_bind: &str = load_api_key_sql!(
            "k.id = $1",
            " b.binding_pool_ids, b.binding_is_defaults, NULL::text[]",
            r#"
 LEFT JOIN LATERAL (
    SELECT
        array_agg(b.pool_id ORDER BY
            CASE WHEN k.policy_mode = 'image_only' OR k.policy_access IS NOT NULL
                 THEN 0 ELSE COALESCE(b.is_default::integer, 0) END DESC,
            b.pool_id) AS binding_pool_ids,
        array_agg(b.is_default::integer ORDER BY
            CASE WHEN k.policy_mode = 'image_only' OR k.policy_access IS NOT NULL
                 THEN 0 ELSE COALESCE(b.is_default::integer, 0) END DESC,
            b.pool_id) AS binding_is_defaults
    FROM api_key_pool_bindings b
    WHERE b.api_key_id = k.id
 ) b ON TRUE"#,
            " NULL::text, NULL::text",
            ""
        );
        const $by_hash_prof: &str = load_api_key_sql!(
            "k.key_hash IN ($1, 'scope:' || $1)",
            " NULL::text[], NULL::integer[], NULL::text[]",
            "",
            " p_def.jev_profile, p_vm.jev_profile",
            r#"
 LEFT JOIN scheduler_pools p_def ON p_def.id = NULLIF(btrim(k.default_pool_id), '')
 LEFT JOIN scheduler_pools p_vm ON p_vm.id = NULLIF(btrim(k.vm_pool_id), '')"#
        );
        const $by_id_prof: &str = load_api_key_sql!(
            "k.id = $1",
            " NULL::text[], NULL::integer[], NULL::text[]",
            "",
            " p_def.jev_profile, p_vm.jev_profile",
            r#"
 LEFT JOIN scheduler_pools p_def ON p_def.id = NULLIF(btrim(k.default_pool_id), '')
 LEFT JOIN scheduler_pools p_vm ON p_vm.id = NULLIF(btrim(k.vm_pool_id), '')"#
        );
        const $by_hash_full: &str = load_api_key_sql!(
            "k.key_hash IN ($1, 'scope:' || $1)",
            " b.binding_pool_ids, b.binding_is_defaults, b.binding_jev_profiles",
            r#"
 LEFT JOIN LATERAL (
    SELECT
        array_agg(b.pool_id ORDER BY
            CASE WHEN k.policy_mode = 'image_only' OR k.policy_access IS NOT NULL
                 THEN 0 ELSE COALESCE(b.is_default::integer, 0) END DESC,
            b.pool_id) AS binding_pool_ids,
        array_agg(b.is_default::integer ORDER BY
            CASE WHEN k.policy_mode = 'image_only' OR k.policy_access IS NOT NULL
                 THEN 0 ELSE COALESCE(b.is_default::integer, 0) END DESC,
            b.pool_id) AS binding_is_defaults,
        array_agg(p.jev_profile ORDER BY
            CASE WHEN k.policy_mode = 'image_only' OR k.policy_access IS NOT NULL
                 THEN 0 ELSE COALESCE(b.is_default::integer, 0) END DESC,
            b.pool_id) AS binding_jev_profiles
    FROM api_key_pool_bindings b
    LEFT JOIN scheduler_pools p ON p.id = b.pool_id
    WHERE b.api_key_id = k.id
 ) b ON TRUE"#,
            " p_def.jev_profile, p_vm.jev_profile",
            r#"
 LEFT JOIN scheduler_pools p_def ON p_def.id = NULLIF(btrim(k.default_pool_id), '')
 LEFT JOIN scheduler_pools p_vm ON p_vm.id = NULLIF(btrim(k.vm_pool_id), '')"#
        );
        const $by_id_full: &str = load_api_key_sql!(
            "k.id = $1",
            " b.binding_pool_ids, b.binding_is_defaults, b.binding_jev_profiles",
            r#"
 LEFT JOIN LATERAL (
    SELECT
        array_agg(b.pool_id ORDER BY
            CASE WHEN k.policy_mode = 'image_only' OR k.policy_access IS NOT NULL
                 THEN 0 ELSE COALESCE(b.is_default::integer, 0) END DESC,
            b.pool_id) AS binding_pool_ids,
        array_agg(b.is_default::integer ORDER BY
            CASE WHEN k.policy_mode = 'image_only' OR k.policy_access IS NOT NULL
                 THEN 0 ELSE COALESCE(b.is_default::integer, 0) END DESC,
            b.pool_id) AS binding_is_defaults,
        array_agg(p.jev_profile ORDER BY
            CASE WHEN k.policy_mode = 'image_only' OR k.policy_access IS NOT NULL
                 THEN 0 ELSE COALESCE(b.is_default::integer, 0) END DESC,
            b.pool_id) AS binding_jev_profiles
    FROM api_key_pool_bindings b
    LEFT JOIN scheduler_pools p ON p.id = b.pool_id
    WHERE b.api_key_id = k.id
 ) b ON TRUE"#,
            " p_def.jev_profile, p_vm.jev_profile",
            r#"
 LEFT JOIN scheduler_pools p_def ON p_def.id = NULLIF(btrim(k.default_pool_id), '')
 LEFT JOIN scheduler_pools p_vm ON p_vm.id = NULLIF(btrim(k.vm_pool_id), '')"#
        );
    };
}

load_api_key_sql_variants!(
    LOAD_API_KEY_BASE_BY_HASH_SQL,
    LOAD_API_KEY_BASE_BY_ID_SQL,
    LOAD_API_KEY_BINDINGS_BY_HASH_SQL,
    LOAD_API_KEY_BINDINGS_BY_ID_SQL,
    LOAD_API_KEY_PROFILES_BY_HASH_SQL,
    LOAD_API_KEY_PROFILES_BY_ID_SQL,
    LOAD_API_KEY_FULL_BY_HASH_SQL,
    LOAD_API_KEY_FULL_BY_ID_SQL
);

// Catalog check never errors on missing optional relations, so it is safe even
// inside an open REPEATABLE READ or READ COMMITTED transaction.
const PROBE_KEY_READ_SCHEMA_SQL: &str = "SELECT \
    to_regclass('api_key_pool_bindings') IS NOT NULL, \
    EXISTS (SELECT FROM pg_attribute WHERE attrelid = to_regclass('scheduler_pools') \
            AND attname = 'jev_profile' AND NOT attisdropped)";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyReadSchema {
    Base,
    WithBindings,
    WithProfiles,
    Full,
}

impl KeyReadSchema {
    fn has_bindings(self) -> bool {
        matches!(self, Self::WithBindings | Self::Full)
    }

    fn has_jev_profile(self) -> bool {
        matches!(self, Self::WithProfiles | Self::Full)
    }

    fn sql(self, by_id: bool) -> &'static str {
        match (self, by_id) {
            (Self::Base, false) => LOAD_API_KEY_BASE_BY_HASH_SQL,
            (Self::Base, true) => LOAD_API_KEY_BASE_BY_ID_SQL,
            (Self::WithBindings, false) => LOAD_API_KEY_BINDINGS_BY_HASH_SQL,
            (Self::WithBindings, true) => LOAD_API_KEY_BINDINGS_BY_ID_SQL,
            (Self::WithProfiles, false) => LOAD_API_KEY_PROFILES_BY_HASH_SQL,
            (Self::WithProfiles, true) => LOAD_API_KEY_PROFILES_BY_ID_SQL,
            (Self::Full, false) => LOAD_API_KEY_FULL_BY_HASH_SQL,
            (Self::Full, true) => LOAD_API_KEY_FULL_BY_ID_SQL,
        }
    }
}

async fn resolve_key_read_schema(
    client: &impl deadpool_postgres::GenericClient,
    full_schema: Option<&AtomicBool>,
) -> Result<KeyReadSchema, StoreError> {
    if full_schema.is_some_and(|ready| ready.load(Ordering::Acquire)) {
        return Ok(KeyReadSchema::Full);
    }
    let stmt = client
        .prepare_cached(PROBE_KEY_READ_SCHEMA_SQL)
        .await
        .map_err(|e| StoreError::Database(e.to_string()))?;
    let row = client
        .query_one(&stmt, &[])
        .await
        .map_err(|e| StoreError::Database(e.to_string()))?;
    let has_bindings: bool = row.get(0);
    let has_jev_profile: bool = row.get(1);
    let schema = match (has_bindings, has_jev_profile) {
        (true, true) => {
            if let Some(ready) = full_schema {
                ready.store(true, Ordering::Release);
            }
            KeyReadSchema::Full
        }
        (true, false) => KeyReadSchema::WithBindings,
        (false, true) => KeyReadSchema::WithProfiles,
        (false, false) => KeyReadSchema::Base,
    };
    Ok(schema)
}

#[cfg_attr(not(test), allow(dead_code))]
pub(super) async fn load_api_key_pg(
    pool: &deadpool_postgres::Pool,
    lookup: &str,
    by_id: bool,
) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
    load_api_key_pg_with_schema(pool, lookup, by_id, None).await
}

pub(super) async fn load_api_key_pg_with_schema(
    pool: &deadpool_postgres::Pool,
    lookup: &str,
    by_id: bool,
    full_schema: Option<&AtomicBool>,
) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
    let client = pool
        .get()
        .await
        .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;
    let read = load_api_key_pg_with_client_schema(&client, lookup, by_id, full_schema);
    match tokio::time::timeout(crate::db::LOCKED_QUERY_TIMEOUT, read).await {
        Ok(record) => record,
        Err(_) => {
            crate::db::abandon(client);
            Err(StoreError::Database("api key read timed out".into()))
        }
    }
}

pub(super) async fn load_api_key_pg_with_client(
    client: &impl deadpool_postgres::GenericClient,
    lookup: &str,
    by_id: bool,
) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
    load_api_key_pg_with_client_schema(client, lookup, by_id, None).await
}

pub(super) async fn load_api_key_pg_with_client_schema(
    client: &impl deadpool_postgres::GenericClient,
    lookup: &str,
    by_id: bool,
    full_schema: Option<&AtomicBool>,
) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
    let schema = resolve_key_read_schema(client, full_schema).await?;
    let sql = schema.sql(by_id);
    let stmt = client
        .prepare_cached(sql)
        .await
        .map_err(|e| StoreError::Database(e.to_string()))?;

    let row = client
        .query_opt(&stmt, &[&lookup])
        .await
        .map_err(|e| StoreError::Database(e.to_string()))?;
    let Some(row) = row else {
        return Ok(None);
    };

    let invalid_policy = || StoreError::Database("Invalid API key capability policy".into());
    let key_mode = match row.get::<_, Option<String>>(43).as_deref() {
        Some("standard") => KeyMode::Standard,
        Some("image_only") => KeyMode::ImageOnly,
        _ => return Err(invalid_policy()),
    };
    let user_id: Option<String> = row.get(2);
    let owner_status: Option<String> = row.get(26);
    if user_id.is_some() && owner_status.as_deref() != Some("active") {
        if key_mode == KeyMode::ImageOnly {
            return Err(invalid_policy());
        }
        return Ok(None);
    }

    let id: String = row.get(0);
    let key_hash: String = row.get(1);
    let access_mode: Option<String> = row.get(45);
    let platforms = row
        .get::<_, Option<String>>(46)
        .map(|raw| serde_json::from_str::<Vec<String>>(&raw).map_err(|_| invalid_policy()))
        .transpose()?;
    let scoped = access_mode.is_some();
    let protected = key_hash.starts_with("scope:");
    let key_hash = match (key_hash.strip_prefix("scope:"), scoped, platforms.is_some()) {
        (Some(hash), true, true) if key_mode == KeyMode::Standard => hash.to_owned(),
        (None, true, true)
            if key_mode == KeyMode::Standard && access_mode.as_deref() == Some("all") =>
        {
            key_hash
        }
        (None, false, false) => key_hash,
        _ => return Err(invalid_policy()),
    };
    let status: String = row.get(3);
    let allowed_vms_raw: String = row.get(4);
    let vm_pool_id: Option<String> = row.get(5);
    let allowed_models_raw: String = row.get(6);
    let quota: f64 = row.get(7);
    let quota_used: f64 = row.get(8);
    let rate_limit_5h: f64 = row.get(9);
    let usage_5h: f64 = row.get(10);
    let window_5h_start: Option<String> = row.get(11);
    let rate_limit_1d: f64 = row.get(12);
    let usage_1d: f64 = row.get(13);
    let window_1d_start: Option<String> = row.get(14);
    let rate_limit_7d: f64 = row.get(15);
    let usage_7d: f64 = row.get(16);
    let window_7d_start: Option<String> = row.get(17);
    let max_concurrency_raw: i32 = row.get(18);
    let category: String = row.get(19);
    let group_type: String = row.get(20);
    let group_id: i64 = row.get(21);
    let expires_at: Option<String> = row.get(22);
    let quota_requests: i64 = row.get(23);
    let quota_requests_used: i64 = row.get(24);
    let rpm: i32 = row.get(25);
    let owner_role: Option<String> = row.get(27);
    let rate_multiplier: f64 = row.get(28);
    let key_owner_id: Option<String> = row
        .get::<_, Option<String>>(29)
        .filter(|s| !s.is_empty())
        .map(|s| crate::canonical_key_owner(&s).to_owned());
    // An explicit malformed tenant must never become a platform key through trimming.
    if key_owner_id
        .as_deref()
        .is_some_and(crate::is_reserved_key_owner)
    {
        return Err(invalid_policy());
    }
    let raw_permission_tier: String = row.get(30);
    let permission_tier = if key_owner_id.is_some() && raw_permission_tier == "platform" {
        "tenant".to_owned()
    } else {
        raw_permission_tier
    };
    let db_default_pool_id: Option<String> = row
        .get::<_, Option<String>>(31)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let pool_binding_mode: String = row.get(32);
    let allowed_endpoints_raw: String = row.get(33);
    let allowed_gemini_envs_raw: String = row.get(34);
    let api_endpoint_id: Option<String> = row
        .get::<_, Option<String>>(35)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let owner_conc_raw: i32 = row.get(36);
    let key_name: Option<CompactString> = row
        .get::<_, Option<String>>(37)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(CompactString::from);
    let key_prefix: Option<CompactString> = row
        .get::<_, Option<String>>(38)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(CompactString::from);
    let key_suffix: Option<CompactString> = row
        .get::<_, Option<String>>(39)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(CompactString::from);
    let created_at: Option<String> = row
        .get::<_, Option<String>>(40)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let last_used_at: Option<String> = row
        .get::<_, Option<String>>(41)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let device_id_trust: String = row
        .get::<_, Option<String>>(42)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| s == "untrusted")
        .unwrap_or_else(|| "trusted".to_owned());

    let image_billing = row
        .get::<_, Option<String>>(44)
        .map(|raw| serde_json::from_str(&raw).map_err(|_| invalid_policy()))
        .transpose()?;
    let allowed_models = match key_mode {
        KeyMode::Standard => parse_string_list(Some(&allowed_models_raw)),
        KeyMode::ImageOnly => {
            serde_json::from_str(&allowed_models_raw).map_err(|_| invalid_policy())?
        }
    };

    if !schema.has_bindings() && (key_mode == KeyMode::ImageOnly || scoped) {
        return Err(invalid_policy());
    }

    let mut allowed_pool_ids: Vec<PoolId> = Vec::new();
    let mut default_binding_pool_id: Option<String> = None;
    let mut profiles = BTreeMap::new();
    let binding_pool_ids: Option<Vec<Option<String>>> =
        row.try_get(47).map_err(|_| invalid_policy())?;
    let binding_is_defaults: Option<Vec<Option<i32>>> =
        row.try_get(48).map_err(|_| invalid_policy())?;
    let binding_jev_profiles: Option<Vec<Option<String>>> =
        row.try_get(49).map_err(|_| invalid_policy())?;
    let default_pool_jev_profile: Option<String> = row.get(50);
    let vm_pool_jev_profile: Option<String> = row.get(51);

    let strict_bindings = key_mode == KeyMode::ImageOnly || scoped;
    match (binding_pool_ids, binding_is_defaults) {
        (None, None) => {}
        (Some(pids), Some(is_defs)) if pids.len() == is_defs.len() => {
            if let Some(ref jev_profs) = binding_jev_profiles
                && jev_profs.len() != pids.len()
            {
                return Err(invalid_policy());
            }
            for (idx, (pid_opt, is_def_opt)) in pids.into_iter().zip(is_defs).enumerate() {
                let pid = match pid_opt {
                    Some(pid) => pid,
                    None => return Err(invalid_policy()),
                };
                let is_def = match is_def_opt {
                    Some(v) => v,
                    None if strict_bindings => return Err(invalid_policy()),
                    None => 0,
                };
                if let Some(prof) = binding_jev_profiles
                    .as_ref()
                    .and_then(|profs| profs.get(idx))
                    .cloned()
                {
                    profiles.insert(pid.clone(), prof);
                }
                if strict_bindings
                    && (pid.trim().is_empty()
                        || pid.starts_with("__virtual_")
                        || !matches!(is_def, 0 | 1)
                        || (is_def != 0 && default_binding_pool_id.is_some()))
                {
                    return Err(invalid_policy());
                }
                if !pid.is_empty() {
                    if is_def != 0 && default_binding_pool_id.is_none() {
                        default_binding_pool_id = Some(pid.clone());
                    }
                    allowed_pool_ids.push(CompactString::from(pid));
                }
            }
        }
        _ => return Err(invalid_policy()),
    }
    if scoped
        && !protected
        && (pool_binding_mode != "legacy_scope"
            || db_default_pool_id.is_some()
            || !allowed_pool_ids.is_empty())
    {
        return Err(invalid_policy());
    }
    if key_mode == KeyMode::ImageOnly
        && ((db_default_pool_id.is_none()
            && pool_binding_mode != crate::models::IMAGE_ALL_RESOURCES)
            || db_default_pool_id != default_binding_pool_id)
    {
        return Err(invalid_policy());
    }
    let effective_vm_pool_id = if scoped
        || key_mode == KeyMode::ImageOnly
        || group_type.trim().eq_ignore_ascii_case("gemini")
    {
        None
    } else {
        vm_pool_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    if schema.has_jev_profile() {
        if let Some(pid) = &db_default_pool_id
            && default_pool_jev_profile.is_some()
        {
            profiles
                .entry(pid.clone())
                .or_insert(default_pool_jev_profile);
        }
        if let Some(pid) = &effective_vm_pool_id
            && vm_pool_jev_profile.is_some()
        {
            profiles.entry(pid.clone()).or_insert(vm_pool_jev_profile);
        }
    }
    if allowed_pool_ids.is_empty() {
        if let Some(pid) = &effective_vm_pool_id {
            allowed_pool_ids.push(CompactString::from(pid.as_str()));
        }
    }
    let default_pool_id = db_default_pool_id
        .filter(|id| !scoped || allowed_pool_ids.iter().any(|p| p.as_str() == id))
        .or(default_binding_pool_id)
        .or(effective_vm_pool_id);

    let mut candidate_pool_ids: Vec<String> = Vec::new();
    if let Some(def_pid) = &default_pool_id {
        if !def_pid.is_empty() {
            candidate_pool_ids.push(def_pid.clone());
        }
    }
    for pid in &allowed_pool_ids {
        if !pid.is_empty() && !candidate_pool_ids.iter().any(|c| c == pid.as_str()) {
            candidate_pool_ids.push(pid.to_string());
        }
    }
    let mut pool_jev_profiles = serde_json::Map::new();
    for pid in &candidate_pool_ids {
        if let Some(prof) = profiles.get(pid) {
            let pid_trimmed = pid.trim();
            if let Some(norm) = prof
                .as_deref()
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| {
                    matches!(
                        s.as_str(),
                        "inherit_global" | "enforce" | "downgrade_only" | "bypass_trusted"
                    )
                })
            {
                if !pid_trimmed.is_empty() {
                    pool_jev_profiles
                        .insert(pid_trimmed.to_owned(), serde_json::Value::String(norm));
                }
            }
        }
    }
    let default_jev_profile: Option<String> = default_pool_id
        .as_deref()
        .and_then(|pid| pool_jev_profiles.get(pid))
        .and_then(|v| v.as_str())
        .map(str::to_owned);

    let tier_policy = serde_json::json!({
        "access_mode": access_mode,
        "platforms": platforms,
        "category": category,
        "group_type": group_type,
        "group_id": group_id,
        "expires_at": expires_at,
        "quota_requests": quota_requests,
        "quota_requests_used": quota_requests_used,
        "rpm": rpm,
        "owner_id": key_owner_id,
        "permission_tier": permission_tier,
        "pool_binding_mode": pool_binding_mode,
        "default_pool_id": default_pool_id,
        "jev_profile": default_jev_profile,
        "pool_jev_profiles": pool_jev_profiles,
        "api_endpoint_id": api_endpoint_id,
        "allowed_endpoints": parse_string_list(Some(&allowed_endpoints_raw)),
        "allowed_gemini_envs": parse_string_list(Some(&allowed_gemini_envs_raw)),
        "device_id_trust": device_id_trust,
    });

    let resolved_role = owner_role.unwrap_or_else(|| "user".to_string());
    let owner_max_concurrency = if user_id.is_some()
        && !resolved_role.eq_ignore_ascii_case("admin")
        && !resolved_role.eq_ignore_ascii_case("master")
        && !resolved_role.eq_ignore_ascii_case("super")
        && owner_conc_raw > 0
    {
        Some(owner_conc_raw as u32)
    } else {
        None
    };

    let record = ApiKeyAuthRecord {
        key_mode,
        image_billing,
        id: CompactString::from(id),
        key_hash: CompactString::from(key_hash),
        owner_id: user_id.map(CompactString::from),
        role: CompactString::from(resolved_role),
        status: CompactString::from(status),
        allowed_vms: parse_string_list(Some(&allowed_vms_raw)),
        allowed_pool_ids,
        allowed_models,
        tier_policy: Some(tier_policy),
        rate_multiplier,
        quota_limit: positive_limit(quota),
        quota_used,
        window_5h: WindowQuotaState {
            limit: positive_limit(rate_limit_5h),
            used: usage_5h,
            window_start: window_5h_start,
        },
        window_1d: WindowQuotaState {
            limit: positive_limit(rate_limit_1d),
            used: usage_1d,
            window_start: window_1d_start,
        },
        window_7d: WindowQuotaState {
            limit: positive_limit(rate_limit_7d),
            used: usage_7d,
            window_start: window_7d_start,
        },
        max_concurrency: if max_concurrency_raw > 0 {
            Some(max_concurrency_raw as u32)
        } else {
            None
        },
        expires_at,
        quota_requests: quota_requests.max(0),
        quota_requests_used: quota_requests_used.max(0),
        rpm: rpm.max(0) as u32,
        owner_max_concurrency,
        key_name,
        key_prefix,
        key_suffix,
        created_at,
        last_used_at,
    };
    if !record.valid_key_policy() {
        return Err(invalid_policy());
    }
    Ok(Some(record))
}

// 1:1 parity with `src/lib/admin/api-keys.mjs` `_applyUsageBatchToPg`, hardened with per-op
// idempotent ledger deduplication (`billing_applied_ops`) so duplicate Redis fallback/lease replay
// never double-charges PostgreSQL.
pub(super) const APPLY_BILLING_OPS_PG_SQL: &str = r#"
  WITH incoming AS (
    SELECT * FROM UNNEST(
      $2::text[],
      $3::text[],
      $4::bigint[],
      $5::bigint[],
      $6::bigint[],
      $7::bigint[],
      $8::bigint[],
      $9::bigint[],
      $10::double precision[],
      $11::text[]
    ) AS t(op_id, key_id, requests, quota_requests_used, tokens_in, tokens_out, cache_read_tokens, cache_creation_tokens, cost, last_used_at)
  ),
  claimed AS (
    INSERT INTO billing_applied_ops (op_id, api_key_id, applied_at)
    SELECT i.op_id, i.key_id, $1::text
    FROM incoming i
    JOIN api_keys k ON k.id = i.key_id AND k.deleted_at IS NULL
    ORDER BY i.op_id ASC
    ON CONFLICT (op_id) DO NOTHING
    RETURNING op_id
  ),
  agg AS (
    SELECT
      i.key_id AS id,
      bool_and(i.op_id LIKE 'img:%') AS image_only,
      SUM(i.requests)::bigint AS requests,
      SUM(i.quota_requests_used)::bigint AS quota_requests_used,
      SUM(i.tokens_in)::bigint AS tokens_in,
      SUM(i.tokens_out)::bigint AS tokens_out,
      SUM(i.cache_read_tokens)::bigint AS cache_read_tokens,
      SUM(i.cache_creation_tokens)::bigint AS cache_creation_tokens,
      SUM(i.cost)::double precision AS cost,
      MAX(NULLIF(i.last_used_at, '')) AS last_used_at
    FROM incoming i
    JOIN claimed c ON c.op_id = i.op_id
    GROUP BY i.key_id
    ORDER BY i.key_id ASC
  )
  UPDATE api_keys AS k
  SET
    requests = COALESCE(k.requests, 0) + v.requests,
    quota_requests_used = COALESCE(k.quota_requests_used, 0) + v.quota_requests_used,
    tokens_in = COALESCE(k.tokens_in, 0) + v.tokens_in,
    tokens_out = COALESCE(k.tokens_out, 0) + v.tokens_out,
    cache_read_tokens = COALESCE(k.cache_read_tokens, 0) + v.cache_read_tokens,
    cache_creation_tokens = COALESCE(k.cache_creation_tokens, 0) + v.cache_creation_tokens,
    quota_used = CASE WHEN v.image_only THEN round(COALESCE(k.quota_used, 0)::numeric + v.cost::numeric, 8)::float8
                      ELSE COALESCE(k.quota_used, 0) + v.cost END,
    usage_5h = CASE
      WHEN k.window_5h_start IS NULL OR k.window_5h_start = ''
        OR (EXTRACT(EPOCH FROM (($1::text)::timestamptz - NULLIF(k.window_5h_start, '')::timestamptz)) * 1000) >= 18000000
      THEN v.cost
      WHEN v.image_only THEN round(COALESCE(k.usage_5h, 0)::numeric + v.cost::numeric, 8)::float8
      ELSE COALESCE(k.usage_5h, 0) + v.cost
    END,
    window_5h_start = CASE
      WHEN k.window_5h_start IS NULL OR k.window_5h_start = ''
        OR (EXTRACT(EPOCH FROM (($1::text)::timestamptz - NULLIF(k.window_5h_start, '')::timestamptz)) * 1000) >= 18000000
      THEN $1::text
      ELSE k.window_5h_start
    END,
    usage_1d = CASE
      WHEN k.window_1d_start IS NULL OR k.window_1d_start = ''
        OR (EXTRACT(EPOCH FROM (($1::text)::timestamptz - NULLIF(k.window_1d_start, '')::timestamptz)) * 1000) >= 86400000
      THEN v.cost
      WHEN v.image_only THEN round(COALESCE(k.usage_1d, 0)::numeric + v.cost::numeric, 8)::float8
      ELSE COALESCE(k.usage_1d, 0) + v.cost
    END,
    window_1d_start = CASE
      WHEN k.window_1d_start IS NULL OR k.window_1d_start = ''
        OR (EXTRACT(EPOCH FROM (($1::text)::timestamptz - NULLIF(k.window_1d_start, '')::timestamptz)) * 1000) >= 86400000
      THEN $1::text
      ELSE k.window_1d_start
    END,
    usage_7d = CASE
      WHEN k.window_7d_start IS NULL OR k.window_7d_start = ''
        OR (EXTRACT(EPOCH FROM (($1::text)::timestamptz - NULLIF(k.window_7d_start, '')::timestamptz)) * 1000) >= 604800000
      THEN v.cost
      WHEN v.image_only THEN round(COALESCE(k.usage_7d, 0)::numeric + v.cost::numeric, 8)::float8
      ELSE COALESCE(k.usage_7d, 0) + v.cost
    END,
    window_7d_start = CASE
      WHEN k.window_7d_start IS NULL OR k.window_7d_start = ''
        OR (EXTRACT(EPOCH FROM (($1::text)::timestamptz - NULLIF(k.window_7d_start, '')::timestamptz)) * 1000) >= 604800000
      THEN $1::text
      ELSE k.window_7d_start
    END,
    status = CASE
      WHEN k.status = 'active' AND (
        (COALESCE(k.quota, 0) > 0 AND CASE WHEN v.image_only
            THEN round(COALESCE(k.quota_used, 0)::numeric + v.cost::numeric, 8) >= round(k.quota::numeric, 8)
            ELSE (COALESCE(k.quota_used, 0) + v.cost) >= k.quota END)
        OR (COALESCE(k.quota_requests, 0) > 0 AND (COALESCE(k.quota_requests_used, 0) + v.quota_requests_used) >= k.quota_requests)
      )
      THEN 'quota_exhausted'
      ELSE k.status
    END,
    last_used_at = CASE
      WHEN v.last_used_at IS NOT NULL AND v.last_used_at <> '' AND (k.last_used_at IS NULL OR v.last_used_at > k.last_used_at)
      THEN v.last_used_at
      ELSE COALESCE(k.last_used_at, $1::text)
    END,
    updated_at = $1::text
  FROM agg AS v
  WHERE k.id = v.id AND k.deleted_at IS NULL
  RETURNING k.id
"#;

pub(super) async fn ensure_billing_ops_table_pg(
    client: &deadpool_postgres::Client,
    ready: &AtomicBool,
) -> Result<(), StoreError> {
    if ready.load(Ordering::Acquire) {
        return Ok(());
    }
    client
        .batch_execute(
            "SET LOCAL statement_timeout='2500ms';
             DO $$
             BEGIN
               CREATE TABLE IF NOT EXISTS billing_applied_ops (
                 op_id TEXT PRIMARY KEY,
                 api_key_id TEXT NOT NULL,
                 applied_at TEXT NOT NULL
               );
             EXCEPTION
               -- Concurrent cold starts can collide on the table's implicit
               -- row type before PostgreSQL detects the duplicate relation.
               WHEN duplicate_table OR duplicate_object OR unique_violation THEN
                 IF to_regclass('billing_applied_ops') IS NULL THEN
                   RAISE;
                 END IF;
                 PERFORM op_id, api_key_id, applied_at FROM billing_applied_ops LIMIT 0;
             END $$;",
        )
        .await
        .map_err(|e| StoreError::Database(e.to_string()))?;
    ready.store(true, Ordering::Release);
    Ok(())
}

// Unproven while a commit is running or after it failed. Only a confirmed
// commit proves the client again, so an unproven one is never passed on.
pub(super) struct BillingCheckout {
    client: Option<deadpool_postgres::Client>,
    proven: bool,
    waited: std::time::Duration,
    writer: Option<std::sync::Arc<super::request_quota::Lane>>,
}

impl BillingCheckout {
    pub(super) async fn get(
        pool: &deadpool_postgres::Pool,
        writer: Option<std::sync::Arc<super::request_quota::Lane>>,
    ) -> Result<Self, StoreError> {
        let start = std::time::Instant::now();
        let (client, donated) = match &writer {
            Some(lane) => lane.checkout_settlement(pool).await?,
            None => (
                pool.get()
                    .await
                    .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?,
                false,
            ),
        };
        Ok(Self {
            client: Some(client),
            proven: true,
            waited: start.elapsed(),
            writer: writer.filter(|_| !donated),
        })
    }

    // The journal and the accounting transaction share one client in turn.
    fn begin(&mut self) -> Result<&mut deadpool_postgres::Client, CommitError> {
        self.proven = false;
        self.client.as_mut().ok_or_else(|| {
            CommitError::Retry(StoreError::Database("billing checkout already used".into()))
        })
    }

    /// After a cancelled commit PG may still be busy with it. Close the
    /// connection instead of handing it to the next borrower.
    pub(super) fn discard(self) {
        if let Some(client) = self.client {
            crate::db::abandon(client);
        }
    }

    /// Read the committed keys on the client which committed them, then hand
    /// it on. A second pool queue here would delay overlay retirement and send
    /// more authentications through PG while the pool is already busy.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) async fn refresh(
        self,
        pool: &deadpool_postgres::Pool,
        key_ids: &[String],
    ) -> AppliedBillingBatch {
        self.refresh_with_schema(pool, key_ids, None).await
    }

    pub(super) async fn refresh_with_schema(
        mut self,
        pool: &deadpool_postgres::Pool,
        key_ids: &[String],
        full_schema: Option<&AtomicBool>,
    ) -> AppliedBillingBatch {
        let usable = self.client.take().filter(|c| self.proven && !c.is_closed());
        let Some(client) = usable else {
            return refresh_api_keys_pg_with_schema(pool, key_ids, full_schema).await;
        };
        let (applied, client) = refresh_with_client(client, key_ids, full_schema).await;
        let Some(client) = client else {
            return applied;
        };
        if client.is_closed() && !applied.refresh_failed_ids.is_empty() {
            // The bill is durable. Only this read is repeated elsewhere.
            drop(client);
            return refresh_api_keys_pg_with_schema(pool, key_ids, full_schema).await;
        }
        self.client = Some(client);
        self.release();
        applied
    }

    /// Offer the client to a same-key waiter, or return it to the pool.
    pub(super) fn release(mut self) {
        if !self.proven {
            return;
        }
        if let (Some(client), Some(writer)) = (self.client.take(), self.writer.take()) {
            writer.offer_committed(client);
        }
    }
}

/// Why nothing of a batch was charged.
#[derive(Debug)]
pub(super) enum CommitError {
    /// PG named a data or constraint problem and rolled back. One operation
    /// may be the cause for all of them, so the batch can be halved.
    Refused(StoreError),
    /// A lock or statement timeout, rolled back. Somebody else holds a key, so
    /// halving helps only between keys.
    Busy(StoreError),
    /// These operations, or their stored evidence, can never be charged as they
    /// are. The rest of the batch is fine without them.
    Invalid(Vec<String>),
    /// Any other error PG named, with its SQLSTATE, and rolled back. It may pass
    /// by itself. If it stays the same, treat it as `Refused`.
    Reported(String, StoreError),
    /// No connection, a deadlock, an unknown COMMIT, or a server which is
    /// closing or out of resources. No operation is at fault: repeat the same ids.
    Retry(StoreError),
}

impl From<tokio_postgres::Error> for CommitError {
    fn from(err: tokio_postgres::Error) -> Self {
        let state = err.code().map(|code| code.code().to_owned());
        let err = StoreError::Database(err.to_string());
        let Some(code) = state else {
            return Self::Retry(err);
        };
        match (code.as_str(), code.get(..2).unwrap_or_default()) {
            ("55P03" | "57014", _) => Self::Busy(err),
            (_, "22" | "23") => Self::Refused(err),
            // The server, its schema or the session is at fault, never one operation.
            // 25 has the read-only server after a failover and transaction timeouts.
            (_, "08" | "0A" | "25" | "26" | "40" | "42" | "53" | "57" | "58") => Self::Retry(err),
            _ => Self::Reported(code, err),
        }
    }
}

impl From<CommitError> for StoreError {
    fn from(err: CommitError) -> Self {
        match err {
            CommitError::Refused(err)
            | CommitError::Busy(err)
            | CommitError::Reported(_, err)
            | CommitError::Retry(err) => err,
            CommitError::Invalid(ops) => {
                Self::Database(format!("invalid billing operations: {ops:?}"))
            }
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct Committed {
    pub(super) keys: Vec<String>,
    /// Reserved operations with neither a usable hold nor a ledger entry.
    pub(super) unresolved: Vec<String>,
}

/// Checked before an operation may share a batch, and again on stored evidence.
pub(super) fn valid_operation(op: &str, delta: &AccumulatedBillingDelta) -> bool {
    !delta.key_id.is_empty()
        && !delta.key_id.contains('\0')
        && !op.contains('\0')
        && delta.cost_usd.is_finite()
        && (!op.starts_with("req:") || (delta.requests == 1 && delta.quota_requests_used == 1))
}

/// Commit terminal evidence on its own and return every operation whose hold
/// carries evidence. A failed accounting transaction must not erase its own
/// replay source, and concurrent replays cannot replace it.
pub(super) async fn journal_billing_ops_pg(
    ops: &[(String, AccumulatedBillingDelta)],
    checkout: &mut BillingCheckout,
) -> Result<HashSet<String>, CommitError> {
    let invalid: Vec<String> = ops
        .iter()
        .filter(|(op, delta)| !delta.is_empty() && !valid_operation(op, delta))
        .map(|(op, _)| op.clone())
        .collect();
    if !invalid.is_empty() {
        return Err(CommitError::Invalid(invalid));
    }
    let mut reserved: BTreeMap<&str, &AccumulatedBillingDelta> = BTreeMap::new();
    for (op, delta) in ops {
        if op.starts_with("req:") && !delta.is_empty() {
            reserved.entry(op).or_insert(delta);
        }
    }
    if reserved.is_empty() {
        return Ok(HashSet::new());
    }
    let mut op_ids = Vec::with_capacity(reserved.len());
    let mut key_ids = Vec::with_capacity(reserved.len());
    let mut payloads = Vec::with_capacity(reserved.len());
    for (&op, delta) in &reserved {
        op_ids.push(op);
        key_ids.push(delta.key_id.as_str());
        payloads.push(
            serde_json::to_string(delta).map_err(|e| CommitError::Retry(StoreError::Serde(e)))?,
        );
    }
    let journal = checkout.begin()?.transaction().await?;
    let setup = journal.batch_execute(
        "SET LOCAL synchronous_commit=on; SET LOCAL lock_timeout='1s';
         SET LOCAL statement_timeout='3s'",
    );
    let write = async {
        // Holds are always locked in op_id order, here and in the accounting.
        let stmt = journal
            .prepare_cached(
                "WITH due AS MATERIALIZED (
                    SELECT h.op_id,o.payload FROM request_quota_holds h
                    JOIN unnest($1::text[],$2::text[],$3::text[]) AS o(op_id,key_id,payload)
                      ON h.op_id=o.op_id AND h.api_key_id=o.key_id
                    WHERE h.prepare_until IS NULL AND h.terminal_delta IS NULL
                    ORDER BY h.op_id FOR UPDATE OF h
                 ) UPDATE request_quota_holds h SET terminal_delta=due.payload,
                     recover_after=clock_timestamp()+interval '5 seconds'
                   FROM due WHERE h.op_id=due.op_id
                   RETURNING h.op_id, h.api_key_id, h.terminal_delta IS NOT NULL",
            )
            .await?;
        let params: &[&(dyn tokio_postgres::types::ToSql + Sync)] = &[&op_ids, &key_ids, &payloads];
        // Only a complete set of newly journaled pairs proves the whole batch.
        // Await the write first: a lock timeout must never queue another command.
        let updated = journal.query(&stmt, params).await?;
        if updated.len() == reserved.len()
            && updated.iter().all(|row| {
                row.get::<_, bool>(2)
                    && reserved
                        .get(row.get::<_, &str>(0))
                        .is_some_and(|d| d.key_id == row.get::<_, &str>(1))
            })
        {
            return Ok(updated);
        }
        // Evidence from an earlier attempt with an unknown COMMIT counts too.
        let recorded = journal
            .prepare_cached(
                "SELECT h.op_id FROM request_quota_holds h
                 JOIN unnest($1::text[],$2::text[]) AS o(op_id,key_id)
                   ON h.op_id=o.op_id AND h.api_key_id=o.key_id
                 WHERE h.terminal_delta IS NOT NULL",
            )
            .await?;
        let held: &[&(dyn tokio_postgres::types::ToSql + Sync)] = &[&op_ids, &key_ids];
        journal.query(&recorded, held).await
    };
    let (_, rows) = tokio::try_join!(biased; setup, write)?;
    journal.commit().await?;
    checkout.proven = true;
    Ok(rows.into_iter().map(|row| row.get(0)).collect())
}

/// Consume the journaled holds, write the ledger and debit the keys in one
/// transaction. [`journal_billing_ops_pg`] must have committed before.
pub(super) async fn commit_billing_ops_pg(
    pool: &deadpool_postgres::Pool,
    ops: &[(String, AccumulatedBillingDelta)],
    now_iso_str: &str,
    strong_commit: bool,
    table_ready: &AtomicBool,
    checkout: Option<&mut BillingCheckout>,
) -> Result<Committed, CommitError> {
    // Deduplicate by op_id in sorted order so each op_id appears at most once in `incoming`
    // and `billing_applied_ops` row locks are acquired deterministically.
    let mut deduped: BTreeMap<String, AccumulatedBillingDelta> = BTreeMap::new();
    for (op_id, entry) in ops {
        if entry.is_empty() {
            continue;
        }
        deduped
            .entry(op_id.clone())
            .or_insert_with(|| entry.clone());
    }
    if deduped.is_empty() {
        return Ok(Committed::default());
    }

    // A release racing settlement must have one winner. Consume only the exact
    // (op, key) pairs still held, in the same transaction as the op ledger,
    // usage counters and money. A replay after release cannot debit the key.
    let (reserved_ops, reserved_keys): (Vec<String>, Vec<String>) = deduped
        .iter()
        .filter(|(op, _)| op.starts_with("req:"))
        .map(|(op, delta)| (op.clone(), delta.key_id.clone()))
        .unzip();
    let mut own = None;
    let checkout = match checkout {
        Some(checkout) => checkout,
        None => own.insert(
            BillingCheckout::get(pool, None)
                .await
                .map_err(CommitError::Retry)?,
        ),
    };
    let waited = checkout.waited;
    let client = checkout.begin()?;
    ensure_billing_ops_table_pg(client, table_ready)
        .await
        .map_err(CommitError::Retry)?;

    tracing::debug!(target:"gateway_dispatch::settlement_pool", wait_us=waited.as_micros() as u64, size=deduped.len());
    let tx = client.transaction().await?;
    // One locked key must not hold up a whole batch for long.
    let setup = tx.batch_execute(if strong_commit || !reserved_ops.is_empty() {
        "SET LOCAL synchronous_commit=on; SET LOCAL lock_timeout='1s';
         SET LOCAL statement_timeout='3s'"
    } else {
        "SET LOCAL lock_timeout='1s'; SET LOCAL statement_timeout='3s'"
    });
    // Prepare the accounting statements before locking any terminal rows.
    // Keep the journal's separate synchronous commit as the replay boundary.
    let prepare = tx.prepare_cached(APPLY_BILLING_OPS_PG_SQL);
    // The accounting UPDATE itself guarantees no lock order.
    let lock = tx.prepare_cached(
        "SELECT 1 FROM api_keys WHERE id=ANY($1::text[]) ORDER BY id FOR NO KEY UPDATE",
    );
    let consume = async {
        if reserved_ops.is_empty() {
            return Ok(Vec::new());
        }
        let stmt = tx
            .prepare_cached(
                "WITH due AS MATERIALIZED (
                    SELECT h.op_id FROM request_quota_holds h
                    JOIN unnest($1::text[],$2::text[]) AS o(op_id,key_id)
                      ON h.op_id=o.op_id AND h.api_key_id=o.key_id
                    WHERE h.terminal_delta IS NOT NULL
                      AND EXISTS (SELECT 1 FROM api_keys k WHERE k.id=h.api_key_id AND k.deleted_at IS NULL)
                    ORDER BY h.op_id FOR UPDATE OF h
                 ) DELETE FROM request_quota_holds h USING due WHERE h.op_id=due.op_id
                   RETURNING h.op_id,h.terminal_delta",
            )
            .await?;
        tx.query(&stmt, &[&reserved_ops, &reserved_keys]).await
    };
    let (_, apply, lock, consumed) = tokio::try_join!(biased; setup, prepare, lock, consume)?;
    let mut unresolved = Vec::new();
    let mut accepted = HashSet::new();
    let mut invalid = Vec::new();
    for row in consumed {
        let op: String = row.get(0);
        let durable = serde_json::from_str::<AccumulatedBillingDelta>(row.get(1))
            .ok()
            .filter(|d| valid_operation(&op, d) && d.key_id == deduped[&op].key_id);
        match durable {
            Some(durable) => {
                accepted.insert(op.clone());
                deduped.insert(op, durable);
            }
            None => invalid.push(op),
        }
    }
    if !invalid.is_empty() {
        // Rolls back. The bad evidence stays with its hold for inspection.
        return Err(CommitError::Invalid(invalid));
    }
    if accepted.len() < reserved_ops.len() {
        // Another settlement deletes the hold and writes the ledger in one
        // commit. The DELETE above waited for it, so this later snapshot
        // tells a duplicate from an operation which was never charged.
        let stmt = tx
            .prepare_cached(
                "SELECT a.op_id FROM billing_applied_ops a
                 JOIN unnest($1::text[],$2::text[]) AS o(op_id,key_id)
                   ON a.op_id=o.op_id AND a.api_key_id=o.key_id",
            )
            .await?;
        let charged: HashSet<String> = tx
            .query(&stmt, &[&reserved_ops, &reserved_keys])
            .await?
            .into_iter()
            .map(|row| row.get(0))
            .collect();
        unresolved = reserved_ops
            .iter()
            .filter(|op| !accepted.contains(*op) && !charged.contains(*op))
            .cloned()
            .collect();
    }
    deduped.retain(|op, _| !op.starts_with("req:") || accepted.contains(op));

    let n = deduped.len();
    let mut op_ids = Vec::with_capacity(n);
    let mut ids = Vec::with_capacity(n);
    let mut requests = Vec::with_capacity(n);
    let mut quota_requests_used = Vec::with_capacity(n);
    let mut tokens_in = Vec::with_capacity(n);
    let mut tokens_out = Vec::with_capacity(n);
    let mut cache_read_tokens = Vec::with_capacity(n);
    let mut cache_creation_tokens = Vec::with_capacity(n);
    let mut costs = Vec::with_capacity(n);
    let mut last_used_ats = Vec::with_capacity(n);

    for (op_id, entry) in deduped {
        op_ids.push(op_id);
        ids.push(entry.key_id);
        requests.push(entry.requests);
        quota_requests_used.push(entry.quota_requests_used);
        tokens_in.push(entry.tokens_in);
        tokens_out.push(entry.tokens_out);
        cache_read_tokens.push(entry.cache_read_tokens);
        cache_creation_tokens.push(entry.cache_creation_tokens);
        costs.push(entry.cost_usd);
        last_used_ats.push(
            entry
                .last_used_at
                .unwrap_or_else(|| now_iso_str.to_string()),
        );
    }
    let params: &[&(dyn tokio_postgres::types::ToSql + Sync)] = &[
        &now_iso_str,
        &op_ids,
        &ids,
        &requests,
        &quota_requests_used,
        &tokens_in,
        &tokens_out,
        &cache_read_tokens,
        &cache_creation_tokens,
        &costs,
        &last_used_ats,
    ];

    // Only send the accounting statement once every key lock succeeded.
    let started = std::time::Instant::now();
    let keys: &[&(dyn tokio_postgres::types::ToSql + Sync)] = &[&ids];
    tx.query(&lock, keys).await?;
    let rows = tx.query(&apply, params).await?;
    let updated = std::time::Instant::now();
    let debited: Vec<String> = rows.into_iter().map(|r| r.get(0)).collect();
    let unpaid: Vec<String> = {
        let known: HashSet<&str> = debited.iter().map(String::as_str).collect();
        op_ids
            .iter()
            .zip(&ids)
            .filter(|(op, key)| accepted.contains(*op) && !known.contains(key.as_str()))
            .map(|(op, _)| op.clone())
            .collect()
    };
    if !unpaid.is_empty() {
        // Rolls back. A consumed hold without a debit would lose the charge.
        tracing::error!(?unpaid, "consumed holds did not debit their keys");
        return Err(CommitError::Invalid(unpaid));
    }
    tx.commit().await?;
    tracing::debug!(target:"gateway_dispatch::settlement_pg", update_us=(updated-started).as_micros() as u64,commit_us=updated.elapsed().as_micros() as u64);

    // Only a confirmed accounting commit may service the key refresh and a
    // same-key waiter. An ambiguous commit or the journal alone never does.
    checkout.proven = true;
    Ok(Committed {
        keys: debited,
        unresolved,
    })
}

#[cfg_attr(not(test), allow(dead_code))]
pub(super) async fn refresh_api_keys_pg(
    pool: &deadpool_postgres::Pool,
    key_ids: &[String],
) -> AppliedBillingBatch {
    refresh_api_keys_pg_with_schema(pool, key_ids, None).await
}

pub(super) async fn refresh_api_keys_pg_with_schema(
    pool: &deadpool_postgres::Pool,
    key_ids: &[String],
    full_schema: Option<&AtomicBool>,
) -> AppliedBillingBatch {
    match pool.get().await {
        Ok(client) => refresh_with_client(client, key_ids, full_schema).await.0,
        Err(err) => {
            tracing::warn!(
                error = %err,
                "post-commit api_key pool checkout failed; billing batch already committed"
            );
            AppliedBillingBatch {
                refreshed: Vec::new(),
                refresh_failed_ids: key_ids.to_vec(),
            }
        }
    }
}

/// Begins or ends the transaction which carries the limit for PG. COMMIT also
/// ends a transaction which has failed.
async fn run(client: &deadpool_postgres::Client, sql: &str) -> Result<(), StoreError> {
    client
        .batch_execute(sql)
        .await
        .map_err(|e| StoreError::Database(e.to_string()))
}

/// One limit for all keys. After it, or after a panic, the client is closed and
/// not returned: the pool would hand on its open transaction.
/// Keys which were read in time still count: a key without a known hash makes
/// the caller drop the cached records of every key.
async fn refresh_with_client(
    client: deadpool_postgres::Client,
    key_ids: &[String],
    full_schema: Option<&AtomicBool>,
) -> (AppliedBillingBatch, Option<deadpool_postgres::Client>) {
    let deadline = tokio::time::Instant::now() + crate::db::LOCKED_QUERY_TIMEOUT;
    let begin = format!("BEGIN; {}", crate::db::LIMIT_STATEMENT_SQL);
    let mut begun = false;
    let mut client = Some(crate::db::InUse::new(client));
    let mut refreshed = Vec::with_capacity(key_ids.len());
    let mut refresh_failed_ids = Vec::new();
    let mut seen = std::collections::HashSet::with_capacity(key_ids.len());
    for id in key_ids {
        if !seen.insert(id.as_str()) {
            continue;
        }
        let Some(open) = client.as_deref() else {
            refresh_failed_ids.push(id.clone());
            continue;
        };
        let read = async {
            let limit = async {
                if begun {
                    return Ok(());
                }
                run(open, &begin).await
            };
            // Sent together, so the limit costs no round trip of its own.
            let load = load_api_key_pg_with_client_schema(open, id, true, full_schema);
            let read = tokio::try_join!(biased; limit, load);
            if read.is_err() {
                // PG refuses everything else in a failed transaction.
                run(open, "COMMIT").await?;
            }
            read.map(|((), record)| record)
        };
        let read = tokio::time::timeout_at(deadline, read).await;
        begun = matches!(read, Ok(Ok(_)));
        match read {
            Ok(Ok(Some(rec))) => refreshed.push(rec),
            Ok(Ok(None)) => {}
            Ok(Err(err)) => {
                tracing::warn!(
                    key_id = %id,
                    error = %err,
                    "post-commit api_key refresh failed; billing batch already committed"
                );
                refresh_failed_ids.push(id.clone());
            }
            Err(_) => {
                tracing::warn!(
                    keys = key_ids.len(),
                    refreshed = refreshed.len(),
                    "post-commit api_key refresh timed out; billing batch already committed"
                );
                drop(client.take());
                refresh_failed_ids.push(id.clone());
            }
        }
    }
    if begun && let Some(open) = client.as_deref() {
        let ended = tokio::time::timeout_at(deadline, run(open, "COMMIT")).await;
        if !matches!(ended, Ok(Ok(()))) {
            // Every key is read. Only the connection is in doubt.
            drop(client.take());
        }
    }
    let applied = AppliedBillingBatch {
        refreshed,
        refresh_failed_ids,
    };
    (applied, client.map(crate::db::InUse::release))
}
