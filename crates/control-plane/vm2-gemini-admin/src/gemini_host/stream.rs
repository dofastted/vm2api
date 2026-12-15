//! Streaming response bodies handed to the Gemini scheduler (G3): the `/infer` SSE from the
//! host and the CRAGGemini SSE from a direct submit.

use super::error::{CancelToken, cancelled};
use super::http1::{Body, BodyError};
use bytes::Bytes;
use serde_json::Value;
use tokio::time::Instant;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamError {
    /// Socket / framing failure while reading.
    Body(BodyError),
    /// The request deadline passed while the body was still streaming. Node ends such a
    /// stream silently (truncated, no error); Rust reports it (DIFFERENCES.md).
    Deadline,
    /// The caller cancelled.
    Cancelled,
}

#[derive(Debug)]
enum Inner {
    Socket(Body),
    /// A response the client synthesized locally (no socket), e.g. an over-limit body.
    Buffered(Option<Bytes>),
}

/// A response body with the request's remaining deadline and cancellation attached.
#[derive(Debug)]
pub struct StreamBody {
    inner: Inner,
    deadline: Option<Instant>,
    cancel: Option<CancelToken>,
}

impl StreamBody {
    pub(crate) fn socket(
        body: Body,
        deadline: Option<Instant>,
        cancel: Option<CancelToken>,
    ) -> Self {
        Self {
            inner: Inner::Socket(body),
            deadline,
            cancel,
        }
    }

    pub(crate) fn buffered(bytes: Bytes) -> Self {
        Self {
            inner: Inner::Buffered(Some(bytes)),
            deadline: None,
            cancel: None,
        }
    }

    /// Next body bytes; `Ok(None)` at the end.
    pub async fn next_chunk(&mut self) -> Result<Option<Bytes>, StreamError> {
        let body = match &mut self.inner {
            Inner::Buffered(b) => return Ok(b.take().filter(|b| !b.is_empty())),
            Inner::Socket(body) => body,
        };
        if self.cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
            return Err(StreamError::Cancelled);
        }
        let deadline = self.deadline;
        tokio::select! {
            biased;
            _ = cancelled(self.cancel.as_ref()) => Err(StreamError::Cancelled),
            _ = sleep_until_opt(deadline) => Err(StreamError::Deadline),
            r = body.next_chunk() => r.map_err(StreamError::Body),
        }
    }

    /// Reads to the end.
    pub async fn read_to_end(&mut self) -> Result<Vec<u8>, StreamError> {
        let mut out = Vec::new();
        while let Some(chunk) = self.next_chunk().await? {
            out.extend_from_slice(&chunk);
        }
        Ok(out)
    }

    /// `readErrorPayload` (scheduler.mjs:3731): whole chunks while the running total stays
    /// within 64 KiB, then `JSON.parse` or `null`.
    pub async fn read_error_payload(&mut self) -> Option<Value> {
        let mut kept = Vec::new();
        let mut total = 0usize;
        while let Ok(Some(chunk)) = self.next_chunk().await {
            total += chunk.len();
            if total > 64 * 1024 {
                break;
            }
            kept.extend_from_slice(&chunk);
        }
        vm2_catalog::gemini_policy::js::parse_json_lossy(&kept)
    }
}

pub(crate) async fn sleep_until_opt(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}
