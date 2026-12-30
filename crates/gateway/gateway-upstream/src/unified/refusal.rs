//! One write-back decision for an upstream HTTP or SSE bad request. A normal stop
//! reason never enters this path, even when the lease is settled as a refusal.
use super::{
    Arc, BoundedRefusalRecordOutcome, Bytes, CanonicalStreamError, CompactString, Duration,
    IMAGE_GENERATION_BLOCKED, Instant, RiskPrincipal, SchedulerEngine, TargetChannel,
    UnifiedRequestContext, Value, WireProtocol, classify_craggemini_stateful_tool_mismatch_400,
    classify_upstream_400_error, is_codex_account_model_unsupported,
    is_context_length_exceeded_message, json,
};

pub(super) struct Upstream400Guard {
    pub gate: Arc<dyn gateway_risk::PreDispatchGate>,
    pub engine: Arc<SchedulerEngine>,
    pub node_key: CompactString,
    pub cooldown: bool,
    pub principal: RiskPrincipal,
    pub platform: &'static str,
    pub protocol: WireProtocol,
    pub model: String,
    pub target: TargetChannel,
    pub check_state_mismatch: bool,
    // The committed request context drops the wire bytes. Replay needs the exact
    // original body, so keep a shared Bytes handle only for in-scope requests.
    pub raw_body: Bytes,
    pub inbound_json: Option<Arc<Value>>,
    pub inflight: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

pub(super) struct GuardedError {
    pub client: CanonicalStreamError,
    pub details: Value,
}

impl Upstream400Guard {
    pub(super) async fn evaluate(
        &self,
        ctx: &UnifiedRequestContext,
        error: &CanonicalStreamError,
        http_body: Option<&str>,
        deadline: Option<Instant>,
    ) -> Option<GuardedError> {
        let text = http_body.unwrap_or(&error.message);
        if error.status != 400
            || error.retryable
            || error.is_context_length_exceeded
            || is_context_length_exceeded_message(text)
            || is_codex_account_model_unsupported(self.target, error)
            || error.code == IMAGE_GENERATION_BLOCKED
            || (self.target == TargetChannel::GoogleAiPlan
                && matches!(
                    error.code.as_str(),
                    "google_ai_plan_service_disabled" | "google_ai_plan_model_not_on_plan"
                ))
        {
            return None;
        }
        let code = if self.check_state_mismatch
            && classify_craggemini_stateful_tool_mismatch_400(
                error.status,
                Some(&error.code),
                text,
                None,
            )
            .is_some()
        {
            "state_reference_invalid"
        } else {
            error.code.as_str()
        };
        let verdict = classify_upstream_400_error(error.status, Some(code), text, None)?;
        // The first-byte deadline may have elapsed long before a committed stream fails.
        let deadline = deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(1));
        self.gate.remember_upstream_400_replay(
            Some(&ctx.api_key.id),
            self.protocol.as_str(),
            &ctx.path,
            &self.raw_body,
            error.status,
            Some(code),
            text,
            None,
            &ctx.request_id,
        );
        let recorded = self
            .record_upstream_refusal_bounded(
                ctx.request_id.to_string(),
                error.status,
                Some(code.to_owned()),
                text.to_owned(),
                deadline,
            )
            .await;
        if verdict.is_policy_refusal {
            let original_request = self
                .inbound_json
                .as_deref()
                .cloned()
                .or_else(|| serde_json::from_slice::<Value>(&self.raw_body).ok());
            if let Some(original_request) = original_request {
                let upstream_error_body =
                    serde_json::from_str::<Value>(text).unwrap_or_else(|_| {
                        json!({
                            "type": "error",
                            "error": {
                                "type": "invalid_request_error",
                                "code": code,
                                "message": text,
                            }
                        })
                    });
                let original_protocol = match self.protocol {
                    WireProtocol::Anthropic => "anthropic_messages",
                    WireProtocol::OpenAiChat => "openai_chat_completions",
                    WireProtocol::OpenAiResponses => "openai_responses",
                    WireProtocol::Gemini => "gemini_generate_content",
                };
                let upstream_provider = match self.platform {
                    "claude" => "anthropic",
                    "gpt" => "openai",
                    "google" => "google",
                    other => other,
                };
                self.gate.report_safe_jev_upstream_rejection(
                    gateway_risk::SafeJevRejectionReport {
                        gateway_request_id: ctx.request_id.to_string(),
                        api_key_id: ctx.api_key.id.to_string(),
                        original_protocol: original_protocol.to_owned(),
                        upstream_provider: upstream_provider.to_owned(),
                        http_status: error.status,
                        original_request,
                        upstream_error_body,
                    },
                );
            }
            if self.cooldown
                && let Some(until_ms) = self
                    .engine
                    .record_node_upstream_refusal(self.node_key.as_str(), self.engine.now_ms())
            {
                tracing::warn!(node_key = %self.node_key, cooldown_until_ms = until_ms,
                    reason = %verdict.reason, "node entered protective cooldown after repeated upstream refusals");
            }
            let allow_device = gateway_risk::should_allow_vm2_device_ban(
                None,
                Some(&verdict.reason),
                recorded.ban().map(|b| b.scope.as_str()),
            );
            self.remember_vm2_upstream_refusal_bounded(
                ctx,
                error.status,
                code,
                text,
                ctx.api_key.trusts_inbound_device_id() && allow_device,
                deadline,
            )
            .await;
        }
        if !verdict.block_session {
            return None;
        }
        let (expires, session, device) = match &recorded {
            BoundedRefusalRecordOutcome::Recorded(ban) => (
                ban.expires_at_ms,
                ban.scope == "session",
                ban.scope == "device",
            ),
            BoundedRefusalRecordOutcome::NotBlocked => (None, false, false),
            BoundedRefusalRecordOutcome::Unknown => (
                None,
                self.principal
                    .session_id
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty())
                    && self
                        .gate
                        .upstream_400_session_block_enabled(verdict.is_policy_refusal),
                false,
            ),
        };
        if !verdict.is_policy_refusal && !session && !device {
            return None;
        }
        let message = self.gate.resolve_upstream_400_client_message(
            &verdict.reason,
            expires,
            session,
            device,
        );
        let message =
            gateway_risk::refusal_copy_for_protocol(message, self.protocol.as_str(), &self.model);
        let scope = if device {
            "device"
        } else if session {
            "session"
        } else {
            "upstream"
        };
        Some(GuardedError {
            client: CanonicalStreamError {
                code: CompactString::const_new(if verdict.is_policy_refusal {
                    "refusal_guard"
                } else {
                    "client_protocol_400_guard"
                }),
                message: if message.trim().is_empty() {
                    "Request blocked by the refusal guard.".to_owned()
                } else {
                    message
                },
                status: error.status,
                retryable: false,
                is_context_length_exceeded: false,
            },
            details: json!({
                "blocked_by": scope,
                "ban_scope": scope,
                "ban_key": recorded.ban().map(|b| b.key.as_str()),
                "ban_reason": verdict.reason,
                "category": verdict.category,
                "is_policy_refusal": verdict.is_policy_refusal,
                "upstream_status": error.status,
                "expires_at_ms": expires,
            }),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use gateway_risk::{PreDispatchDecision, PreDispatchGate, PreDispatchInput, RiskError};
    use gateway_store::ApiKeyAuthRecord;
    use http::HeaderMap;
    use std::sync::Mutex;

    struct RecordingGate {
        reports: Mutex<Vec<gateway_risk::SafeJevRejectionReport>>,
    }

    impl RecordingGate {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                reports: Mutex::new(Vec::new()),
            })
        }
    }

    #[async_trait]
    impl PreDispatchGate for RecordingGate {
        async fn evaluate(
            &self,
            _input: &PreDispatchInput<'_>,
        ) -> Result<PreDispatchDecision, RiskError> {
            Ok(PreDispatchDecision::Allow)
        }

        fn report_safe_jev_upstream_rejection(
            &self,
            report: gateway_risk::SafeJevRejectionReport,
        ) -> bool {
            self.reports.lock().unwrap().push(report);
            true
        }
    }

    fn test_ctx(inbound_json: &Value) -> UnifiedRequestContext {
        let raw = Bytes::from(serde_json::to_vec(inbound_json).unwrap());
        UnifiedRequestContext {
            request_id: CompactString::const_new("gw-req-safe-jev-1"),
            api_key: ApiKeyAuthRecord {
                id: CompactString::const_new("ak-safe-1"),
                ..ApiKeyAuthRecord::default()
            },
            endpoint_kind: super::super::InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            raw_body: raw,
            client_ip: Some(CompactString::const_new("198.51.100.9")),
            device_id: None,
        }
    }

    fn test_guard(gate: Arc<RecordingGate>, inbound: Value) -> Upstream400Guard {
        let raw = Bytes::from(serde_json::to_vec(&inbound).unwrap());
        Upstream400Guard {
            gate,
            engine: Arc::new(SchedulerEngine::new(Default::default())),
            node_key: CompactString::const_new("claude_vm:vm-1"),
            cooldown: false,
            principal: RiskPrincipal::default(),
            platform: "claude",
            protocol: WireProtocol::Anthropic,
            model: "claude-sonnet-4-6".to_owned(),
            target: TargetChannel::CcNativeCrag,
            check_state_mismatch: false,
            raw_body: raw,
            inbound_json: Some(Arc::new(inbound)),
            inflight: None,
        }
    }

    #[tokio::test]
    async fn safe_jev_feedback_fires_only_on_upstream_content_policy_rejection() {
        let inbound = json!({
            "model": "claude-sonnet-4-6",
            "system": "User original system prompt",
            "messages": [{"role": "user", "content": "Original user message"}],
            "metadata": {"user_id": "u-secret"}
        });
        let ctx = test_ctx(&inbound);
        let gate = RecordingGate::new();
        let guard = test_guard(Arc::clone(&gate), inbound);

        // Non-policy cases must NOT trigger Safe-JEV feedback: 429, 401, 500, context length, syntax 400.
        let non_policy = [
            (429, "rate_limit_error", "too many requests", false, false),
            (401, "authentication_error", "invalid api key", false, false),
            (500, "api_error", "internal server error", true, false),
            (
                400,
                "invalid_request_error",
                "prompt is too long: 210000 tokens > 200000 maximum",
                false,
                true,
            ),
            (
                400,
                "invalid_request_error",
                "messages: Field required",
                false,
                false,
            ),
        ];
        for (status, code, msg, retryable, ctx_len) in non_policy {
            let err = CanonicalStreamError {
                code: CompactString::new(code),
                message: msg.to_owned(),
                status,
                retryable,
                is_context_length_exceeded: ctx_len,
            };
            let _ = guard.evaluate(&ctx, &err, Some(msg), None).await;
        }
        assert!(
            gate.reports.lock().unwrap().is_empty(),
            "non-policy upstream errors must never report to Safe-JEV feedback"
        );

        // Genuine content-policy 400 triggers feedback with original inbound request.
        let policy_body = r#"{"type":"error","error":{"type":"invalid_request_error","message":"Output blocked by content filtering policy"}}"#;
        let policy_err = CanonicalStreamError {
            code: CompactString::const_new("invalid_request_error"),
            message: "Output blocked by content filtering policy".to_owned(),
            status: 400,
            retryable: false,
            is_context_length_exceeded: false,
        };
        let guarded = guard
            .evaluate(&ctx, &policy_err, Some(policy_body), None)
            .await;
        assert!(guarded.is_some());
        let reports = gate.reports.lock().unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].gateway_request_id, "gw-req-safe-jev-1");
        assert_eq!(reports[0].api_key_id, "ak-safe-1");
        assert_eq!(reports[0].original_protocol, "anthropic_messages");
        assert_eq!(reports[0].upstream_provider, "anthropic");
        assert_eq!(reports[0].http_status, 400);
        assert_eq!(
            reports[0].original_request["system"],
            "User original system prompt"
        );
        assert_eq!(
            reports[0].upstream_error_body["error"]["message"],
            "Output blocked by content filtering policy"
        );
    }
}
