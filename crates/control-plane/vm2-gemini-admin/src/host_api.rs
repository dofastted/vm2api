//! `callHost(operation, payload)` as the panel handler and the background jobs use it
//! (routes.mjs `callGeminiHost` = `hostRequest` on the control socket). Production wires
//! [`crate::gemini_host::host::HostClient`] (panel flavour); tests use a scripted fake host.

use crate::error::PanelError;
use crate::gemini_host::host::{HostCallOptions, HostClient};
use async_trait::async_trait;
use serde_json::Value;

/// Errors are [`PanelError`] so a fake host can also raise the subscription-layer fields the
/// panel catch block reads (`recovery`, `authorityRequestId`); the real client never sets them.
#[async_trait]
pub trait HostApi: Send + Sync {
    async fn call(&self, op: &str, payload: Value) -> Result<Value, PanelError>;
    /// `callHost(op, payload, { timeoutMs })` (only `usage-probe` passes a transport timeout).
    async fn call_with_timeout(
        &self,
        op: &str,
        payload: Value,
        _timeout_ms: Option<f64>,
    ) -> Result<Value, PanelError> {
        self.call(op, payload).await
    }
}

#[async_trait]
impl HostApi for HostClient {
    async fn call(&self, op: &str, payload: Value) -> Result<Value, PanelError> {
        self.call_named(op, &payload, &HostCallOptions::default())
            .await
            .map_err(PanelError::from)
    }

    async fn call_with_timeout(
        &self,
        op: &str,
        payload: Value,
        timeout_ms: Option<f64>,
    ) -> Result<Value, PanelError> {
        let opts = HostCallOptions {
            timeout_ms,
            ..HostCallOptions::default()
        };
        self.call_named(op, &payload, &opts)
            .await
            .map_err(PanelError::from)
    }
}
