#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{code}: {message}")]
pub struct ClusterError {
    pub status: u16,
    pub code: String,
    pub message: String,
    pub reason: Option<String>,
}

impl ClusterError {
    pub fn new(status: u16, code: &str, message: impl Into<String>) -> Self {
        Self {
            status,
            code: code.to_string(),
            message: message.into(),
            reason: None,
        }
    }

    pub fn with_reason(mut self, reason: Option<&str>) -> Self {
        self.reason = reason.map(str::to_string);
        self
    }

    pub fn is(&self, code: &str) -> bool {
        self.code == code
    }
}

pub type ClusterResult<T> = Result<T, ClusterError>;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct SshError {
    pub message: String,
    pub open_failure: Option<u32>,
}

impl SshError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            open_failure: None,
        }
    }
    pub fn open_failed(code: u32, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            open_failure: Some(code),
        }
    }
}
