use thiserror::Error;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("{}", pg_message(.0))]
    Db(#[from] tokio_postgres::Error),
    #[error("postgres pool error: {0}")]
    Pool(String),
    #[error("configuration error: {0}")]
    Config(String),
    #[error("{0}")]
    Migration(String),
    #[error("{0}")]
    Crypto(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("{message}")]
    Rejected { code: &'static str, message: String },
    #[error("{0}")]
    Invalid(String),
    #[error("log writer is closed")]
    Closed,
}

impl StoreError {
    pub fn sqlstate(&self) -> Option<&str> {
        match self {
            StoreError::Db(e) => e.code().map(|c| c.code()),
            _ => None,
        }
    }

    pub fn is_lock_timeout(&self) -> bool {
        if self.sqlstate() == Some("55P03") {
            return true;
        }
        let msg = self.db_message();
        msg.to_ascii_lowercase().contains("lock timeout")
    }

    pub fn is_retryable_conflict(&self) -> bool {
        matches!(self.sqlstate(), Some("40P01") | Some("40001"))
    }

    pub fn db_message(&self) -> String {
        self.to_string()
    }

    pub fn constraint(&self) -> Option<&str> {
        match self {
            StoreError::Db(e) => e.as_db_error().and_then(|d| d.constraint()),
            _ => None,
        }
    }

    pub fn table(&self) -> Option<&str> {
        match self {
            StoreError::Db(e) => e.as_db_error().and_then(|d| d.table()),
            _ => None,
        }
    }

    pub fn is_unique_violation(&self) -> bool {
        if self.sqlstate() == Some("23505") {
            return true;
        }
        let m = self.to_string().to_ascii_lowercase();
        m.contains("unique") || m.contains("duplicate key")
    }

    pub fn is_foreign_key_violation(&self) -> bool {
        if self.sqlstate() == Some("23503") {
            return true;
        }
        self.to_string()
            .to_ascii_lowercase()
            .contains("foreign key")
    }

    pub fn constraint_detail(&self) -> String {
        format!("{} {}", self, self.constraint().unwrap_or(""))
    }

    pub fn rejected(code: &'static str, message: impl Into<String>) -> Self {
        StoreError::Rejected {
            code,
            message: message.into(),
        }
    }

    pub fn code(&self) -> Option<&str> {
        match self {
            StoreError::Rejected { code, .. } => Some(code),
            other => other.sqlstate(),
        }
    }
}

pub fn pg_message(e: &tokio_postgres::Error) -> String {
    match e.as_db_error() {
        Some(db) => db.message().to_string(),
        None => e.to_string(),
    }
}

pub type Result<T, E = StoreError> = std::result::Result<T, E>;

impl From<deadpool_postgres::PoolError> for StoreError {
    fn from(e: deadpool_postgres::PoolError) -> Self {
        match e {
            deadpool_postgres::PoolError::Backend(err) => StoreError::Db(err),
            other => StoreError::Pool(other.to_string()),
        }
    }
}
