//! `users`. Port of `src/lib/db/repos/users-repo.mjs` (soft delete; `enabled` ⇔ status 'active').
//! Lookups by id / username are cached 15 s (`entity:user:id:` / `entity:user:name:`), including
//! "not found", exactly like the Node EntityCache.

use crate::Store;
use crate::cache::{Invalidation, USER_ID_PREFIX, USER_NAME_PREFIX};
use crate::error::Result;
use crate::jscompat_local::js_trim;
use serde::{Deserialize, Serialize};
use tokio_postgres::Row;

/// `rowToRec` shape.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UserRecord {
    pub id: String,
    pub email: String,
    pub username: String,
    pub password_hash: String,
    pub role: String,
    pub balance: f64,
    pub concurrency: i64,
    pub vm_create_quota: i64,
    pub status: String,
    pub enabled: bool,
    pub notes: String,
    pub last_login_at: Option<String>,
    pub last_active_at: Option<String>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
}

impl UserRecord {
    fn from_row(r: &Row) -> Self {
        let status: String = r.get("status");
        UserRecord {
            id: r.get("id"),
            email: r.get("email"),
            username: r.get("username"),
            password_hash: r.get("password_hash"),
            role: r.get("role"),
            balance: r.get("balance"),
            concurrency: r.get::<_, i32>("concurrency") as i64,
            vm_create_quota: r.get::<_, i32>("vm_create_quota") as i64,
            enabled: status == "active",
            status,
            notes: r.get("notes"),
            last_login_at: r.get("last_login_at"),
            last_active_at: r.get("last_active_at"),
            created_at: r.get("created_at"),
            updated_at: r.get("updated_at"),
        }
    }
}

/// Input for insert / full update (`valueForColumn` defaults applied).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct UserInput {
    pub id: String,
    pub email: Option<String>,
    pub username: String,
    pub password_hash: Option<String>,
    pub role: Option<String>,
    pub balance: Option<f64>,
    pub concurrency: Option<i64>,
    pub vm_create_quota: Option<i64>,
    pub status: Option<String>,
    /// Explicit boolean wins over `status`.
    pub enabled: Option<bool>,
    pub notes: Option<String>,
    pub last_login_at: Option<String>,
    pub last_active_at: Option<String>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
}

impl UserInput {
    fn email(&self) -> String {
        self.email
            .clone()
            .unwrap_or_else(|| format!("{}@panel.local", self.username))
    }
    fn status(&self) -> String {
        match self.enabled {
            Some(true) => "active".to_string(),
            Some(false) => "disabled".to_string(),
            None => self.status.clone().unwrap_or_else(|| "active".to_string()),
        }
    }
}

fn norm_username(u: &str) -> String {
    js_trim(u).to_lowercase()
}

pub struct UsersRepo {
    store: Store,
}

impl UsersRepo {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    fn invalidate(&self, id: Option<&str>, username: Option<&str>, prev_username: Option<&str>) {
        let mut keys = Vec::new();
        if let Some(id) = id.filter(|s| !s.is_empty()) {
            keys.push(format!("{USER_ID_PREFIX}{id}"));
        }
        let norm = username.map(norm_username).unwrap_or_default();
        if !norm.is_empty() {
            keys.push(format!("{USER_NAME_PREFIX}{norm}"));
        }
        let prev = prev_username.map(norm_username).unwrap_or_default();
        if !prev.is_empty() && prev != norm {
            keys.push(format!("{USER_NAME_PREFIX}{prev}"));
        }
        self.store.cache().invalidate(Invalidation::keys(keys));
    }

    async fn load_by_id(&self, id: &str) -> Result<Option<UserRecord>> {
        let c = self.store.db().hot().await?;
        let row = c
            .query_opt(
                "SELECT * FROM users WHERE id = $1 AND deleted_at IS NULL",
                &[&id],
            )
            .await?;
        Ok(row.as_ref().map(UserRecord::from_row))
    }

    async fn load_by_username(&self, username: &str) -> Result<Option<UserRecord>> {
        let c = self.store.db().hot().await?;
        let row = c
            .query_opt(
                "SELECT * FROM users WHERE LOWER(username) = LOWER($1) AND deleted_at IS NULL",
                &[&username],
            )
            .await?;
        Ok(row.as_ref().map(UserRecord::from_row))
    }

    pub async fn list(&self) -> Result<Vec<UserRecord>> {
        let c = self.store.db().heavy().await?;
        let rows = c
            .query(
                "SELECT * FROM users WHERE deleted_at IS NULL ORDER BY created_at, username",
                &[],
            )
            .await?;
        Ok(rows.iter().map(UserRecord::from_row).collect())
    }

    pub async fn get_by_id(&self, id: &str) -> Result<Option<UserRecord>> {
        if id.is_empty() {
            return Ok(None);
        }
        self.store
            .caches()
            .users_by_id
            .get_or_load(id, || self.load_by_id(id))
            .await
    }

    pub async fn get_by_username(&self, username: &str) -> Result<Option<UserRecord>> {
        let trimmed = js_trim(username);
        if trimmed.is_empty() {
            return Ok(None);
        }
        self.store
            .caches()
            .users_by_name
            .get_or_load(&norm_username(trimmed), || self.load_by_username(trimmed))
            .await
    }

    pub async fn insert(&self, rec: &UserInput) -> Result<Option<UserRecord>> {
        let c = self.store.db().write().await?;
        let row = c
            .query_opt(
                "INSERT INTO users (id, email, username, password_hash, role, balance, concurrency, vm_create_quota, \
                 status, notes, last_login_at, last_active_at, created_at, updated_at, deleted_at) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, NULL) RETURNING *",
                &[
                    &rec.id,
                    &rec.email(),
                    &rec.username,
                    &rec.password_hash,
                    &rec.role,
                    &rec.balance.unwrap_or(0.0),
                    &(rec.concurrency.unwrap_or(5) as i32),
                    &(rec.vm_create_quota.unwrap_or(0) as i32),
                    &rec.status(),
                    &rec.notes.clone().unwrap_or_default(),
                    &rec.last_login_at,
                    &rec.last_active_at,
                    &rec.created_at,
                    &rec.updated_at,
                ],
            )
            .await?;
        drop(c);
        self.invalidate(Some(&rec.id), Some(&rec.username), None);
        Ok(row.as_ref().map(UserRecord::from_row))
    }

    /// Full-row update (all columns except id / balance / deleted_at).
    pub async fn update(&self, rec: &UserInput) -> Result<Option<UserRecord>> {
        let prev = self.get_by_id(&rec.id).await?;
        let c = self.store.db().write().await?;
        let row = c
            .query_opt(
                "UPDATE users SET email = $1, username = $2, password_hash = $3, role = $4, concurrency = $5, \
                 vm_create_quota = $6, status = $7, notes = $8, last_login_at = $9, last_active_at = $10, \
                 created_at = $11, updated_at = $12 WHERE id = $13 AND deleted_at IS NULL RETURNING *",
                &[
                    &rec.email(),
                    &rec.username,
                    &rec.password_hash,
                    &rec.role,
                    &(rec.concurrency.unwrap_or(5) as i32),
                    &(rec.vm_create_quota.unwrap_or(0) as i32),
                    &rec.status(),
                    &rec.notes.clone().unwrap_or_default(),
                    &rec.last_login_at,
                    &rec.last_active_at,
                    &rec.created_at,
                    &rec.updated_at,
                    &rec.id,
                ],
            )
            .await?;
        drop(c);
        self.invalidate(
            Some(&rec.id),
            Some(&rec.username),
            prev.as_ref().map(|p| p.username.as_str()),
        );
        Ok(row.as_ref().map(UserRecord::from_row))
    }

    /// Record a sign-in time only.
    pub async fn touch_last_login(&self, id: &str, at: Option<&str>) -> Result<Option<UserRecord>> {
        if id.is_empty() {
            return Ok(None);
        }
        let at = at
            .map(str::to_string)
            .unwrap_or_else(|| self.store.now_iso());
        let prev = self.get_by_id(id).await?;
        let c = self.store.db().write().await?;
        let row = c
            .query_opt(
                "UPDATE users SET last_login_at = $1 WHERE id = $2 AND deleted_at IS NULL RETURNING *",
                &[&at, &id],
            )
            .await?;
        drop(c);
        let Some(row) = row else { return Ok(None) };
        let rec = UserRecord::from_row(&row);
        self.invalidate(
            Some(id),
            Some(&rec.username),
            prev.as_ref().map(|p| p.username.as_str()),
        );
        Ok(Some(rec))
    }

    /// Soft delete.
    pub async fn remove(&self, id: &str) -> Result<bool> {
        let prev = self.get_by_id(id).await?;
        let now = self.store.now_iso();
        let c = self.store.db().write().await?;
        let n = c
            .execute(
                "UPDATE users SET deleted_at = $1, updated_at = $2 WHERE id = $3 AND deleted_at IS NULL",
                &[&now, &now, &id],
            )
            .await?;
        drop(c);
        if n > 0 {
            self.invalidate(Some(id), prev.as_ref().map(|p| p.username.as_str()), None);
        }
        Ok(n > 0)
    }

    pub async fn count_enabled_role(&self, role: &str) -> Result<i64> {
        let c = self.store.db().hot().await?;
        let row = c
            .query_one(
                "SELECT COUNT(*)::int AS c FROM users WHERE role = $1 AND status = 'active' AND deleted_at IS NULL",
                &[&role],
            )
            .await?;
        Ok(row.get::<_, i32>(0) as i64)
    }

    /// Atomic balance credit/debit (negative delta = charge).
    pub async fn add_balance(&self, id: &str, delta: f64) -> Result<Option<UserRecord>> {
        let delta = if delta.is_finite() { delta } else { 0.0 };
        let prev = self.get_by_id(id).await?;
        let now = self.store.now_iso();
        let c = self.store.db().write().await?;
        let row = c
            .query_opt(
                "UPDATE users SET balance = balance + $1, updated_at = $2 WHERE id = $3 AND deleted_at IS NULL RETURNING *",
                &[&delta, &now, &id],
            )
            .await?;
        drop(c);
        self.invalidate(Some(id), prev.as_ref().map(|p| p.username.as_str()), None);
        Ok(row.as_ref().map(UserRecord::from_row))
    }
}
