use thiserror::Error;

#[derive(Debug, Error)]
pub enum ProtoError {
    #[error("invalid JSON payload: {0}")]
    InvalidJson(#[from] serde_json::Error),
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    #[error("unrepresentable request field: {0}")]
    UnrepresentableField(String),
    #[error("downstream channel closed")]
    DownstreamClosed,
    #[error("malformed SSE stream: {0}")]
    MalformedSse(String),
    #[error("native handoff error ({code}): {message}")]
    NativeHandoff {
        code: &'static str,
        message: String,
        status: u16,
    },
    #[error("stream buffer exceeded limit of {0} bytes")]
    BufferLimitExceeded(usize),
}
