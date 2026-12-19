//! AFO key metadata & buyer key write-time validation (`legacy/node/src/lib/afo/key-meta.mjs`).
//!
//! Zero-migration persistence under `settings['afo_key_meta']` and
//! `settings['afo_key_meta_archive']` (exact JSON shape read by `gateway-store/src/afo.rs` and
//! `vm2-panel/src/handlers/slots/afo_usage.rs`).

use crate::store::SettingsStore;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;

pub const AFO_KEY_META_KEY: &str = "afo_key_meta";
pub const AFO_KEY_META_ARCHIVE_KEY: &str = "afo_key_meta_archive";
pub const AFO_BUYER_OWNER_PREFIX: &str = "afo-buyer:";
pub const MAX_ARCHIVE_ENTRIES: usize = 5000;
const PG_AFO_KEY_META_LOCK_ID: i64 = 0x6166_6f5f_6b65_796d; // "afo_keym"

pub type AfoMetaChangeHook = Arc<dyn Fn() -> BoxFuture<'static, Result<(), String>> + Send + Sync>;

/// Operation applied inside a caller-managed PG transaction alongside `api_keys` / bindings (P1-G).
pub enum AfoMetaTxOp<'a> {
    Set(&'a Value),
    Remove,
}

const VALID_ROLES: [&str; 2] = ["supplier_self", "buyer"];
const VALID_FORMATS: [&str; 5] = ["anthropic", "openai", "gemini", "api", "all"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AfoKeyMetaError {
    pub status: u16,
    pub code: &'static str,
    pub message: String,
}

impl AfoKeyMetaError {
    pub fn new(status: u16, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }
}

fn clean_str(v: Option<&Value>, max_len: usize) -> Result<Option<String>, ()> {
    let Some(v) = v else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    let raw = match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => return Err(()),
    };
    let cleaned: String = raw
        .chars()
        .filter(|c| !matches!(*c as u32, 0x00..=0x1f | 0x7f))
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    Ok(Some(trimmed.chars().take(max_len).collect()))
}

pub fn afo_buyer_owner_id(afo_user_id: &str) -> Option<String> {
    let uid = clean_str(Some(&json!(afo_user_id)), 128).ok().flatten()?;
    Some(format!("{AFO_BUYER_OWNER_PREFIX}{uid}"))
}

pub fn is_afo_buyer_owner_id(owner_id: &str) -> bool {
    owner_id.starts_with(AFO_BUYER_OWNER_PREFIX)
}

fn now_iso() -> String {
    crate::jscompat_local::iso_from_ms(crate::jscompat_local::now_ms())
}

pub fn sanitize_stored_meta(raw: Option<&Value>) -> Option<Value> {
    let obj = raw?.as_object()?;
    let role_raw = clean_str(obj.get("role").or_else(|| obj.get("afo_key_role")), 32)
        .ok()
        .flatten()?;
    let role = role_raw.to_ascii_lowercase();
    if !VALID_ROLES.contains(&role.as_str()) {
        return None;
    }
    let afo_user_id = clean_str(obj.get("afo_user_id").or_else(|| obj.get("user_id")), 128)
        .ok()
        .flatten();
    let format = clean_str(obj.get("format"), 32)
        .ok()
        .flatten()
        .map(|s| s.to_ascii_lowercase())
        .filter(|s| VALID_FORMATS.contains(&s.as_str()));
    let exclude_from_consumption = obj
        .get("exclude_from_consumption")
        .and_then(Value::as_bool)
        .unwrap_or(role == "supplier_self");
    let dynamic_afo_pool = obj
        .get("dynamic_afo_pool")
        .and_then(Value::as_bool)
        .unwrap_or(role == "buyer");
    let updated_at = clean_str(obj.get("updated_at"), 64)
        .ok()
        .flatten()
        .unwrap_or_else(now_iso);
    Some(json!({
        "role": role,
        "afo_user_id": afo_user_id,
        "exclude_from_consumption": exclude_from_consumption,
        "format": format,
        "dynamic_afo_pool": dynamic_afo_pool,
        "updated_at": updated_at,
    }))
}

#[derive(Clone, Debug)]
pub struct ParsedAfoKeyMeta {
    pub present: bool,
    pub clear: bool,
    pub meta: Option<Value>,
}

pub fn parse_afo_key_meta_input(
    body: &Value,
    existing: Option<&Value>,
    default_user_id: Option<&str>,
) -> Result<ParsedAfoKeyMeta, AfoKeyMetaError> {
    let Some(obj) = body.as_object() else {
        return Ok(ParsedAfoKeyMeta {
            present: false,
            clear: false,
            meta: existing.cloned(),
        });
    };
    let has_any = obj.contains_key("afo_key_role")
        || obj.contains_key("afo_user_id")
        || obj.contains_key("exclude_from_consumption")
        || obj.contains_key("format")
        || obj.contains_key("dynamic_afo_pool");
    if !has_any {
        return Ok(ParsedAfoKeyMeta {
            present: false,
            clear: false,
            meta: existing.cloned(),
        });
    }

    let mut role = existing
        .and_then(|e| e.get("role"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    if let Some(raw_role_val) = obj.get("afo_key_role") {
        let raw_role = clean_str(Some(raw_role_val), 32).map_err(|_| {
            AfoKeyMetaError::new(
                400,
                "invalid_afo_key_role",
                "afo_key_role must be 'supplier_self' or 'buyer'",
            )
        })?;
        let Some(raw_role) = raw_role else {
            return Ok(ParsedAfoKeyMeta {
                present: true,
                clear: true,
                meta: None,
            });
        };
        let lower = raw_role.to_ascii_lowercase();
        if !VALID_ROLES.contains(&lower.as_str()) {
            return Err(AfoKeyMetaError::new(
                400,
                "invalid_afo_key_role",
                "afo_key_role must be 'supplier_self' or 'buyer'",
            ));
        }
        role = Some(lower);
    }
    let Some(role) = role else {
        return Err(AfoKeyMetaError::new(
            400,
            "invalid_afo_key_role",
            "afo_key_role is required when setting AFO key metadata",
        ));
    };

    let mut afo_user_id = existing
        .and_then(|e| e.get("afo_user_id"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| default_user_id.and_then(|u| clean_str(Some(&json!(u)), 128).ok().flatten()));
    if let Some(v) = obj.get("afo_user_id") {
        let parsed = clean_str(Some(v), 128).map_err(|_| {
            AfoKeyMetaError::new(400, "invalid_afo_key_meta", "afo_user_id must be a string")
        })?;
        afo_user_id = parsed;
    }

    let mut format = existing
        .and_then(|e| e.get("format"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    if let Some(v) = obj.get("format") {
        if v.is_null() || v.as_str() == Some("") {
            format = None;
        } else {
            let parsed = clean_str(Some(v), 32)
                .ok()
                .flatten()
                .map(|s| s.to_ascii_lowercase());
            match parsed {
                Some(ref f) if VALID_FORMATS.contains(&f.as_str()) => format = Some(f.clone()),
                _ => {
                    return Err(AfoKeyMetaError::new(
                        400,
                        "invalid_afo_key_meta",
                        "format must be one of anthropic, openai, gemini, api, all",
                    ));
                }
            }
        }
    }

    let mut exclude_from_consumption = existing
        .and_then(|e| e.get("exclude_from_consumption"))
        .and_then(Value::as_bool)
        .unwrap_or(role == "supplier_self");
    if let Some(v) = obj.get("exclude_from_consumption") {
        let Some(b) = v.as_bool() else {
            return Err(AfoKeyMetaError::new(
                400,
                "invalid_afo_key_meta",
                "exclude_from_consumption must be a boolean",
            ));
        };
        exclude_from_consumption = b;
    }

    let mut dynamic_afo_pool = existing
        .and_then(|e| e.get("dynamic_afo_pool"))
        .and_then(Value::as_bool)
        .unwrap_or(role == "buyer");
    if let Some(v) = obj.get("dynamic_afo_pool") {
        let Some(b) = v.as_bool() else {
            return Err(AfoKeyMetaError::new(
                400,
                "invalid_afo_key_meta",
                "dynamic_afo_pool must be a boolean",
            ));
        };
        dynamic_afo_pool = b;
    }

    Ok(ParsedAfoKeyMeta {
        present: true,
        clear: false,
        meta: Some(json!({
            "role": role,
            "afo_user_id": afo_user_id,
            "exclude_from_consumption": exclude_from_consumption,
            "format": format,
            "dynamic_afo_pool": dynamic_afo_pool,
            "updated_at": now_iso(),
        })),
    })
}

/// Reconcile `format="api"` with `category` so callers never create a deadlocked key
/// (`format="api"` paired with `category="oauth"`).
pub fn reconcile_afo_format_category(
    format: Option<&Value>,
    existing_format: Option<&str>,
    has_format: bool,
    category: Option<&Value>,
    has_category: bool,
    current_category: Option<&str>,
) -> Result<(Option<String>, bool), AfoKeyMetaError> {
    let effective_format = if has_format {
        format
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase)
    } else {
        existing_format
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase)
    };
    let normalized_cat = if has_category {
        category
            .and_then(|v| match v {
                Value::String(s) => Some(s.trim().to_ascii_lowercase()),
                Value::Null => None,
                other => Some(other.to_string().trim().to_ascii_lowercase()),
            })
            .filter(|s| !s.is_empty())
    } else {
        None
    };

    if effective_format.as_deref() == Some("api") {
        if normalized_cat.as_deref() == Some("oauth") {
            return Err(AfoKeyMetaError::new(
                400,
                "invalid_afo_key_meta",
                "format=\"api\" is incompatible with category=\"oauth\"",
            ));
        }
        if !has_category {
            return Ok((Some("api".to_owned()), true));
        }
        return Ok((
            normalized_cat
                .or_else(|| current_category.map(str::to_owned))
                .or_else(|| Some("api".to_owned())),
            false,
        ));
    }
    Ok((
        if has_category {
            normalized_cat
        } else {
            current_category.map(str::to_owned)
        },
        false,
    ))
}

/// Attach `afo_meta`, `afo_key_role`, `afo_user_id`, `exclude_from_consumption`, and `format`
/// onto a serialized API key view object (`attachAfoKeyMeta`).
pub fn attach_afo_key_meta(mut view: Value, meta: Option<&Value>) -> Value {
    let normalized = sanitize_stored_meta(meta);
    if let Some(m) = view.as_object_mut() {
        m.insert("afo_meta".into(), normalized.clone().unwrap_or(Value::Null));
        m.insert(
            "afo_key_role".into(),
            normalized
                .as_ref()
                .and_then(|n| n.get("role").cloned())
                .unwrap_or(Value::Null),
        );
        m.insert(
            "afo_user_id".into(),
            normalized
                .as_ref()
                .and_then(|n| n.get("afo_user_id").cloned())
                .unwrap_or(Value::Null),
        );
        m.insert(
            "exclude_from_consumption".into(),
            json!(
                normalized
                    .as_ref()
                    .and_then(|n| n.get("exclude_from_consumption"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            ),
        );
        m.insert(
            "format".into(),
            normalized
                .as_ref()
                .and_then(|n| n.get("format").cloned())
                .unwrap_or(Value::Null),
        );
    }
    view
}

/// Persistent `settings['afo_key_meta']` + `settings['afo_key_meta_archive']` store.
///
/// Serializes concurrent in-process writers with `tokio::sync::Mutex`, uses PostgreSQL
/// advisory-locked transactions (`SELECT ... FOR UPDATE`) when a `vm2_store::Store` is supplied,
/// never silently collapses read errors into empty maps, and awaits the post-commit async hook
/// (`RuntimeViewStore::refresh_afo_runtime_from_db`) before returning so buyer scopes have
/// read-after-write visibility.
pub struct AfoKeyMetaStore {
    settings: Arc<dyn SettingsStore>,
    on_change: Option<AfoMetaChangeHook>,
    lock: Mutex<()>,
}

fn parse_settings_map_strict(raw: Option<&str>, key: &str) -> Result<Map<String, Value>, String> {
    let Some(s) = raw else {
        return Ok(Map::new());
    };
    if s.trim().is_empty() || s.trim() == "null" {
        return Ok(Map::new());
    }
    match serde_json::from_str::<Value>(s) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(Value::Null) => Ok(Map::new()),
        Ok(_) => Err(format!("settings[{key}] is not a JSON object")),
        Err(e) => Err(format!("settings[{key}] JSON parse failed: {e}")),
    }
}

fn trim_archive_map(mut arch: Map<String, Value>) -> Map<String, Value> {
    if arch.len() <= MAX_ARCHIVE_ENTRIES {
        return arch;
    }
    let mut entries: Vec<(String, Value)> = arch.into_iter().collect();
    entries.sort_by(|a, b| {
        let ts = |v: &Value| {
            v.get("deleted_at")
                .or_else(|| v.get("updated_at"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        };
        ts(&b.1).cmp(&ts(&a.1))
    });
    entries.truncate(MAX_ARCHIVE_ENTRIES);
    arch = entries.into_iter().collect();
    arch
}

async fn pg_load_locked_maps(
    tx: &tokio_postgres::Transaction<'_>,
) -> Result<(Map<String, Value>, Map<String, Value>), String> {
    tx.execute(
        "SELECT pg_advisory_xact_lock($1)",
        &[&PG_AFO_KEY_META_LOCK_ID],
    )
    .await
    .map_err(|e| format!("afo_key_meta advisory lock failed: {e}"))?;
    let rows = tx
        .query(
            "SELECT key, value FROM settings WHERE key IN ($1, $2) FOR UPDATE",
            &[&AFO_KEY_META_KEY, &AFO_KEY_META_ARCHIVE_KEY],
        )
        .await
        .map_err(|e| format!("afo_key_meta read failed: {e}"))?;
    let mut active_raw: Option<String> = None;
    let mut arch_raw: Option<String> = None;
    for r in rows {
        let k: String = r.try_get("key").map_err(|e| e.to_string())?;
        let v: Option<String> = r.try_get("value").map_err(|e| e.to_string())?;
        if k == AFO_KEY_META_KEY {
            active_raw = v;
        } else if k == AFO_KEY_META_ARCHIVE_KEY {
            arch_raw = v;
        }
    }
    let active = parse_settings_map_strict(active_raw.as_deref(), AFO_KEY_META_KEY)?;
    let arch = parse_settings_map_strict(arch_raw.as_deref(), AFO_KEY_META_ARCHIVE_KEY)?;
    Ok((active, arch))
}

async fn pg_upsert_setting_tx(
    tx: &tokio_postgres::Transaction<'_>,
    key: &str,
    map: &Map<String, Value>,
    now_iso: &str,
) -> Result<(), String> {
    let serialized = serde_json::to_string(&Value::Object(map.clone()))
        .map_err(|e| format!("serialize settings[{key}] failed: {e}"))?;
    tx.execute(
        "INSERT INTO settings (key, value, updated_at) VALUES ($1, $2, $3) \
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = EXCLUDED.updated_at",
        &[&key, &serialized, &now_iso],
    )
    .await
    .map_err(|e| format!("upsert settings[{key}] failed: {e}"))?;
    Ok(())
}

impl AfoKeyMetaStore {
    pub fn new(settings: Arc<dyn SettingsStore>, on_change: Option<AfoMetaChangeHook>) -> Self {
        Self {
            settings,
            on_change,
            lock: Mutex::new(()),
        }
    }

    pub async fn lock_meta(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.lock.lock().await
    }

    /// Lock `afo_key_meta` directly in PG (`PG_AFO_KEY_META_LOCK_ID` + `settings FOR UPDATE`)
    /// inside an open write transaction and return the authoritative entry for `key_id` (`P1-F`).
    /// Never reads stale cached settings!
    pub async fn load_locked_entry_in_tx(
        &self,
        tx: &tokio_postgres::Transaction<'_>,
        key_id: &str,
    ) -> Result<Option<Value>, String> {
        let id = key_id.trim();
        if id.is_empty() {
            return Ok(None);
        }
        let (active, _arch) = pg_load_locked_maps(tx).await?;
        Ok(sanitize_stored_meta(active.get(id)))
    }

    async fn notify_changed(&self) -> Result<(), String> {
        if let Some(cb) = &self.on_change {
            cb().await?;
        }
        Ok(())
    }

    /// Apply `afo_key_meta` mutation inside an existing PG transaction (P1-G).
    ///
    /// Acquires the advisory lock + `SELECT ... FOR UPDATE` on `settings`, verifies the target
    /// `api_keys` row still exists (`deleted_at IS NULL`) inside the same transaction so a
    /// delayed PATCH can NEVER resurrect metadata or erase `afo_key_meta_archive` for a deleted
    /// key, and stages updates atomically alongside key + pool-binding mutations.
    pub async fn apply_meta_in_tx(
        &self,
        tx: &tokio_postgres::Transaction<'_>,
        key_id: &str,
        op: AfoMetaTxOp<'_>,
        now: &str,
    ) -> Result<Option<Value>, String> {
        let id = key_id.trim();
        if id.is_empty() {
            return Ok(None);
        }
        let exists = tx
            .query_opt(
                "SELECT 1 FROM api_keys WHERE id = $1 AND deleted_at IS NULL FOR SHARE",
                &[&id],
            )
            .await
            .map_err(|e| format!("afo_key_meta check api_key failed: {e}"))?;
        if exists.is_none() {
            return Err("api_key_not_found".to_owned());
        }
        let (mut active, mut arch) = pg_load_locked_maps(tx).await?;
        match op {
            AfoMetaTxOp::Set(meta) => {
                let mut merged = meta.as_object().cloned().unwrap_or_default();
                merged.insert("updated_at".into(), json!(now));
                let Some(normalized) = sanitize_stored_meta(Some(&Value::Object(merged))) else {
                    if active.remove(id).is_some() {
                        pg_upsert_setting_tx(tx, AFO_KEY_META_KEY, &active, now).await?;
                    }
                    return Ok(None);
                };
                active.insert(id.to_owned(), normalized.clone());
                pg_upsert_setting_tx(tx, AFO_KEY_META_KEY, &active, now).await?;
                if arch.remove(id).is_some() {
                    pg_upsert_setting_tx(tx, AFO_KEY_META_ARCHIVE_KEY, &arch, now).await?;
                }
                Ok(Some(normalized))
            }
            AfoMetaTxOp::Remove => {
                if active.remove(id).is_some() {
                    pg_upsert_setting_tx(tx, AFO_KEY_META_KEY, &active, now).await?;
                }
                Ok(None)
            }
        }
    }

    /// Publish canonical post-commit cache invalidations (`apikey:`, `apikey:auth:`,
    /// `entity:api_key`, `api_key_pool_bindings`, `afo:`, and settings keys) BEFORE executing the
    /// fallible runtime refresh barrier (`P1-12`), so even an HTTP 500 refresh failure cannot leave
    /// deleted/modified keys usable in auth L1/L2 caches!
    pub async fn finish_pg_mutation(
        &self,
        store: &vm2_store::Store,
        notify: bool,
    ) -> Result<(), String> {
        store.api_keys().mark_structural_change();
        store
            .cache()
            .invalidate(vm2_store::cache::Invalidation::keys([
                format!("{}{AFO_KEY_META_KEY}", vm2_store::cache::SETTING_PREFIX),
                format!(
                    "{}{AFO_KEY_META_ARCHIVE_KEY}",
                    vm2_store::cache::SETTING_PREFIX
                ),
            ]));
        store
            .cache()
            .invalidate(vm2_store::cache::Invalidation::prefixes([
                vm2_store::cache::APIKEY_PREFIX,
                vm2_store::cache::APIKEY_AUTH_PREFIX,
                "entity:api_key",
                "api_key_pool_bindings",
                "afo:",
            ]));
        if notify {
            self.notify_changed().await?;
        }
        Ok(())
    }

    async fn read_map(&self, key: &str) -> Result<Map<String, Value>, String> {
        match self.settings.get(key).await {
            Ok(Some(Value::Object(m))) => Ok(m),
            Ok(None) | Ok(Some(Value::Null)) => Ok(Map::new()),
            Ok(Some(_)) => Err(format!("settings[{key}] is not a JSON object")),
            Err(e) => Err(format!("read settings[{key}] failed: {e}")),
        }
    }

    async fn write_map(&self, key: &str, map: Map<String, Value>) -> Result<(), String> {
        let now = now_iso();
        self.settings
            .set(key, &Value::Object(map), &now)
            .await
            .map_err(|e| format!("write settings[{key}] failed: {e}"))
    }

    pub async fn get(&self, key_id: &str) -> Result<Option<Value>, String> {
        let id = key_id.trim();
        if id.is_empty() {
            return Ok(None);
        }
        let all = self.read_map(AFO_KEY_META_KEY).await?;
        Ok(sanitize_stored_meta(all.get(id)))
    }

    pub async fn get_all_map(
        &self,
        include_archived: bool,
    ) -> Result<HashMap<String, Value>, String> {
        let mut out = HashMap::new();
        if include_archived {
            let arch = self.read_map(AFO_KEY_META_ARCHIVE_KEY).await?;
            for (id, raw) in arch {
                if let Some(mut norm) = sanitize_stored_meta(Some(&raw)) {
                    if let Some(m) = norm.as_object_mut() {
                        m.insert("archived".into(), json!(true));
                        if let Some(del) = clean_str(raw.get("deleted_at"), 64).ok().flatten() {
                            m.insert("deleted_at".into(), json!(del));
                        }
                    }
                    out.insert(id, norm);
                }
            }
        }
        let all = self.read_map(AFO_KEY_META_KEY).await?;
        for (id, raw) in all {
            if let Some(norm) = sanitize_stored_meta(Some(&raw)) {
                out.insert(id, norm);
            }
        }
        Ok(out)
    }

    /// Serialized `SettingsStore`-backed set (for unit tests without a live PG handle).
    pub async fn set(&self, key_id: &str, meta: &Value) -> Result<Option<Value>, String> {
        let id = key_id.trim();
        if id.is_empty() {
            return Ok(None);
        }
        let mut merged = meta.as_object().cloned().unwrap_or_default();
        merged.insert("updated_at".into(), json!(now_iso()));
        let Some(normalized) = sanitize_stored_meta(Some(&Value::Object(merged))) else {
            return self.remove(id).await;
        };
        {
            let _g = self.lock.lock().await;
            let mut all = self.read_map(AFO_KEY_META_KEY).await?;
            let mut arch = self.read_map(AFO_KEY_META_ARCHIVE_KEY).await?;
            all.insert(id.to_owned(), normalized.clone());
            self.write_map(AFO_KEY_META_KEY, all).await?;
            if arch.remove(id).is_some() {
                self.write_map(AFO_KEY_META_ARCHIVE_KEY, arch).await?;
            }
        }
        self.notify_changed().await?;
        Ok(Some(normalized))
    }

    /// Transactional PG set (`SELECT ... FOR UPDATE` + advisory lock + `api_keys` existence check)
    /// with cache invalidation and synchronous local runtime refresh barrier.
    pub async fn set_pg(
        &self,
        store: &vm2_store::Store,
        key_id: &str,
        meta: &Value,
    ) -> Result<Option<Value>, String> {
        let id = key_id.trim();
        if id.is_empty() {
            return Ok(None);
        }
        let now = now_iso();
        let saved = {
            let _g = self.lock.lock().await;
            let mut conn = store
                .db()
                .heavy()
                .await
                .map_err(|e| format!("afo_key_meta db connect failed: {e}"))?;
            let tx = conn
                .transaction()
                .await
                .map_err(|e| format!("afo_key_meta begin tx failed: {e}"))?;
            let res = self
                .apply_meta_in_tx(&tx, id, AfoMetaTxOp::Set(meta), &now)
                .await?;
            tx.commit()
                .await
                .map_err(|e| format!("afo_key_meta commit failed: {e}"))?;
            res
        };
        self.finish_pg_mutation(store, true).await?;
        Ok(saved)
    }

    pub async fn remove(&self, key_id: &str) -> Result<Option<Value>, String> {
        let id = key_id.trim();
        if id.is_empty() {
            return Ok(None);
        }
        let mut changed = false;
        {
            let _g = self.lock.lock().await;
            let mut all = self.read_map(AFO_KEY_META_KEY).await?;
            if all.remove(id).is_some() {
                self.write_map(AFO_KEY_META_KEY, all).await?;
                changed = true;
            }
        }
        if changed {
            self.notify_changed().await?;
        }
        Ok(None)
    }

    pub async fn remove_pg(
        &self,
        store: &vm2_store::Store,
        key_id: &str,
    ) -> Result<Option<Value>, String> {
        let id = key_id.trim();
        if id.is_empty() {
            return Ok(None);
        }
        let now = now_iso();
        {
            let _g = self.lock.lock().await;
            let mut conn = store
                .db()
                .heavy()
                .await
                .map_err(|e| format!("afo_key_meta db connect failed: {e}"))?;
            let tx = conn
                .transaction()
                .await
                .map_err(|e| format!("afo_key_meta begin tx failed: {e}"))?;
            let _ = self
                .apply_meta_in_tx(&tx, id, AfoMetaTxOp::Remove, &now)
                .await?;
            tx.commit()
                .await
                .map_err(|e| format!("afo_key_meta commit failed: {e}"))?;
        }
        self.finish_pg_mutation(store, true).await?;
        Ok(None)
    }

    /// Archive active key metadata on key deletion into `settings['afo_key_meta_archive']`
    /// (capped at `MAX_ARCHIVE_ENTRIES = 5000`, newest first).
    pub async fn archive(&self, key_id: &str) -> Result<(), String> {
        let id = key_id.trim();
        if id.is_empty() {
            return Ok(());
        }
        {
            let _g = self.lock.lock().await;
            let mut all = self.read_map(AFO_KEY_META_KEY).await?;
            let Some(raw) = all.remove(id) else {
                return Ok(());
            };
            let mut arch = self.read_map(AFO_KEY_META_ARCHIVE_KEY).await?;
            if let Some(mut normalized) = sanitize_stored_meta(Some(&raw)) {
                if let Some(m) = normalized.as_object_mut() {
                    m.insert("deleted_at".into(), json!(now_iso()));
                }
                arch.insert(id.to_owned(), normalized);
                arch = trim_archive_map(arch);
                // Write archive BEFORE removing from active so billing attribution is never lost.
                self.write_map(AFO_KEY_META_ARCHIVE_KEY, arch).await?;
            }
            self.write_map(AFO_KEY_META_KEY, all).await?;
        }
        self.notify_changed().await?;
        Ok(())
    }

    /// Atomically delete `api_keys` row AND archive `afo_key_meta[id]` -> `afo_key_meta_archive[id]`
    /// inside a single PostgreSQL transaction, then invalidate caches and synchronously refresh
    /// the local AFO runtime snapshot (propagating refresh barrier failures).
    pub async fn delete_key_and_archive_pg(
        &self,
        store: &vm2_store::Store,
        key_id: &str,
    ) -> Result<bool, String> {
        let id = key_id.trim();
        if id.is_empty() {
            return Ok(false);
        }
        let now = now_iso();
        let deleted = {
            let _g = self.lock.lock().await;
            let mut conn = store
                .db()
                .heavy()
                .await
                .map_err(|e| format!("afo delete_key db connect failed: {e}"))?;
            let tx = conn
                .transaction()
                .await
                .map_err(|e| format!("afo delete_key begin tx failed: {e}"))?;
            let n = tx
                .execute("DELETE FROM api_keys WHERE id = $1", &[&id])
                .await
                .map_err(|e| format!("delete api_keys failed: {e}"))?;
            if n == 0 {
                let _ = tx.rollback().await;
                return Ok(false);
            }
            let _ = tx
                .execute(
                    "DELETE FROM api_key_pool_bindings WHERE api_key_id = $1",
                    &[&id],
                )
                .await;
            let (mut active, mut arch) = pg_load_locked_maps(&tx).await?;
            if let Some(raw) = active.remove(id) {
                if let Some(mut normalized) = sanitize_stored_meta(Some(&raw)) {
                    if let Some(m) = normalized.as_object_mut() {
                        m.insert("deleted_at".into(), json!(now));
                    }
                    arch.insert(id.to_owned(), normalized);
                    arch = trim_archive_map(arch);
                    pg_upsert_setting_tx(&tx, AFO_KEY_META_ARCHIVE_KEY, &arch, &now).await?;
                }
                pg_upsert_setting_tx(&tx, AFO_KEY_META_KEY, &active, &now).await?;
            }
            tx.commit()
                .await
                .map_err(|e| format!("afo delete_key commit failed: {e}"))?;
            true
        };
        if deleted {
            self.finish_pg_mutation(store, true).await?;
        }
        Ok(deleted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_reconcile_afo_key_meta_matches_node_rules() {
        let buyer = parse_afo_key_meta_input(
            &json!({ "afo_key_role": "buyer", "afo_user_id": "u-123", "format": "api" }),
            None,
            None,
        )
        .unwrap();
        assert!(buyer.present);
        let m = buyer.meta.unwrap();
        assert_eq!(m["role"], json!("buyer"));
        assert_eq!(m["afo_user_id"], json!("u-123"));
        assert_eq!(m["exclude_from_consumption"], json!(false));
        assert_eq!(m["dynamic_afo_pool"], json!(true));

        let (cat, auto) =
            reconcile_afo_format_category(Some(&json!("api")), None, true, None, false, None)
                .unwrap();
        assert_eq!(cat.as_deref(), Some("api"));
        assert!(auto);

        let err = reconcile_afo_format_category(
            Some(&json!("api")),
            None,
            true,
            Some(&json!("oauth")),
            true,
            None,
        )
        .unwrap_err();
        assert_eq!(err.code, "invalid_afo_key_meta");
        assert_eq!(
            afo_buyer_owner_id("u-123").as_deref(),
            Some("afo-buyer:u-123")
        );
    }
}
