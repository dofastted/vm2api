use crate::Store;
use crate::error::{Result, StoreError};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio_postgres::Row;
use tokio_postgres::types::ToSql;

pub enum KeyScopePhase {
    Locked,
    Final,
}

pub type KeyScopeGuard =
    std::sync::Arc<dyn Fn(KeyScopePhase, &ApiKeyRecord, &[String]) -> bool + Send + Sync>;

impl Store {
    pub fn with_key_edit_snapshot(&self, key: ApiKeyRecord, bindings: Vec<String>) -> Self {
        let approval = self.key_scope_guard.clone();
        self.with_key_scope_guard(std::sync::Arc::new(move |phase, row, ids| {
            if matches!(phase, KeyScopePhase::Locked)
                && (row.id != key.id
                    || ids != bindings
                    || row.default_pool_id != key.default_pool_id
                    || row.pool_binding_mode != key.pool_binding_mode
                    || !same_metadata(&key, row))
            {
                return false;
            }
            approval.as_ref().is_none_or(|check| check(phase, row, ids))
        }))
    }
}

fn same_metadata(expected: &ApiKeyRecord, locked: &ApiKeyRecord) -> bool {
    let (Ok(expected), Ok(locked)) = (serde_json::to_value(expected), serde_json::to_value(locked))
    else {
        return false;
    };
    METADATA_UPDATE_COLUMNS
        .iter()
        // Settlement advances `updated_at` without changing key config.
        .filter(|&&key| key != "updated_at")
        .all(|&key| expected[key] == locked[key])
}

/// Put only what an edit changed onto the row as it is under the lock, so that a concurrent edit
/// of other settings survives. `None` when both changed the same setting to different values.
fn merge_edit(
    read: &ApiKeyRecord,
    edit: &ApiKeyRecord,
    locked: &ApiKeyRecord,
    columns: &[&str],
    rebind: bool,
) -> Option<ApiKeyRecord> {
    let row = |r: &ApiKeyRecord| serde_json::to_value(r).ok();
    let (read, edit, mut merged) = (row(read)?, row(edit)?, row(locked)?);
    // Settlement and quota resets move a key between these two by themselves. Nobody edited its
    // status, so this must not get in the way of disabling it.
    let usable = |r: &Value| matches!(r["status"].as_str(), Some("active" | "quota_exhausted"));
    if edit["status"] != read["status"] && usable(&read) && usable(&merged) {
        merged["status"] = read["status"].clone();
    }
    let single = columns.iter().filter(|c| !SCOPE_COLUMNS.contains(c));
    for unit in std::iter::once(SCOPE_COLUMNS).chain(single.map(std::slice::from_ref)) {
        let same = |a: &Value, b: &Value| unit.iter().all(|&c| a[c] == b[c]);
        // The counters are only listed by a quota reset, which wins over a concurrent settlement.
        let always = unit == ["updated_at"] || RESET_QUOTA_EXTRA_COLUMNS.contains(&unit[0]);
        if !always {
            if same(&edit, &read) && !(rebind && unit == SCOPE_COLUMNS) {
                continue;
            }
            if !same(&merged, &read) && !same(&merged, &edit) {
                return None;
            }
        }
        for &column in unit {
            merged[column] = edit[column].clone();
        }
    }
    serde_json::from_value(merged).ok()
}

/// Callers must lock the parent key row before reading bindings.
async fn check_scope(
    tx: &tokio_postgres::Transaction<'_>,
    guard: &KeyScopeGuard,
    phase: KeyScopePhase,
    key: &ApiKeyRecord,
) -> Result<()> {
    let ids: Vec<String> = tx.query_one(
        "SELECT ARRAY(SELECT pool_id FROM api_key_pool_bindings WHERE api_key_id=$1 ORDER BY pool_id)",
        &[&key.id],
    ).await?.get(0);
    if !guard(phase, key, &ids) {
        return Err(StoreError::rejected(
            "key_config_conflict",
            "密钥范围已变化，请刷新后重试",
        ));
    }
    Ok(())
}

macro_rules! api_key_record {
    ($($field:ident : $ty:ty),* $(,)?) => {
        #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
        pub struct ApiKeyRecord {
            #[serde(default = "standard_mode")]
            pub key_mode: String,
            pub image_billing: Option<serde_json::Value>,
            $(pub $field: $ty,)*
        }

        impl Default for ApiKeyRecord {
            fn default() -> Self {
                Self { key_mode: standard_mode(), image_billing: None, $($field: Default::default(),)* }
            }
        }

        impl ApiKeyRecord {
            pub const COLUMNS: &'static [&'static str] = &[$(stringify!($field)),*, "key_mode", "image_billing"];

            pub fn from_row(r: &Row) -> Result<Self> {
                Ok(Self {
                    key_mode: r.try_get("key_mode")?,
                    image_billing: r.try_get("image_billing")?,
                    $($field: r.try_get(stringify!($field))?,)*
                })
            }
        }
    };
}

fn standard_mode() -> String {
    "standard".into()
}

api_key_record! {
    id: String,
    name: Option<String>,
    key: String,
    status: Option<String>,
    max_concurrency: Option<i32>,
    quota_requests: Option<i64>,
    quota_requests_used: Option<i64>,
    rpm: Option<i32>,
    expires_at: Option<String>,
    created_at: Option<String>,
    updated_at: Option<String>,
    last_used_at: Option<String>,
    requests: Option<i64>,
    tokens_in: Option<i64>,
    tokens_out: Option<i64>,
    cache_read_tokens: Option<i64>,
    cache_creation_tokens: Option<i64>,
    key_hash: Option<String>,
    key_prefix: Option<String>,
    key_suffix: Option<String>,
    category: Option<String>,
    api_endpoint_id: Option<String>,
    group_type: Option<String>,
    allowed_vms: Option<String>,
    vm_pool_id: Option<String>,
    allowed_models: Option<String>,
    permission_tier: Option<String>,
    owner_id: Option<String>,
    allowed_endpoints: Option<String>,
    allowed_gemini_envs: Option<String>,
    key_secret: Option<String>,
    user_id: Option<String>,
    group_id: Option<i64>,
    quota: Option<f64>,
    quota_used: Option<f64>,
    rate_limit_5h: Option<f64>,
    rate_limit_1d: Option<f64>,
    rate_limit_7d: Option<f64>,
    usage_5h: Option<f64>,
    usage_1d: Option<f64>,
    usage_7d: Option<f64>,
    window_5h_start: Option<String>,
    window_1d_start: Option<String>,
    window_7d_start: Option<String>,
    ip_whitelist: Option<String>,
    ip_blacklist: Option<String>,
    deleted_at: Option<String>,
    default_pool_id: Option<String>,
    pool_binding_mode: Option<String>,
    device_id_trust: Option<String>,
    access_mode: Option<String>,
    platforms: Option<serde_json::Value>,
}

pub enum ImageWrite {
    Create,
    Rebind,
    Panel {
        expected: Option<String>,
        multiplier: f64,
    },
}

fn image_conflict() -> StoreError {
    StoreError::rejected(
        "image_config_conflict",
        "密钥或分组配置已更新，请刷新后重试",
    )
}

impl ApiKeyRecord {
    // Exclude `updated_at` and counters from If-Match (mutated by settlement).
    pub fn image_config_version(&self, pools: &[String]) -> String {
        let mut ids = pools.to_vec();
        ids.sort();
        let config = serde_json::json!([
            self.id,
            self.key_mode,
            self.name,
            self.status,
            self.permission_tier,
            self.owner_id,
            self.group_id,
            self.category,
            self.group_type,
            self.pool_binding_mode,
            self.default_pool_id,
            ids,
            self.allowed_models,
            self.image_billing,
            self.max_concurrency,
            self.rpm,
            self.expires_at,
            self.quota_requests,
            self.quota,
            self.rate_limit_5h,
            self.rate_limit_1d,
            self.rate_limit_7d,
            self.device_id_trust
        ]);
        hex::encode(Sha256::digest(config.to_string()))
    }

    /// An exhausted key works again once its usage is below its limits.
    fn unblock_under_quota(&mut self) {
        let quota = self.quota.unwrap_or_default();
        let requests = self.quota_requests.unwrap_or_default();
        let exhausted = (quota > 0.0 && self.quota_used.unwrap_or_default() >= quota)
            || (requests > 0 && self.quota_requests_used.unwrap_or_default() >= requests);
        if self.status.as_deref() == Some("quota_exhausted") && !exhausted {
            self.status = Some("active".into());
        }
    }

    fn json_list(raw: &Option<String>) -> Vec<String> {
        raw.as_deref()
            .and_then(|s| serde_json::from_str::<Vec<serde_json::Value>>(s).ok())
            .map(|v| {
                v.into_iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }
    pub fn allowed_vms_list(&self) -> Vec<String> {
        Self::json_list(&self.allowed_vms)
    }
    pub fn allowed_models_list(&self) -> Vec<String> {
        Self::json_list(&self.allowed_models)
    }
}

const WRITE_COLUMNS: &[&str] = &[
    "id",
    "name",
    "key",
    "status",
    "max_concurrency",
    "quota_requests",
    "quota_requests_used",
    "rpm",
    "expires_at",
    "created_at",
    "updated_at",
    "last_used_at",
    "requests",
    "tokens_in",
    "tokens_out",
    "cache_read_tokens",
    "cache_creation_tokens",
    "key_hash",
    "key_prefix",
    "key_suffix",
    "category",
    "api_endpoint_id",
    "group_type",
    "allowed_vms",
    "vm_pool_id",
    "allowed_models",
    "permission_tier",
    "owner_id",
    "allowed_endpoints",
    "allowed_gemini_envs",
    "key_secret",
    "user_id",
    "group_id",
    "quota",
    "quota_used",
    "rate_limit_5h",
    "rate_limit_1d",
    "rate_limit_7d",
    "usage_5h",
    "usage_1d",
    "usage_7d",
    "window_5h_start",
    "window_1d_start",
    "window_7d_start",
    "ip_whitelist",
    "ip_blacklist",
    "deleted_at",
    "device_id_trust",
    "access_mode",
    "platforms",
    "key_mode",
    "image_billing",
];

/// Never include billing accumulator columns here; mutated only by atomic usage increments or `reset_quota`.
const METADATA_UPDATE_COLUMNS: &[&str] = &[
    "name",
    "key",
    "status",
    "max_concurrency",
    "quota_requests",
    "rpm",
    "expires_at",
    "created_at",
    "updated_at",
    "key_hash",
    "key_prefix",
    "key_suffix",
    "category",
    "api_endpoint_id",
    "group_type",
    "allowed_vms",
    "vm_pool_id",
    "allowed_models",
    "permission_tier",
    "owner_id",
    "allowed_endpoints",
    "allowed_gemini_envs",
    "key_secret",
    "user_id",
    "group_id",
    "quota",
    "rate_limit_5h",
    "rate_limit_1d",
    "rate_limit_7d",
    "ip_whitelist",
    "ip_blacklist",
    "deleted_at",
    "device_id_trust",
    "access_mode",
    "platforms",
    "key_mode",
    "image_billing",
];

const RESET_QUOTA_EXTRA_COLUMNS: &[&str] = &["quota_requests_used", "quota_used"];

/// What a key may use. An edit is validated against all of these together, so it must not be
/// combined with a concurrent change to any of them.
const SCOPE_COLUMNS: &[&str] = &[
    "key_mode",
    "category",
    "permission_tier",
    "owner_id",
    "user_id",
    "api_endpoint_id",
    "allowed_endpoints",
    "allowed_gemini_envs",
    "group_type",
    "allowed_vms",
    "vm_pool_id",
    "access_mode",
    "platforms",
    "pool_binding_mode",
    "default_pool_id",
];

const KEY_MATERIAL_COLUMNS: &[&str] = &[
    "key",
    "key_hash",
    "key_prefix",
    "key_suffix",
    "key_secret",
    "updated_at",
];

type Param = Box<dyn ToSql + Sync + Send>;

fn column_param(r: &ApiKeyRecord, col: &str) -> Param {
    fn s(v: &Option<String>) -> Param {
        Box::new(v.clone())
    }
    fn s_or(v: &Option<String>, d: &str) -> Param {
        Box::new(v.clone().unwrap_or_else(|| d.to_string()))
    }
    fn i64z(v: Option<i64>) -> Param {
        Box::new(v.unwrap_or(0))
    }
    fn f64z(v: Option<f64>) -> Param {
        Box::new(v.unwrap_or(0.0))
    }
    match col {
        "id" => Box::new(r.id.clone()),
        "name" => s(&r.name),
        "key" => Box::new(r.key.clone()),
        "status" => s(&r.status),
        "max_concurrency" => Box::new(r.max_concurrency),
        "quota_requests" => i64z(r.quota_requests),
        "quota_requests_used" => i64z(r.quota_requests_used),
        "rpm" => Box::new(r.rpm),
        "expires_at" => s(&r.expires_at),
        "created_at" => s(&r.created_at),
        "updated_at" => s(&r.updated_at),
        "last_used_at" => s(&r.last_used_at),
        "requests" => i64z(r.requests),
        "tokens_in" => i64z(r.tokens_in),
        "tokens_out" => i64z(r.tokens_out),
        "cache_read_tokens" => Box::new(r.cache_read_tokens),
        "cache_creation_tokens" => Box::new(r.cache_creation_tokens),
        "key_hash" => s(&r.key_hash),
        "key_prefix" => s(&r.key_prefix),
        "key_suffix" => s(&r.key_suffix),
        "category" => s_or(&r.category, "oauth"),
        "api_endpoint_id" => s(&r.api_endpoint_id),
        "group_type" => s_or(&r.group_type, "all"),
        "allowed_vms" => s_or(&r.allowed_vms, "[]"),
        "vm_pool_id" => s(&r.vm_pool_id),
        "allowed_models" => s_or(&r.allowed_models, "[]"),
        "permission_tier" => s_or(&r.permission_tier, "platform"),
        "owner_id" => s(&r.owner_id),
        "allowed_endpoints" => s_or(&r.allowed_endpoints, "[]"),
        "allowed_gemini_envs" => s_or(&r.allowed_gemini_envs, "[]"),
        "key_secret" => s(&r.key_secret),
        "user_id" => s(&r.user_id),
        "group_id" => Box::new(r.group_id),
        "quota" => f64z(r.quota),
        "quota_used" => f64z(r.quota_used),
        "rate_limit_5h" => f64z(r.rate_limit_5h),
        "rate_limit_1d" => f64z(r.rate_limit_1d),
        "rate_limit_7d" => f64z(r.rate_limit_7d),
        "usage_5h" => f64z(r.usage_5h),
        "usage_1d" => f64z(r.usage_1d),
        "usage_7d" => f64z(r.usage_7d),
        "window_5h_start" => s(&r.window_5h_start),
        "window_1d_start" => s(&r.window_1d_start),
        "window_7d_start" => s(&r.window_7d_start),
        "ip_whitelist" => s(&r.ip_whitelist),
        "ip_blacklist" => s(&r.ip_blacklist),
        "deleted_at" => s(&r.deleted_at),
        "device_id_trust" => s_or(&r.device_id_trust, "trusted"),
        "access_mode" => s(&r.access_mode),
        "platforms" => Box::new(r.platforms.clone()),
        "key_mode" => Box::new(r.key_mode.clone()),
        "image_billing" => Box::new(r.image_billing.clone()),
        "pool_binding_mode" => s(&r.pool_binding_mode),
        "default_pool_id" => s(&r.default_pool_id),
        _ => unreachable!("unknown api_keys column: {col}"),
    }
}

fn insert_sql(columns: &[&str]) -> String {
    let ph: Vec<String> = (1..=columns.len()).map(|i| format!("${i}")).collect();
    format!(
        "INSERT INTO api_keys ({}) VALUES ({}) RETURNING *",
        columns.join(", "),
        ph.join(", ")
    )
}

fn update_columns_sql(cols: &[&str], metadata_only: bool) -> String {
    let sets: Vec<String> = cols
        .iter()
        .enumerate()
        .map(|(i, &c)| {
            if metadata_only && c == "updated_at" {
                // Preserve newer `updated_at` from concurrent settlement.
                return format!("updated_at = GREATEST(updated_at, ${})", i + 1);
            }
            format!("{c} = ${}", i + 1)
        })
        .collect();
    format!(
        "UPDATE api_keys SET {} WHERE id = ${} RETURNING *",
        sets.join(", "),
        cols.len() + 1
    )
}

fn update_sql() -> String {
    update_columns_sql(&WRITE_COLUMNS[1..], false)
}

fn metadata_columns(reset_quota: bool) -> Vec<&'static str> {
    let mut cols = METADATA_UPDATE_COLUMNS.to_vec();
    if reset_quota {
        cols.extend_from_slice(RESET_QUOTA_EXTRA_COLUMNS);
    }
    cols
}

fn metadata_update_sql(reset_quota: bool) -> String {
    update_columns_sql(&metadata_columns(reset_quota), true)
}

fn key_material_update_sql() -> String {
    let sets: Vec<String> = KEY_MATERIAL_COLUMNS
        .iter()
        .enumerate()
        .map(|(i, c)| format!("{c} = ${}", i + 1))
        .collect();
    format!(
        "UPDATE api_keys SET {} WHERE id = ${} AND deleted_at IS NULL RETURNING *",
        sets.join(", "),
        KEY_MATERIAL_COLUMNS.len() + 1
    )
}

fn advisory_pool_ref(r: &ApiKeyRecord) -> Option<String> {
    if r.deleted_at.is_some() {
        return None;
    }
    let p = crate::jscompat_local::js_trim(r.vm_pool_id.as_deref().unwrap_or(""));
    if p.is_empty() || p.starts_with("__default_") {
        None
    } else {
        Some(p.to_string())
    }
}

/// Lock order: sorted `pool_ref` advisory locks -> pool rows -> key row -> extension locks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyMutation {
    Create,
    Update,
    Delete,
}

pub type KeyHookFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>>;

pub trait KeyWriteHook: Send + Sync {
    fn before_in_tx<'a>(
        &'a self,
        _tx: &'a tokio_postgres::Transaction<'_>,
        _op: KeyMutation,
        _key: &'a ApiKeyRecord,
    ) -> KeyHookFuture<'a> {
        Box::pin(async { Ok(()) })
    }
    fn in_tx<'a>(
        &'a self,
        _tx: &'a tokio_postgres::Transaction<'_>,
        _op: KeyMutation,
        _key: &'a ApiKeyRecord,
    ) -> KeyHookFuture<'a> {
        Box::pin(async { Ok(()) })
    }
    /// Run only after PG commit succeeds.
    fn after_commit(&self, _id: &str, _op: KeyMutation) {}
}

pub struct ApiKeysRepo {
    store: Store,
}

impl ApiKeysRepo {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    fn rows(rows: &[Row]) -> Result<Vec<ApiKeyRecord>> {
        rows.iter().map(ApiKeyRecord::from_row).collect()
    }

    fn structural_change(&self) {
        self.store.cache().on_tables_mutated(&["api_keys"]);
    }

    pub async fn list(&self) -> Result<Vec<ApiKeyRecord>> {
        let c = self.store.db().heavy().await?;
        let rows = c
            .query(
                "SELECT * FROM api_keys WHERE deleted_at IS NULL ORDER BY created_at",
                &[],
            )
            .await?;
        Self::rows(&rows)
    }

    pub async fn panel_keys(&self, id: Option<&str>) -> Result<Vec<(ApiKeyRecord, Vec<String>)>> {
        let start = std::time::Instant::now();
        let c = self.store.db().hot().await?;
        let acquired = std::time::Instant::now();
        let rows = c.query(
            "SELECT k.*, ARRAY(SELECT b.pool_id FROM api_key_pool_bindings b
                    WHERE (k.key_mode='image_only' OR $1::text IS NOT NULL) AND b.api_key_id=k.id ORDER BY b.pool_id)
                    AS image_pools FROM api_keys k WHERE k.deleted_at IS NULL
                    AND ($1::text IS NULL OR k.id=$1) ORDER BY k.created_at",
            &[&id],
        )
        .await?;
        let fetched = std::time::Instant::now();
        // Release hot connection before decoding buffered rows.
        drop(c);
        let projection = std::time::Instant::now();
        let result: Result<Vec<_>> = rows
            .iter()
            .map(|r| Ok((ApiKeyRecord::from_row(r)?, r.try_get("image_pools")?)))
            .collect();
        tracing::debug!(
            target: "panel_read",
            operation = "panel_keys",
            single = id.is_some(),
            rows = rows.len(),
            pool_us = (acquired - start).as_micros() as u64,
            query_us = (fetched - acquired).as_micros() as u64,
            projection_us = projection.elapsed().as_micros() as u64,
            projection_ok = result.is_ok(),
            "panel read phases"
        );
        result
    }

    pub async fn disable_image_key(&self, id: &str) -> Result<Option<ApiKeyRecord>> {
        let mut c = self.store.db().write().await?;
        let tx = c.transaction().await?;
        if let Some(hook) = &self.store.key_hook {
            let Some(row) = tx.query_opt(
                "SELECT * FROM api_keys WHERE id=$1 AND key_mode='image_only' AND deleted_at IS NULL FOR UPDATE",
                &[&id],
            ).await? else {
                return Ok(None);
            };
            hook.before_in_tx(&tx, KeyMutation::Update, &ApiKeyRecord::from_row(&row)?)
                .await?;
        }
        let row = tx
            .query_opt(
                "UPDATE api_keys SET status='disabled', updated_at=$2
            WHERE id=$1 AND key_mode='image_only' AND deleted_at IS NULL RETURNING *",
                &[&id, &self.store.now_iso()],
            )
            .await?;
        let record = row.as_ref().map(ApiKeyRecord::from_row).transpose()?;
        if let (Some(hook), Some(saved)) = (&self.store.key_hook, &record) {
            hook.in_tx(&tx, KeyMutation::Update, saved).await?;
        }
        tx.commit().await?;
        if let (Some(hook), Some(_)) = (&self.store.key_hook, &record) {
            hook.after_commit(id, KeyMutation::Update);
        }
        self.structural_change();
        Ok(record)
    }

    pub async fn get_by_id(&self, id: &str) -> Result<Option<ApiKeyRecord>> {
        let c = self.store.db().hot().await?;
        let row = c
            .query_opt(
                "SELECT * FROM api_keys WHERE id = $1 AND deleted_at IS NULL",
                &[&id],
            )
            .await?;
        row.as_ref().map(ApiKeyRecord::from_row).transpose()
    }

    pub async fn get_by_key(&self, key: &str) -> Result<Option<ApiKeyRecord>> {
        let c = self.store.db().hot().await?;
        let row = c
            .query_opt(
                "SELECT * FROM api_keys WHERE key = $1 AND deleted_at IS NULL",
                &[&key],
            )
            .await?;
        row.as_ref().map(ApiKeyRecord::from_row).transpose()
    }

    pub async fn get_by_hash(&self, hash: &str) -> Result<Option<ApiKeyRecord>> {
        let c = self.store.db().hot().await?;
        let row = c
            .query_opt(
                "SELECT * FROM api_keys WHERE key_hash = $1 AND deleted_at IS NULL",
                &[&hash],
            )
            .await?;
        row.as_ref().map(ApiKeyRecord::from_row).transpose()
    }

    pub async fn auth_lookup(&self, hash: &str) -> Result<Option<ApiKeyRecord>> {
        let caches = self.store.caches();
        let hub = self.store.cache();
        if let Some(rec) = caches.api_key_auth.get(hash) {
            return Ok(Some(rec));
        }
        if hub.api_key_negative(hash) {
            return Ok(None);
        }
        match self.get_by_hash(hash).await? {
            Some(rec) => {
                hub.clear_api_key_negative(hash);
                caches.api_key_auth.put(hash, &rec);
                Ok(Some(rec))
            }
            None => {
                hub.set_api_key_negative(hash);
                Ok(None)
            }
        }
    }

    /// Must be taken before any pool or key row locks (matches pool deletion).
    pub(super) async fn acquire_pool_ref_advisory_locks_in_tx(
        &self,
        tx: &tokio_postgres::Transaction<'_>,
        pools: &[String],
    ) -> Result<()> {
        for pool in pools.iter().collect::<std::collections::BTreeSet<_>>() {
            tx.execute(
                "SELECT pg_advisory_xact_lock(hashtext('vm2api:vm_pool_ref'), hashtext($1))",
                &[pool],
            )
            .await?;
        }
        Ok(())
    }

    async fn write_with_pool_check(
        &self,
        mut rec: ApiKeyRecord,
        sql: &str,
        columns: &[&str],
        update: bool,
        bindings: Option<&[String]>,
        expected: Option<&ApiKeyRecord>,
    ) -> Result<Option<ApiKeyRecord>> {
        let mut c = self.store.db().write().await?;
        let tx = c.transaction().await?;
        // Same pool -> key lock order as `force_remove` and single-pool edits.
        let mut refs_to_lock = bindings.unwrap_or_default().to_vec();
        refs_to_lock.extend(advisory_pool_ref(&rec));
        self.acquire_pool_ref_advisory_locks_in_tx(&tx, &refs_to_lock)
            .await?;
        if let Some(ids) = bindings
            && !ids.is_empty()
        {
            let locked = tx
                .query(
                    "SELECT id FROM scheduler_pools WHERE id=ANY($1) ORDER BY id FOR SHARE",
                    &[&ids],
                )
                .await?;
            if locked.len() != ids.len() {
                return Err(StoreError::rejected(
                    "vm_pool_unknown",
                    "账号池不存在或重复",
                ));
            }
        }
        if let Some(expected) = expected {
            let Some(row) = tx
                .query_opt(
                    "SELECT * FROM api_keys WHERE id=$1 AND deleted_at IS NULL FOR UPDATE",
                    &[&rec.id],
                )
                .await?
            else {
                return Ok(None);
            };
            let locked = ApiKeyRecord::from_row(&row)?;
            if let Some(guard) = &self.store.key_scope_guard {
                check_scope(&tx, guard, KeyScopePhase::Locked, &locked).await?;
            }
            rec = merge_edit(expected, &rec, &locked, columns, bindings.is_some()).ok_or_else(
                || StoreError::rejected("key_config_conflict", "密钥配置已更新，请刷新后重试"),
            )?;
            rec.unblock_under_quota();
        }
        if let Some(pool_ref) = advisory_pool_ref(&rec) {
            let ok: bool = if update {
                tx.query_one(
                        "SELECT (EXISTS (SELECT 1 FROM vm_pools WHERE id = $1) OR EXISTS (SELECT 1 FROM scheduler_pools WHERE id = $1) \
                         OR EXISTS (SELECT 1 FROM api_keys WHERE id = $2 AND vm_pool_id = $1 AND deleted_at IS NULL)) AS ok",
                        &[&pool_ref, &rec.id],
                    )
                    .await?
                    .get(0)
            } else {
                tx.query_one(
                        "SELECT (EXISTS (SELECT 1 FROM vm_pools WHERE id = $1) OR EXISTS (SELECT 1 FROM scheduler_pools WHERE id = $1)) AS ok",
                        &[&pool_ref],
                    )
                    .await?
                    .get(0)
            };
            if !ok {
                return Err(StoreError::Rejected {
                    code: "vm_pool_unknown",
                    message: "账号池不存在".to_string(),
                });
            }
        }
        if update && let Some(hook) = &self.store.key_hook {
            if expected.is_none()
                && tx
                    .query_opt("SELECT id FROM api_keys WHERE id=$1 FOR UPDATE", &[&rec.id])
                    .await?
                    .is_none()
            {
                return Ok(None);
            }
            hook.before_in_tx(&tx, KeyMutation::Update, &rec).await?;
        }
        let mut params: Vec<Param> = columns.iter().map(|c| column_param(&rec, c)).collect();
        if update {
            params.push(Box::new(rec.id.clone()));
        }
        let refs: Vec<&(dyn ToSql + Sync)> = params
            .iter()
            .map(|p| p.as_ref() as &(dyn ToSql + Sync))
            .collect();
        let row = tx.query_opt(sql, &refs).await?;
        let mut result = row.as_ref().map(ApiKeyRecord::from_row).transpose()?;
        if !update && let (Some(hook), Some(saved)) = (&self.store.key_hook, &result) {
            hook.before_in_tx(&tx, KeyMutation::Create, saved).await?;
        }
        if let Some(ids) = bindings
            && result.is_some()
        {
            let default = rec.default_pool_id.as_deref();
            if default.is_some_and(|id| !ids.iter().any(|p| p == id)) {
                return Err(StoreError::rejected(
                    "invalid_default_pool",
                    "优先池必须在已选池中",
                ));
            }
            super::scheduler_pools::replace_bindings(
                &tx,
                &rec.id,
                ids,
                default,
                &self.store.now_iso(),
            )
            .await?;
            let updated = tx.query_one("UPDATE api_keys SET default_pool_id=$2, pool_binding_mode=$3 WHERE id=$1 RETURNING *", &[&rec.id, &default, &rec.pool_binding_mode]).await?;
            result = Some(ApiKeyRecord::from_row(&updated)?);
        }
        if let (Some(guard), Some(key)) = (&self.store.key_scope_guard, &result) {
            check_scope(&tx, guard, KeyScopePhase::Final, key).await?;
        }
        let op = if update {
            KeyMutation::Update
        } else {
            KeyMutation::Create
        };
        if let (Some(hook), Some(saved)) = (&self.store.key_hook, &result) {
            hook.in_tx(&tx, op, saved).await?;
        }
        tx.commit().await?;
        if let (Some(hook), Some(saved)) = (&self.store.key_hook, &result) {
            hook.after_commit(&saved.id, op);
        }
        if bindings.is_some() {
            self.store
                .cache()
                .on_tables_mutated(&["api_keys", "api_key_pool_bindings"]);
        } else {
            self.structural_change();
        }
        Ok(result)
    }

    pub async fn write_image_policy(
        &self,
        rec: &ApiKeyRecord,
        pools: &[String],
        write: ImageWrite,
        validate: impl FnOnce(&ApiKeyRecord, &[super::scheduler_pools::SchedulerPool]) -> Result<()>,
    ) -> Result<ApiKeyRecord> {
        let invalid =
            || StoreError::rejected("invalid_image_pool_binding", "请检查生图密钥用途与默认池");
        let bound = match rec.pool_binding_mode.as_deref() {
            Some("strict_pool") => rec
                .default_pool_id
                .as_ref()
                .is_some_and(|d| pools.contains(d)),
            Some(gateway_store::IMAGE_ALL_RESOURCES) => {
                rec.default_pool_id.is_none() && pools.is_empty()
            }
            _ => false,
        };
        if rec.key_mode != "image_only"
            || rec.vm_pool_id.is_some()
            || !bound
            || pools
                .iter()
                .any(|p| p.trim().is_empty() || p.starts_with("__virtual_"))
        {
            return Err(invalid());
        }
        let mut c = self.store.db().write().await?;
        let tx = c.transaction().await?;
        self.acquire_pool_ref_advisory_locks_in_tx(&tx, pools)
            .await?;
        let create = matches!(
            write,
            ImageWrite::Create | ImageWrite::Panel { expected: None, .. }
        );
        let locked =
            super::scheduler_pools::SchedulerPoolsRepo::lock_image_pools(&tx, pools).await?;
        if !create {
            let row = tx.query_opt("SELECT * FROM api_keys WHERE id=$1 AND key_mode='image_only' AND deleted_at IS NULL FOR UPDATE", &[&rec.id]).await?.ok_or_else(invalid)?;
            let old = ApiKeyRecord::from_row(&row)?;
            if let Some(guard) = &self.store.key_scope_guard {
                check_scope(&tx, guard, KeyScopePhase::Locked, &old).await?;
            }
            if let ImageWrite::Panel {
                expected: Some(expected),
                ..
            } = &write
            {
                let ids: Vec<String> = tx.query_one("SELECT ARRAY(SELECT pool_id FROM api_key_pool_bindings WHERE api_key_id=$1 ORDER BY pool_id)", &[&rec.id]).await?.get(0);
                if old.image_config_version(&ids) != *expected {
                    return Err(image_conflict());
                }
                Self::check_image_idle(&tx, &rec.id).await?;
            } else if old.owner_id != rec.owner_id
                || old.permission_tier != rec.permission_tier
                || old.image_billing != rec.image_billing
                || old.updated_at != rec.updated_at
            {
                return Err(StoreError::rejected(
                    "image_key_binding_conflict",
                    "密钥已更新，请重新加载",
                ));
            }
        }
        if let ImageWrite::Panel { multiplier, .. } = write {
            let group = tx.query_opt("SELECT rate_multiplier FROM groups WHERE id=$1 AND status='active' AND deleted_at IS NULL FOR SHARE", &[&rec.group_id]).await?.ok_or_else(image_conflict)?;
            if gateway_store::effective_group_rate(group.get(0)) != multiplier {
                return Err(image_conflict());
            }
            if let Some(owner) = &rec.owner_id
                && tx.query_opt("SELECT 1 FROM users WHERE id=$1 AND status='active' AND deleted_at IS NULL FOR SHARE", &[owner]).await?.is_none() {
                return Err(StoreError::rejected("image_owner_forbidden", "租户已失效"));
            }
        }
        validate(rec, &locked)?;
        if !create && let Some(hook) = &self.store.key_hook {
            hook.before_in_tx(&tx, KeyMutation::Update, rec).await?;
        }
        let now = self.store.now_iso();
        let row = if create {
            let mut columns = WRITE_COLUMNS.to_vec();
            columns.extend(["pool_binding_mode", "default_pool_id"]);
            let params: Vec<_> = columns.iter().map(|col| column_param(rec, col)).collect();
            let refs: Vec<_> = params
                .iter()
                .map(|p| p.as_ref() as &(dyn ToSql + Sync))
                .collect();
            tx.query_one(&insert_sql(&columns), &refs).await?
        } else if matches!(write, ImageWrite::Panel { .. }) {
            tx.query_one(
                "UPDATE api_keys SET name=$2, status=$3, max_concurrency=$4, rpm=$5,
                expires_at=$6, quota_requests=$7, quota=$8, rate_limit_5h=$9, rate_limit_1d=$10,
                rate_limit_7d=$11, group_id=$12, permission_tier=$13, owner_id=$14,
                default_pool_id=$15, allowed_models=$16, image_billing=$17, updated_at=$18,
                pool_binding_mode=$19
                WHERE id=$1 RETURNING *",
                &[
                    &rec.id,
                    &rec.name,
                    &rec.status,
                    &rec.max_concurrency,
                    &rec.rpm,
                    &rec.expires_at,
                    &rec.quota_requests,
                    &rec.quota,
                    &rec.rate_limit_5h,
                    &rec.rate_limit_1d,
                    &rec.rate_limit_7d,
                    &rec.group_id,
                    &rec.permission_tier,
                    &rec.owner_id,
                    &rec.default_pool_id,
                    &rec.allowed_models,
                    &rec.image_billing,
                    &now,
                    &rec.pool_binding_mode,
                ],
            )
            .await?
        } else {
            tx.query_one("UPDATE api_keys SET default_pool_id=$1, vm_pool_id=NULL, allowed_models=$2, updated_at=$3, pool_binding_mode=$5 WHERE id=$4 RETURNING *", &[&rec.default_pool_id, &rec.allowed_models, &now, &rec.id, &rec.pool_binding_mode]).await?
        };
        let result = ApiKeyRecord::from_row(&row)?;
        if create && let Some(hook) = &self.store.key_hook {
            hook.before_in_tx(&tx, KeyMutation::Create, &result).await?;
        }
        super::scheduler_pools::replace_bindings(
            &tx,
            &rec.id,
            pools,
            rec.default_pool_id.as_deref(),
            &now,
        )
        .await?;
        if let Some(guard) = &self.store.key_scope_guard {
            check_scope(&tx, guard, KeyScopePhase::Final, &result).await?;
        }
        let op = if create {
            KeyMutation::Create
        } else {
            KeyMutation::Update
        };
        if let Some(hook) = &self.store.key_hook {
            hook.in_tx(&tx, op, &result).await?;
        }
        tx.commit().await?;
        if let Some(hook) = &self.store.key_hook {
            hook.after_commit(&result.id, op);
        }
        self.store
            .cache()
            .on_tables_mutated(&["api_keys", "api_key_pool_bindings"]);
        Ok(result)
    }

    pub async fn insert(&self, rec: &ApiKeyRecord) -> Result<Option<ApiKeyRecord>> {
        self.insert_with_bindings(rec, None).await
    }

    pub async fn insert_with_bindings(
        &self,
        rec: &ApiKeyRecord,
        bindings: Option<&[String]>,
    ) -> Result<Option<ApiKeyRecord>> {
        if rec.key_mode == "image_only" {
            return Err(StoreError::rejected(
                "image_key_binding_conflict",
                "生图密钥须与账号池绑定一起写入",
            ));
        }
        let sql = insert_sql(WRITE_COLUMNS);
        self.write_with_pool_check(rec.clone(), &sql, WRITE_COLUMNS, false, bindings, None)
            .await
    }

    pub async fn update(&self, rec: &ApiKeyRecord) -> Result<Option<ApiKeyRecord>> {
        if rec.key_mode == "image_only" {
            return Err(StoreError::rejected(
                "image_key_binding_conflict",
                "生图密钥须通过专用编辑事务更新",
            ));
        }
        let columns = &WRITE_COLUMNS[1..];
        self.write_with_pool_check(rec.clone(), &update_sql(), columns, true, None, None)
            .await
    }

    pub async fn update_metadata(
        &self,
        rec: &ApiKeyRecord,
        reset_quota: bool,
    ) -> Result<Option<ApiKeyRecord>> {
        self.update_with_bindings(rec, reset_quota, None, None)
            .await
    }

    /// `expected` is the row the edit was made from. Only the settings that differ from it are
    /// changed; `key_config_conflict` when another edit has changed the same ones since.
    pub async fn update_with_bindings(
        &self,
        rec: &ApiKeyRecord,
        reset_quota: bool,
        bindings: Option<&[String]>,
        expected: Option<&ApiKeyRecord>,
    ) -> Result<Option<ApiKeyRecord>> {
        let mut rec = rec.clone();
        if reset_quota {
            rec.quota_requests_used = Some(0);
            rec.quota_used = Some(0.0);
        }
        if rec.key_mode == "image_only" {
            // Nothing has changed since the read, or the version check refuses the edit.
            rec.unblock_under_quota();
            return self.update_image_limits(&rec, reset_quota).await;
        }
        self.write_with_pool_check(
            rec,
            &metadata_update_sql(reset_quota),
            &metadata_columns(reset_quota),
            true,
            bindings,
            expected,
        )
        .await
    }

    pub async fn update_key_material(&self, rec: &ApiKeyRecord) -> Result<Option<ApiKeyRecord>> {
        let mut params: Vec<Param> = KEY_MATERIAL_COLUMNS
            .iter()
            .map(|c| column_param(rec, c))
            .collect();
        params.push(Box::new(rec.id.clone()));
        let refs: Vec<&(dyn ToSql + Sync)> = params
            .iter()
            .map(|p| p.as_ref() as &(dyn ToSql + Sync))
            .collect();
        let c = self.store.db().write().await?;
        let row = c.query_opt(&key_material_update_sql(), &refs).await?;
        drop(c);
        self.structural_change();
        row.as_ref().map(ApiKeyRecord::from_row).transpose()
    }

    async fn update_image_limits(
        &self,
        rec: &ApiKeyRecord,
        reset: bool,
    ) -> Result<Option<ApiKeyRecord>> {
        let mut client = self.store.db().write().await?;
        let tx = client.transaction().await?;
        let Some(row) = tx.query_opt(
            "SELECT * FROM api_keys WHERE id=$1 AND key_mode='image_only' AND deleted_at IS NULL FOR UPDATE",
            &[&rec.id],
        ).await? else {return Ok(None);};
        let old = ApiKeyRecord::from_row(&row)?;
        let reduced = |before: Option<f64>, after: Option<f64>| {
            let before = before.unwrap_or_default();
            let after = after.unwrap_or_default();
            after > 0.0 && (before == 0.0 || after < before)
        };
        if reset
            || reduced(old.quota, rec.quota)
            || reduced(
                old.quota_requests.map(|v| v as f64),
                rec.quota_requests.map(|v| v as f64),
            )
            || reduced(old.rate_limit_5h, rec.rate_limit_5h)
            || reduced(old.rate_limit_1d, rec.rate_limit_1d)
            || reduced(old.rate_limit_7d, rec.rate_limit_7d)
        {
            Self::check_image_idle(&tx, &rec.id).await?;
        }
        if old.updated_at != rec.updated_at {
            return Err(StoreError::rejected(
                "image_key_binding_conflict",
                "密钥已更新，请重新加载",
            ));
        }
        if let Some(hook) = &self.store.key_hook {
            hook.before_in_tx(&tx, KeyMutation::Update, rec).await?;
        }
        let result = tx
            .query_one(
                "UPDATE api_keys SET status=$2, quota_requests=$3, quota=$4, rate_limit_5h=$5,
                rate_limit_1d=$6, rate_limit_7d=$7, updated_at=$8,
                quota_used=CASE WHEN $9 THEN 0 ELSE quota_used END,
                quota_requests_used=CASE WHEN $9 THEN 0 ELSE quota_requests_used END
             WHERE id=$1 RETURNING *",
                &[
                    &rec.id,
                    &rec.status,
                    &rec.quota_requests,
                    &rec.quota,
                    &rec.rate_limit_5h,
                    &rec.rate_limit_1d,
                    &rec.rate_limit_7d,
                    &self.store.now_iso(),
                    &reset,
                ],
            )
            .await?;
        let record = ApiKeyRecord::from_row(&result)?;
        if let Some(hook) = &self.store.key_hook {
            hook.in_tx(&tx, KeyMutation::Update, &record).await?;
        }
        tx.commit().await?;
        if let Some(hook) = &self.store.key_hook {
            hook.after_commit(&rec.id, KeyMutation::Update);
        }
        self.structural_change();
        Ok(Some(record))
    }

    async fn check_image_idle(tx: &deadpool_postgres::Transaction<'_>, id: &str) -> Result<()> {
        if tx
            .query_opt(
                "SELECT 1 FROM image_billing_holds WHERE api_key_id=$1 LIMIT 1",
                &[&id],
            )
            .await?
            .is_some()
        {
            return Err(StoreError::rejected(
                "image_billing_inflight",
                "生图请求结算中，请稍后重试",
            ));
        }
        Ok(())
    }

    pub async fn remove(&self, id: &str) -> Result<bool> {
        self.remove_with_version(id, None).await
    }

    pub async fn remove_with_version(&self, id: &str, version: Option<&str>) -> Result<bool> {
        let mut c = self.store.db().write().await?;
        let tx = c.transaction().await?;
        // Fence blocks concurrent budget reservations and serializes removals.
        tx.execute(
            "SELECT pg_advisory_xact_lock(hashtextextended('vm2api:request_budget:'||id,0))
             FROM api_keys WHERE id=$1 AND key_mode='standard'",
            &[&id],
        )
        .await?;
        // Delete holds BEFORE locking key row (settlement locks hold -> key; upgrading NO KEY UPDATE deadlocks 067 triggers).
        const DROP_HOLDS: &str = "DELETE FROM request_quota_holds WHERE api_key_id=$1
             AND EXISTS (SELECT 1 FROM api_keys WHERE id=$1 AND key_mode='standard')";
        tx.execute(DROP_HOLDS, &[&id]).await?;
        let Some(row) = tx
            .query_opt("SELECT * FROM api_keys WHERE id=$1 FOR UPDATE", &[&id])
            .await?
        else {
            return Ok(false);
        };
        // Re-sweep holds that an older unfenced gateway may have committed while waiting on key row.
        tx.execute(DROP_HOLDS, &[&id]).await?;
        let record = ApiKeyRecord::from_row(&row)?;
        if record.key_mode == "image_only" {
            if let Some(expected) = version {
                let ids: Vec<String> = tx.query_one("SELECT ARRAY(SELECT pool_id FROM api_key_pool_bindings WHERE api_key_id=$1 ORDER BY pool_id)", &[&id]).await?.get(0);
                if record.image_config_version(&ids) != expected {
                    return Err(image_conflict());
                }
            }
            Self::check_image_idle(&tx, id).await?;
        } else if version.is_some() {
            return Err(image_conflict());
        }
        if let Some(hook) = &self.store.key_hook {
            hook.before_in_tx(&tx, KeyMutation::Delete, &record).await?;
            hook.in_tx(&tx, KeyMutation::Delete, &record).await?;
        }
        let n = tx
            .execute("DELETE FROM api_keys WHERE id = $1", &[&id])
            .await?;
        tx.commit().await?;
        drop(c);
        if n > 0 {
            if let Some(hook) = &self.store.key_hook {
                hook.after_commit(id, KeyMutation::Delete);
            }
            self.structural_change();
        }
        Ok(n > 0)
    }

    pub async fn count(&self) -> Result<i64> {
        let c = self.store.db().hot().await?;
        Ok(c.query_one(
            "SELECT COUNT(*)::int AS c FROM api_keys WHERE deleted_at IS NULL",
            &[],
        )
        .await?
        .get::<_, i32>(0) as i64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const USAGE_COLS: &[&str] = &[
        "quota_used",
        "requests",
        "quota_requests_used",
        "tokens_in",
        "tokens_out",
        "cache_read_tokens",
        "cache_creation_tokens",
        "usage_5h",
        "usage_1d",
        "usage_7d",
        "window_5h_start",
        "window_1d_start",
        "window_7d_start",
        "last_used_at",
    ];

    fn set_columns(sql: &str) -> Vec<&str> {
        let body = sql
            .split("SET ")
            .nth(1)
            .and_then(|s| s.split(" WHERE ").next())
            .unwrap_or("");
        body.split(',')
            .filter_map(|assign| assign.split_once('=').map(|(column, _)| column.trim()))
            .collect()
    }

    #[test]
    fn an_edit_keeps_what_others_changed_and_conflicts_only_on_the_same_setting() {
        type Change = fn(&mut ApiKeyRecord);
        let read = ApiKeyRecord {
            id: "k".into(),
            name: Some("old".into()),
            status: Some("active".into()),
            quota: Some(10.0),
            quota_used: Some(4.0),
            allowed_vms: Some("[]".into()),
            default_pool_id: Some("p".into()),
            updated_at: Some("2026-01-01".into()),
            ..Default::default()
        };
        let with = |change: Change| {
            let mut row = read.clone();
            change(&mut row);
            row
        };
        let merge = |edit: Change, locked: Change| {
            merge_edit(
                &read,
                &with(edit),
                &with(locked),
                METADATA_UPDATE_COLUMNS,
                false,
            )
        };
        let name: Change = |k| k.name = Some("new".into());
        let disable: Change = |k| k.status = Some("disabled".into());
        let scope: Change = |k| k.group_type = Some("openai".into());

        // A disable survives a rename that was prepared before it, and the other way round.
        let both = with(|k| {
            k.name = Some("new".into());
            k.status = Some("disabled".into());
        });
        assert_eq!(merge(name, disable), Some(both.clone()));
        assert_eq!(merge(disable, name), Some(both));
        // The same setting: refused, unless both chose the same value.
        assert_eq!(merge(name, |k| k.name = Some("other".into())), None);
        assert_eq!(merge(disable, disable), Some(with(disable)));
        assert_eq!(merge(|_| (), scope), Some(with(scope)));
        // Settings which are only valid together count as one.
        assert_eq!(merge(scope, |k| k.owner_id = Some("u".into())), None);
        assert_eq!(merge(scope, scope), Some(with(scope)));
        let moved = with(|k| k.default_pool_id = None);
        let rebind = |locked| merge_edit(&read, &read, locked, METADATA_UPDATE_COLUMNS, true);
        assert_eq!(rebind(&moved), None);
        assert_eq!(rebind(&read), Some(read.clone()));

        // A settlement in between: its usage stays, and it is no edit of the status.
        let settle: Change = |k| {
            k.status = Some("quota_exhausted".into());
            k.quota_used = Some(12.0);
            k.updated_at = Some("2026-01-02".into());
        };
        let disabled = merge(disable, settle).unwrap();
        assert_eq!(disabled.status.as_deref(), Some("disabled"));
        assert_eq!(disabled.quota_used, Some(12.0));
        let mut renamed = merge(name, settle).unwrap();
        renamed.unblock_under_quota();
        assert_eq!(renamed.status.as_deref(), Some("quota_exhausted"));
        renamed.quota = Some(20.0);
        renamed.unblock_under_quota();
        assert_eq!(renamed.status.as_deref(), Some("active"));
        // A reset clears usage that was settled after it read the key, even from zero.
        let unused = with(|k| k.quota_used = Some(0.0));
        let columns = metadata_columns(true);
        let mut reset = merge_edit(&unused, &unused, &with(settle), &columns, false).unwrap();
        reset.unblock_under_quota();
        assert_eq!(reset.quota_used, Some(0.0));
        assert_eq!(reset.status.as_deref(), Some("active"));
    }

    #[test]
    fn metadata_and_key_material_updates_never_overwrite_usage_columns() {
        let meta_sql = metadata_update_sql(false);
        let meta_cols = set_columns(&meta_sql);
        for col in USAGE_COLS {
            assert!(
                !meta_cols.contains(col),
                "metadata_update_sql(false) must not update usage column {col}: {meta_sql}"
            );
        }
        assert_eq!(
            meta_cols.len() + USAGE_COLS.len() + 1,
            WRITE_COLUMNS.len(),
            "metadata + usage + id must partition WRITE_COLUMNS"
        );
        assert!(meta_sql.contains(&format!(
            "WHERE id = ${}",
            METADATA_UPDATE_COLUMNS.len() + 1
        )));

        let reset_sql = metadata_update_sql(true);
        let reset_cols = set_columns(&reset_sql);
        assert!(reset_cols.contains(&"quota_used"));
        assert!(reset_cols.contains(&"quota_requests_used"));
        for col in USAGE_COLS {
            if *col == "quota_used" || *col == "quota_requests_used" {
                continue;
            }
            assert!(
                !reset_cols.contains(col),
                "metadata_update_sql(true) must not overwrite {col}: {reset_sql}"
            );
        }

        let rot_sql = key_material_update_sql();
        let rot_cols = set_columns(&rot_sql);
        assert_eq!(rot_cols, KEY_MATERIAL_COLUMNS);
        for col in USAGE_COLS {
            assert!(
                !rot_cols.contains(col),
                "key_material_update_sql must not update usage column {col}: {rot_sql}"
            );
        }
        assert!(rot_sql.contains(&format!("WHERE id = ${}", KEY_MATERIAL_COLUMNS.len() + 1)));
    }
}
