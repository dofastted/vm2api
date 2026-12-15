//! The error shape every CRAG module throws in Node: `Object.assign(new Error(code), { code,
//! status })`, optionally with `recovery` / `authorityRequestId` / `retryable`. Raw filesystem
//! errors keep their errno code and no status (Node rethrows them untouched; the panel routes turn
//! a status-less error into 500 `crag_subscription_failed`).

use std::fmt;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CragError {
    pub code: String,
    /// `None` = not a coded failure (raw fs / internal error).
    pub status: Option<u16>,
    pub message: String,
    pub recovery: Option<String>,
    pub authority_request_id: Option<String>,
    /// `error.retryable` (`None` = not set).
    pub retryable: Option<bool>,
}

impl CragError {
    /// `fail(code, status)`.
    pub fn new(code: &str, status: u16) -> Self {
        Self {
            code: code.to_string(),
            status: Some(status),
            message: code.to_string(),
            recovery: None,
            authority_request_id: None,
            retryable: None,
        }
    }
    /// `fail()` = 503 `crag_subscription_unavailable`.
    pub fn unavailable() -> Self {
        Self::new("crag_subscription_unavailable", 503)
    }
    pub fn with_message(mut self, m: &str) -> Self {
        self.message = m.to_string();
        self
    }
    /// A raw error (`error.code` only).
    pub fn raw(code: &str, message: &str) -> Self {
        Self {
            code: code.to_string(),
            status: None,
            message: message.to_string(),
            recovery: None,
            authority_request_id: None,
            retryable: None,
        }
    }
    pub fn io(e: &std::io::Error) -> Self {
        Self::raw(&crate::fsx::errno_code(e), &e.to_string())
    }
    pub fn is(&self, code: &str) -> bool {
        self.code == code
    }
}

impl fmt::Display for CragError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.code)
    }
}

impl std::error::Error for CragError {}

impl From<std::io::Error> for CragError {
    fn from(e: std::io::Error) -> Self {
        Self::io(&e)
    }
}

pub type CragResult<T> = Result<T, CragError>;
