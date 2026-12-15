//! The error shape the Node Gemini code passes around (`Error` + ad-hoc properties), and a
//! cancellation token standing in for `AbortSignal`.

use serde_json::{Map, Value};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Notify;

/// A Node error object as the Gemini code builds it: `Object.assign(new Error(msg), {...})`.
/// Only the properties some caller reads are modelled; `to_view` emits the set ones under
/// their Node names so golden samples compare field by field.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GeminiError {
    /// `err.name` when it is not plain `Error` (`AbortError` for a raw abort).
    pub name: Option<&'static str>,
    pub status: Option<u16>,
    pub code: String,
    pub message: String,
    pub stage: Option<String>,
    /// Host message (`detail`) kept by the standalone host client.
    pub detail: Option<String>,
    /// The pre-connect socket errno behind a mapped host error (drives the connect retry).
    pub raw_socket_code: Option<&'static str>,
    pub upstream_status: Option<i64>,
    pub worker_code: Option<String>,
    pub upstream_reason: Option<String>,
    pub upstream_grpc_status: Option<String>,
    pub upstream_model: Option<String>,
    /// `upstreamCode` (the stream error code a mapped stream failure carries, scheduler.mjs:739).
    pub upstream_code: Option<String>,
    pub cooldown_fast_fail: bool,
    pub retry_after_ms: Option<i64>,
    pub retry_after: Option<i64>,
    pub validation_url: Option<String>,
    pub appeal_url: Option<String>,
    pub retryable: Option<bool>,
    pub failoverable: Option<bool>,
    pub trip_circuit: Option<bool>,
    pub local_error: bool,
    pub bridge_disconnected: bool,
    pub proxy_edge_forbidden: bool,
    pub content_rejected: bool,
    pub details: Option<Value>,
}

impl GeminiError {
    /// `hostError(code, status)`: message is the code.
    pub fn coded(code: &str, status: u16) -> Self {
        Self {
            status: Some(status),
            code: code.to_owned(),
            message: code.to_owned(),
            ..Self::default()
        }
    }

    /// An error with an explicit message (`message || code` already applied by the caller).
    pub fn with_message(code: &str, status: u16, message: &str) -> Self {
        Self {
            status: Some(status),
            code: code.to_owned(),
            message: message.to_owned(),
            ..Self::default()
        }
    }

    /// The raw `AbortError` Node rejects with when the caller's signal fires.
    pub fn abort() -> Self {
        Self {
            name: Some("AbortError"),
            code: "ABORT_ERR".to_owned(),
            message: "The operation was aborted".to_owned(),
            ..Self::default()
        }
    }

    /// The raw error of a response that ended before its declared length (`'aborted'`).
    pub fn response_aborted() -> Self {
        Self {
            code: "ECONNRESET".to_owned(),
            message: "aborted".to_owned(),
            ..Self::default()
        }
    }

    pub fn is_abort(&self) -> bool {
        self.code == "ABORT_ERR" && self.name == Some("AbortError")
    }

    /// The Node property bag (`errView` in the golden recorder).
    pub fn to_view(&self) -> Value {
        let mut m = Map::new();
        let s = |v: &str| Value::String(v.to_owned());
        if let Some(name) = self.name {
            m.insert("name".into(), s(name));
        }
        if let Some(status) = self.status {
            m.insert("status".into(), Value::from(status));
        }
        m.insert("code".into(), s(&self.code));
        m.insert("message".into(), s(&self.message));
        if let Some(v) = &self.stage {
            m.insert("stage".into(), s(v));
        }
        if let Some(v) = &self.detail {
            m.insert("detail".into(), s(v));
        }
        if let Some(v) = self.raw_socket_code {
            m.insert("rawSocketCode".into(), s(v));
        }
        if let Some(v) = self.upstream_status {
            m.insert("upstreamStatus".into(), Value::from(v));
        }
        if let Some(v) = &self.worker_code {
            m.insert("workerCode".into(), s(v));
        }
        if let Some(v) = &self.upstream_reason {
            m.insert("upstreamReason".into(), s(v));
        }
        if let Some(v) = &self.upstream_grpc_status {
            m.insert("upstreamGrpcStatus".into(), s(v));
        }
        if let Some(v) = &self.upstream_model {
            m.insert("upstreamModel".into(), s(v));
        }
        if let Some(v) = &self.upstream_code {
            m.insert("upstreamCode".into(), s(v));
        }
        if self.cooldown_fast_fail {
            m.insert("cooldownFastFail".into(), Value::Bool(true));
        }
        if let Some(v) = self.retry_after_ms {
            m.insert("retryAfterMs".into(), Value::from(v));
        }
        if let Some(v) = self.retry_after {
            m.insert("retryAfter".into(), Value::from(v));
        }
        if let Some(v) = &self.validation_url {
            m.insert("validationUrl".into(), s(v));
        }
        if let Some(v) = &self.appeal_url {
            m.insert("appealUrl".into(), s(v));
        }
        if let Some(v) = self.retryable {
            m.insert("retryable".into(), Value::Bool(v));
        }
        if let Some(v) = self.failoverable {
            m.insert("failoverable".into(), Value::Bool(v));
        }
        if let Some(v) = self.trip_circuit {
            m.insert("tripCircuit".into(), Value::Bool(v));
        }
        if self.local_error {
            m.insert("localError".into(), Value::Bool(true));
        }
        if self.bridge_disconnected {
            m.insert("bridgeDisconnected".into(), Value::Bool(true));
        }
        if self.proxy_edge_forbidden {
            m.insert("proxyEdgeForbidden".into(), Value::Bool(true));
        }
        if self.content_rejected {
            m.insert("contentRejected".into(), Value::Bool(true));
        }
        if let Some(v) = &self.details {
            m.insert("details".into(), v.clone());
        }
        Value::Object(m)
    }
}

impl GeminiError {
    /// The inverse of [`GeminiError::to_view`] for a plain property bag (golden inputs, failures
    /// rebuilt from a host / kernel error body). Unknown keys are ignored; `name` and
    /// `rawSocketCode` are not read.
    pub fn from_view(v: &Value) -> Self {
        let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
        let i = |k: &str| {
            v.get(k)
                .and_then(Value::as_f64)
                .filter(|x| x.is_finite() && x.fract() == 0.0)
                .map(|x| x as i64)
        };
        let b = |k: &str| v.get(k).and_then(Value::as_bool);
        Self {
            name: None,
            status: i("status").and_then(|x| u16::try_from(x).ok()),
            code: s("code").unwrap_or_default(),
            message: s("message").unwrap_or_default(),
            stage: s("stage"),
            detail: s("detail"),
            raw_socket_code: None,
            upstream_status: i("upstreamStatus"),
            worker_code: s("workerCode"),
            upstream_reason: s("upstreamReason"),
            upstream_grpc_status: s("upstreamGrpcStatus"),
            upstream_model: s("upstreamModel"),
            upstream_code: s("upstreamCode"),
            cooldown_fast_fail: b("cooldownFastFail") == Some(true),
            retry_after_ms: i("retryAfterMs"),
            retry_after: i("retryAfter"),
            validation_url: s("validationUrl"),
            appeal_url: s("appealUrl"),
            retryable: b("retryable"),
            failoverable: b("failoverable"),
            trip_circuit: b("tripCircuit"),
            local_error: b("localError") == Some(true),
            bridge_disconnected: b("bridgeDisconnected") == Some(true),
            proxy_edge_forbidden: b("proxyEdgeForbidden") == Some(true),
            content_rejected: b("contentRejected") == Some(true),
            details: v.get("details").filter(|d| !d.is_null()).cloned(),
        }
    }
}

impl std::fmt::Display for GeminiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.status {
            Some(status) => write!(f, "{} ({status}): {}", self.code, self.message),
            None => write!(f, "{}: {}", self.code, self.message),
        }
    }
}

impl std::error::Error for GeminiError {}

#[derive(Default)]
struct CancelInner {
    cancelled: AtomicBool,
    notify: Notify,
}

/// `AbortSignal` stand-in: cloneable, cancel once, await `cancelled()`.
#[derive(Clone, Default)]
pub struct CancelToken(Arc<CancelInner>);

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.cancelled.store(true, Ordering::SeqCst);
        self.0.notify.notify_waiters();
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::SeqCst)
    }

    pub async fn cancelled(&self) {
        loop {
            let notified = self.0.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}

impl std::fmt::Debug for CancelToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CancelToken")
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

/// Waits on an optional token; never resolves without one.
pub async fn cancelled(token: Option<&CancelToken>) {
    match token {
        Some(t) => t.cancelled().await,
        None => std::future::pending().await,
    }
}
