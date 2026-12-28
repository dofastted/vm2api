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
