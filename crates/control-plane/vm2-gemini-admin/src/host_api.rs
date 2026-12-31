use crate::error::PanelError;
use crate::gemini_host::host::{HostCallOptions, HostClient};
use async_trait::async_trait;
use serde_json::Value;

#[async_trait]
pub trait HostApi: Send + Sync {
    async fn call(&self, op: &str, payload: Value) -> Result<Value, PanelError>;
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
