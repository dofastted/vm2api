use thiserror::Error;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Database(String),
    #[error("redis error: {0}")]
    Redis(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("concurrency limit exceeded for api key {key_id} (max={max})")]
    ConcurrencyLimitExceeded { key_id: String, max: u32 },
    #[error("user concurrency limit exceeded for user {user_id} (max={max})")]
    UserConcurrencyLimitExceeded { user_id: String, max: u32 },
    #[error("not found: {0}")]
    NotFound(String),
    #[error("configuration error: {0}")]
    Config(String),
    #[error("operation timed out: {0}")]
    Timeout(String),
    #[error("not implemented: {0}")]
    NotImplemented(&'static str),
}
