use async_trait::async_trait;
use deadpool_postgres::Pool;
use parking_lot::Mutex;
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    Unavailable(String),
    Query(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::Unavailable(m) => write!(f, "store unavailable: {m}"),
            StoreError::Query(m) => write!(f, "store query failed: {m}"),
        }
    }
}

impl std::error::Error for StoreError {}

fn pg_err(e: impl std::fmt::Display) -> StoreError {
    StoreError::Query(e.to_string())
}

async fn pg_client(pool: &Pool) -> Result<deadpool_postgres::Object, StoreError> {
    pool.get()
        .await
        .map_err(|e| StoreError::Unavailable(e.to_string()))
}

#[async_trait]
pub trait SettingsStore: Send + Sync {
    async fn get(&self, key: &str) -> Result<Option<Value>, StoreError>;
    async fn set(&self, key: &str, value: &Value, now_iso: &str) -> Result<(), StoreError>;
    async fn remove(&self, key: &str) -> Result<(), StoreError>;
}

#[derive(Default)]
pub struct MemorySettings {
    rows: Mutex<BTreeMap<String, String>>,
}

impl MemorySettings {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn put_raw(&self, key: &str, raw: &str) {
        self.rows.lock().insert(key.to_owned(), raw.to_owned());
    }

    pub fn snapshot(&self) -> BTreeMap<String, String> {
        self.rows.lock().clone()
    }

    pub fn replace_all(&self, rows: BTreeMap<String, String>) {
        *self.rows.lock() = rows;
    }
}

#[async_trait]
impl SettingsStore for MemorySettings {
    async fn get(&self, key: &str) -> Result<Option<Value>, StoreError> {
        Ok(self
            .rows
            .lock()
            .get(key)
            .and_then(|raw| serde_json::from_str(raw).ok()))
    }

    async fn set(&self, key: &str, value: &Value, _now_iso: &str) -> Result<(), StoreError> {
        let text = serde_json::to_string(value).map_err(pg_err)?;
        self.rows.lock().insert(key.to_owned(), text);
        Ok(())
    }

    async fn remove(&self, key: &str) -> Result<(), StoreError> {
        self.rows.lock().remove(key);
        Ok(())
    }
}

pub struct PgSettings {
    pool: Pool,
}

impl PgSettings {
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl SettingsStore for PgSettings {
    async fn get(&self, key: &str) -> Result<Option<Value>, StoreError> {
        let client = pg_client(&self.pool).await?;
        let row = client
            .query_opt("SELECT value FROM settings WHERE key = $1", &[&key])
            .await
            .map_err(pg_err)?;
        Ok(row.and_then(|r| {
            let raw: String = r.get(0);
            serde_json::from_str(&raw).ok()
        }))
    }

    async fn set(&self, key: &str, value: &Value, now_iso: &str) -> Result<(), StoreError> {
        let text = serde_json::to_string(value).map_err(pg_err)?;
        let client = pg_client(&self.pool).await?;
        client
            .execute(
                "INSERT INTO settings (key, value, updated_at) VALUES ($1, $2, $3) \
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = EXCLUDED.updated_at",
                &[&key, &text, &now_iso],
            )
            .await
            .map_err(pg_err)?;
        Ok(())
    }

    async fn remove(&self, key: &str) -> Result<(), StoreError> {
        let client = pg_client(&self.pool).await?;
        client
            .execute("DELETE FROM settings WHERE key = $1", &[&key])
            .await
            .map_err(pg_err)?;
        Ok(())
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PanelUserRecord {
    pub id: String,
    pub username: String,
    pub password_hash: String,
    pub role: String,
    pub enabled: bool,
    pub vm_create_quota: f64,
}

#[async_trait]
pub trait UserStore: Send + Sync {
    async fn get_by_username(&self, username: &str) -> Result<Option<PanelUserRecord>, StoreError>;
    async fn touch_last_login(
        &self,
        id: &str,
        now_iso: &str,
    ) -> Result<Option<PanelUserRecord>, StoreError>;
    async fn insert_admin(
        &self,
        id: &str,
        username: &str,
        password_hash: &str,
        now_iso: &str,
    ) -> Result<Option<PanelUserRecord>, StoreError>;

    /// Atomic CAS on `(role = 'admin', expected_password_hash)` so concurrent changes win and non-admins
    /// are excluded; intentionally ignores `status` so disabled admins remain recoverable.
    async fn compare_and_set_password_hash(
        &self,
        id: &str,
        expected_password_hash: &str,
        password_hash: &str,
        now_iso: &str,
    ) -> Result<bool, StoreError>;
}

#[derive(Default)]
pub struct MemoryUsers {
    rows: Mutex<Vec<PanelUserRecord>>,
    touches: Mutex<Vec<String>>,
}

impl MemoryUsers {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn upsert(&self, rec: PanelUserRecord) {
        let mut rows = self.rows.lock();
        rows.retain(|r| r.id != rec.id);
        rows.push(rec);
    }

    pub fn remove(&self, id: &str) {
        self.rows.lock().retain(|r| r.id != id);
    }

    pub fn touched(&self) -> Vec<String> {
        self.touches.lock().clone()
    }

    #[cfg(test)]
    pub fn get_by_username_sync(&self, username: &str) -> Option<PanelUserRecord> {
        let lower = username.to_lowercase();
        self.rows
            .lock()
            .iter()
            .find(|r| r.username.to_lowercase() == lower)
            .cloned()
    }
}

#[async_trait]
impl UserStore for MemoryUsers {
    async fn get_by_username(&self, username: &str) -> Result<Option<PanelUserRecord>, StoreError> {
        let lower = username.to_lowercase();
        Ok(self
            .rows
            .lock()
            .iter()
            .find(|r| r.username.to_lowercase() == lower)
            .cloned())
    }

    async fn touch_last_login(
        &self,
        id: &str,
        _now_iso: &str,
    ) -> Result<Option<PanelUserRecord>, StoreError> {
        self.touches.lock().push(id.to_owned());
        Ok(self.rows.lock().iter().find(|r| r.id == id).cloned())
    }

    async fn insert_admin(
        &self,
        id: &str,
        username: &str,
        password_hash: &str,
        _now_iso: &str,
    ) -> Result<Option<PanelUserRecord>, StoreError> {
        if self.get_by_username(username).await?.is_some() {
            return Ok(None);
        }
        let rec = PanelUserRecord {
            id: id.to_owned(),
            username: username.to_owned(),
            password_hash: password_hash.to_owned(),
            role: "admin".to_owned(),
            enabled: true,
            vm_create_quota: 0.0,
        };
        self.rows.lock().push(rec.clone());
        Ok(Some(rec))
    }

    async fn compare_and_set_password_hash(
        &self,
        id: &str,
        expected_password_hash: &str,
        password_hash: &str,
        _now_iso: &str,
    ) -> Result<bool, StoreError> {
        // Must match the PG predicate so the in-memory store never accepts what PG rejects.
        let mut rows = self.rows.lock();
        match rows
            .iter_mut()
            .find(|r| r.id == id && r.password_hash == expected_password_hash && r.role == "admin")
        {
            Some(rec) => {
                rec.password_hash = password_hash.to_owned();
                Ok(true)
            }
            None => Ok(false),
        }
    }
}

pub struct PgUsers {
    pool: Pool,
}

impl PgUsers {
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

const USER_COLUMNS: &str = "id, username, password_hash, role, status, vm_create_quota";

fn user_from_row(r: &tokio_postgres::Row) -> PanelUserRecord {
    let status: Option<String> = r.get(4);
    let quota: Option<i32> = r.get(5);
    PanelUserRecord {
        id: r.get(0),
        username: r.get(1),
        password_hash: r.get(2),
        role: r.get::<_, Option<String>>(3).unwrap_or_default(),
        enabled: status.as_deref() == Some("active"),
        vm_create_quota: f64::from(quota.unwrap_or(0)),
    }
}

#[async_trait]
impl UserStore for PgUsers {
    async fn get_by_username(&self, username: &str) -> Result<Option<PanelUserRecord>, StoreError> {
        let client = pg_client(&self.pool).await?;
        let row = client
            .query_opt(
                &format!(
                    "SELECT {USER_COLUMNS} FROM users WHERE LOWER(username) = LOWER($1) AND deleted_at IS NULL"
                ),
                &[&username],
            )
            .await
            .map_err(pg_err)?;
        Ok(row.as_ref().map(user_from_row))
    }

    async fn touch_last_login(
        &self,
        id: &str,
        now_iso: &str,
    ) -> Result<Option<PanelUserRecord>, StoreError> {
        let client = pg_client(&self.pool).await?;
        let row = client
            .query_opt(
                &format!(
                    "UPDATE users SET last_login_at = $1 WHERE id = $2 AND deleted_at IS NULL RETURNING {USER_COLUMNS}"
                ),
                &[&now_iso, &id],
            )
            .await
            .map_err(pg_err)?;
        Ok(row.as_ref().map(user_from_row))
    }

    async fn insert_admin(
        &self,
        id: &str,
        username: &str,
        password_hash: &str,
        now_iso: &str,
    ) -> Result<Option<PanelUserRecord>, StoreError> {
        let client = pg_client(&self.pool).await?;
        let email = format!("{username}@panel.local");
        let res = client
            .query_opt(
                &format!(
                    "INSERT INTO users (id, email, username, password_hash, role, balance, concurrency, vm_create_quota, \
                     status, notes, last_login_at, last_active_at, created_at, updated_at, deleted_at) \
                     VALUES ($1, $2, $3, $4, 'admin', 0, 5, 0, 'active', '', NULL, NULL, $5, $5, NULL) \
                     RETURNING {USER_COLUMNS}"
                ),
                &[&id, &email, &username, &password_hash, &now_iso],
            )
            .await;
        match res {
            Ok(row) => Ok(row.as_ref().map(user_from_row)),
            Err(e) if e.code().map(|c| c.code()) == Some("23505") => Ok(None),
            Err(e) => Err(pg_err(e)),
        }
    }

    async fn compare_and_set_password_hash(
        &self,
        id: &str,
        expected_password_hash: &str,
        password_hash: &str,
        now_iso: &str,
    ) -> Result<bool, StoreError> {
        let client = pg_client(&self.pool).await?;
        let n = client
            .execute(
                "UPDATE users SET password_hash = $1, updated_at = $2 \
                 WHERE id = $3 AND password_hash = $4 AND role = 'admin' \
                 AND deleted_at IS NULL",
                &[&password_hash, &now_iso, &id, &expected_password_hash],
            )
            .await
            .map_err(pg_err)?;
        Ok(n > 0)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionRow {
    pub username: String,
    pub role: String,
    pub user_id: Option<String>,
    pub buyer_json: Option<String>,
    pub exp_ms: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SessionSubjectRow {
    pub id: String,
    pub role: String,
    pub enabled: bool,
    pub vm_create_quota: f64,
}

impl From<&PanelUserRecord> for SessionSubjectRow {
    fn from(r: &PanelUserRecord) -> Self {
        Self {
            id: r.id.clone(),
            role: r.role.clone(),
            enabled: r.enabled,
            vm_create_quota: r.vm_create_quota,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum SessionUserLookup {
    Loaded(Option<SessionSubjectRow>),
    /// Backend did not join `users`; caller must query [`UserStore::get_by_username`].
    NotLoaded,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SessionWithSubject {
    pub session: SessionRow,
    pub subject: SessionUserLookup,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionOp {
    Upsert(String, SessionRow),
    Read(String),
    Delete(String),
    DeleteUser(String, Option<String>),
    Prune(i64, i64),
}

#[async_trait]
pub trait SessionBackend: Send + Sync {
    async fn upsert(&self, token_hash: &str, row: &SessionRow) -> Result<(), StoreError>;
    async fn read(&self, token_hash: &str) -> Result<Option<SessionRow>, StoreError>;
    async fn read_with_subject(
        &self,
        token_hash: &str,
    ) -> Result<Option<SessionWithSubject>, StoreError> {
        Ok(self
            .read(token_hash)
            .await?
            .map(|session| SessionWithSubject {
                session,
                subject: SessionUserLookup::NotLoaded,
            }))
    }
    async fn delete(&self, token_hash: &str) -> Result<Option<String>, StoreError>;
    async fn delete_user(
        &self,
        username: &str,
        except_hash: Option<&str>,
    ) -> Result<Vec<String>, StoreError>;
    async fn prune(&self, now_ms: i64, limit: i64) -> Result<u64, StoreError>;
}

#[derive(Default)]
pub struct MemorySessions {
    rows: Mutex<BTreeMap<String, SessionRow>>,
    ops: Mutex<Vec<SessionOp>>,
    fail: Mutex<bool>,
}

impl MemorySessions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn rows(&self) -> BTreeMap<String, SessionRow> {
        self.rows.lock().clone()
    }

    fn check(&self) -> Result<(), StoreError> {
        if *self.fail.lock() {
            Err(StoreError::Unavailable("simulated outage".to_owned()))
        } else {
            Ok(())
        }
    }
}

#[async_trait]
impl SessionBackend for MemorySessions {
    async fn upsert(&self, token_hash: &str, row: &SessionRow) -> Result<(), StoreError> {
        self.check()?;
        self.ops
            .lock()
            .push(SessionOp::Upsert(token_hash.to_owned(), row.clone()));
        self.rows.lock().insert(token_hash.to_owned(), row.clone());
        Ok(())
    }

    async fn read(&self, token_hash: &str) -> Result<Option<SessionRow>, StoreError> {
        self.check()?;
        self.ops.lock().push(SessionOp::Read(token_hash.to_owned()));
        Ok(self.rows.lock().get(token_hash).cloned())
    }

    async fn delete(&self, token_hash: &str) -> Result<Option<String>, StoreError> {
        self.check()?;
        self.ops
            .lock()
            .push(SessionOp::Delete(token_hash.to_owned()));
        Ok(self.rows.lock().remove(token_hash).map(|r| r.username))
    }

    async fn delete_user(
        &self,
        username: &str,
        except_hash: Option<&str>,
    ) -> Result<Vec<String>, StoreError> {
        self.check()?;
        self.ops.lock().push(SessionOp::DeleteUser(
            username.to_owned(),
            except_hash.map(str::to_owned),
        ));
        let mut rows = self.rows.lock();
        let doomed: Vec<String> = rows
            .iter()
            .filter(|(h, r)| r.username == username && Some(h.as_str()) != except_hash)
            .map(|(h, _)| h.clone())
            .collect();
        for h in &doomed {
            rows.remove(h);
        }
        Ok(doomed)
    }

    async fn prune(&self, now_ms: i64, limit: i64) -> Result<u64, StoreError> {
        self.check()?;
        self.ops.lock().push(SessionOp::Prune(now_ms, limit));
        let mut rows = self.rows.lock();
        let doomed: Vec<String> = rows
            .iter()
            .filter(|(_, r)| r.exp_ms <= now_ms)
            .take(limit.max(0) as usize)
            .map(|(h, _)| h.clone())
            .collect();
        for h in &doomed {
            rows.remove(h);
        }
        Ok(doomed.len() as u64)
    }
}

pub struct PgSessions {
    pool: Pool,
}

impl PgSessions {
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl SessionBackend for PgSessions {
    async fn upsert(&self, token_hash: &str, row: &SessionRow) -> Result<(), StoreError> {
        let client = pg_client(&self.pool).await?;
        let exp = row.exp_ms as f64;
        client
            .execute(
                "INSERT INTO panel_sessions (token_hash, username, role, user_id, buyer_json, expires_at, created_at, updated_at)
       VALUES ($1, $2, $3, $4, $5, to_timestamp($6::double precision / 1000.0), NOW(), NOW())
       ON CONFLICT (token_hash) DO UPDATE SET
         username = EXCLUDED.username,
         role = EXCLUDED.role,
         user_id = EXCLUDED.user_id,
         buyer_json = EXCLUDED.buyer_json,
         expires_at = EXCLUDED.expires_at,
         updated_at = NOW()",
                &[&token_hash, &row.username, &row.role, &row.user_id, &row.buyer_json, &exp],
            )
            .await
            .map_err(pg_err)?;
        Ok(())
    }

    async fn read(&self, token_hash: &str) -> Result<Option<SessionRow>, StoreError> {
        let client = pg_client(&self.pool).await?;
        let row = client
            .query_opt(
                "SELECT username, role, user_id, buyer_json,
              ROUND(EXTRACT(EPOCH FROM expires_at) * 1000)::BIGINT AS exp_ms
       FROM panel_sessions
       WHERE token_hash = $1",
                &[&token_hash],
            )
            .await
            .map_err(pg_err)?;
        Ok(row.map(|r| SessionRow {
            username: r.get(0),
            role: r.get(1),
            user_id: r.get(2),
            buyer_json: r.get(3),
            exp_ms: r.get(4),
        }))
    }

    async fn read_with_subject(
        &self,
        token_hash: &str,
    ) -> Result<Option<SessionWithSubject>, StoreError> {
        let client = pg_client(&self.pool).await?;
        let row = client
            .query_opt(
                "SELECT s.username, s.role, s.user_id, s.buyer_json,
                        ROUND(EXTRACT(EPOCH FROM s.expires_at) * 1000)::BIGINT AS exp_ms,
                        u.id, u.role, u.status, u.vm_create_quota
                 FROM panel_sessions s
                 LEFT JOIN users u
                   ON LOWER(u.username) = LOWER(s.username)
                  AND u.deleted_at IS NULL
                 WHERE s.token_hash = $1",
                &[&token_hash],
            )
            .await
            .map_err(pg_err)?;
        Ok(row.map(|r| {
            let session = SessionRow {
                username: r.get(0),
                role: r.get(1),
                user_id: r.get(2),
                buyer_json: r.get(3),
                exp_ms: r.get(4),
            };
            let user_id: Option<String> = r.get(5);
            let subject = user_id.map(|id| {
                let status: Option<String> = r.get(7);
                let quota: Option<i32> = r.get(8);
                SessionSubjectRow {
                    id,
                    role: r.get::<_, Option<String>>(6).unwrap_or_default(),
                    enabled: status.as_deref() == Some("active"),
                    vm_create_quota: f64::from(quota.unwrap_or(0)),
                }
            });
            SessionWithSubject {
                session,
                subject: SessionUserLookup::Loaded(subject),
            }
        }))
    }

    async fn delete(&self, token_hash: &str) -> Result<Option<String>, StoreError> {
        let client = pg_client(&self.pool).await?;
        let row = client
            .query_opt(
                "DELETE FROM panel_sessions WHERE token_hash = $1 RETURNING username",
                &[&token_hash],
            )
            .await
            .map_err(pg_err)?;
        Ok(row.map(|r| r.get(0)))
    }

    async fn delete_user(
        &self,
        username: &str,
        except_hash: Option<&str>,
    ) -> Result<Vec<String>, StoreError> {
        let client = pg_client(&self.pool).await?;
        let rows = match except_hash {
            Some(except) => {
                client
                    .query(
                        "DELETE FROM panel_sessions WHERE username = $1 AND token_hash <> $2 RETURNING token_hash",
                        &[&username, &except],
                    )
                    .await
            }
            None => {
                client
                    .query(
                        "DELETE FROM panel_sessions WHERE username = $1 RETURNING token_hash",
                        &[&username],
                    )
                    .await
            }
        }
        .map_err(pg_err)?;
        Ok(rows.iter().map(|r| r.get::<_, String>(0)).collect())
    }

    async fn prune(&self, now_ms: i64, limit: i64) -> Result<u64, StoreError> {
        let client = pg_client(&self.pool).await?;
        let now = now_ms as f64;
        let n = client
            .execute(
                "DELETE FROM panel_sessions
         WHERE token_hash IN (
           SELECT token_hash FROM panel_sessions
           WHERE expires_at <= to_timestamp($1::double precision / 1000.0)
           LIMIT $2
         )",
                &[&now, &limit],
            )
            .await
            .map_err(pg_err)?;
        Ok(n)
    }
}
