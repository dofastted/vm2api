//! One write-back decision for an upstream HTTP or SSE bad request, plus Safe-JEV
//! upstream content-policy rejection reporting (non-2xx and structured HTTP 200 policy stops).
//! A normal stop reason never enters `Upstream400Guard` or session/device bans, and HTTP 200
//! structured policy stops ONLY feed Safe-JEV's opt-in async telemetry — never bans.
use super::{
    Arc, BoundedRefusalRecordOutcome, Bytes, CanonicalStreamError, CompactString, Duration,
    FlatStopReason, IMAGE_GENERATION_BLOCKED, Instant, RiskPrincipal, SchedulerEngine,
    TargetChannel, UnifiedRequestContext, Value, WireProtocol,
    classify_craggemini_stateful_tool_mismatch_400, classify_upstream_400_error,
    is_codex_account_model_unsupported, is_context_length_exceeded_message, json,
};
use crate::api_direct::is_api_content_policy_error_text;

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

pub(super) fn safe_jev_protocol_name(protocol: WireProtocol) -> &'static str {
    match protocol {
        WireProtocol::Anthropic => "anthropic_messages",
        WireProtocol::OpenAiChat => "openai_chat_completions",
        WireProtocol::OpenAiResponses => "openai_responses",
        WireProtocol::Gemini => "gemini_generate_content",
    }
}

pub(super) fn safe_jev_upstream_provider_name(
    platform: Option<&str>,
    target: TargetChannel,
) -> &str {
    match platform {
        Some("claude") => "anthropic",
        Some("gpt") => "openai",
        Some("google") => "google",
        Some(other) if !other.is_empty() => other,
        _ => match target {
            TargetChannel::CcNativeCrag
            | TargetChannel::CcNativeShm
            | TargetChannel::ApiDirect(WireProtocol::Anthropic) => "anthropic",
            TargetChannel::CodexOAuth
            | TargetChannel::Siwc
            | TargetChannel::ApiDirect(WireProtocol::OpenAiChat)
            | TargetChannel::ApiDirect(WireProtocol::OpenAiResponses) => "openai",
            TargetChannel::GeminiCrag
            | TargetChannel::GoogleAiPlan
            | TargetChannel::ApiDirect(WireProtocol::Gemini) => "google",
        },
    }
}

pub(super) fn is_safe_jev_anthropic_upstream(
    platform: Option<&str>,
    target: TargetChannel,
) -> bool {
    safe_jev_upstream_provider_name(platform, target) == "anthropic"
}

fn is_third_party_client_billing_text(lower: &str) -> bool {
    lower.contains("third-party apps")
        || lower.contains("third party apps")
        || lower.contains("claude code is only authorized")
        || (lower.contains("extra usage") && lower.contains("third-party"))
}

pub(super) fn is_safe_jev_non_2xx_policy_rejection(
    platform: Option<&str>,
    target: TargetChannel,
    http_status: u16,
    error_code: Option<&str>,
    error_message: &str,
    is_context_length_exceeded: bool,
) -> bool {
    if !is_safe_jev_anthropic_upstream(platform, target) {
        return false;
    }
    if is_context_length_exceeded || !matches!(http_status, 400 | 403) {
        return false;
    }
    let code = error_code.unwrap_or("").trim();
    if is_context_length_exceeded_message(error_message) {
        return false;
    }
    let combined = if code.is_empty() {
        error_message.to_owned()
    } else {
        format!("{code}\n{error_message}")
    };
    let lower = combined.to_ascii_lowercase();
    if is_third_party_client_billing_text(&lower) {
        return false;
    }
    if http_status == 400
        && classify_upstream_400_error(400, Some(code), error_message, None)
            .is_some_and(|v| v.is_policy_refusal)
    {
        return true;
    }
    is_api_content_policy_error_text(&combined)
}

pub(super) fn is_safe_jev_200_policy_stop(
    stop_reason: Option<&FlatStopReason>,
    stop_reason_str: Option<&str>,
    target_channel: TargetChannel,
    _gemini_raw_finish_reason: Option<&str>,
) -> Option<&'static str> {
    if !matches!(
        target_channel,
        TargetChannel::CcNativeCrag
            | TargetChannel::CcNativeShm
            | TargetChannel::ApiDirect(WireProtocol::Anthropic)
    ) {
        return None;
    }

    match stop_reason {
        Some(FlatStopReason::Refusal) => return Some("refusal"),
        Some(FlatStopReason::ContentFilter) => return Some("content_filter"),
        Some(_) => return None,
        None => {}
    }

    let s = stop_reason_str?.trim();
    if s.eq_ignore_ascii_case("refusal") {
        Some("refusal")
    } else if s.eq_ignore_ascii_case("content_filter") {
        Some("content_filter")
    } else {
        None
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Safe-JEV feedback reporting needs request metadata, protocol, channel, and raw/parsed body handles"
)]
pub(super) fn report_safe_jev_policy_rejection(
    gate: &dyn gateway_risk::PreDispatchGate,
    ctx: &UnifiedRequestContext,
    protocol: WireProtocol,
    platform: Option<&str>,
    target: TargetChannel,
    http_status: u16,
    inbound_json: Option<&Arc<Value>>,
    raw_body: &Bytes,
    upstream_error_body: gateway_risk::FeedbackJsonInput,
    error_bytes_hint: usize,
) -> bool {
    if !is_safe_jev_anthropic_upstream(platform, target) {
        return false;
    }
    let original_request = if let Some(arc) = inbound_json {
        gateway_risk::FeedbackJsonInput::Parsed(Arc::clone(arc))
    } else if !raw_body.is_empty() {
        gateway_risk::FeedbackJsonInput::RawBytes(raw_body.clone())
    } else {
        return false;
    };
    let estimated_bytes = raw_body.len().saturating_add(error_bytes_hint);
    gate.report_safe_jev_upstream_rejection(gateway_risk::SafeJevRejectionReport {
        gateway_request_id: ctx.request_id.to_string(),
        api_key_id: ctx.api_key.id.to_string(),
        original_protocol: safe_jev_protocol_name(protocol).to_owned(),
        upstream_provider: safe_jev_upstream_provider_name(platform, target).to_owned(),
        http_status,
        original_request,
        upstream_error_body,
        estimated_bytes,
    })
}

/// Submit Safe-JEV feedback for an HTTP 200 structured upstream content-policy stop reason.
/// Never triggers session/device bans or `refusal_guards` writes.
#[expect(
    clippy::too_many_arguments,
    reason = "HTTP 200 policy stop reporting carries request context, stop reason metadata, and raw/parsed request handles"
)]
pub(super) fn maybe_report_safe_jev_200_policy_stop(
    gate: &dyn gateway_risk::PreDispatchGate,
    ctx: &UnifiedRequestContext,
    protocol: WireProtocol,
    platform: Option<&str>,
    target: TargetChannel,
    inbound_json: Option<&Arc<Value>>,
    stop_reason: Option<&FlatStopReason>,
    stop_reason_str: Option<&str>,
    gemini_raw_finish_reason: Option<&str>,
    stop_details_category: Option<&str>,
) -> bool {
    let Some(policy_stop) = is_safe_jev_200_policy_stop(
        stop_reason,
        stop_reason_str,
        target,
        gemini_raw_finish_reason,
    ) else {
        return false;
    };
    let mut body = json!({
        "type": "upstream_policy_stop",
        "stop_reason": policy_stop,
    });
    if let Some(cat) = stop_details_category
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        body["stop_details_category"] = Value::String(cat.to_owned());
    }
    report_safe_jev_policy_rejection(
        gate,
        ctx,
        protocol,
        platform,
        target,
        200,
        inbound_json,
        &ctx.raw_body,
        gateway_risk::FeedbackJsonInput::Parsed(Arc::new(body)),
        128,
    )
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
        let safe_jev_policy = is_safe_jev_non_2xx_policy_rejection(
            Some(self.platform),
            self.target,
            error.status,
            Some(code),
            text,
            error.is_context_length_exceeded,
        );
        if safe_jev_policy {
            report_safe_jev_policy_rejection(
                self.gate.as_ref(),
                ctx,
                self.protocol,
                Some(self.platform),
                self.target,
                error.status,
                self.inbound_json.as_ref(),
                &self.raw_body,
                gateway_risk::FeedbackJsonInput::RawErrorText {
                    code: code.to_owned(),
                    text: text.to_owned(),
                },
                text.len(),
            );
        }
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

        // Genuine content-policy 400 triggers feedback with shared Arc handle (no clone/parse on path).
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
        match &reports[0].original_request {
            gateway_risk::FeedbackJsonInput::Parsed(v) => {
                assert_eq!(v["system"], "User original system prompt");
            }
            other => panic!("expected Arc-shared Parsed original_request, got {other:?}"),
        }
        match &reports[0].upstream_error_body {
            gateway_risk::FeedbackJsonInput::RawErrorText { text, .. } => {
                assert!(text.contains("Output blocked by content filtering policy"));
            }
            other => panic!("expected RawErrorText upstream_error_body, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn safe_jev_feedback_ignores_openai_and_gemini_non_2xx_policy_rejections() {
        let inbound = json!({
            "model": "gpt-5.4",
            "messages": [{"role": "user", "content": "Original OpenAI prompt"}],
            "prompt_cache_key": "pck-1"
        });
        let ctx = test_ctx(&inbound);
        let gate = RecordingGate::new();
        let mut guard = test_guard(Arc::clone(&gate), inbound);
        guard.platform = "gpt";
        guard.protocol = WireProtocol::OpenAiChat;
        guard.target = TargetChannel::ApiDirect(WireProtocol::OpenAiChat);

        let oai_policy_body = r#"{"error":{"code":"content_policy_violation","type":"invalid_request_error","message":"Your request was rejected as a result of our safety system."}}"#;
        let oai_err = CanonicalStreamError {
            code: CompactString::const_new("content_policy_violation"),
            message: "Your request was rejected as a result of our safety system.".to_owned(),
            status: 400,
            retryable: false,
            is_context_length_exceeded: false,
        };
        let _ = guard
            .evaluate(&ctx, &oai_err, Some(oai_policy_body), None)
            .await;
        assert!(
            gate.reports.lock().unwrap().is_empty(),
            "OpenAI content_policy_violation must NOT trigger Safe-JEV feedback"
        );
    }

    #[test]
    fn safe_jev_non_2xx_and_200_policy_classifiers_cover_anthropic_only_and_exclude_model_text_refusals()
     {
        // Non-2xx: Anthropic 400/403 content policy triggers; OpenAI & Gemini do NOT trigger.
        assert!(is_safe_jev_non_2xx_policy_rejection(
            Some("claude"),
            TargetChannel::CcNativeCrag,
            400,
            Some("invalid_request_error"),
            "Output blocked by content filtering policy",
            false
        ));
        assert!(is_safe_jev_non_2xx_policy_rejection(
            Some("claude"),
            TargetChannel::ApiDirect(WireProtocol::Anthropic),
            403,
            Some("content_filter"),
            "Request blocked by content moderation policy",
            false
        ));
        assert!(!is_safe_jev_non_2xx_policy_rejection(
            Some("gpt"),
            TargetChannel::ApiDirect(WireProtocol::OpenAiChat),
            400,
            Some("content_policy_violation"),
            "Your request was rejected as a result of our safety system.",
            false
        ));
        assert!(!is_safe_jev_non_2xx_policy_rejection(
            Some("google"),
            TargetChannel::GeminiCrag,
            400,
            Some("gemini_content_rejected"),
            r#"{"error":{"code":"gemini_content_rejected","message":"PROHIBITED_CONTENT"}}"#,
            false
        ));
        // Non-2xx exclusions: 429, context overflow, third-party billing.
        assert!(!is_safe_jev_non_2xx_policy_rejection(
            Some("claude"),
            TargetChannel::CcNativeCrag,
            429,
            Some("rate_limit_error"),
            "content_filter",
            false
        ));
        assert!(!is_safe_jev_non_2xx_policy_rejection(
            Some("claude"),
            TargetChannel::CcNativeCrag,
            400,
            Some("invalid_request_error"),
            "Extra usage is required for third-party apps",
            false
        ));
        assert!(!is_safe_jev_non_2xx_policy_rejection(
            Some("claude"),
            TargetChannel::CcNativeCrag,
            400,
            Some("context_length_exceeded"),
            "prompt is too long",
            true
        ));

        // HTTP 200 structured policy stops: ONLY Anthropic refusal / content_filter.
        assert_eq!(
            is_safe_jev_200_policy_stop(
                Some(&FlatStopReason::Refusal),
                None,
                TargetChannel::CcNativeCrag,
                None
            ),
            Some("refusal")
        );
        assert_eq!(
            is_safe_jev_200_policy_stop(None, Some("refusal"), TargetChannel::CcNativeCrag, None),
            Some("refusal")
        );
        assert_eq!(
            is_safe_jev_200_policy_stop(
                Some(&FlatStopReason::ContentFilter),
                None,
                TargetChannel::ApiDirect(WireProtocol::Anthropic),
                None
            ),
            Some("content_filter")
        );
        // Exclusions: Model's own polite text refusal (EndTurn / end_turn / max_tokens) MUST NOT trigger.
        assert_eq!(
            is_safe_jev_200_policy_stop(
                Some(&FlatStopReason::EndTurn),
                Some("end_turn"),
                TargetChannel::CcNativeCrag,
                None
            ),
            None
        );
        assert_eq!(
            is_safe_jev_200_policy_stop(
                Some(&FlatStopReason::MaxTokens),
                Some("max_tokens"),
                TargetChannel::CcNativeCrag,
                None
            ),
            None
        );
    }

    #[test]
    fn safe_jev_200_policy_stop_helper_reports_http_200_without_banning() {
        let inbound = json!({
            "model": "claude-sonnet-4-6",
            "messages": [{"role": "user", "content": "test prompt"}]
        });
        let ctx = test_ctx(&inbound);
        let gate = RecordingGate::new();
        let inbound_arc = Arc::new(inbound);

        // Normal model text refusal (EndTurn) -> does NOT report.
        assert!(!maybe_report_safe_jev_200_policy_stop(
            gate.as_ref(),
            &ctx,
            WireProtocol::Anthropic,
            Some("claude"),
            TargetChannel::CcNativeCrag,
            Some(&inbound_arc),
            Some(&FlatStopReason::EndTurn),
            Some("end_turn"),
            None,
            None,
        ));
        assert!(gate.reports.lock().unwrap().is_empty());

        // Structured HTTP 200 refusal -> reports with http_status=200 and stop_reason=refusal.
        assert!(maybe_report_safe_jev_200_policy_stop(
            gate.as_ref(),
            &ctx,
            WireProtocol::Anthropic,
            Some("claude"),
            TargetChannel::CcNativeCrag,
            Some(&inbound_arc),
            Some(&FlatStopReason::Refusal),
            Some("refusal"),
            None,
            Some("cyber"),
        ));
        let reports = gate.reports.lock().unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].http_status, 200);
        assert_eq!(reports[0].upstream_provider, "anthropic");
        match &reports[0].upstream_error_body {
            gateway_risk::FeedbackJsonInput::Parsed(v) => {
                assert_eq!(v["type"], "upstream_policy_stop");
                assert_eq!(v["stop_reason"], "refusal");
                assert_eq!(v["stop_details_category"], "cyber");
            }
            other => panic!("expected structured 200 policy stop body, got {other:?}"),
        }
    }

    #[test]
    fn safe_jev_feedback_narrows_to_anthropic_and_ignores_openai_and_gemini() {
        let inbound = json!({
            "model": "gpt-5.4",
            "messages": [{"role": "user", "content": "test"}]
        });
        let ctx = test_ctx(&inbound);
        let gate = RecordingGate::new();
        let inbound_arc = Arc::new(inbound);

        assert_eq!(
            is_safe_jev_200_policy_stop(
                Some(&FlatStopReason::ContentFilter),
                Some("content_filter"),
                TargetChannel::ApiDirect(WireProtocol::OpenAiChat),
                None,
            ),
            None,
            "OpenAI Chat content_filter must NOT trigger Safe-JEV feedback"
        );
        assert_eq!(
            is_safe_jev_200_policy_stop(
                Some(&FlatStopReason::Refusal),
                Some("refusal"),
                TargetChannel::CodexOAuth,
                None,
            ),
            None,
            "Codex content_filter must NOT trigger Safe-JEV feedback"
        );
        assert_eq!(
            is_safe_jev_200_policy_stop(
                Some(&FlatStopReason::Refusal),
                Some("refusal"),
                TargetChannel::GeminiCrag,
                Some("SAFETY"),
            ),
            None,
            "Gemini SAFETY must NOT trigger Safe-JEV feedback"
        );
        assert!(!maybe_report_safe_jev_200_policy_stop(
            gate.as_ref(),
            &ctx,
            WireProtocol::OpenAiChat,
            Some("gpt"),
            TargetChannel::ApiDirect(WireProtocol::OpenAiChat),
            Some(&inbound_arc),
            Some(&FlatStopReason::ContentFilter),
            Some("content_filter"),
            None,
            None,
        ));
        assert!(gate.reports.lock().unwrap().is_empty());
    }
}
