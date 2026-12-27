//! Codex WebSocket failures before the first output: one HTTP resend per request, plus a short
//! per-slot WebSocket cooldown. All state is in memory and starts empty after a restart.

use super::{
    AnyUpstreamDecoder, AttemptDiagnostics, Duration, FailoverRunner, HashMap, HeaderMap, Instant,
    NodeKey, StatusCode, Value, response_stream, stream_tasks,
};
use crate::codex_degraded::{CodexTransportKind, extract_codex_header_signals};
use crate::codex_ws::CodexSessionTransportRecovery;
use crate::error::{GatewayError, UpstreamTransportKind};
use gateway_ir::PlatformPassthrough;
use gateway_platform::codex_oauth::CodexKernelOptions;

/// Less time than this before the request deadline is not worth a second upstream turn.
const MIN_RETRY_BUDGET: Duration = Duration::from_secs(5);
/// Lets the kernel drop the cancelled turn, so its `request_id` can be registered again.
const KERNEL_RELEASE_WAIT: Duration = Duration::from_millis(250);

/// Request-wide HTTP fallback state, shared by every attempt.
#[derive(Debug, Default)]
pub(super) struct CodexHttpFallback {
    /// The single HTTP resend was used. Every later complete attempt stays on HTTP.
    used: bool,
    /// The current attempt preferred WebSocket and can be resent in full over HTTP.
    available: bool,
    /// Nodes whose stall this request already counted, with the cooldown that count gave.
    counted_stalls: HashMap<NodeKey, u64>,
}

impl CodexHttpFallback {
    pub(super) fn begin_attempt(&mut self) {
        self.available = false;
    }

    /// Pick the transport for this attempt. Incomplete requests keep the configured one.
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

    /// Count a stall once per request and node: the HTTP resend of a stalled turn stalls again on
    /// the same account, and one long silent request must not look like two.
    pub(super) fn count_stall(&mut self, node_key: &NodeKey, now_ms: u64) -> u64 {
        *self
            .counted_stalls
            .entry(node_key.clone())
            .or_insert_with(|| {
                stream_tasks::record_codex_zero_output_stall(node_key.as_str(), now_ms)
            })
    }

    /// Whether a dispatch timeout of this attempt points at the upstream WebSocket. The kernel
    /// answers only after the first upstream event; failing to reach the kernel is not its fault.
    pub(super) fn is_ws_dispatch_timeout(&self, err: &GatewayError) -> bool {
        self.available && err.is_timeout() && !err.to_string().contains("connect codex UDS")
    }

    /// Claim the resend. `false` when it was used, does not apply, or there is no time left.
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

/// Whether the outbound body can run without upstream WebSocket state. `previous_response_id`
/// turns that were not expanded and `generate: false` warmups cannot.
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

/// Start the slot's cooldown (`WEBSOCKET_COOLDOWN`). A running one is not extended.
pub(super) fn cool_slot_ws_at(
    recovery: &CodexSessionTransportRecovery,
    slot_id: &str,
    now: Instant,
) {
    // Drops a finished cooldown first; the recorder would otherwise keep its old start time.
    let _ = slot_ws_cooling_at(recovery, slot_id, now);
    recovery.record_websocket_failure_at(&slot_key(slot_id), 0, None, now);
}

pub(super) fn sent_over_ws(headers: &HeaderMap) -> bool {
    extract_codex_header_signals(headers).transport == CodexTransportKind::WebSocket
}

/// The kernel's own 502 for a WebSocket that broke or went idle before the first event. The same
/// code covers HTTP failures and cancelled turns, so the timing header must say WebSocket.
pub(super) fn is_ws_transport_failure(status: StatusCode, headers: &HeaderMap, body: &str) -> bool {
    if status != StatusCode::BAD_GATEWAY || !sent_over_ws(headers) {
        return false;
    }
    let Ok(body) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    body["error"]["code"] == "upstream_transport" && body["error"]["message"] != "request cancelled"
}

/// A Codex body that broke or went idle before any output reached the client.
#[derive(Clone, Copy, Debug)]
pub(super) struct ZeroOutputFailure {
    /// Set for an idle timeout after `response.created`: the node cooldown, 0 below the threshold.
    pub(super) stall_cooldown_sec: Option<u64>,
}

impl FailoverRunner {
    /// Count the stall and cool the slot's WebSocket. `None` when output had started or the body
    /// did not fail in transport.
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

    /// Free the failed turn's `request_id` in the kernel. The kernel refuses a second turn with
    /// an ID that is still running, even for another slot of the same shared kernel.
    pub(super) async fn release_codex_kernel_turn(
        &self,
        vm: Option<&gateway_store::VmRuntimeRecord>,
        request_id: &str,
    ) {
        if let Some(vm) = vm {
            self.codex_client().cancel_request(vm, request_id).await;
            tokio::time::sleep(KERNEL_RELEASE_WAIT).await;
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
        // A failure after expiry starts a full new cooldown.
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
