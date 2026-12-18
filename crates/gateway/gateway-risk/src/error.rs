use thiserror::Error;

#[derive(Debug, Error)]
pub enum RiskError {
    #[error("store error: {0}")]
    Store(#[from] gateway_store::StoreError),
    #[error("invalid policy regex: {0}")]
    Regex(#[from] regex::Error),
    #[error("license verification error: {0}")]
    License(String),
    #[error("internal risk evaluation error: {0}")]
    Internal(String),
}
