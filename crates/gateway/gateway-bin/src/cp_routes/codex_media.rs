//! Usage rows and per-call charges of the Codex media routes: video, Sound, `/v1/files` and live
//! calls.
//!
//! Bodies on these routes carry signed upload and download URLs, so a row gets the operation, the
//! account and an error code, never a body or an upstream message.

use crate::handover::{HandoverCoordinator, InflightGuard};
use crate::p2_routes::{
    ActionBillingLogSpec, MediaBilling, codex_billing_account_id, record_action_billing_and_log,
};
use crate::proxy::{GatewayDataPlane, localized_error_response, rollback_rpm_bounded};
use axum::body::{Body, HttpBody};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use compact_str::CompactString;
use futures_util::future::BoxFuture;
use gateway_ir::WireProtocol;
use gateway_store::{ApiKeyAuthRecord, ConcurrencyPermit, RpmReservation, VmRuntimeRecord};
use gateway_upstream::CodexFileOwnership;
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::oneshot;
use tokio::time::Instant;

/// Error envelopes are small; anything larger is not one.
const MAX_ERROR_BODY_BYTES: u64 = 256 * 1024;

pub(super) struct MediaOperation {
    pub(super) protocol: &'static str,
    pub(super) via: &'static str,
    /// What the row shows as its model: the tool, or the live model.
    pub(super) name: String,
    pub(super) billing: MediaBilling,
}

/// One admitted media request, from the moment its operation is known.
pub(super) struct MediaCall {
    pub(super) dp: GatewayDataPlane,
    pub(super) api_key: ApiKeyAuthRecord,
    pub(super) headers: HeaderMap,
    pub(super) req_id: CompactString,
    pub(super) deadline: Instant,
    /// Slot and account of the latest attempt.
    pub(super) served_by: Option<(String, String)>,
    pub(super) attempts: usize,
    /// Set when the upstream answered 2xx but the operation itself failed.
    pub(super) failure: Option<&'static str>,
    /// Ownership record to put back if the client leaves before it is charged.
    pub(super) unpaid: Option<(String, CodexFileOwnership)>,
    operation: MediaOperation,
    method: &'static str,
    path: String,
    started_at: Instant,
    conc: Option<ConcurrencyPermit>,
    inflight: InflightGuard,
}

impl MediaCall {
    pub(super) fn new(
        dp: &GatewayDataPlane,
        api_key: ApiKeyAuthRecord,
        (method, uri, headers): (&Method, &Uri, &HeaderMap),
        req_id: CompactString,
        operation: MediaOperation,
        (started_at, deadline): (Instant, Instant),
        (conc, inflight): (Option<ConcurrencyPermit>, InflightGuard),
    ) -> Self {
        Self {
            dp: dp.clone(),
            api_key,
            headers: headers.clone(),
            req_id,
            deadline,
            served_by: None,
            attempts: 0,
            failure: None,
            unpaid: None,
            operation,
            method: if method == Method::GET { "GET" } else { "POST" },
            path: uri.path().to_owned(),
            started_at,
            conc,
            inflight,
        }
    }

    /// Runs `work` in its own task and writes the row once it ends, so a client that leaves early
    /// still gets one: 499 at no charge. A charged operation then runs to its end, since the
    /// upstream is already working on it; any other stops with the client, as it always did.
    pub(super) async fn run<F>(mut self, work: F) -> Response
    where
        F: for<'a> FnOnce(&'a mut MediaCall) -> BoxFuture<'a, Result<Response, Response>>
            + Send
            + 'static,
    {
        let (mut tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let resp = if matches!(self.operation.billing, MediaBilling::PerCall { .. }) {
                Some(work(&mut self).await)
            } else {
                tokio::select! {
                    resp = work(&mut self) => Some(resp),
                    () = tx.closed() => None,
                }
            };
            match resp {
                Some(Ok(resp) | Err(resp)) if !tx.is_closed() => {
                    let _ = tx.send(self.finish(resp).await);
                }
                _ => {
                    if let Some((id, owner)) = self.unpaid.take() {
                        let files = self.dp.failover.codex_file_registry();
                        if files.record(&id, owner).await.is_err() {
                            tracing::warn!(request_id = %self.req_id, "unpaid task stays marked");
                        }
                    }
                    self.record(499, Some("client_cancelled".to_owned())).await;
                }
            }
        });
        rx.await.unwrap_or_else(|_| {
            localized_error_response(
                WireProtocol::OpenAiResponses,
                500,
                "internal_error",
                "The request ended unexpectedly",
            )
        })
    }

    /// Holds the request a charged call is about to use. Unless the call is charged, dropping it
    /// gives the unit back.
    pub(super) async fn reserve(
        &mut self,
        handover: &Arc<HandoverCoordinator>,
        rpm: Option<RpmReservation>,
    ) -> Result<(), Response> {
        if matches!(self.operation.billing, MediaBilling::LogOnly) {
            return Ok(());
        }
        let scoped = self
            .dp
            .for_billable_dispatch(
                &self.api_key,
                &self.req_id,
                WireProtocol::OpenAiResponses,
                self.deadline,
            )
            .await;
        match scoped {
            Ok(dp) => {
                self.dp = dp;
                Ok(())
            }
            Err(resp) => {
                if let Some(rpm) = rpm {
                    rollback_rpm_bounded(&self.dp, handover, &self.api_key.id, rpm, self.deadline)
                        .await;
                }
                Err(resp)
            }
        }
    }

    /// Moves the row to another media channel, once the file shows which one it belongs to.
    pub(super) fn set_channel(&mut self, protocol: &'static str, via: &'static str) {
        self.operation.protocol = protocol;
        self.operation.via = via;
    }

    /// The key has paid for this result before, so the call only leaves a row.
    pub(super) fn waive_charge(&mut self) {
        self.operation.billing = MediaBilling::LogOnly;
    }

    pub(super) fn tried(&mut self, vm: &VmRuntimeRecord) {
        self.attempts += 1;
        self.served_by = Some((vm.vm_id.to_string(), codex_billing_account_id(vm)));
    }

    async fn finish(self, resp: Response) -> Response {
        let status = resp.status();
        if status.is_success() || status == StatusCode::SWITCHING_PROTOCOLS {
            match self.failure {
                // The client keeps the upstream's 200; the row must not count as a success.
                Some(code) => self.record(502, Some(code.to_owned())).await,
                None => self.record(status.as_u16(), None).await,
            }
            return resp;
        }
        let (resp, code) = error_code(resp).await;
        self.record(status.as_u16(), Some(code)).await;
        resp
    }

    async fn record(self, status: u16, error_code: Option<String>) {
        let (vm_id, account_id) = self.served_by.unzip();
        record_action_billing_and_log(
            &self.dp,
            &self.api_key,
            &self.headers,
            self.conc,
            self.inflight,
            self.deadline,
            ActionBillingLogSpec {
                request_id: &self.req_id,
                method: self.method,
                path: &self.path,
                protocol: self.operation.protocol,
                via: self.operation.via,
                req_model: &self.operation.name,
                up_model: &self.operation.name,
                vm_id: vm_id.as_deref(),
                account_id: account_id.as_deref(),
                status,
                attempt_count: self.attempts as i32,
                duration_ms: self.started_at.elapsed().as_millis() as i64,
                usage_json: None,
                is_images: false,
                codex_images: None,
                media: Some(self.operation.billing),
                inbound_val: None,
                outbound_val: None,
                response_val: None,
                response_headers: None,
                error_code,
                error_message: None,
            },
        )
        .await;
    }
}

/// The `error.code` of a failed reply. Some replies are the upstream's own, so only something
/// shaped like a code is kept.
async fn error_code(resp: Response) -> (Response, String) {
    let mut code = "upstream_error".to_owned();
    if resp
        .body()
        .size_hint()
        .exact()
        .is_none_or(|len| len > MAX_ERROR_BODY_BYTES)
    {
        return (resp, code);
    }
    let (parts, body) = resp.into_parts();
    let raw = axum::body::to_bytes(body, MAX_ERROR_BODY_BYTES as usize)
        .await
        .unwrap_or_default();
    if let Ok(reply) = serde_json::from_slice::<Value>(&raw)
        && let Some(found) = reply["error"]["code"].as_str()
        && (1..=64).contains(&found.len())
        && found
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        code = found.to_owned();
    }
    (Response::from_parts(parts, Body::from(raw)), code)
}

/// Why a 2xx JSON-RPC reply is no success. Tool results run to 64 MiB, so nothing is copied out.
pub(super) fn json_rpc_failure(raw: &[u8]) -> Option<&'static str> {
    #[derive(Deserialize)]
    struct Reply {
        error: Option<IgnoredAny>,
        result: Option<ToolResult>,
    }
    #[derive(Deserialize)]
    struct ToolResult {
        #[serde(default, rename = "isError")]
        is_error: bool,
    }
    match serde_json::from_slice::<Reply>(raw) {
        Ok(Reply { error: Some(_), .. }) => Some("mcp_error"),
        Ok(Reply {
            result: Some(result),
            ..
        }) => result.is_error.then_some("mcp_tool_error"),
        _ => Some("upstream_invalid_body"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_rpc_replies_only_succeed_with_a_clean_result() {
        for (raw, want) in [
            (r#"{"id":1,"result":{"content":[]}}"#, None),
            (r#"{"result":{"isError":false},"error":null}"#, None),
            (r#"{"result":{"isError":true}}"#, Some("mcp_tool_error")),
            (r#"{"error":{"code":-32000}}"#, Some("mcp_error")),
            (
                r#"{"result":{},"error":{"code":-32000}}"#,
                Some("mcp_error"),
            ),
            (r#"{"id":1}"#, Some("upstream_invalid_body")),
            ("<html>", Some("upstream_invalid_body")),
        ] {
            assert_eq!(json_rpc_failure(raw.as_bytes()), want, "{raw}");
        }
    }

    #[tokio::test]
    async fn only_a_code_is_taken_from_an_error_reply() {
        let signed = r#"{"error":{"code":"https://blob.invalid/put?sig=1"}}"#;
        for (raw, want) in [
            (r#"{"error":{"code":"rate_limit"}}"#, "rate_limit"),
            (signed, "upstream_error"),
            ("gone", "upstream_error"),
        ] {
            let resp = Response::new(Body::from(raw));
            let (resp, code) = error_code(resp).await;
            assert_eq!(code, want);
            let kept = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
            assert_eq!(kept, raw);
        }
    }
}
