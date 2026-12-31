use super::{
    AnyUpstreamDecoder, AttemptDiagnostics, Duration, FailoverRunner, HashMap, HeaderMap, Instant,
    NodeKey, PendingAttemptFailure, StatusCode, Value, response_stream, stream_tasks,
};
use crate::codex_degraded::{CodexTransportKind, extract_codex_header_signals};
use crate::codex_uds::{CodexCancelOutcome, ResolvedCodexTarget};
use crate::codex_ws::CodexSessionTransportRecovery;
use crate::error::UpstreamTransportKind;
use gateway_ir::PlatformPassthrough;
use gateway_platform::codex_oauth::CodexKernelOptions;

const MIN_RETRY_BUDGET: Duration = Duration::from_secs(5);
const KERNEL_RELEASE_WAIT: Duration = Duration::from_millis(250);

#[derive(Default)]
pub(super) struct CodexHttpFallback {
    used: bool,
    available: bool,
    pub(super) kernel_turn: Option<ResolvedCodexTarget>,
    counted_stalls: HashMap<NodeKey, u64>,
}

impl CodexHttpFallback {
    pub(super) fn begin_attempt(&mut self) {
        self.available = false;
        self.kernel_turn = None;
    }

    pub(super) fn apply(
        &mut self,
        options: Option<&mut CodexKernelOptions>,
        complete: bool,
        slot_cooling: bool,
    ) {
        self.available = false;
        let Some(options) = options.filter(|o| {
            complete
                && o.upstream_transport
                    .as_deref()
                    .is_some_and(|t| t.eq_ignore_ascii_case("prefer_websocket"))
        }) else {
            return;
        };
        if self.used || slot_cooling {
            options.upstream_transport = Some("http".to_owned());
        } else {
            self.available = true;
        }
    }

    /// Count stalls once per `(request, node)` so an HTTP resend stalling again does not double-count.
    pub(super) fn count_stall(&mut self, node_key: &NodeKey, now_ms: u64) -> u64 {
        *self
            .counted_stalls
            .entry(node_key.clone())
            .or_insert_with(|| {
                stream_tasks::record_codex_zero_output_stall(node_key.as_str(), now_ms)
            })
    }

    pub(super) fn is_ws_dispatch_timeout(&self, err: &crate::error::GatewayError) -> bool {
        self.available && self.kernel_turn.is_some() && err.is_timeout()
    }

    pub(super) fn claim(&mut self, deadline: Instant) -> bool {
        if self.used
            || !self.available
            || deadline.saturating_duration_since(Instant::now()) < MIN_RETRY_BUDGET
        {
            return false;
        }
        self.used = true;
        self.available = false;
        true
    }
}

impl PendingAttemptFailure {
    pub(super) fn with_unconfirmed_codex_cancel(mut self) -> Self {
        self.canonical.code = "codex_submission_uncertain".into();
        self.canonical.message = "请求可能已经在上游运行，无法确认已停止，请手动重试。".to_owned();
        self.with_retry_veto(true)
    }
}

pub(super) fn is_complete_request(
    passthrough: &PlatformPassthrough,
    raw_body: Option<&serde_json::Map<String, Value>>,
) -> bool {
    let incremental = raw_body
        .and_then(|body| body.get("previous_response_id"))
        .is_some_and(|id| !id.is_null())
        || (!passthrough.responses_prev_expanded
            && passthrough
                .previous_response_id
                .as_deref()
                .is_some_and(|id| !id.trim().is_empty()));
    let warmup = [
        raw_body.and_then(|body| body.get("generate")),
        passthrough.extra_fields.get("generate"),
    ]
    .contains(&Some(&Value::Bool(false)));
    !incremental && !warmup
}

fn slot_key(slot_id: &str) -> String {
    format!("slot:{slot_id}")
}

pub(super) fn slot_ws_cooling_at(
    recovery: &CodexSessionTransportRecovery,
    slot_id: &str,
    now: Instant,
) -> bool {
    recovery.uses_http_at(&slot_key(slot_id), true, now)
}

pub(super) fn cool_slot_ws_at(
    recovery: &CodexSessionTransportRecovery,
    slot_id: &str,
    now: Instant,
) {
    // Expire any finished cooldown first; otherwise the recorder keeps its old start time.
    let _ = slot_ws_cooling_at(recovery, slot_id, now);
    recovery.record_websocket_failure_at(&slot_key(slot_id), 0, None, now);
}

pub(super) fn sent_over_ws(headers: &HeaderMap) -> bool {
    extract_codex_header_signals(headers).transport == CodexTransportKind::WebSocket
}

/// Kernel 502 also covers HTTP failures and cancels; verify the timing header says WebSocket.
pub(super) fn is_ws_transport_failure(status: StatusCode, headers: &HeaderMap, body: &str) -> bool {
    if status != StatusCode::BAD_GATEWAY || !sent_over_ws(headers) {
        return false;
    }
    let Ok(body) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    body["error"]["code"] == "upstream_transport" && body["error"]["message"] != "request cancelled"
}

#[derive(Clone, Copy, Debug)]
pub(super) struct ZeroOutputFailure {
    pub(super) stall_cooldown_sec: Option<u64>,
}

impl FailoverRunner {
    pub(super) fn note_codex_zero_output_failure(
        &self,
        fallback: &mut CodexHttpFallback,
        diagnostics: &AttemptDiagnostics,
        decoder: &AnyUpstreamDecoder,
        node_key: &NodeKey,
        slot_id: &str,
        ws_hop: bool,
    ) -> Option<ZeroOutputFailure> {
        let kind = diagnostics.stream_transport_error?;
        if response_stream::responses_output_started(decoder) {
            return None;
        }
        if ws_hop {
            cool_slot_ws_at(self.codex_ws_recovery(), slot_id, Instant::now());
        }
        let stalled =
            kind == UpstreamTransportKind::IdleTimeout && decoder.responses_response_id().is_some();
        Some(ZeroOutputFailure {
            stall_cooldown_sec: stalled
                .then(|| fallback.count_stall(node_key, self.engine().now_ms())),
        })
    }

    pub(super) fn codex_ws_recovery(&self) -> &CodexSessionTransportRecovery {
        self.codex_client().direct_ws_http().recovery()
    }

    pub(super) async fn release_codex_kernel_turn(
        &self,
        fallback: &CodexHttpFallback,
        vm: Option<&gateway_store::VmRuntimeRecord>,
        request_id: &str,
        stream_error: Option<&str>,
    ) -> bool {
        let Some(target) = fallback.kernel_turn.as_ref() else {
            return true;
        };
        if let Some(code) = stream_error
            && !matches!(
                code,
                "upstream_timeout"
                    | "upstream_stream_error"
                    | "upstream_precommit_disconnect"
                    | "upstream_truncated"
                    | "upstream_truncated_empty"
                    | "upstream_empty_stream"
                    | "truncated_response"
                    | "upstream_decode_error"
            )
        {
            return true;
        }
        let outcome = match vm {
            Some(vm) => {
                self.codex_client()
                    .cancel_request_at(vm, target, request_id)
                    .await
            }
            None => CodexCancelOutcome::NotAttempted,
        };
        match outcome {
            CodexCancelOutcome::AlreadyEnded => true,
            CodexCancelOutcome::Cancelled => {
                tokio::time::sleep(KERNEL_RELEASE_WAIT).await;
                true
            }
            CodexCancelOutcome::NotAttempted | CodexCancelOutcome::Unconfirmed => {
                tracing::warn!(
                    request_id,
                    ?outcome,
                    "codex cancel unconfirmed; stopping failover"
                );
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codex_ws::WEBSOCKET_COOLDOWN;

    fn transport(fallback: &mut CodexHttpFallback, complete: bool, cooling: bool) -> String {
        let mut options = CodexKernelOptions {
            upstream_transport: Some("prefer_websocket".to_owned()),
            ..Default::default()
        };
        fallback.apply(Some(&mut options), complete, cooling);
        options.upstream_transport.unwrap()
    }

    #[test]
    fn slot_cooldown_sends_only_complete_requests_over_http_until_it_expires() {
        let recovery = CodexSessionTransportRecovery::new();
        let t0 = Instant::now();
        cool_slot_ws_at(&recovery, "vm-a", t0);
        let pick = |complete, slot: &str, now| {
            let cooling = slot_ws_cooling_at(&recovery, slot, now);
            transport(&mut CodexHttpFallback::default(), complete, cooling)
        };
        let before = t0 + WEBSOCKET_COOLDOWN - Duration::from_secs(1);
        assert_eq!(pick(true, "vm-a", before), "http");
        assert_eq!(pick(false, "vm-a", before), "prefer_websocket");
        assert_eq!(pick(true, "vm-b", before), "prefer_websocket");
        let after = t0 + WEBSOCKET_COOLDOWN;
        assert_eq!(pick(true, "vm-a", after), "prefer_websocket");
        cool_slot_ws_at(&recovery, "vm-a", after);
        assert_eq!(pick(true, "vm-a", after + Duration::from_secs(1)), "http");
    }

    #[test]
    fn incremental_and_warmup_requests_are_not_complete() {
        let raw = |v: Value| v.as_object().cloned().unwrap();
        let plain = PlatformPassthrough::default();
        assert!(is_complete_request(&plain, None));
        assert!(is_complete_request(
            &plain,
            Some(&raw(
                serde_json::json!({"previous_response_id": null, "generate": true})
            ))
        ));
        for body in [
            serde_json::json!({"previous_response_id": "resp_1"}),
            serde_json::json!({"generate": false}),
        ] {
            assert!(!is_complete_request(&plain, Some(&raw(body))));
        }
        let mut turn = PlatformPassthrough {
            previous_response_id: Some("resp_1".to_owned()),
            ..Default::default()
        };
        assert!(!is_complete_request(&turn, None));
        turn.responses_prev_expanded = true;
        assert!(is_complete_request(&turn, None));
    }

    #[test]
    fn http_resend_is_claimed_once_and_only_with_time_left() {
        let later = Instant::now() + Duration::from_secs(60);
        let mut fallback = CodexHttpFallback::default();
        assert_eq!(transport(&mut fallback, false, false), "prefer_websocket");
        assert!(!fallback.claim(later));
        assert_eq!(transport(&mut fallback, true, false), "prefer_websocket");
        assert!(!fallback.claim(Instant::now()));
        assert!(fallback.claim(later));
        assert_eq!(transport(&mut fallback, true, false), "http");
        assert!(!fallback.claim(later));
    }

    #[test]
    fn only_kernel_websocket_transport_errors_qualify() {
        let mut ws = HeaderMap::new();
        ws.insert(
            "x-tap-turn-timing",
            r#"{"transport":"websocket"}"#.parse().unwrap(),
        );
        let mut http = HeaderMap::new();
        http.insert(
            "x-tap-turn-timing",
            r#"{"transport":"http"}"#.parse().unwrap(),
        );
        let body = |code: &str, message: &str| {
            serde_json::json!({"error": {"code": code, "message": message}}).to_string()
        };
        let idle = body("upstream_transport", "upstream websocket read idle timeout");
        let bad_gateway = StatusCode::BAD_GATEWAY;
        assert!(is_ws_transport_failure(bad_gateway, &ws, &idle));
        assert!(!is_ws_transport_failure(bad_gateway, &http, &idle));
        for status in [401, 400, 429, 503] {
            let status = StatusCode::from_u16(status).unwrap();
            assert!(!is_ws_transport_failure(status, &ws, &idle));
        }
        for other in [
            body("upstream_transport", "request cancelled"),
            body("server_error", "x"),
        ] {
            assert!(!is_ws_transport_failure(bad_gateway, &ws, &other));
        }
    }
}
