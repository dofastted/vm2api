use super::GatewayAuthStore;
use crate::config::{PanelAdminConfig, PanelSessionStoreMode};
use crate::crypto::{constant_time_eq, sha256_hex};
use crate::error::StoreError;
use crate::models::ApiKeyAuthRecord;
use compact_str::CompactString;
use serde::Deserialize;
use std::collections::HashMap;
#[cfg(not(unix))]
use std::time::SystemTime;

pub const MASTER_API_KEY_ID: &str = "__master__";
pub const PANEL_SESSION_KEY_PREFIX: &str = "__panel:";
pub const PANEL_TOKEN_PREFIX: &str = "kin-panel-";

pub fn is_synthetic_auth_key_id(key_id: &str) -> bool {
    key_id == MASTER_API_KEY_ID || key_id.starts_with(PANEL_SESSION_KEY_PREFIX)
}

const PANEL_SESSION_REDIS_KEY_PREFIX: &str = "session:panel:";

pub fn resolve_master_api_key(explicit: Option<&str>) -> Option<String> {
    if let Some(s) = explicit {
        let trimmed = s.trim();
        return if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        };
    }
    for env_key in ["VM2API_API_KEY", "KIN_API_KEY"] {
        if let Ok(val) = std::env::var(env_key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

#[derive(Clone, Debug, Deserialize)]
pub(super) struct PanelSessionEntry {
    #[serde(default, alias = "username")]
    pub(super) user: String,
    #[serde(default)]
    pub(super) role: Option<String>,
    #[serde(default, alias = "userId")]
    pub(super) user_id: Option<serde_json::Value>,
    #[serde(default)]
    pub(super) buyer: Option<serde_json::Value>,
    #[serde(default)]
    pub(super) exp: f64,
}

fn json_id_to_non_empty_string(val: &serde_json::Value) -> Option<String> {
    match val {
        serde_json::Value::String(s) if !s.is_empty() => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

impl PanelSessionEntry {
    fn is_active_at(&self, now_ms: u64) -> bool {
        self.exp.is_finite() && self.exp > now_ms as f64
    }

    fn bound_user_id(&self) -> Option<String> {
        if let Some(uid) = self.user_id.as_ref().and_then(json_id_to_non_empty_string) {
            return Some(uid);
        }
        self.buyer
            .as_ref()
            .and_then(serde_json::Value::as_object)
            .and_then(|obj| obj.get("id"))
            .and_then(json_id_to_non_empty_string)
    }
}

#[derive(Clone, Debug)]
pub(super) struct PanelUserRow {
    pub(super) id: String,
    pub(super) role: Option<String>,
    pub(super) status: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct ResolvedPanelSubject {
    pub(super) user: String,
    pub(super) role: String,
}

enum PanelSessionLookup {
    Hit(PanelSessionEntry),
    Expired,
    Miss,
}

/// Fail-closed: rejects deleted/disabled users and user_id mismatches; allows None only for unbound env-admin.
pub(super) fn resolve_active_panel_session_subject(
    entry: &PanelSessionEntry,
    user_row: Option<&PanelUserRow>,
    configured_admin: &PanelAdminConfig,
) -> Option<ResolvedPanelSubject> {
    let user = entry.user.trim();
    if user.is_empty() {
        return None;
    }
    let entry_role = entry
        .role
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let bound_id = entry.bound_user_id();
    if let Some(rec) = user_row {
        if rec.status.as_deref() != Some("active") {
            return None;
        }
        if let Some(ref bid) = bound_id {
            if !rec.id.is_empty() && rec.id != *bid {
                return None;
            }
        }
        let role = rec
            .role
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(entry_role)
            .unwrap_or("user");
        return Some(ResolvedPanelSubject {
            user: user.to_owned(),
            role: role.to_owned(),
        });
    }
    let is_env_admin = configured_admin.password_configured
        && !configured_admin.username.is_empty()
        && user == configured_admin.username
        && entry_role.is_none_or(|r| r == "admin")
        && bound_id.is_none();
    if !is_env_admin {
        return None;
    }
    Some(ResolvedPanelSubject {
        user: user.to_owned(),
        role: "admin".to_owned(),
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileStatSig {
    len: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    mtime: i64,
    #[cfg(unix)]
    mtime_nsec: i64,
    #[cfg(unix)]
    ctime: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
    #[cfg(not(unix))]
    modified: Option<SystemTime>,
}

impl FileStatSig {
    fn from_metadata(meta: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                len: meta.len(),
                ino: meta.ino(),
                mtime: meta.mtime(),
                mtime_nsec: meta.mtime_nsec(),
                ctime: meta.ctime(),
                ctime_nsec: meta.ctime_nsec(),
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                len: meta.len(),
                modified: meta.modified().ok(),
            }
        }
    }
}

#[derive(Default)]
pub(super) struct PanelSessionsCache {
    sig: Option<FileStatSig>,
    entries: HashMap<String, PanelSessionEntry>,
}

pub fn resolve_api_key_hash_secret(explicit: Option<&str>) -> String {
    if let Some(s) = explicit.filter(|s| !s.is_empty()) {
        return s.to_string();
    }
    for env_key in [
        "VM2API_API_KEY_HASH_SECRET",
        "KIN_API_KEY_HASH_SECRET",
        "VM2API_DB_SECRET",
        "KIN_DB_SECRET",
        "VM2API_API_KEY",
        "KIN_API_KEY",
    ] {
        if let Ok(val) = std::env::var(env_key) {
            if !val.is_empty() {
                return val;
            }
        }
    }
    "kin-development-api-key-hash-secret".to_string()
}

impl GatewayAuthStore {
    pub(super) fn verify_master_api_key(&self, raw_key: &str) -> Option<ApiKeyAuthRecord> {
        let expected = self.master_api_key.as_deref()?;
        if expected.is_empty() || !constant_time_eq(expected, raw_key) {
            return None;
        }
        Some(ApiKeyAuthRecord {
            key_mode: crate::KeyMode::Standard,
            id: CompactString::const_new(MASTER_API_KEY_ID),
            key_hash: CompactString::from(sha256_hex(raw_key.as_bytes())),
            owner_id: None,
            role: CompactString::const_new("master"),
            status: CompactString::const_new("active"),
            rate_multiplier: 1.0,
            ..ApiKeyAuthRecord::default()
        })
    }

    pub(super) fn lookup_legacy_panel_session_file(
        &self,
        token_hash: &str,
        now_ms: u64,
    ) -> Option<PanelSessionEntry> {
        let path = self.panel_sessions_file.as_ref()?;
        let mut cache = self.panel_sessions_cache.lock();
        match std::fs::metadata(path) {
            Ok(meta) => {
                let sig = FileStatSig::from_metadata(&meta);
                if cache.sig != Some(sig) {
                    if let Ok(content) = std::fs::read_to_string(path) {
                        if let Ok(raw_map) = serde_json::from_str::<
                            serde_json::Map<String, serde_json::Value>,
                        >(&content)
                        {
                            let mut next = HashMap::with_capacity(raw_map.len());
                            for (stored_key, val) in raw_map {
                                if let Ok(entry) = serde_json::from_value::<PanelSessionEntry>(val)
                                {
                                    if !entry.user.trim().is_empty() && entry.is_active_at(now_ms) {
                                        let key = if stored_key.starts_with(PANEL_TOKEN_PREFIX) {
                                            sha256_hex(stored_key.as_bytes())
                                        } else {
                                            stored_key
                                        };
                                        next.insert(key, entry);
                                    }
                                }
                            }
                            cache.entries = next;
                            cache.sig = Some(sig);
                        }
                    }
                }
            }
            Err(_) => {
                cache.entries.clear();
                cache.sig = None;
                return None;
            }
        }
        let entry = cache.entries.get(token_hash)?.clone();
        if !entry.is_active_at(now_ms) {
            cache.entries.remove(token_hash);
            return None;
        }
        Some(entry)
    }

    async fn read_panel_session_from_redis(
        &self,
        token_hash: &str,
        now_ms: u64,
    ) -> PanelSessionLookup {
        let Some(mut conn) = self.cache.state_redis_connection() else {
            return PanelSessionLookup::Miss;
        };
        let key = self
            .cache
            .redis_key(&format!("{PANEL_SESSION_REDIS_KEY_PREFIX}{token_hash}"));
        let raw: Option<Option<String>> = self
            .cache
            .state_redis_op(async { redis::cmd("GET").arg(&key).query_async(&mut conn).await })
            .await;
        let Some(Some(payload)) = raw else {
            return PanelSessionLookup::Miss;
        };
        match serde_json::from_str::<PanelSessionEntry>(&payload) {
            Ok(entry) if !entry.user.trim().is_empty() && entry.exp.is_finite() => {
                if entry.is_active_at(now_ms) {
                    PanelSessionLookup::Hit(entry)
                } else {
                    PanelSessionLookup::Expired
                }
            }
            Ok(_) => {
                tracing::warn!("ignoring malformed panel session entry in redis-state");
                PanelSessionLookup::Miss
            }
            Err(err) => {
                tracing::warn!(error = %err, "failed to decode panel session JSON from redis-state");
                PanelSessionLookup::Miss
            }
        }
    }

    async fn read_panel_session_from_pg(
        &self,
        token_hash: &str,
        now_ms: u64,
    ) -> PanelSessionLookup {
        let deadline = tokio::time::Instant::now() + crate::db::LOCKED_QUERY_TIMEOUT;
        let client = match tokio::time::timeout_at(deadline, self.db.pool().get()).await {
            Ok(Ok(c)) => crate::db::InUse::new(c),
            Ok(Err(err)) => {
                tracing::warn!(error = %err, "panel session PG fallback pool error");
                return PanelSessionLookup::Miss;
            }
            Err(_) => {
                tracing::warn!("panel session PG fallback pool checkout timed out");
                return PanelSessionLookup::Miss;
            }
        };
        let row = match tokio::time::timeout_at(
            deadline,
            client.query_opt(
                "SELECT username, role, user_id, buyer_json, \
                        ROUND(EXTRACT(EPOCH FROM expires_at) * 1000)::BIGINT AS exp_ms, \
                        (expires_at > NOW()) AS active \
                 FROM panel_sessions \
                 WHERE token_hash = $1",
                &[&token_hash],
            ),
        )
        .await
        {
            Ok(Ok(r)) => {
                drop(client.release());
                r
            }
            Ok(Err(err)) => {
                if err.code().map(|c| c.code()) != Some("42P01") {
                    tracing::warn!(error = %err, "panel session PG fallback query failed");
                }
                return PanelSessionLookup::Miss;
            }
            Err(_) => {
                tracing::warn!("panel session PG fallback query timed out");
                return PanelSessionLookup::Miss;
            }
        };
        let Some(row) = row else {
            return PanelSessionLookup::Miss;
        };
        let exp_ms: i64 = row.get(4);
        let active: bool = row.get(5);
        if !active || exp_ms <= 0 || (exp_ms as u64) <= now_ms {
            return PanelSessionLookup::Expired;
        }
        let user: String = row.get(0);
        if user.trim().is_empty() {
            return PanelSessionLookup::Miss;
        }
        let role: Option<String> = row.get(1);
        let user_id: Option<String> = row.get(2);
        let buyer_json: Option<String> = row.get(3);
        let buyer = buyer_json.as_deref().and_then(|raw| {
            if raw.is_empty() {
                None
            } else {
                serde_json::from_str::<serde_json::Value>(raw).ok()
            }
        });
        PanelSessionLookup::Hit(PanelSessionEntry {
            user,
            role,
            user_id: user_id.map(serde_json::Value::String),
            buyer,
            exp: exp_ms as f64,
        })
    }

    async fn load_panel_user_from_pg(
        &self,
        username: &str,
    ) -> Result<Option<PanelUserRow>, StoreError> {
        let deadline = tokio::time::Instant::now() + crate::db::LOCKED_QUERY_TIMEOUT;
        let client = tokio::time::timeout_at(deadline, self.db.pool().get())
            .await
            .map_err(|_| StoreError::Timeout("panel user PG checkout timed out".into()))?
            .map_err(|e| StoreError::Database(e.to_string()))?;
        let client = crate::db::InUse::new(client);
        let row = tokio::time::timeout_at(
            deadline,
            client.query_opt(
                "SELECT id, role, status \
                 FROM users \
                 WHERE LOWER(username) = LOWER($1) AND deleted_at IS NULL \
                 LIMIT 1",
                &[&username],
            ),
        )
        .await
        .map_err(|_| StoreError::Timeout("panel user PG query timed out".into()))?
        .map_err(|e| StoreError::Database(e.to_string()))?;
        drop(client.release());
        Ok(row.map(|r| PanelUserRow {
            id: r.get(0),
            role: r.get(1),
            status: r.get(2),
        }))
    }

    pub(super) async fn verify_panel_session(
        &self,
        raw_token: &str,
        now_ms: u64,
    ) -> Option<ApiKeyAuthRecord> {
        if !raw_token.starts_with(PANEL_TOKEN_PREFIX) {
            return None;
        }
        let token_hash = sha256_hex(raw_token.as_bytes());
        let entry = match self.panel_session_store_mode {
            PanelSessionStoreMode::File => {
                self.lookup_legacy_panel_session_file(&token_hash, now_ms)?
            }
            PanelSessionStoreMode::Redis => {
                match self
                    .read_panel_session_from_redis(&token_hash, now_ms)
                    .await
                {
                    PanelSessionLookup::Hit(e) => e,
                    PanelSessionLookup::Expired => return None,
                    PanelSessionLookup::Miss => {
                        match self.read_panel_session_from_pg(&token_hash, now_ms).await {
                            PanelSessionLookup::Hit(e) => e,
                            PanelSessionLookup::Expired => return None,
                            PanelSessionLookup::Miss => {
                                self.lookup_legacy_panel_session_file(&token_hash, now_ms)?
                            }
                        }
                    }
                }
            }
        };
        let user_trimmed = entry.user.trim();
        if user_trimmed.is_empty() {
            return None;
        }
        let user_row = match self.load_panel_user_from_pg(user_trimmed).await {
            Ok(row) => row,
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    user = user_trimmed,
                    "panel session active-user check failed; rejecting fail-closed"
                );
                return None;
            }
        };
        let subject =
            resolve_active_panel_session_subject(&entry, user_row.as_ref(), &self.panel_admin)?;
        let role = if subject.role.eq_ignore_ascii_case("admin")
            || subject.role.eq_ignore_ascii_case("super")
        {
            CompactString::const_new("master")
        } else {
            CompactString::const_new("panel_user")
        };
        Some(ApiKeyAuthRecord {
            key_mode: crate::KeyMode::Standard,
            id: CompactString::from(format!("{PANEL_SESSION_KEY_PREFIX}{}__", subject.user)),
            key_hash: CompactString::from(token_hash),
            owner_id: Some(CompactString::from(subject.user)),
            role,
            status: CompactString::const_new("active"),
            rate_multiplier: 1.0,
            ..ApiKeyAuthRecord::default()
        })
    }
}
