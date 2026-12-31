//! Pre-commit failure classification, attempt diagnostics, failover resolution, terminal error rendering, and retry helpers.

use super::{
    Arc, BTreeMap, Bytes, CanonicalStreamError, CcEchoHeaders, CodexOverload, CompactString,
    DebugOutboundCapture, Duration, ErrorClass, ExtraBillingUsage, FailoverConfig, FailureReport,
    FlatUsage, GEMINI_FIRST_BYTE_TIMEOUT_CODE, HashSet, HeaderMap, HeaderName, HeaderValue,
    Instant, LeaseGuard, LogSink, NodeKey, NodeTelemetryUpdate, ParsedInbound, PoolId,
    PreCommitSseError, QuotaHeaders, ReleaseOutcome, RenderedClientResponse, RequestAttemptRow,
    ResolvedRequestLog, SchedulerEngine, StatusCode, TargetChannel, TelemetryBatchRequest,
    TelemetrySource, Value, WireError, WireProtocol, build_session_home_slot_busy_payload,
    classify_gemini_canonical_error_with_raw, codex_overload, fable_cooldown_scope,
    gemini_429_flavour_details, is_context_length_exceeded_message,
    is_gemini_individual_quota_text, is_zero_execution_slot_busy, parse_sse_frame_event,
    write_error_as,
};

pub(super) const MAX_ERROR_SNIPPET_BYTES: usize = 64 * 1024;

/// Seconds left on CRAG's own principal cooldown, when its 429 says the local gate refused the
/// request. A marker without a positive count is not recognised.
pub(super) fn crag_local_cooldown_sec(body: &Value) -> Option<u64> {
    let details = &body["error"]["details"];
    (details["cooldown_source"] == "crag_local_gate")
        .then(|| details["cooldown_remaining_sec"].as_u64())
        .flatten()
        .filter(|&sec| sec > 0)
}

/// On authenticated `/internal/v1/messages`, CRAG attaches `x-kin-provider-result` to
/// provider errors, even when the provider has no request ID. CRAG 6.0.26 has no
/// positive local marker, so only accept its bare validation shape for private fields.
pub(super) fn is_crag_local_validation(headers: &HeaderMap, body: &Value) -> bool {
    if headers.contains_key("x-kin-provider-result")
        || headers.get("x-kin-upstream-sent").is_some_and(|v| v == "1")
        || headers.contains_key("request-id")
        || headers.contains_key("x-request-id")
        || body["type"] != "error"
        || body["error"]["type"] != "invalid_request_error"
        || body.as_object().is_none_or(|obj| obj.len() != 2)
        || body["error"].as_object().is_none_or(|obj| obj.len() != 2)
    {
        return false;
    }
    if headers.contains_key(crate::agent_sessions::HEADER_CRAG_EXECUTION_PHASE) {
        return crate::agent_sessions::has_explicit_pre_execution_marker(headers);
    }
    let Some((field, _)) = body["error"]["message"]
        .as_str()
        .and_then(|s| s.split_once(" must be "))
    else {
        return false;
    };
    matches!(
        field.split('.').next(),
        Some("cache_ttl" | "session_slots" | "crag_options" | "crag_prompt" | "gateway_policy")
    )
}

/// Classify retryable Gemini turn-isolation 503 errors (`"Gemini turn unavailable"`) so they
/// enter `resolve_unified_pre_commit_failure` and activate account failover instead of returning
/// 503 immediately.
///
/// Returns `Some((error_class, hard_exclude_node))`:
/// - `gemini_environment_conflict`: the scheduler briefly excludes this stale environment
///   and unbinds the failed session without revoking the credential.
/// - Account-scoped `gemini_operation_busy` (host admission 409) / `gemini_turn_state_unavailable`:
///   `ErrorClass::KernelBusy` (zero node health penalty; excludes this node for the remainder of
///   the request and switches to another eligible account).
/// - Session-scoped `gemini_operation_busy` (`session_turn_busy == true`, from `TurnPool`):
///   returns `None` because the lock key is account-independent and switching healthy nodes
///   cannot succeed.
/// - `gemini_submission_uncertain` / `gemini_turn_binding_unavailable` /
///   `gemini_environment_required`: `ErrorClass::Server5xx` + hard-exclude this node so we never
///   replay onto an uncertain or misconfigured account, switching immediately to another account.
///
/// Non-retryable hard blocks (e.g. Claude `license_binding_mismatch` 403, `gemini_waf_required`,
/// `google_ai_plan_reauth_required`, `gemini_turn_envelope_required`, `gemini_cancel_target_invalid`)
/// return `None` and stay terminal `Blocked`.
pub(super) fn classify_retryable_gemini_turn_blocked(
    target_channel: TargetChannel,
    http_status: u16,
    code: &str,
    pinned: bool,
    session_turn_busy: bool,
) -> Option<(ErrorClass, bool)> {
    if target_channel == TargetChannel::GeminiCrag
        && http_status == 504
        && code == GEMINI_FIRST_BYTE_TIMEOUT_CODE
    {
        // The kernel turn was cancelled; exclude this account for the rest of the request so the
        // still-running turn is never re-submitted, but it is a slow turn, not an account fault
        // (`scheduler_core::health` exempts first-byte timeouts from ban/cooldown).
        return Some((ErrorClass::Timeout, true));
    }
    if target_channel != TargetChannel::GeminiCrag || http_status != 503 {
        return None;
    }
    match code {
        // Pinned diagnostics keep the existing terminal rendering and health accounting.
        "gemini_maintenance_draining" if pinned => Some((ErrorClass::KernelBusy, false)),
        "gemini_operation_busy" if session_turn_busy => None,
        "gemini_admission_unavailable"
        | "gemini_environment_conflict"
        | crate::craggemini_client::GEMINI_ENV_COLD
        | "gemini_operation_busy"
        | "gemini_turn_state_unavailable" => Some((ErrorClass::KernelBusy, true)),
        "gemini_submission_uncertain"
        | "gemini_turn_binding_unavailable"
        | "gemini_environment_required" => Some((ErrorClass::Server5xx, true)),
        _ => None,
    }
}

/// Whether a Gemini pre-dispatch `GatewayError::Blocked` code guarantees the turn was never
/// submitted to the upstream kernel and the bound account remains valid, so existing
/// `GeminiToolContinuationStore` bindings should be preserved for the client's retry.
pub(super) fn preserves_gemini_tool_continuations_on_blocked(code: &str) -> bool {
    matches!(
        code,
        "gemini_operation_busy"
            | "gemini_admission_unavailable"
            | crate::craggemini_client::GEMINI_ENV_COLD
            | "gemini_maintenance_draining"
    )
}

pub(super) const ATTEMPT_ERROR_DETAIL_MAX_BYTES: usize = 2048;

pub(super) fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

/// The one client wording for "the pool cannot take this request right now". Same text as
/// `CLIENT_POOL_BUSY_MESSAGE` in `vm2-core`.
pub const CLIENT_POOL_BUSY_MESSAGE: &str = "号池负载过高，稍后再试";

/// Header marking a local pre-dispatch offload refusal (never forwarded upstream).
pub const HEADER_VM2API_OFFLOAD: &str = "x-vm2api-offload";
/// Offload header value when Codex prefill pressure budget is exceeded.
pub const OFFLOAD_PREFILL_BUDGET_EXCEEDED: &str = "prefill_budget_exceeded";

/// Map `ScheduleError` with `ErrorCode::PrefillBudgetExceeded` directly to HTTP 503
/// carrying `X-Vm2api-Offload: prefill_budget_exceeded` and `Retry-After: 1`
/// (never dispatching upstream).
pub fn prefill_budget_exceeded_response(
    inbound_proto: WireProtocol,
    sched_err: &scheduler_proto::ScheduleError,
) -> Option<RenderedClientResponse> {
    if sched_err.code() != scheduler_proto::ErrorCode::PrefillBudgetExceeded {
        return None;
    }
    let canonical = CanonicalStreamError {
        code: CompactString::const_new(OFFLOAD_PREFILL_BUDGET_EXCEEDED),
        message: sched_err.to_string(),
        status: 503,
        retryable: true,
        is_context_length_exceeded: false,
    };
    let mut rendered = write_error_as(inbound_proto, &canonical);
    rendered.status = StatusCode::SERVICE_UNAVAILABLE;
    rendered.headers.insert(
        HeaderName::from_static(HEADER_VM2API_OFFLOAD),
        HeaderValue::from_static(OFFLOAD_PREFILL_BUDGET_EXCEEDED),
    );
    let retry_sec = sched_err.retry_after_sec().unwrap_or(1).max(1);
    if let Ok(val) = HeaderValue::from_str(&retry_sec.to_string()) {
        rendered.headers.insert(http::header::RETRY_AFTER, val);
    }
    Some(rendered)
}

/// Every key of the channel is bound to a proxy that was deleted, disabled or has no address.
pub(super) const KEY_PROXY_UNAVAILABLE: &str = "api_key_proxy_unavailable";

/// Cooldown expiry can be days away; clients must not sleep that long.
const BUSY_RETRY_AFTER_MAX_SEC: u64 = 60;

/// `429 pool_overloaded`: replaces every internal capacity / account-pool error in client replies.
/// Usage logs keep the original code and explain.
pub fn pool_busy_canonical() -> CanonicalStreamError {
    CanonicalStreamError {
        code: CompactString::const_new("pool_overloaded"),
        message: CLIENT_POOL_BUSY_MESSAGE.to_owned(),
        status: 429,
        retryable: true,
        is_context_length_exceeded: false,
    }
}

/// `Some(retry_after_sec)` when the scheduler could not give the request an execution position.
/// Authorization, bad-request and unsupported-model rejections keep their own answers.
pub fn schedule_busy_retry_after(sched_err: &scheduler_proto::ScheduleError) -> Option<u64> {
    use scheduler_proto::ScheduleError as E;
    match sched_err {
        E::PoolExhausted { explain, .. }
            if !explain.excluded.is_empty()
                && explain.order.is_empty()
                && explain
                    .excluded
                    .iter()
                    .all(|e| e.reason == scheduler_proto::ExcludeReason::ModelUnsupported) =>
        {
            None
        }
        E::PoolExhausted { .. }
        | E::PoolQueueFull { .. }
        | E::SessionQueueFull
        | E::SessionQueueTimeout
        | E::SessionInFlight
        | E::NodeBusy { .. }
        | E::SessionNodeBusy { .. }
        | E::NotBootstrapped
        | E::ConfigVersionTimeout { .. } => Some(
            sched_err
                .retry_after_sec()
                .unwrap_or(1)
                .clamp(1, BUSY_RETRY_AFTER_MAX_SEC),
        ),
        _ => None,
    }
}

/// An explicit upstream content-policy refusal (usage policy, content filter, "unable to
/// respond") judges the prompt, not the account. It keeps its request-level handling even when
/// it arrives with a 403 that the status-only classifier files under `AuthError`.
pub(super) fn is_explicit_policy_refusal(canonical: &CanonicalStreamError) -> bool {
    if canonical.code.as_str() == "refusal_guard" {
        return true;
    }
    let check_status = if canonical.status == 403 {
        400
    } else {
        canonical.status
    };
    gateway_risk::pre_dispatch::classify_upstream_400_error(
        check_status,
        Some(canonical.code.as_str()),
        canonical.message.as_str(),
        None,
    )
    .is_some_and(|verdict| verdict.is_policy_refusal)
}

/// Failures that describe the selected account rather than the request: switch accounts, and
/// never show the upstream text to the client.
pub(super) fn is_account_side_failure_class(class: ErrorClass) -> bool {
    matches!(
        class,
        ErrorClass::PermanentBan
            | ErrorClass::AuthError
            | ErrorClass::RateLimit429
            | ErrorClass::QuotaExhausted
    )
}

/// A Codex slot answered HTTP 400 `... is not supported when using Codex with a ChatGPT account`:
/// the account behind the slot cannot serve the requested model (seat revoked, plan downgraded,
/// account catalog without the model). It describes the account, so the request must switch to
/// another node. The wording is Codex-specific and only honoured on the Codex channel.
pub(super) fn is_codex_account_model_unsupported(
    channel: TargetChannel,
    canonical: &CanonicalStreamError,
) -> bool {
    channel == TargetChannel::CodexOAuth
        && scheduler_core::health::is_account_model_unsupported_400(
            canonical.status,
            canonical.message.as_str(),
        )
}

/// A recognized capability rejection still gates the slot if replay was explicitly vetoed.
pub(super) fn codex_audio_failover(payload: &Value) -> Option<bool> {
    let permits_retry = |body: &Value| {
        body["failoverable"] != false
            && body["error"]["failoverable"] != false
            && body["error"]["details"]["retryable"] != false
    };
    let mut retry = permits_retry(payload);
    // Kernel HTTP rejections embed the upstream JSON. First-event WS errors are direct.
    let nested: Value;
    let error = if payload["error"]["code"] == "upstream_status" {
        let raw = payload["error"]["message"]
            .as_str()?
            .strip_prefix("upstream status 400: ")?;
        nested = serde_json::from_str(raw).ok()?;
        retry &= permits_retry(&nested);
        &nested["error"]
    } else {
        &payload["error"]
    };
    let unsupported = error["type"] == "invalid_request_error"
        && error["code"] == "invalid_value"
        && error["param"] == "input"
        && error["message"].as_str().is_some_and(|msg| {
            let msg = msg.trim();
            let msg = msg.strip_suffix(['.', '!', '?']).unwrap_or(msg);
            msg.eq_ignore_ascii_case("audio input is not supported by this model")
                || msg.eq_ignore_ascii_case("this model does not support audio input")
        });
    unsupported.then_some(retry)
}

#[derive(Clone, Debug)]
pub(super) struct PendingAttemptFailure {
    pub(super) canonical: CanonicalStreamError,
    pub(super) error_class: ErrorClass,
    pub(super) scheduler_signature: Option<CompactString>,
    pub(super) retry_after_sec: Option<u64>,
    /// Explicit client `Retry-After` seconds for terminal responses (e.g. remaining Gemini
    /// session turn quarantine TTL) without altering scheduler account cooldown duration.
    pub(super) client_retry_after_sec: Option<u64>,
    pub(super) quota_headers: Option<QuotaHeaders>,
    pub(super) cooldown_scope: Option<CompactString>,
    pub(super) retry_same_account: bool,
    pub(super) wording_only_ban: bool,
    pub(super) upstream_reason: Option<CompactString>,
    pub(super) action_url: Option<String>,
    pub(super) html_or_edge_403: bool,
    pub(super) quota_exhausted_confirmed: Option<bool>,
    pub(super) auth_dead: bool,
    pub(super) auth_dead_reason: Option<CompactString>,
}

impl PendingAttemptFailure {
    /// Apply last so a quota or auth classification cannot re-enable replay.
    pub(super) fn with_retry_veto(mut self, veto: bool) -> Self {
        if veto {
            self.canonical.retryable = false;
            self.retry_same_account = false;
        }
        self
    }

    pub(super) fn from_canonical(
        mut canonical: CanonicalStreamError,
        quota_headers: Option<QuotaHeaders>,
        retry_same_account: bool,
    ) -> Self {
        let is_individual_quota = is_gemini_individual_quota_text(&canonical.message);
        let combined = format!("{} {}", canonical.code, canonical.message).to_ascii_lowercase();
        let unauthorized_detail =
            crate::quota_headers::is_openai_unauthorized_detail(&canonical.message);
        let deactivated_ws = crate::quota_headers::is_deactivated_workspace(&combined);
        let is_perm_ban = crate::quota_headers::is_permanent_ban_text(&combined)
            || deactivated_ws
            || unauthorized_detail;
        let wording_only_ban = unauthorized_detail
            || (is_perm_ban && crate::quota_headers::is_wording_only_ban_text(&combined));
        let upstream_reason = crate::quota_headers::extract_structured_upstream_reason(&combined);
        let html_or_edge_403 =
            canonical.status == 403 && crate::quota_headers::is_proxy_edge_403(&combined);
        let action_url = crate::quota_headers::extract_action_url(&canonical.message);
        // Keep these in step with `classify_upstream_http_response`, which sorts the same upstream
        // failures when they arrive as a plain HTTP error instead of a pre-first-frame SSE error.
        let lower_msg = canonical.message.to_ascii_lowercase();
        let single_model_capacity = matches!(canonical.status, 429 | 502 | 503)
            && crate::quota_headers::is_single_model_capacity_body(&combined);
        let error_class = if canonical.is_context_length_exceeded
            || is_context_length_exceeded_message(&canonical.message)
        {
            ErrorClass::ContextTooLong
        } else if matches!(canonical.status, 408 | 504) {
            ErrorClass::Timeout
        } else if canonical.code.as_str() == "runtime_queue_full"
            || lower_msg.contains("runtime queue is full")
        {
            ErrorClass::KernelBusy
        } else if single_model_capacity {
            ErrorClass::RateLimit429
        } else if matches!(canonical.status, 500..=599)
            && crate::quota_headers::is_overloaded_text(&combined)
        {
            // An upstream overload that arrives as a pre-first-frame stream error (Codex
            // `server_is_overloaded`, Anthropic `overloaded_error`) is the same failure the HTTP
            // path already sorts as `Overloaded529`; without this it fell through to `Server5xx`
            // (30s transient ban plus the node cooldown ladder).
            ErrorClass::Overloaded529
        } else if html_or_edge_403 {
            ErrorClass::Transport
        } else if matches!(canonical.status, 400..=403) && is_perm_ban {
            ErrorClass::PermanentBan
        } else if canonical.status == 400
            && (crate::quota_headers::is_credit_balance_error(&combined)
                || crate::quota_headers::is_identity_verification_required(&combined))
        {
            ErrorClass::AuthError
        } else {
            match canonical.status {
                429 if is_individual_quota => ErrorClass::QuotaExhausted,
                429 => ErrorClass::RateLimit429,
                529 => ErrorClass::Overloaded529,
                401 | 403 => ErrorClass::AuthError,
                400..=499 => ErrorClass::Client4xx,
                _ => ErrorClass::Server5xx,
            }
        };
        let is_verify = crate::quota_headers::is_identity_verification_required(&combined);
        let is_loc = crate::quota_headers::is_google_location_restriction(&combined);
        let auth_dead = is_verify
            || is_loc
            || (matches!(
                error_class,
                ErrorClass::AuthError | ErrorClass::PermanentBan
            ) && !wording_only_ban);
        let auth_dead_reason = if !auth_dead {
            None
        } else if is_verify {
            Some(CompactString::const_new("verification_required"))
        } else if is_loc {
            Some(CompactString::const_new("location_unsupported"))
        } else if error_class == ErrorClass::PermanentBan {
            Some(CompactString::const_new("permanent_ban"))
        } else {
            Some(CompactString::const_new("auth_dead"))
        };
        // A pre-first-frame SSE `authentication_error`/`permission_error` arrives non-retryable,
        // but it describes this account, not the request: another account can still serve it.
        if is_account_side_failure_class(error_class) && !is_explicit_policy_refusal(&canonical) {
            canonical.retryable = true;
        }
        let cooldown_scope = fable_cooldown_scope(canonical.code.as_str());
        Self {
            canonical,
            error_class,
            scheduler_signature: single_model_capacity.then(|| {
                CompactString::const_new(
                    scheduler_core::health::MODEL_CAPACITY_RATE_LIMIT_SIGNATURE,
                )
            }),
            retry_after_sec: None,
            client_retry_after_sec: None,
            quota_headers,
            cooldown_scope,
            retry_same_account: retry_same_account && !single_model_capacity,
            wording_only_ban,
            upstream_reason,
            action_url,
            html_or_edge_403,
            quota_exhausted_confirmed: single_model_capacity.then_some(false),
            auth_dead,
            auth_dead_reason,
        }
    }

    pub(super) fn from_craggemini_image_error(
        channel: TargetChannel,
        error: &CanonicalStreamError,
        raw: Option<&str>,
        quota_headers: Option<QuotaHeaders>,
    ) -> Option<Self> {
        if channel != TargetChannel::GeminiCrag {
            return None;
        }
        let class = crate::quota_headers::craggemini_image_error(error.status, raw)?;
        let mut canonical = error.clone();
        canonical.code = class.reason.clone();
        canonical.is_context_length_exceeded = false;
        Some(Self::from_gemini_classification(
            canonical,
            quota_headers,
            class,
        ))
    }

    pub(super) fn from_gemini_canonical(
        canonical: CanonicalStreamError,
        quota_headers: Option<QuotaHeaders>,
        error_json: Option<&str>,
    ) -> Self {
        // PERMISSION_DENIED can carry the only account evidence in details[].reason.
        // Classify the frame like HTTP without copying its JSON into the wire message.
        let class = match (canonical.status, error_json) {
            (403, Some(raw)) => crate::quota_headers::classify_gemini_upstream_response(
                StatusCode::FORBIDDEN,
                &HeaderMap::new(),
                Some(raw),
                0,
            ),
            _ => classify_gemini_canonical_error_with_raw(
                canonical.status,
                canonical.code.as_str(),
                canonical.message.as_str(),
                error_json,
            ),
        };
        Self::from_gemini_classification(canonical, quota_headers, class)
    }

    fn from_gemini_classification(
        mut canonical: CanonicalStreamError,
        quota_headers: Option<QuotaHeaders>,
        class: crate::quota_headers::UpstreamHttpClassification,
    ) -> Self {
        if class.error_class == ErrorClass::ContextTooLong {
            canonical.is_context_length_exceeded = true;
        }
        canonical.retryable = class.retryable && !canonical.is_context_length_exceeded;
        let msg_lower = canonical.message.to_ascii_lowercase();
        let auth_dead_reason = if class.auth_dead {
            if class.reason == "gemini_account_verification_required"
                || class.upstream_reason.as_deref() == Some("VALIDATION_REQUIRED")
                || crate::quota_headers::is_identity_verification_required(&msg_lower)
            {
                Some(CompactString::const_new("verification_required"))
            } else if class.reason == "gemini_location_unsupported"
                || class.upstream_reason.as_deref() == Some("UNSUPPORTED_REGION")
            {
                Some(CompactString::const_new("location_unsupported"))
            } else if class.reason == "gemini_client_unsupported" {
                Some(CompactString::const_new("client_unsupported"))
            } else if class.error_class == ErrorClass::PermanentBan {
                Some(CompactString::const_new("permanent_ban"))
            } else {
                Some(CompactString::const_new("auth_dead"))
            }
        } else {
            None
        };
        Self {
            canonical,
            error_class: class.error_class,
            // Preserve the original wire code for diagnostics. The scheduler
            // consumes the same normalized signature as the HTTP path.
            scheduler_signature: Some(class.reason),
            retry_after_sec: class.retry_after_sec,
            client_retry_after_sec: None,
            quota_headers,
            cooldown_scope: None,
            retry_same_account: class.retry_same_account,
            wording_only_ban: class.wording_only_ban,
            upstream_reason: class.upstream_reason,
            action_url: class.action_url,
            html_or_edge_403: class.html_or_edge_403,
            quota_exhausted_confirmed: class.quota_exhausted_confirmed,
            auth_dead: class.auth_dead,
            auth_dead_reason,
        }
    }

    pub(super) fn with_gemini_raw_action_url(mut self, raw_error_json: Option<&str>) -> Self {
        if self.action_url.is_none()
            && let Some(raw) = raw_error_json
        {
            self.action_url = crate::quota_headers::extract_google_action_url(raw);
        }
        self
    }

    /// What the client sees when this failure ends the request. Account-side failures (ban,
    /// revoked/unverified/unlicensed account, account quota or rate limit) describe the pool's
    /// accounts, not the request, so the client gets the pool-busy answer; the upstream text stays
    /// in usage logs and failure reports.
    pub(super) fn client_canonical(&self) -> std::borrow::Cow<'_, CanonicalStreamError> {
        let c = &self.canonical;
        if is_explicit_policy_refusal(c) {
            return std::borrow::Cow::Borrowed(c);
        }
        // The Google AI Plan per-model limits carry the gateway's own wording (which model, when it
        // resets, switch models), not the account's upstream text, and it is actionable.
        if matches!(
            c.code.as_str(),
            "google_ai_plan_rate_limit" | "google_ai_plan_daily_limit"
        ) {
            return std::borrow::Cow::Borrowed(c);
        }
        if matches!(
            self.error_class,
            ErrorClass::RateLimit429 | ErrorClass::QuotaExhausted
        ) || is_account_side_failure_class(self.error_class)
            || c.code.as_str() == "crag_license_denied"
        {
            return std::borrow::Cow::Owned(pool_busy_canonical());
        }
        std::borrow::Cow::Borrowed(c)
    }

    pub(super) fn with_sse_timeout_signature(
        mut self,
        channel: TargetChannel,
        upstream_is_sse: bool,
    ) -> Self {
        // CRAG emits this exact error when its first-output timer expires before any output.
        // Preserve the wire error and use the scheduler's existing no-cooldown signature.
        if upstream_is_sse
            && channel == TargetChannel::CcNativeCrag
            && self.error_class == ErrorClass::Timeout
            && self.canonical.code == "timeout_error"
            && self.canonical.message == "request timed out: first_output"
        {
            self.scheduler_signature =
                Some(scheduler_core::health::FIRST_BYTE_TIMEOUT_SIGNATURE.into());
        }
        self
    }

    /// Report a zero-output idle timeout. With `cooldown_sec` 0 this only sinks the slot within its
    /// tier: one long silent step must not ban a healthy account.
    pub(super) fn with_codex_zero_output_stall(mut self, cooldown_sec: u64) -> Self {
        self.error_class = ErrorClass::Transport;
        self.retry_after_sec = Some(cooldown_sec);
        self.scheduler_signature = Some(CompactString::const_new(
            super::stream_tasks::CODEX_ZERO_OUTPUT_STALL_SIGNATURE,
        ));
        self
    }

    /// Make a Codex account-level "model not supported" 400 retryable so the request switches to
    /// another node, and stamp the scheduler signature that cools this model on this node.
    /// `error_class` stays `Client4xx`: the account is alive, and a caller that runs out of nodes
    /// still gets the original 400 with the original message.
    pub(super) fn with_codex_account_model_unsupported(mut self, channel: TargetChannel) -> Self {
        if is_codex_account_model_unsupported(channel, &self.canonical) {
            self.canonical.retryable = true;
            self.scheduler_signature =
                Some(scheduler_core::health::ACCOUNT_MODEL_UNSUPPORTED_SIGNATURE.into());
        }
        self
    }

    /// Enrich an in-band SSE failure with `Retry-After` and rejected-window classification from
    /// any `response_headers` / `codex.rate_limits` frame observed on the same stream (#4590).
    pub(super) fn with_frame_observation(
        mut self,
        obs: Option<&crate::codex_rate_limits::FrameQuotaObservation>,
        header_retry_after_sec: Option<u64>,
    ) -> Self {
        let single_model_capacity = self.scheduler_signature.as_deref()
            == Some(scheduler_core::health::MODEL_CAPACITY_RATE_LIMIT_SIGNATURE)
            || self.canonical.code.as_str()
                == scheduler_core::health::MODEL_CAPACITY_RATE_LIMIT_SIGNATURE
            || (matches!(self.canonical.status, 429 | 502 | 503)
                && crate::quota_headers::is_single_model_capacity_body(
                    &format!("{} {}", self.canonical.code, self.canonical.message)
                        .to_ascii_lowercase(),
                ));
        let frame_retry = obs.and_then(|o| o.retry_after_sec);
        if self.retry_after_sec.is_none() {
            self.retry_after_sec = if single_model_capacity {
                header_retry_after_sec
            } else {
                frame_retry.or(header_retry_after_sec)
            };
        }
        if !single_model_capacity
            && self.error_class == ErrorClass::RateLimit429
            && let Some(q) = obs.and_then(|o| o.quota.as_ref())
        {
            if q.rejected_5h || q.rejected_7d {
                self.error_class = ErrorClass::QuotaExhausted;
                if self.scheduler_signature.is_none() {
                    self.scheduler_signature =
                        Some(CompactString::const_new("account_quota_exhausted"));
                }
            } else if q.rejected_fable_7d {
                self.error_class = ErrorClass::QuotaExhausted;
                if self.scheduler_signature.is_none() {
                    self.scheduler_signature = Some(CompactString::const_new("fable_rate_limited"));
                }
                if self.cooldown_scope.is_none() {
                    self.cooldown_scope = Some(CompactString::const_new("group:fable"));
                }
            }
        }
        self
    }

    pub(super) fn to_failure_report(&self, exit_id: Option<String>) -> FailureReport {
        FailureReport {
            http_status: self.canonical.status,
            error_class: self.error_class,
            error_signature: Some(
                self.scheduler_signature
                    .as_deref()
                    .unwrap_or_else(|| match self.canonical.code.as_str() {
                        // Only the structured validator can issue this internal signature.
                        scheduler_core::health::CODEX_AUDIO_UNSUPPORTED_SIGNATURE => {
                            "invalid_request"
                        }
                        code => code,
                    })
                    .to_owned(),
            ),
            error_message: Some(self.canonical.message.clone()),
            retry_after_sec: self.retry_after_sec,
            quota_headers: self.quota_headers.clone(),
            cooldown_scope: self.cooldown_scope.clone(),
            exit_id,
            wording_only_ban: self.wording_only_ban,
            upstream_reason: self.upstream_reason.clone(),
            action_url: self.action_url.clone(),
            html_or_edge_403: self.html_or_edge_403,
            quota_exhausted_confirmed: self.quota_exhausted_confirmed,
        }
    }
}

#[cfg(test)]
pub(super) fn push_pre_commit_auth_dead_telemetry(
    engine: &SchedulerEngine,
    node_key: &NodeKey,
    pending: &PendingAttemptFailure,
    attempt_started_at_ms: Option<u64>,
) {
    push_pre_commit_auth_dead_telemetry_with_hook(
        engine,
        node_key,
        pending,
        attempt_started_at_ms,
        None,
    );
}

pub(super) fn push_pre_commit_auth_dead_telemetry_with_hook(
    engine: &SchedulerEngine,
    node_key: &NodeKey,
    pending: &PendingAttemptFailure,
    attempt_started_at_ms: Option<u64>,
    claude_auth_dead_hook: Option<&crate::failover::ClaudeAuthDeadHook>,
) {
    if !pending.auth_dead || engine.uses_gemini_model_test(node_key) {
        return;
    }
    let reason = pending
        .auth_dead_reason
        .clone()
        .unwrap_or_else(|| CompactString::const_new("auth_dead"));
    let timing = engine.classify_node_auth_dead(node_key.as_str(), engine.now_ms());
    tracing::warn!(
        target: "auth_dead_guard",
        node_key = %node_key,
        reason = %reason,
        idle_since_last_200_sec = ?timing.idle_since_last_200_sec,
        ban_discovery_kind = timing.discovery_kind.as_str(),
        "auth_dead observed"
    );
    engine.update_telemetry_from(
        TelemetrySource::DataPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::DataPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: node_key.clone(),
                schedulable: Some(false),
                unschedulable_reason: Some(Some(reason.clone())),
                attempt_started_at_ms,
                ..Default::default()
            }],
        },
    );
    if node_key.as_str().starts_with("claude_vm:")
        && let Some(hook) = claude_auth_dead_hook
    {
        const HOOK_DEDUPE_TTL_MS: u64 = 15_000;
        const HOOK_DEDUPE_MAX_ENTRIES: usize = 2_048;
        static RECENT_HOOK_FIRES: std::sync::OnceLock<dashmap::DashMap<CompactString, u64>> =
            std::sync::OnceLock::new();
        let dedupe = RECENT_HOOK_FIRES.get_or_init(dashmap::DashMap::new);
        let now_ms = engine.now_ms();
        let should_fire = {
            if dedupe.len() >= HOOK_DEDUPE_MAX_ENTRIES {
                dedupe.retain(|_, ts| now_ms.saturating_sub(*ts) < HOOK_DEDUPE_TTL_MS);
            }
            let mut fire = true;
            if let Some(prev) = dedupe.get(node_key.as_str()) {
                if now_ms.saturating_sub(*prev) < HOOK_DEDUPE_TTL_MS {
                    fire = false;
                }
            }
            if fire {
                dedupe.insert(CompactString::from(node_key.as_str()), now_ms);
            }
            fire
        };
        if should_fire {
            let hook = std::sync::Arc::clone(hook);
            let nk = node_key.clone();
            let reason_owned = reason.to_string();
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn(async move {
                    hook(&nk, &reason_owned);
                });
            } else {
                hook(&nk, &reason_owned);
            }
        }
    }
}

pub(super) fn release_active_lease_with_failure(
    active_lease: &mut Option<(LeaseGuard, scheduler_proto::SelectedNodeInfo)>,
    pending: &PendingAttemptFailure,
    exit_id: Option<String>,
) {
    if let Some((guard, _)) = active_lease.take() {
        let outcome = if pending.error_class == ErrorClass::Timeout {
            ReleaseOutcome::Timeout
        } else {
            ReleaseOutcome::Error
        };
        let _ = guard.release_failure(outcome, pending.to_failure_report(exit_id), None);
    }
}

pub(super) enum UnifiedAttemptFailureAction {
    RetrySameSlot,
    SwitchToNextNode,
    ReturnImmediate(RenderedClientResponse),
}

pub(super) fn selection_notes(
    acquired: &scheduler_proto::AcquireResponse,
    probe: bool,
) -> Option<String> {
    let affinity = &acquired.explain.affinity;
    let mut notes: Vec<_> = affinity
        .notes
        .iter()
        .map(|n| serde_json::json!(n))
        .collect();
    if let Some(prior) = &acquired.prior_node_key
        && !prior.is_empty()
        && prior.as_str() != acquired.selected_node.node_key.as_str()
        && !affinity
            .notes
            .iter()
            .any(|n| n.node.as_str() == prior.as_str())
    {
        notes.push(serde_json::json!({"why": "session_moved", "node": prior}));
    }
    for note in &mut notes {
        if let Some(hit) = acquired
            .explain
            .excluded
            .iter()
            .find(|e| note["node"].as_str() == Some(e.node.as_str()))
        {
            note["reason"] = serde_json::json!(hit.reason);
            if !hit.detail.is_empty() {
                let mut remaining = 200usize;
                let detail: String = hit
                    .detail
                    .chars()
                    .take_while(|c| {
                        let Some(rest) = remaining.checked_sub(c.len_utf16()) else {
                            return false;
                        };
                        remaining = rest;
                        true
                    })
                    .collect();
                note["detail"] = Value::String(detail);
            }
        } else if probe && note["why"] == "session_moved" {
            note["reason"] = Value::from("ephemeral_probe");
        }
    }
    if let Some(shadow) = &acquired.explain.ttft_shadow {
        let mut note = serde_json::json!(shadow);
        note["why"] = Value::from("ttft_shadow");
        notes.push(note);
    }
    (!notes.is_empty()).then(|| Value::Array(notes).to_string())
}

/// Keep the scheduler identity through streaming. Logged slot IDs and public
/// model aliases may differ from the keys used for cooldowns.
#[derive(Clone, Debug)]
pub(super) struct AttemptCooldownScope {
    pub(super) node_key: NodeKey,
    pub(super) model: CompactString,
    pub(super) model_group: Option<CompactString>,
    pub(super) quota_group: Option<CompactString>,
}

impl AttemptCooldownScope {
    pub(super) fn lookup(&self, engine: &SchedulerEngine) -> Option<u64> {
        engine.attempt_cooldown_until(
            &self.node_key,
            &self.model,
            self.model_group.as_deref(),
            self.quota_group.as_deref(),
        )
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct AttemptDiagnostics {
    /// Only Anthropic SSE attempts track a veto, even when attempt logging is off.
    pub(super) anthropic_retry_veto: Option<bool>,
    pub(super) refusal_details: Option<Value>,
    pub(super) cooldown_scope: Option<AttemptCooldownScope>,
    pub(super) cc_echo_headers: CcEchoHeaders,
    pub(super) selection_reason: String,
    pub(super) selection_notes_json: Option<String>,
    pub(super) hop_request_id: Option<String>,
    pub(super) run_id: Option<String>,
    pub(super) turn_id: Option<String>,
    pub(super) attempt_id: Option<i64>,
    pub(super) request_id: Option<String>,
    pub(super) fallback_id: Option<String>,
    pub(super) upstream_type: Option<String>,
    /// Why reading the upstream body failed, when it did.
    pub(super) stream_transport_error: Option<crate::error::UpstreamTransportKind>,
    pub(super) error_details: serde_json::Map<String, Value>,
}

pub(super) fn correlation_id(raw: &str) -> Option<String> {
    let id = raw.trim();
    if id.is_empty()
        || id.encode_utf16().count() > 128
        || id.chars().any(|c| c.is_control() || c.is_whitespace())
        || ["sk-ant-", "sk-kin-", "sk-vm-", "AIza", "eyJ"]
            .iter()
            .any(|prefix| {
                id.get(..prefix.len())
                    .is_some_and(|s| s.eq_ignore_ascii_case(prefix))
            })
    {
        return None;
    }
    Some(id.to_owned())
}

impl AttemptDiagnostics {
    pub(super) fn row(&self) -> RequestAttemptRow {
        RequestAttemptRow {
            selection_reason: Some(if self.selection_reason.is_empty() {
                "rust-scheduler".to_owned()
            } else {
                self.selection_reason.clone()
            }),
            selection_notes_json: self.selection_notes_json.clone(),
            hop_request_id: self.hop_request_id.clone(),
            provider_run_id: self.run_id.clone(),
            provider_turn_id: self.turn_id.clone(),
            provider_attempt_id: self.attempt_id,
            provider_request_id: self.request_id.clone().or_else(|| self.fallback_id.clone()),
            ..Default::default()
        }
    }

    pub(super) fn observe_provider(&mut self, provider: &Value) {
        let id = |key: &str| {
            provider
                .get(key)
                .and_then(Value::as_str)
                .and_then(correlation_id)
        };
        let number = |key: &str| {
            provider
                .get(key)
                .and_then(Value::as_i64)
                .filter(|n| (0..=9_007_199_254_740_991).contains(n))
        };
        if let Some(run) = id("run_id") {
            self.run_id = Some(run);
        }
        if let Some(turn) = id("turn_id").or_else(|| number("turn_id").map(|n| n.to_string())) {
            self.turn_id = Some(turn);
        }
        if let Some(attempt) = number("attempt_id") {
            self.attempt_id = Some(attempt);
        }
        if let Some(request) = id("request_id") {
            self.request_id = Some(request);
        }
    }

    pub(super) fn observe_headers(&mut self, headers: &HeaderMap) {
        self.fallback_id = ["request-id", "x-request-id"]
            .into_iter()
            .find_map(|name| correlation_id(headers.get(name)?.to_str().ok()?));
        if let Some(raw) = headers
            .get("x-kin-provider-result")
            .filter(|v| v.len() <= 16 * 1024)
            && let Ok(provider) = serde_json::from_slice::<Value>(raw.as_bytes())
        {
            self.observe_provider(&provider);
        }
    }

    pub(super) fn observe_body(&mut self, body: &Value) {
        if let Some(error) = body.get("error") {
            self.upstream_type = error
                .get("type")
                .and_then(Value::as_str)
                .and_then(correlation_id);
            if let Some(code) = error
                .get("upstream_code")
                .or_else(|| error.get("code"))
                .and_then(Value::as_str)
                .and_then(correlation_id)
            {
                self.error_details
                    .insert("upstream_code".into(), Value::String(code));
            }
            if let Some(details) = error.get("details").and_then(Value::as_object) {
                for &key in PARTIAL_CONTINUATION_DETAIL_KEYS.iter().chain(&[
                    "reason",
                    "retryable",
                    "source",
                    "root_cause",
                    "sub_category",
                    // CRAG answered from its own principal cooldown; nothing went upstream.
                    // Log-only: this `error_scope` is CRAG's, not the attempt row's column, and
                    // these stay out of `PARTIAL_CONTINUATION_DETAIL_KEYS`, which reaches clients.
                    "error_scope",
                    "cooldown_source",
                    "cooldown_remaining_sec",
                ]) {
                    if let Some(v) = details.get(key) {
                        match v {
                            Value::Number(_) | Value::Bool(_) => {
                                self.error_details.insert(key.to_owned(), v.clone());
                            }
                            Value::String(s) if s.len() <= 256 => {
                                self.error_details.insert(key.to_owned(), v.clone());
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        if let Some(provider) = body
            .get("provider_result")
            .or_else(|| body.get("providerResult"))
            .or_else(|| body.get("_kin_provider_result"))
        {
            self.observe_provider(provider);
        }
        if let Some(id) = [body.pointer("/error/request_id"), body.get("request_id")]
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .find_map(correlation_id)
        {
            self.fallback_id = Some(id);
        }
    }

    pub(super) fn failure_details(&self, status: u16, code: &str, ty: Option<&str>) -> String {
        let mut details = self.error_details.clone();
        details.insert("upstream_status".into(), Value::from(status));
        if let Some(Value::Object(guard)) = &self.refusal_details {
            details.extend(guard.clone());
        }
        if let Some(ty) = ty {
            details.insert("upstream_type".into(), Value::from(ty));
        }
        if status == 410
            || (status == 409
                && matches!(
                    ty,
                    Some(
                        "partial_provider_output_nonretryable"
                            | "refused_continuation_conflict"
                            | "tool_continuation_account_changed"
                    )
                ))
        {
            details.insert("retryable".into(), Value::Bool(false));
        }
        if status == 429 || status == 529 {
            details.remove("retryable");
        }
        if status == 503 {
            let category = ["sub_category", "upstream_code", "reason"]
                .iter()
                .filter_map(|k| details.get(*k).and_then(Value::as_str))
                .chain(ty)
                .chain([code])
                .find(|v| {
                    !matches!(
                        *v,
                        "upstream_503" | "overloaded_error" | "api_error" | "service_unavailable"
                    )
                })
                .unwrap_or("service_unavailable")
                .to_owned();
            let source = match category.as_str() {
                "runtime_queue_full" | "runtime_queue_timeout" => Some("local_kernel_queue"),
                "slot_busy" | "worker_process_exit" => Some("local_slot_worker"),
                "scheduler_unavailable" => Some("local_scheduler"),
                "kernel_unavailable"
                | "wrap_connection_error"
                | "slot_oauth_unavailable"
                | "cluster_slot_reconnecting" => Some("local_slot_transport"),
                _ => None,
            };
            if let Some(source) = source {
                details.entry("source").or_insert(Value::from(source));
            }
            details.insert("sub_category".into(), Value::String(category));
        }
        Value::Object(details).to_string()
    }

    pub(super) fn observe_frame(&mut self, name: Option<&str>, data: &str) {
        // Data-only Anthropic frames identify the event by their JSON type.
        let unnamed =
            self.anthropic_retry_veto == Some(false) && name.is_none_or(|s| s.trim().is_empty());
        if (unnamed
            || matches!(
                name,
                Some("kin_provider_result" | "error" | "response_headers")
            ))
            && let Ok(body) = serde_json::from_str::<Value>(data)
        {
            if let Some(veto) = &mut self.anthropic_retry_veto {
                let kind = if unnamed { body["type"].as_str() } else { name };
                *veto |= match kind {
                    Some("error") => gateway_proto::anthropic_retry_veto(&body),
                    Some("response_headers") => {
                        gateway_proto::anthropic_response_headers_veto(&body)
                    }
                    _ => false,
                };
            }
            if unnamed {
                return;
            }
            if name == Some("kin_provider_result") {
                self.observe_provider(&body);
            }
            if let Some(headers) = body.get("headers") {
                if name == Some("response_headers")
                    && let Some(map) = headers.as_object()
                {
                    for key in map.keys() {
                        self.cc_echo_headers.observe(key);
                    }
                }
                if let Some(id) = headers
                    .get("request-id")
                    .and_then(Value::as_str)
                    .and_then(correlation_id)
                {
                    self.fallback_id = Some(id);
                }
                if let Some(raw) = headers.get("x-kin-provider-result").and_then(Value::as_str)
                    && let Ok(provider) = serde_json::from_str::<Value>(raw)
                {
                    self.observe_provider(&provider);
                }
            }
            self.observe_body(&body);
        }
    }
}

// Raw passthrough owns its decoder. Bound the diagnostic copy and resume at the
// next frame separator even if a content block spans many transport chunks.
#[derive(Default)]
pub(super) struct RawAttemptTelemetry {
    pub(super) frame: Vec<u8>,
    pub(super) oversized: bool,
    pub(super) line_has_data: bool,
    pub(super) observed_usage: FlatUsage,
    pub(super) observed_extra_billing: ExtraBillingUsage,
    pub(super) observed_service_tier: Option<String>,
    pub(super) observed_stop_reason: Option<String>,
    pub(super) observed_tool_use_ids: Vec<String>,
}

impl RawAttemptTelemetry {
    pub(super) fn observe(&mut self, chunk: &[u8], diagnostics: &mut AttemptDiagnostics) {
        for part in chunk.split_inclusive(|b| *b == b'\n') {
            self.oversized |= self.frame.len() + part.len() > 64 * 1024;
            if !self.oversized {
                self.frame.extend_from_slice(part);
            }
            self.line_has_data |= !matches!(part, b"\n" | b"\r" | b"\r\n");
            if !part.ends_with(b"\n") || std::mem::take(&mut self.line_has_data) {
                continue;
            }
            self.process_buffered_frame(diagnostics);
            self.frame.clear();
            self.oversized = false;
        }
    }

    pub(super) fn finish(&mut self, diagnostics: &mut AttemptDiagnostics) {
        if !self.frame.is_empty() {
            self.process_buffered_frame(diagnostics);
            self.frame.clear();
            self.oversized = false;
            self.line_has_data = false;
        }
    }

    fn process_buffered_frame(&mut self, diagnostics: &mut AttemptDiagnostics) {
        if self.oversized {
            return;
        }
        let has_data_line = self
            .frame
            .split(|&b| b == b'\n')
            .any(|line| line.starts_with(b"data:"));
        if !has_data_line {
            return;
        }
        let Some((name, data)) = parse_sse_frame_event(&self.frame) else {
            return;
        };
        if name.is_some() {
            diagnostics.observe_frame(name.as_deref(), &data);
        }
        if self.observed_tool_use_ids.len() < 64
            && (name.as_deref() == Some("content_block_start") || data.contains("\"tool_use\""))
            && let Ok(val) = serde_json::from_str::<Value>(&data)
            && let Some(cb) = val.get("content_block")
            && cb.get("type").and_then(Value::as_str) == Some("tool_use")
            && let Some(id) = cb
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            && !self.observed_tool_use_ids.iter().any(|seen| seen == id)
        {
            self.observed_tool_use_ids.push(id.to_owned());
        }
        observe_sse_billing_frame(
            name.as_deref(),
            &data,
            &mut self.observed_usage,
            &mut self.observed_extra_billing,
            &mut self.observed_service_tier,
            &mut self.observed_stop_reason,
        );
    }
}

pub(super) fn observe_sse_billing_frame(
    name: Option<&str>,
    data: &str,
    observed_usage: &mut FlatUsage,
    observed_extra_billing: &mut ExtraBillingUsage,
    observed_service_tier: &mut Option<String>,
    observed_stop_reason: &mut Option<String>,
) {
    let should_parse_billing = matches!(name, Some("message_start" | "message_delta"))
        || data.contains("\"usage\"")
        || data.contains("web_search_requests")
        || data.contains("iterations")
        || data.contains("image_gen")
        || data.contains("stop_details");
    if should_parse_billing {
        if let Ok(val) = serde_json::from_str::<Value>(data) {
            merge_observed_sse_event_json(
                &val,
                observed_usage,
                observed_extra_billing,
                observed_service_tier,
                observed_stop_reason,
            );
        }
    }
}

fn merge_observed_sse_event_json(
    val: &Value,
    observed_usage: &mut FlatUsage,
    observed_extra_billing: &mut ExtraBillingUsage,
    observed_service_tier: &mut Option<String>,
    observed_stop_reason: &mut Option<String>,
) {
    fn merge_u64(slot: &mut Option<u64>, incoming: u64) {
        if incoming > 0 || slot.unwrap_or(0) == 0 {
            *slot = Some(incoming);
        }
    }
    if let Some(sr) = val
        .get("delta")
        .and_then(|d| d.get("stop_reason"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        *observed_stop_reason = Some(sr.to_owned());
    }
    let usage_obj = val
        .get("usage")
        .or_else(|| val.get("message").and_then(|m| m.get("usage")))
        .or_else(|| val.get("response").and_then(|r| r.get("usage")));
    if let Some(u) = usage_obj {
        let details = u
            .get("input_tokens_details")
            .or_else(|| u.get("prompt_tokens_details"));
        if details.is_some() && u.get("cache_creation_input_tokens").is_none() {
            let priced = crate::pricing::UnifiedPricingInput::from_wire_usage_json(u);
            observed_usage.merge_from(&FlatUsage {
                input_tokens: Some(priced.input_tokens),
                cache_read_input_tokens: Some(priced.cache_read_tokens),
                cache_creation_input_tokens: Some(priced.cache_creation_tokens),
                openai_write: priced.openai_write,
                ..Default::default()
            });
        } else if let Some(v) = u.get("input_tokens").and_then(Value::as_u64) {
            merge_u64(&mut observed_usage.input_tokens, v);
        }
        if let Some(v) = u.get("output_tokens").and_then(Value::as_u64) {
            merge_u64(&mut observed_usage.output_tokens, v);
        }
        if let Some(v) = u.get("cache_read_input_tokens").and_then(Value::as_u64) {
            merge_u64(&mut observed_usage.cache_read_input_tokens, v);
        }
        if let Some(v) = u.get("cache_creation_input_tokens").and_then(Value::as_u64) {
            merge_u64(&mut observed_usage.cache_creation_input_tokens, v);
        }
        if let Some(cc) = u.get("cache_creation").and_then(Value::as_object) {
            if let Some(v) = cc.get("ephemeral_5m_input_tokens").and_then(Value::as_u64) {
                if v > 0 || observed_usage.cache_creation_5m_tokens.is_none() {
                    observed_usage.cache_creation_5m_tokens = Some(v);
                }
            }
            if let Some(v) = cc.get("ephemeral_1h_input_tokens").and_then(Value::as_u64) {
                if v > 0 || observed_usage.cache_creation_1h_tokens.is_none() {
                    observed_usage.cache_creation_1h_tokens = Some(v);
                }
            }
        }
        if let Some(st) = u
            .get("service_tier")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            *observed_service_tier = Some(st.to_owned());
        }
    }
    if let Some(st) = val
        .get("response")
        .and_then(|r| r.get("service_tier"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        *observed_service_tier = Some(st.to_owned());
    }
    observed_extra_billing.merge_from_json(val);
}

/// `decide_us` includes SessionGate residence and pool capacity/recovery waits.
/// Keep the logged split exclusive so `wait_ms = queue_wait_ms + scheduling_ms`;
/// `scheduling_ms` captures remaining scheduling overhead outside `queue_wait_ms`.
pub(super) fn scheduler_attempt_timings(
    decide_us: u64,
    queue_wait_ms: u64,
) -> (Option<i64>, Option<i64>) {
    let total_ms = (decide_us.saturating_add(500) / 1000).min(i64::MAX as u64);
    let queue_ms = queue_wait_ms.min(total_ms);
    (Some(queue_ms as i64), Some((total_ms - queue_ms) as i64))
}

pub(super) fn scheduler_wait_ms(queue_ms: Option<i64>, scheduling_ms: Option<i64>) -> Option<i64> {
    queue_ms
        .zip(scheduling_ms)
        .map(|(queue, scheduling)| queue.saturating_add(scheduling))
}

pub(super) struct UnifiedAttemptLogCtx<'a> {
    pub(super) cooldown_until: Arc<dyn Fn() -> Option<u64> + Send + Sync>,
    pub(super) log_sink: &'a Arc<dyn LogSink>,
    pub(super) log_enabled: bool,
    pub(super) request_id: &'a str,
    pub(super) vm_id: &'a str,
    pub(super) account_id: &'a str,
    pub(super) model: &'a str,
    pub(super) diagnostics: AttemptDiagnostics,
    pub(super) hop_started_ms: u64,
    pub(super) now_ms: u64,
    pub(super) queue_wait_ms: Option<i64>,
    pub(super) scheduling_ms: Option<i64>,
    pub(super) upstream_status: Option<i32>,
    pub(super) upstream_type: Option<String>,
    pub(super) error_scope: &'static str,
    pub(super) overload: Option<CodexOverload>,
    pub(super) upstream_body: Option<String>,
}

pub(super) fn emit_unified_pre_commit_attempt(
    ctx: &UnifiedAttemptLogCtx<'_>,
    attempt_no: i32,
    hop_ms: u64,
    pending: &PendingAttemptFailure,
    action: &UnifiedAttemptFailureAction,
    switch_guard: Option<&mut LeaseGuard>,
) {
    if !ctx.log_enabled && ctx.overload.is_none() {
        return;
    }
    let (action_str, terminal_state) = match action {
        UnifiedAttemptFailureAction::RetrySameSlot => ("retry_same_slot", "retry"),
        UnifiedAttemptFailureAction::SwitchToNextNode => ("switch", "switch"),
        UnifiedAttemptFailureAction::ReturnImmediate(_) => ("stop", "failed"),
    };
    let status = ctx
        .upstream_status
        .map(|s| s as u16)
        .unwrap_or(pending.canonical.status);
    let ty = ctx
        .diagnostics
        .upstream_type
        .as_deref()
        .or(ctx.upstream_type.as_deref())
        .unwrap_or(pending.canonical.code.as_str());
    let mut row = RequestAttemptRow {
        request_id: ctx.request_id.to_owned(),
        attempt_no: attempt_no.max(1),
        vm_id: Some(ctx.vm_id.to_owned()),
        account_id: Some(ctx.account_id.to_owned()),
        model: Some(ctx.model.to_owned()),
        started_at: Some(crate::error::format_utc_rfc3339_ms(ctx.hop_started_ms)),
        completed_at: Some(crate::error::format_utc_rfc3339_ms(ctx.now_ms)),
        upstream_status: ctx
            .upstream_status
            .or_else(|| (pending.canonical.status > 0).then_some(pending.canonical.status as i32)),
        error_scope: Some(ctx.error_scope.to_owned()),
        action: Some(action_str.to_owned()),
        downstream_committed: Some(0),
        terminal_state: Some(terminal_state.to_owned()),
        latency_ms: Some(hop_ms as i64),
        wait_ms: scheduler_wait_ms(ctx.queue_wait_ms, ctx.scheduling_ms),
        queue_wait_ms: ctx.queue_wait_ms,
        scheduling_ms: ctx.scheduling_ms,
        error_code: Some(pending.canonical.code.to_string()),
        upstream_type: Some(ty.to_owned()),
        error_details_json: Some(ctx.diagnostics.failure_details(
            status,
            &pending.canonical.code,
            Some(ty),
        )),
        ..ctx.diagnostics.row()
    };
    if let Some(guard) = switch_guard {
        let lookup = Arc::clone(&ctx.cooldown_until);
        let sink = Arc::clone(ctx.log_sink);
        let logging = ctx.log_enabled;
        let overload = ctx.overload.clone();
        let body = ctx.upstream_body.clone();
        guard.after_attribution = Some(Box::new(move || {
            row.cooldown_until = lookup().and_then(|ms| i64::try_from(ms).ok());
            codex_overload::enqueue_attempt(
                sink.as_ref(),
                row,
                logging,
                overload.as_ref(),
                body.as_deref(),
            );
        }));
        return;
    }
    row.cooldown_until = (ctx.cooldown_until)().and_then(|ms| i64::try_from(ms).ok());
    codex_overload::enqueue_attempt(
        ctx.log_sink.as_ref(),
        row,
        ctx.log_enabled,
        ctx.overload.as_ref(),
        ctx.upstream_body.as_deref(),
    );
}

#[expect(
    clippy::too_many_arguments,
    reason = "Inspects scheduler explain and pool fallback topology for any untried backup node"
)]
pub(super) fn has_untried_backup_candidate(
    engine: &SchedulerEngine,
    acquired: &scheduler_proto::AcquireResponse,
    current_node_key: &NodeKey,
    distinct_nodes: &HashSet<NodeKey>,
    hard_exclude_nodes: &[NodeKey],
    transient_tried_nodes: &[NodeKey],
    attempt_model_gated_nodes: &[NodeKey],
    allowed_node_keys: &[NodeKey],
    allow_queue: bool,
    is_pinned: bool,
) -> bool {
    if is_pinned {
        return false;
    }
    let is_tried_or_excluded = |nk: &NodeKey| -> bool {
        nk == current_node_key
            || distinct_nodes.contains(nk)
            || hard_exclude_nodes.contains(nk)
            || transient_tried_nodes.contains(nk)
            || attempt_model_gated_nodes.contains(nk)
    };
    let is_allowed_by_key =
        |nk: &NodeKey| -> bool { allowed_node_keys.is_empty() || allowed_node_keys.contains(nk) };

    if !acquired.explain.order.is_empty() {
        if acquired
            .explain
            .order
            .iter()
            .any(|e| !is_tried_or_excluded(&e.node) && is_allowed_by_key(&e.node))
        {
            return true;
        }
        if allow_queue
            && acquired.explain.excluded.iter().any(|e| {
                e.reason == scheduler_proto::ExcludeReason::CapacityFull
                    && !is_tried_or_excluded(&e.node)
                    && is_allowed_by_key(&e.node)
            })
        {
            return true;
        }
    }

    let snap = engine.config_snapshot();
    let find_pool = |pid: &PoolId| {
        snap.raw
            .pools
            .iter()
            .find(|p| p.id == *pid || p.slug == *pid)
    };
    let mut visited_pools: HashSet<PoolId> = HashSet::new();
    let mut next_pool_id: Option<PoolId> = if acquired.explain.order.is_empty() {
        // L1 sticky hits / queue wakes skip `rank_candidates_with_context`, so inspect the resolved pool itself.
        Some(acquired.resolved_pool_id.clone())
    } else {
        // `explain.order` already covered `resolved_pool_id`; check fallback pools only.
        find_pool(&acquired.resolved_pool_id).and_then(|p| p.fallback_pool_id.clone())
    };
    while let Some(pid) = next_pool_id {
        if !visited_pools.insert(pid.clone()) {
            break;
        }
        let Some(pool) = find_pool(&pid) else {
            break;
        };
        let has_candidate = pool.members.iter().any(|m| {
            m.enabled
                && !is_tried_or_excluded(&m.node_key)
                && is_allowed_by_key(&m.node_key)
                && snap
                    .raw
                    .nodes
                    .iter()
                    .find(|n| n.node_key == m.node_key)
                    .is_some_and(|n| n.enabled)
        });
        if has_candidate {
            return true;
        }
        next_pool_id = pool.fallback_pool_id.clone();
    }
    false
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn resolve_unified_pre_commit_failure(
    pending: &PendingAttemptFailure,
    is_home_node: bool,
    is_pinned_diagnostic: bool,
    allow_queue: bool,
    panel_diagnostics: bool,
    hop_ms: u64,
    attempt_count: u32,
    total_hops: usize,
    max_attempts: usize,
    distinct_nodes_count: usize,
    effective_node_cap: usize,
    has_backup_candidate: bool,
    account_model_unsupported_nodes: &mut usize,
    started_at: Instant,
    deadline: Instant,
    eff_cfg: &FailoverConfig,
    home_same_account_retries: &mut usize,
    active_lease: &mut Option<(LeaseGuard, scheduler_proto::SelectedNodeInfo)>,
    exit_id: Option<String>,
    inbound_proto: WireProtocol,
    attempt_log: Option<&UnifiedAttemptLogCtx<'_>>,
) -> UnifiedAttemptFailureAction {
    // How many distinct nodes already answered this request with the Codex account-level
    // "model not supported" wording. Counted here so every call site shares one ledger.
    let is_account_model_unsupported = pending.scheduler_signature.as_deref()
        == Some(scheduler_core::health::ACCOUNT_MODEL_UNSUPPORTED_SIGNATURE);
    let prior_account_model_unsupported_nodes = if is_account_model_unsupported {
        *account_model_unsupported_nodes
    } else {
        0
    };
    if is_account_model_unsupported {
        *account_model_unsupported_nodes += 1;
    }
    let action = resolve_unified_pre_commit_failure_inner(
        pending,
        is_home_node,
        is_pinned_diagnostic,
        allow_queue,
        panel_diagnostics,
        hop_ms,
        attempt_count,
        total_hops,
        max_attempts,
        distinct_nodes_count,
        effective_node_cap,
        has_backup_candidate,
        prior_account_model_unsupported_nodes,
        started_at,
        deadline,
        eff_cfg,
        home_same_account_retries,
        active_lease,
        exit_id,
        inbound_proto,
    )
    .await;
    if let Some(log_ctx) = attempt_log {
        let switch_guard = match action {
            UnifiedAttemptFailureAction::SwitchToNextNode => {
                active_lease.as_mut().map(|(guard, _)| guard)
            }
            _ => None,
        };
        emit_unified_pre_commit_attempt(
            log_ctx,
            total_hops as i32,
            hop_ms,
            pending,
            &action,
            switch_guard,
        );
    }
    action
}

pub(super) fn is_gemini_model_capacity_exhausted(err_code: &str, err_text: &str) -> bool {
    let lower_code = err_code.to_ascii_lowercase();
    let lower_text = err_text.to_ascii_lowercase();
    lower_code.contains("model_capacity_exhausted")
        || lower_text.contains("model_capacity_exhausted")
        || lower_text.contains("no capacity available for model")
}

pub(super) fn is_capacity_exhaustion_failure(pending: &PendingAttemptFailure) -> bool {
    matches!(
        pending.error_class,
        ErrorClass::RateLimit429 | ErrorClass::QuotaExhausted | ErrorClass::Overloaded529
    ) || matches!(pending.canonical.status, 429 | 529)
        || matches!(
            pending.canonical.code.as_str(),
            "pool_capacity_exhausted" | "kernel_no_capacity"
        )
}

pub(super) fn desensitized_capacity_exhausted_response(
    inbound_proto: WireProtocol,
    retry_after_sec: Option<u64>,
    panel_diagnostics: bool,
    fallback_canonical: &CanonicalStreamError,
) -> RenderedClientResponse {
    if panel_diagnostics {
        return write_error_as(inbound_proto, fallback_canonical);
    }
    let retry_sec = retry_after_sec
        .unwrap_or(5)
        .clamp(1, BUSY_RETRY_AFTER_MAX_SEC);
    let mut rendered = write_error_as(inbound_proto, &pool_busy_canonical());
    if let Ok(val) = HeaderValue::from_str(&retry_sec.to_string()) {
        rendered.headers.insert(http::header::RETRY_AFTER, val);
    }
    rendered
}

fn enrich_gemini_diagnostic_error_response(
    mut rendered: RenderedClientResponse,
    pending: &PendingAttemptFailure,
) -> RenderedClientResponse {
    if pending.canonical.code.is_empty()
        && pending.upstream_reason.is_none()
        && pending.action_url.is_none()
        && pending.auth_dead_reason.is_none()
    {
        return rendered;
    }
    let Ok(mut body_val) = serde_json::from_slice::<serde_json::Value>(&rendered.body) else {
        return rendered;
    };
    let Some(err_obj) = body_val
        .get_mut("error")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return rendered;
    };
    let reason = if !matches!(
        pending.canonical.code.as_str(),
        "" | "upstream_error"
            | "PERMISSION_DENIED"
            | "permission_denied"
            | "permission_error"
            | "403"
    ) {
        pending.canonical.code.as_str()
    } else if pending.auth_dead_reason.as_deref() == Some("verification_required")
        || pending.upstream_reason.as_deref() == Some("VALIDATION_REQUIRED")
    {
        "gemini_account_verification_required"
    } else if pending.auth_dead_reason.as_deref() == Some("location_unsupported") {
        "gemini_location_unsupported"
    } else if pending.auth_dead_reason.as_deref() == Some("client_unsupported") {
        "gemini_client_unsupported"
    } else if pending.auth_dead_reason.as_deref() == Some("permanent_ban") {
        "gemini_account_suspended"
    } else if !pending.canonical.code.is_empty() {
        pending.canonical.code.as_str()
    } else {
        "upstream_error"
    };
    let mut metadata = serde_json::Map::new();
    if let Some(upstream_reason) = pending.upstream_reason.as_deref().filter(|s| !s.is_empty()) {
        metadata.insert(
            "upstream_reason".to_owned(),
            serde_json::Value::String(upstream_reason.to_owned()),
        );
    }
    if let Some(url) = pending.action_url.as_deref().filter(|s| !s.is_empty()) {
        if url.starts_with("https://accounts.google.com/") {
            metadata.insert(
                "validation_url".to_owned(),
                serde_json::Value::String(url.to_owned()),
            );
        } else if url.starts_with("https://support.google.com/")
            || url.starts_with("https://forms.gle/")
        {
            metadata.insert(
                "appeal_url".to_owned(),
                serde_json::Value::String(url.to_owned()),
            );
        }
    }
    let build_error_info = |meta: serde_json::Map<String, Value>| {
        let mut error_info = serde_json::Map::new();
        error_info.insert(
            "@type".to_owned(),
            Value::String("type.googleapis.com/google.rpc.ErrorInfo".to_owned()),
        );
        error_info.insert("reason".to_owned(), Value::String(reason.to_owned()));
        if !meta.is_empty() {
            error_info.insert("metadata".to_owned(), Value::Object(meta));
        }
        Value::Object(error_info)
    };
    let is_specific_reason = !matches!(
        reason,
        "" | "upstream_error"
            | "PERMISSION_DENIED"
            | "permission_denied"
            | "permission_error"
            | "403"
    );
    if let Some(Value::Array(existing_details)) = err_obj.get_mut("details") {
        if let Some(existing_info) = existing_details.iter_mut().find_map(|item| {
            let obj = item.as_object_mut()?;
            (obj.get("@type").and_then(Value::as_str)
                == Some("type.googleapis.com/google.rpc.ErrorInfo"))
            .then_some(obj)
        }) {
            let existing_reason = existing_info
                .get("reason")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            if existing_reason.is_none() || is_specific_reason {
                if let Some(prev) = existing_reason
                    && prev != reason
                    && !metadata.contains_key("upstream_reason")
                {
                    metadata.insert("upstream_reason".to_owned(), Value::String(prev));
                }
                existing_info.insert("reason".to_owned(), Value::String(reason.to_owned()));
            }
            if !metadata.is_empty() {
                match existing_info.get_mut("metadata") {
                    Some(Value::Object(existing_meta)) => {
                        for (k, v) in metadata {
                            let is_missing_or_blank = match existing_meta.get(&k) {
                                None | Some(Value::Null) => true,
                                Some(Value::String(s)) => s.trim().is_empty(),
                                Some(_) => false,
                            };
                            if is_missing_or_blank {
                                existing_meta.insert(k, v);
                            }
                        }
                    }
                    _ => {
                        existing_info.insert("metadata".to_owned(), Value::Object(metadata));
                    }
                }
            }
        } else {
            existing_details.insert(0, build_error_info(metadata));
        }
    } else {
        err_obj.insert(
            "details".to_owned(),
            Value::Array(vec![build_error_info(metadata)]),
        );
    }
    if let Ok(bytes) = serde_json::to_vec(&body_val) {
        rendered.body = Bytes::from(bytes);
    }
    rendered
}

pub(super) fn render_pending_terminal_response(
    inbound_proto: WireProtocol,
    pending: &PendingAttemptFailure,
    panel_diagnostics: bool,
    is_pinned_diagnostic: bool,
) -> RenderedClientResponse {
    // Only the kernel classifier sets this signature. The model may be
    // discussing context limits or policy in its reply.
    if pending.scheduler_signature.as_deref()
        == Some(crate::quota_headers::IMAGE_GENERATION_BLOCKED)
    {
        return with_no_retry_header(gateway_proto::wire::error_localize::write_error_verbatim(
            inbound_proto,
            &pending.canonical,
        ));
    }
    // Pinned admin diagnostics see the upstream error verbatim (dev `client_canonical_for`).
    if is_pinned_diagnostic {
        let mut rendered = write_error_as(inbound_proto, &pending.canonical);
        if inbound_proto == WireProtocol::Gemini {
            rendered = enrich_gemini_diagnostic_error_response(rendered, pending);
        }
        if let Some(sec) = pending.client_retry_after_sec.filter(|&s| s > 0)
            && !rendered.headers.contains_key(http::header::RETRY_AFTER)
            && let Ok(val) = HeaderValue::from_str(&sec.to_string())
        {
            rendered.headers.insert(http::header::RETRY_AFTER, val);
        }
        return rendered;
    }
    // Account-side failures (429 / quota / auth / ban) use the generic pool wording from
    // `client_canonical` (dev #92204cfb2, kept in step with `errors.mjs`). Only what that mapping
    // leaves verbatim and is still capacity exhaustion (529 overload, an upstream
    // `pool_capacity_exhausted`) gets the #3755 desensitized pool-busy 429 + Retry-After.
    let client = pending.client_canonical();
    let keeps_gateway_wording = is_explicit_policy_refusal(&pending.canonical)
        || matches!(
            pending.canonical.code.as_str(),
            "google_ai_plan_rate_limit" | "google_ai_plan_daily_limit"
        )
        || (pending.scheduler_signature.as_deref() == Some("gemini_submission_uncertain")
            && !pending.canonical.retryable);
    if matches!(client, std::borrow::Cow::Borrowed(_))
        && !keeps_gateway_wording
        && is_capacity_exhaustion_failure(pending)
    {
        let mut rendered = desensitized_capacity_exhausted_response(
            inbound_proto,
            pending.retry_after_sec,
            panel_diagnostics,
            &pending.canonical,
        );
        if let Some(sec) = pending.client_retry_after_sec.filter(|&s| s > 0)
            && let Ok(val) = HeaderValue::from_str(&sec.to_string())
        {
            rendered.headers.insert(http::header::RETRY_AFTER, val);
        }
        return rendered;
    }
    let pool_busy = client.code.as_str() == "pool_overloaded";
    let mut rendered = write_error_as(inbound_proto, &client);
    // Explicit terminal Retry-After (e.g. retained Gemini session lock quarantine TTL) takes
    // precedence over generic pool-busy defaults.
    if let Some(sec) = pending.client_retry_after_sec.filter(|&s| s > 0)
        && !rendered.headers.contains_key(http::header::RETRY_AFTER)
    {
        if let Ok(val) = HeaderValue::from_str(&sec.to_string()) {
            rendered.headers.insert(http::header::RETRY_AFTER, val);
        }
    } else if (pool_busy || pending.canonical.code.as_str() == "gemini_admission_unavailable")
        && !rendered.headers.contains_key(http::header::RETRY_AFTER)
    {
        let retry_sec = if pending.canonical.code.as_str() == "gemini_admission_unavailable" {
            pending.retry_after_sec.unwrap_or(1).max(1)
        } else {
            pending
                .retry_after_sec
                .unwrap_or(5)
                .clamp(1, BUSY_RETRY_AFTER_MAX_SEC)
        };
        if let Ok(val) = HeaderValue::from_str(&retry_sec.to_string()) {
            rendered.headers.insert(http::header::RETRY_AFTER, val);
        }
    }
    rendered
}

#[derive(Clone, Debug)]
pub(super) struct LastAttemptLogSnapshot {
    pub(super) upstream_error_message: Option<String>,
    pub(super) upstream_model: String,
    pub(super) attempt_has_tools: bool,
    pub(super) logged_vm_id: String,
    pub(super) account_id: String,
    pub(super) logged_usage_account_id: String,
    pub(super) via_str: &'static str,
    pub(super) upstream_type: Option<String>,
    pub(super) upstream_status: Option<i32>,
    pub(super) attempt_count: i32,
    pub(super) outbound_session_id: Option<String>,
    pub(super) scheduler_session_id: Option<String>,
    pub(super) inbound_device_id: Option<String>,
    pub(super) reasoning_effort: Option<String>,
    pub(super) outbound_capture: Option<DebugOutboundCapture>,
    pub(super) error_details: Option<String>,
    pub(super) refusal: bool,
    pub(super) intercept: Option<String>,
}

pub(super) fn pending_from_pre_commit_sse_error(
    sse_err: PreCommitSseError,
    quota_headers: Option<QuotaHeaders>,
) -> PendingAttemptFailure {
    let status = if sse_err.status > 0 {
        sse_err.status
    } else {
        match sse_err.error_class {
            ErrorClass::RateLimit429 | ErrorClass::QuotaExhausted => 429,
            ErrorClass::Overloaded529 => 529,
            ErrorClass::AuthError | ErrorClass::PermanentBan => 401,
            _ => 502,
        }
    };
    let retryable = matches!(
        sse_err.error_class,
        ErrorClass::RateLimit429
            | ErrorClass::QuotaExhausted
            | ErrorClass::Overloaded529
            | ErrorClass::KernelBusy
            | ErrorClass::Server5xx
            | ErrorClass::Timeout
            | ErrorClass::Transport
            | ErrorClass::AuthError
            | ErrorClass::PermanentBan
    );
    // Same account-side bookkeeping as `PendingAttemptFailure::from_canonical`, keyed on the
    // class the SSE processor already assigned.
    let combined = format!("{} {}", sse_err.error_type, sse_err.message).to_ascii_lowercase();
    let single_model_capacity = matches!(status, 429 | 502 | 503)
        && crate::quota_headers::is_single_model_capacity_body(&combined);
    let error_class = if single_model_capacity {
        ErrorClass::RateLimit429
    } else {
        sse_err.error_class
    };
    let unauthorized_detail = crate::quota_headers::is_openai_unauthorized_detail(&sse_err.message);
    let wording_only_ban = error_class == ErrorClass::PermanentBan
        && (unauthorized_detail || crate::quota_headers::is_wording_only_ban_text(&combined));
    let upstream_reason = crate::quota_headers::extract_structured_upstream_reason(&combined);
    let action_url = crate::quota_headers::extract_action_url(&sse_err.message);
    let auth_dead = matches!(
        error_class,
        ErrorClass::AuthError | ErrorClass::PermanentBan
    ) && !wording_only_ban;
    let auth_dead_reason = auth_dead.then(|| {
        if error_class == ErrorClass::PermanentBan {
            CompactString::const_new("permanent_ban")
        } else {
            CompactString::const_new("auth_dead")
        }
    });
    let cooldown_scope = fable_cooldown_scope(sse_err.error_type.as_str());
    PendingAttemptFailure {
        canonical: CanonicalStreamError {
            code: if sse_err.error_type.is_empty() {
                CompactString::const_new("upstream_stream_error")
            } else {
                sse_err.error_type
            },
            message: if sse_err.message.is_empty() {
                "Upstream returned pre-commit SSE error".to_owned()
            } else {
                sse_err.message
            },
            status,
            retryable: sse_err.retryable || retryable || single_model_capacity,
            is_context_length_exceeded: error_class == ErrorClass::ContextTooLong,
        },
        error_class,
        scheduler_signature: single_model_capacity.then(|| {
            CompactString::const_new(scheduler_core::health::MODEL_CAPACITY_RATE_LIMIT_SIGNATURE)
        }),
        retry_after_sec: None,
        client_retry_after_sec: None,
        quota_headers,
        cooldown_scope,
        retry_same_account: !single_model_capacity
            && matches!(
                error_class,
                ErrorClass::Overloaded529 | ErrorClass::Server5xx | ErrorClass::Timeout
            ),
        wording_only_ban,
        upstream_reason,
        action_url,
        html_or_edge_403: false,
        quota_exhausted_confirmed: single_model_capacity.then_some(false),
        auth_dead,
        auth_dead_reason,
    }
    .with_retry_veto(sse_err.retry_veto)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn resolve_unified_pre_commit_failure_inner(
    pending: &PendingAttemptFailure,
    is_home_node: bool,
    is_pinned_diagnostic: bool,
    allow_queue: bool,
    panel_diagnostics: bool,
    hop_ms: u64,
    attempt_count: u32,
    total_hops: usize,
    max_attempts: usize,
    distinct_nodes_count: usize,
    effective_node_cap: usize,
    has_backup_candidate: bool,
    prior_account_model_unsupported_nodes: usize,
    started_at: Instant,
    deadline: Instant,
    eff_cfg: &FailoverConfig,
    home_same_account_retries: &mut usize,
    active_lease: &mut Option<(LeaseGuard, scheduler_proto::SelectedNodeInfo)>,
    exit_id: Option<String>,
    inbound_proto: WireProtocol,
) -> UnifiedAttemptFailureAction {
    let now = Instant::now();
    let account_model_unsupported = pending.scheduler_signature.as_deref()
        == Some(scheduler_core::health::ACCOUNT_MODEL_UNSUPPORTED_SIGNATURE);
    // Break `keep_session_home` lock immediately on account-side failures (429 / QuotaExhausted /
    // AuthError / PermanentBan) and `model_not_found`, while retaining home wait/retry on
    // `KernelBusy` (529) and transient `5xx`. A Codex account-level "model not supported" 400
    // breaks it too: the home node cannot serve this model, so the retry must leave it.
    let break_home_lock = is_account_side_failure_class(pending.error_class)
        || matches!(
            pending.canonical.code.as_str(),
            "model_not_found" | KEY_PROXY_UNAVAILABLE
        )
        || pending.scheduler_signature.as_deref()
            == Some(scheduler_core::health::CODEX_AUDIO_UNSUPPORTED_SIGNATURE)
        || account_model_unsupported;
    if is_home_node && !break_home_lock {
        if !pending.canonical.retryable {
            release_active_lease_with_failure(active_lease, pending, exit_id);
            // Rendered like any other last failure: a capacity exhaustion the upstream marked
            // `x-should-failover: false` must not leak the kernel's own wording.
            return UnifiedAttemptFailureAction::ReturnImmediate(render_pending_terminal_response(
                inbound_proto,
                pending,
                panel_diagnostics,
                is_pinned_diagnostic,
            ));
        }
        if is_zero_execution_slot_busy(pending.error_class, Some(pending.canonical.code.as_str())) {
            let max_wait = eff_cfg.home_slot_busy_max_wait_ms;
            let waited_out = max_wait > 0 && started_at.elapsed().as_millis() as u64 >= max_wait;
            if allow_queue && !waited_out && now < deadline {
                let mut sleep_ms = eff_cfg
                    .home_slot_busy_retry_ms
                    .min(deadline.saturating_duration_since(now).as_millis() as u64);
                if max_wait > 0 {
                    let left_wait =
                        max_wait.saturating_sub(started_at.elapsed().as_millis() as u64);
                    sleep_ms = sleep_ms.min(left_wait);
                }
                if sleep_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
                }
                // The wait may have used up the whole budget (the default
                // `home_slot_busy_max_wait_ms` is 0: wait until the deadline). Dispatching again
                // with under a millisecond left could only time out, which would charge the home
                // node a timeout failure for a slot that is merely busy.
                if deadline.saturating_duration_since(Instant::now()) >= Duration::from_millis(1) {
                    return UnifiedAttemptFailureAction::RetrySameSlot;
                }
            }
            release_active_lease_with_failure(active_lease, pending, exit_id);
            let (status, headers, body) = build_session_home_slot_busy_payload(attempt_count);
            return UnifiedAttemptFailureAction::ReturnImmediate(RenderedClientResponse {
                status,
                headers,
                body,
            });
        }
        let can_same_account = pending.retry_same_account
            && *home_same_account_retries < eff_cfg.max_same_account_retries
            && eff_cfg.same_account_retry_max_hop_ms > 0
            && hop_ms <= eff_cfg.same_account_retry_max_hop_ms
            && total_hops < max_attempts
            && now < deadline;
        if can_same_account {
            *home_same_account_retries += 1;
            let sleep_ms = eff_cfg.same_account_retry_delay_ms.min(
                deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis() as u64,
            );
            if sleep_ms > 0 {
                tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
            }
            return UnifiedAttemptFailureAction::RetrySameSlot;
        }
        // When `keep_session_home` retries on transient upstream overload are exhausted, allow
        // spilling to another healthy candidate instead of hard-failing with 503.
        if pending.error_class == ErrorClass::Overloaded529
            && pending.canonical.retryable
            && distinct_nodes_count < effective_node_cap
            && now < deadline
        {
            return UnifiedAttemptFailureAction::SwitchToNextNode;
        }
        release_active_lease_with_failure(active_lease, pending, exit_id);
        return UnifiedAttemptFailureAction::ReturnImmediate(render_pending_terminal_response(
            inbound_proto,
            pending,
            panel_diagnostics,
            is_pinned_diagnostic,
        ));
    }

    // #4504 follow-up: the wording is identical when NO account can serve the model (retired or
    // bare model id). One distinct account saying so still switches (a revoked seat or a free
    // account); a second distinct account answering the same stops the failover, so the client
    // gets its 400 immediately instead of re-uploading the full prompt to the rest of the pool
    // and cooling healthy slots for a model nobody has.
    let stop_account_model_fanout =
        account_model_unsupported && prior_account_model_unsupported_nodes >= 1;
    let can_switch_next = !stop_account_model_fanout
        && pending.canonical.retryable
        && distinct_nodes_count < effective_node_cap
        && now < deadline;

    // For OpenAI/Codex transient upstream overload (`503 server_is_overloaded`), switch
    // immediately when an untried backup candidate exists (preserving #4374), but when no
    // backup candidate remains (e.g. single-slot pool or small pool where every candidate is
    // overloaded even though `distinct_nodes_count < effective_node_cap`), absorb brief spikes
    // with up to 2 short same-slot retries before failing terminally. Anthropic
    // `overloaded_error` is excluded and keeps immediate-switch-only behavior unchanged.
    let is_codex_overload = (matches!(
        inbound_proto,
        WireProtocol::OpenAiResponses | WireProtocol::OpenAiChat
    ) || pending
        .canonical
        .code
        .eq_ignore_ascii_case("server_is_overloaded"))
        && pending.error_class == ErrorClass::Overloaded529;
    let can_overload_same_slot = is_codex_overload
        && pending.canonical.retryable
        && pending.retry_same_account
        && !is_zero_execution_slot_busy(pending.error_class, Some(pending.canonical.code.as_str()))
        && *home_same_account_retries < eff_cfg.max_same_account_retries.min(2)
        && eff_cfg.same_account_retry_max_hop_ms > 0
        && hop_ms <= eff_cfg.same_account_retry_max_hop_ms
        && total_hops < max_attempts
        && now < deadline;
    if can_overload_same_slot && (!can_switch_next || !has_backup_candidate) {
        *home_same_account_retries += 1;
        let sleep_ms = eff_cfg.same_account_retry_delay_ms.min(
            deadline
                .saturating_duration_since(Instant::now())
                .as_millis() as u64,
        );
        if sleep_ms > 0 {
            tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
        }
        return UnifiedAttemptFailureAction::RetrySameSlot;
    }

    if can_switch_next
        && !(is_codex_overload && !has_backup_candidate && *home_same_account_retries > 0)
        && !(pending.canonical.code.as_str() == "gemini_admission_unavailable"
            && !has_backup_candidate)
    {
        return UnifiedAttemptFailureAction::SwitchToNextNode;
    }

    release_active_lease_with_failure(active_lease, pending, exit_id);
    UnifiedAttemptFailureAction::ReturnImmediate(render_pending_terminal_response(
        inbound_proto,
        pending,
        panel_diagnostics,
        is_pinned_diagnostic,
    ))
}

pub(super) fn is_invalid_encrypted_content_400(status: StatusCode, body_text: &str) -> bool {
    if status != StatusCode::BAD_REQUEST {
        return false;
    }
    let lower = body_text.to_ascii_lowercase();
    lower.contains("invalid_encrypted_content")
        || (lower.contains("encrypted") && lower.contains("could not be verified"))
}

pub(super) fn is_unsatisfiable_schema_400(status: StatusCode, body_text: &str) -> bool {
    if status != StatusCode::BAD_REQUEST {
        return false;
    }
    let lower = body_text.to_ascii_lowercase();
    lower.contains("unsatisfiable schema")
        || lower.contains("invalid_function_parameters")
        || lower.contains("invalid schema for function")
}

pub(super) fn render_wire_error_response(
    proto: WireProtocol,
    err: &WireError,
) -> RenderedClientResponse {
    let code = if err.to_string().contains("unsupported_media_type") {
        "unsupported_media_type"
    } else {
        "invalid_request"
    };
    let canonical = CanonicalStreamError {
        code: CompactString::const_new(code),
        message: err.to_string(),
        status: 400,
        retryable: false,
        is_context_length_exceeded: is_context_length_exceeded_message(&err.to_string()),
    };
    with_no_retry_header(write_error_as(proto, &canonical))
}

pub(super) fn flatten_headers_lowercase(headers: &HeaderMap) -> BTreeMap<String, String> {
    let mut flat = BTreeMap::new();
    for (k, v) in headers {
        if let Ok(s) = v.to_str() {
            flat.insert(k.as_str().to_ascii_lowercase(), s.to_owned());
        }
    }
    flat
}

pub(super) fn with_no_retry_header(mut rendered: RenderedClientResponse) -> RenderedClientResponse {
    rendered.headers.insert(
        HeaderName::from_static("x-should-retry"),
        HeaderValue::from_static("false"),
    );
    rendered
}

pub(super) const CONTINUATION_GONE_REASONS: &[&str] = &[
    "waiting_expired",
    "handoff_expired",
    "receipt_expired",
    "cancelled",
];

pub(super) const PARTIAL_CONTINUATION_DETAIL_KEYS: &[&str] = &[
    "prior_reason",
    "interrupted_at",
    "retry_after_sec",
    "recovery_attempts",
    "max_recoveries",
    "recovery_exhausted",
];

/// Mirror Node's `terminalRelayDetails` (`src/lib/core/errors.mjs`) + `respond.mjs`
/// `x-should-retry: false` & `Retry-After` forwarding on terminal upstream errors
/// (CRAG 409 `partial_provider_output_nonretryable` / `refused_continuation_conflict` /
/// `tool_continuation_account_changed`, 410 `continuation_gone`, or explicit
/// `error.details.retryable === false` on non-capacity statuses).
pub(super) fn apply_terminal_upstream_error_relay(
    mut rendered: RenderedClientResponse,
    up_status: StatusCode,
    up_headers: &HeaderMap,
    err_text: &str,
) -> RenderedClientResponse {
    let status_u16 = up_status.as_u16();
    // Capacity errors (429 / 529) are excluded on purpose: clients are meant to retry them.
    if matches!(status_u16, 429 | 529) {
        return rendered;
    }

    let parsed = serde_json::from_str::<Value>(err_text).ok();
    let up_err = parsed.as_ref().and_then(|v| v.get("error"));
    let up_type = up_err
        .and_then(|e| e.get("type"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let up_details = up_err
        .and_then(|e| e.get("details"))
        .and_then(Value::as_object);

    let is_partial_409 =
        status_u16 == 409 && up_type == Some("partial_provider_output_nonretryable");
    let is_terminal_conflict_409 = status_u16 == 409
        && matches!(
            up_type,
            Some("refused_continuation_conflict" | "tool_continuation_account_changed")
        );
    let is_410 = status_u16 == 410;
    let explicit_non_retryable = up_details
        .and_then(|d| d.get("retryable"))
        .and_then(Value::as_bool)
        == Some(false);

    if !is_partial_409 && !is_terminal_conflict_409 && !is_410 && !explicit_non_retryable {
        return rendered;
    }

    let mut relayed_details = serde_json::Map::new();
    if let Some(ty) = up_type {
        relayed_details.insert("upstream_type".to_owned(), Value::String(ty.to_owned()));
    }
    relayed_details.insert("upstream_status".to_owned(), Value::from(status_u16));
    relayed_details.insert("retryable".to_owned(), Value::Bool(false));

    let mut body_retry_after_sec: Option<u64> = None;
    if is_partial_409 {
        if let Some(src) = up_details {
            for &key in PARTIAL_CONTINUATION_DETAIL_KEYS {
                if let Some(val) = src.get(key) {
                    let allowed = match val {
                        Value::String(_) | Value::Bool(_) => true,
                        Value::Number(n) => n.as_f64().is_some_and(f64::is_finite),
                        _ => false,
                    };
                    if allowed {
                        if key == "retry_after_sec" {
                            if let Some(sec) = val.as_u64() {
                                body_retry_after_sec = Some(sec);
                            } else if let Some(f) = val.as_f64() {
                                if f.is_finite() && f > 0.0 {
                                    body_retry_after_sec = Some(f.ceil() as u64);
                                }
                            }
                        }
                        relayed_details.insert(key.to_owned(), val.clone());
                    }
                }
            }
        }
    } else if is_410 {
        if let Some(reason) = up_details
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
        {
            if CONTINUATION_GONE_REASONS.contains(&reason) {
                relayed_details.insert("reason".to_owned(), Value::String(reason.to_owned()));
            }
        }
    }

    rendered = with_no_retry_header(rendered);

    if !rendered.headers.contains_key(http::header::RETRY_AFTER) {
        if let Some(hdr_val) = up_headers
            .get(http::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Ok(hv) = HeaderValue::from_str(hdr_val) {
                rendered.headers.insert(http::header::RETRY_AFTER, hv);
            }
        } else if let Some(sec) = body_retry_after_sec.filter(|&s| s > 0) {
            if let Ok(hv) = HeaderValue::from_str(&sec.to_string()) {
                rendered.headers.insert(http::header::RETRY_AFTER, hv);
            }
        }
    }

    if let Ok(mut body_val) = serde_json::from_slice::<Value>(&rendered.body) {
        if let Some(err_obj) = body_val.get_mut("error").and_then(Value::as_object_mut) {
            if is_partial_409 || is_terminal_conflict_409 {
                if let Some(ty) = up_type {
                    err_obj.insert("type".to_owned(), Value::String(ty.to_owned()));
                }
            }
            err_obj.insert("details".to_owned(), Value::Object(relayed_details));
            if let Ok(bytes) = serde_json::to_vec(&body_val) {
                rendered.body = Bytes::from(bytes);
            }
        }
    }

    rendered
}

const QUOTA_GUARD_REQUEST_TOO_LARGE_MESSAGE: &str = "临近额度闸线，本请求预估未命中缓存过大，未发往上游。请缩短上下文、等待窗口重置，或改用其他模型。Near the quota safety line, this large uncached request is not eligible on any account; shorten the context, wait for the window to reset, or switch to another model.";

/// PANEL_API `guard_large_cold`: when every account that could take this request was excluded
/// by the large-cold quota guard, the client gets a local non-retryable 429 instead of a
/// retryable `pool_exhausted`. Any admitted candidate (even a busy one that spilled out of
/// `order`) or any other blocking exclusion keeps the original error. Only members that could
/// never serve the request (missing from the snapshot, disabled, outside the key scope or
/// tenant) are ignored.
pub(super) fn quota_guard_rejection(
    sched_err: &scheduler_proto::ScheduleError,
) -> Option<CanonicalStreamError> {
    use scheduler_proto::ExcludeReason as R;
    let scheduler_proto::ScheduleError::PoolExhausted { explain, .. } = sched_err else {
        return None;
    };
    let is_guard = |e: &scheduler_proto::ExcludedEntry| {
        e.reason == R::QuotaExhausted && e.detail == "quota_guard_request_too_large"
    };
    let whole_pool = !explain.admitted_before_rank
        && explain.order.is_empty()
        && explain.excluded.iter().any(is_guard)
        && explain.excluded.iter().all(|e| {
            is_guard(e)
                || matches!(
                    e.reason,
                    R::NodeMissing
                        | R::MemberDisabled
                        | R::NodeDisabled
                        | R::KeyScopeFiltered
                        | R::TenantMismatch
                )
        });
    whole_pool.then(|| CanonicalStreamError {
        code: CompactString::const_new("quota_guard_request_too_large"),
        message: QUOTA_GUARD_REQUEST_TOO_LARGE_MESSAGE.to_owned(),
        status: 429,
        retryable: false,
        is_context_length_exceeded: false,
    })
}

/// Format a compact structured log summary and serialized JSON `error_details` from [`scheduler_proto::ScheduleError`].
pub fn summarize_schedule_error(
    sched_err: &scheduler_proto::ScheduleError,
) -> (String, Option<String>) {
    if let Some(explain) = sched_err.explain() {
        let preview: Vec<String> = explain
            .excluded
            .iter()
            .take(8)
            .map(|e| {
                let reason = serde_json::to_value(e.reason)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_else(|| format!("{:?}", e.reason).to_ascii_lowercase());
                if e.detail.is_empty() {
                    format!("{}:{reason}", e.node)
                } else {
                    format!("{}:{reason}({})", e.node, e.detail)
                }
            })
            .collect();
        let more = if explain.excluded.len() > 8 {
            format!(" +{} more", explain.excluded.len() - 8)
        } else {
            String::new()
        };
        let summary = format!(
            "resolved_pool={} cfg_v={} order={} excluded={} [{}{more}]",
            explain.resolved_pool_id,
            explain.config_version,
            explain.order.len(),
            explain.excluded.len(),
            preview.join(", ")
        );
        let details = serde_json::to_string(explain).ok();
        (summary, details)
    } else {
        (sched_err.to_string(), None)
    }
}

pub(super) struct Gemini429StopLossLogCtx<'a> {
    pub(super) inbound: &'a ParsedInbound,
    pub(super) facts: &'a gateway_ir::RoutingFacts,
    pub(super) log_cfg: ResolvedRequestLog,
    pub(super) started_at: Instant,
    pub(super) target_channel: TargetChannel,
    pub(super) vm_id: &'a str,
    pub(super) logged_vm_id: &'a str,
    pub(super) account_id: &'a str,
    pub(super) logged_usage_account_id: &'a str,
    pub(super) upstream_model: &'a str,
    pub(super) attempt_idx: usize,
    pub(super) total_hops: usize,
    pub(super) hop_started_ms: u64,
    pub(super) hop_started_at: Instant,
    pub(super) queue_wait_ms: Option<i64>,
    pub(super) scheduling_ms: Option<i64>,
    pub(super) diagnostics: &'a AttemptDiagnostics,
    pub(super) has_tools: bool,
    pub(super) reasoning_effort: Option<&'a str>,
    pub(super) outbound_session_id: Option<&'a str>,
    pub(super) scheduler_session_id: Option<&'a str>,
    pub(super) outbound_capture: Option<DebugOutboundCapture>,
}

pub(super) fn insert_gemini_429_flavour_details(
    map: &mut serde_json::Map<String, Value>,
    http_status: u16,
    error_code: Option<&str>,
    error_text: &str,
) -> bool {
    let Some(flavour) = gemini_429_flavour_details(http_status, error_code, error_text) else {
        return false;
    };
    map.insert(
        "gemini_429_kind".to_owned(),
        Value::String(flavour.kind.as_str().to_owned()),
    );
    if let Some(status_text) = flavour.upstream_status_text {
        map.insert(
            "gemini_429_upstream_status_text".to_owned(),
            Value::String(status_text),
        );
    }
    if let Some(msg) = flavour.upstream_message {
        map.insert("gemini_429_upstream_message".to_owned(), Value::String(msg));
    }
    true
}

pub(super) fn gemini_429_flavour_details_json(
    attempt_details: &mut serde_json::Map<String, Value>,
    http_status: u16,
    error_code: Option<&str>,
    error_text: &str,
) -> Option<String> {
    let mut map = serde_json::Map::new();
    if !insert_gemini_429_flavour_details(&mut map, http_status, error_code, error_text) {
        return None;
    }
    attempt_details.extend(map.clone());
    Some(Value::Object(map).to_string())
}

const GEMINI_USAGE_ERROR_DETAIL_KEYS: &[&str] = &[
    "gemini_lineage_telemetry",
    "gemini_lock_reason",
    "gemini_session_lock_quarantined",
    "gemini_cancel_confirmed",
    "gemini_cancel_timed_out",
    "gemini_session_lock_retained",
    "gemini_submission_uncertain",
    "gemini_retry_after_sec",
];

pub(super) fn merge_gemini_lineage_telemetry_for_error(
    attempt_details: &serde_json::Map<String, Value>,
    existing_json: Option<String>,
) -> Option<String> {
    let mut extras = Vec::new();
    for &key in GEMINI_USAGE_ERROR_DETAIL_KEYS {
        if let Some(val) = attempt_details.get(key) {
            extras.push((key, val));
        }
    }
    if extras.is_empty() {
        return existing_json;
    }
    let mut map = existing_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    for (key, val) in extras {
        map.insert(key.to_owned(), val.clone());
    }
    serde_json::to_string(&Value::Object(map)).ok()
}

pub(super) fn extract_readable_upstream_error(
    raw: &str,
    status: StatusCode,
    managed_cc: bool,
) -> String {
    if let Ok(val) = serde_json::from_str::<Value>(raw) {
        if let Some(msg) = val
            .get("error")
            .and_then(|e| e.get("message").or(Some(e)))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return msg.to_owned();
        }
        if let Some(msg) = val.get("message").and_then(Value::as_str) {
            return msg.to_owned();
        }
        // Don't stringify an internal identity-bearing object into the public
        // error message. Only the separately projected fields may cross over.
        if managed_cc && val.is_object() {
            return format!("Upstream returned HTTP {}", status.as_u16());
        }
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        format!("Upstream returned HTTP {}", status.as_u16())
    } else {
        trimmed.chars().take(1024).collect()
    }
}

pub(super) fn should_repair_thinking_signature(
    repair_enabled: bool,
    preserved: bool,
    channel: TargetChannel,
    status: StatusCode,
    body_text: &str,
) -> bool {
    repair_enabled
        && preserved
        && matches!(
            channel,
            TargetChannel::CcNativeCrag
                | TargetChannel::CcNativeShm
                | TargetChannel::ApiDirect(WireProtocol::Anthropic)
        )
        && is_invalid_thinking_signature_400(status, body_text)
}

pub(super) fn is_advisor_tool_result_unprocessable_400(
    status: StatusCode,
    body_text: &str,
) -> bool {
    if status != StatusCode::BAD_REQUEST {
        return false;
    }
    let lower = body_text.to_ascii_lowercase();
    lower.contains("advisor tool result content could not be processed")
        || (lower.contains("advisor_tool_result") && lower.contains("could not be processed"))
}

pub(super) fn is_invalid_thinking_signature_400(status: StatusCode, body_text: &str) -> bool {
    // Anthropic may quote `signature` and `thinking` with backticks or single quotes. A thinking
    // block bound to a different conversation opens with the same sentence and is not this fault.
    let lower = body_text.to_ascii_lowercase().replace(['`', '\''], "");
    status == StatusCode::BAD_REQUEST
        && lower.contains("invalid signature in thinking")
        && !lower.contains("bound to a different conversation")
}

#[cfg(test)]
mod diagnostic_enrichment_tests {
    use super::*;

    #[test]
    fn invalid_thinking_signature_400_matches_backticks_single_quotes_and_plain() {
        for msg in [
            "messages.1.content.0: Invalid `signature` in `thinking` block",
            "messages.1.content.0: Invalid 'signature' in 'thinking' block",
            "messages.1.content.0: Invalid signature in thinking block",
        ] {
            assert!(
                is_invalid_thinking_signature_400(StatusCode::BAD_REQUEST, msg),
                "expected match for {msg}"
            );
            assert!(
                !is_invalid_thinking_signature_400(StatusCode::INTERNAL_SERVER_ERROR, msg),
                "non-400 must not match {msg}"
            );
        }
        for excluded in [
            "Invalid `signature` in `thinking` block: bound to a different conversation",
            "Invalid 'signature' in 'thinking' block: bound to a different conversation",
        ] {
            assert!(
                !is_invalid_thinking_signature_400(StatusCode::BAD_REQUEST, excluded),
                "different-conversation fault must not match {excluded}"
            );
        }
    }

    fn verification_pending() -> PendingAttemptFailure {
        PendingAttemptFailure {
            canonical: CanonicalStreamError {
                code: CompactString::const_new("gemini_account_verification_required"),
                message: "Verify your account to continue.".to_owned(),
                status: 403,
                retryable: false,
                is_context_length_exceeded: false,
            },
            error_class: ErrorClass::AuthError,
            scheduler_signature: None,
            retry_after_sec: None,
            client_retry_after_sec: None,
            quota_headers: None,
            cooldown_scope: None,
            retry_same_account: false,
            wording_only_ban: false,
            upstream_reason: None,
            action_url: Some(
                "https://accounts.google.com/signin/continue?sarp=1&plt=xyz".to_owned(),
            ),
            html_or_edge_403: false,
            quota_exhausted_confirmed: None,
            auth_dead: true,
            auth_dead_reason: Some(CompactString::const_new("verification_required")),
        }
    }

    #[test]
    fn enrich_merges_existing_error_info_and_preserves_other_details() {
        let initial = serde_json::json!({
            "error": {
                "code": 403,
                "message": "Verify your account to continue.",
                "status": "PERMISSION_DENIED",
                "details": [
                    {
                        "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                        "reason": "VALIDATION_REQUIRED",
                        "domain": "googleapis.com",
                        "metadata": {
                            "service": "cloudaicompanion.googleapis.com"
                        }
                    },
                    {
                        "@type": "type.googleapis.com/google.rpc.Help",
                        "links": [{ "description": "Support", "url": "https://support.google.com/a/123" }]
                    }
                ]
            }
        });
        let rendered = RenderedClientResponse::json(
            StatusCode::FORBIDDEN,
            Bytes::from(serde_json::to_vec(&initial).unwrap()),
        );
        let enriched = enrich_gemini_diagnostic_error_response(rendered, &verification_pending());
        let val: Value = serde_json::from_slice(&enriched.body).unwrap();
        let details = val["error"]["details"].as_array().unwrap();
        assert_eq!(details.len(), 2);
        assert_eq!(
            details[0]["reason"],
            Value::String("gemini_account_verification_required".to_owned())
        );
        assert_eq!(
            details[0]["domain"],
            Value::String("googleapis.com".to_owned())
        );
        assert_eq!(
            details[0]["metadata"]["service"],
            Value::String("cloudaicompanion.googleapis.com".to_owned())
        );
        assert_eq!(
            details[0]["metadata"]["upstream_reason"],
            Value::String("VALIDATION_REQUIRED".to_owned())
        );
        assert_eq!(
            details[0]["metadata"]["validation_url"],
            Value::String("https://accounts.google.com/signin/continue?sarp=1&plt=xyz".to_owned())
        );
        assert_eq!(
            details[1]["@type"],
            Value::String("type.googleapis.com/google.rpc.Help".to_owned())
        );
    }

    #[test]
    fn enrich_prepends_error_info_when_existing_details_have_none() {
        let initial = serde_json::json!({
            "error": {
                "code": 403,
                "message": "Verify your account to continue.",
                "status": "PERMISSION_DENIED",
                "details": [
                    {
                        "@type": "type.googleapis.com/google.rpc.QuotaFailure",
                        "violations": [{ "subject": "project:demo" }]
                    }
                ]
            }
        });
        let rendered = RenderedClientResponse::json(
            StatusCode::FORBIDDEN,
            Bytes::from(serde_json::to_vec(&initial).unwrap()),
        );
        let mut pending = verification_pending();
        pending.upstream_reason = Some(CompactString::const_new("VALIDATION_REQUIRED"));
        let enriched = enrich_gemini_diagnostic_error_response(rendered, &pending);
        let val: Value = serde_json::from_slice(&enriched.body).unwrap();
        let details = val["error"]["details"].as_array().unwrap();
        assert_eq!(details.len(), 2);
        assert_eq!(
            details[0]["@type"],
            Value::String("type.googleapis.com/google.rpc.ErrorInfo".to_owned())
        );
        assert_eq!(
            details[0]["reason"],
            Value::String("gemini_account_verification_required".to_owned())
        );
        assert_eq!(
            details[0]["metadata"]["validation_url"],
            Value::String("https://accounts.google.com/signin/continue?sarp=1&plt=xyz".to_owned())
        );
        assert_eq!(
            details[1]["@type"],
            Value::String("type.googleapis.com/google.rpc.QuotaFailure".to_owned())
        );
    }
}

#[cfg(test)]
mod overload_retry_tests {
    use super::*;

    #[tokio::test]
    async fn overloaded_529_switches_when_backup_exists_and_retries_same_slot_when_exhausted() {
        let pending = PendingAttemptFailure {
            canonical: CanonicalStreamError {
                code: CompactString::const_new("server_is_overloaded"),
                message: "Our servers are currently overloaded. Please try again later.".to_owned(),
                status: 503,
                retryable: true,
                is_context_length_exceeded: false,
            },
            error_class: ErrorClass::Overloaded529,
            scheduler_signature: None,
            retry_after_sec: None,
            client_retry_after_sec: None,
            quota_headers: None,
            cooldown_scope: None,
            retry_same_account: true,
            wording_only_ban: false,
            upstream_reason: None,
            action_url: None,
            html_or_edge_403: false,
            quota_exhausted_confirmed: None,
            auth_dead: false,
            auth_dead_reason: None,
        };
        let cfg = FailoverConfig {
            max_same_account_retries: 3,
            same_account_retry_delay_ms: 1,
            same_account_retry_max_hop_ms: 10_000,
            ..Default::default()
        };
        let started = Instant::now();
        let deadline = started + Duration::from_secs(10);
        let mut retries = 0usize;
        let mut lease = None;

        // When healthy backup nodes remain and keep_session_home is off, switch immediately.
        let switched = resolve_unified_pre_commit_failure_inner(
            &pending,
            false,
            false,
            true,
            false,
            50,
            1,
            1,
            12,
            1,
            4,
            true,
            0,
            started,
            deadline,
            &cfg,
            &mut retries,
            &mut lease,
            None,
            WireProtocol::OpenAiResponses,
        )
        .await;
        assert!(matches!(
            switched,
            UnifiedAttemptFailureAction::SwitchToNextNode
        ));
        assert_eq!(retries, 0);

        // Single-node / small-pool exhausted scenario with real default `effective_node_cap = 4`
        // (`distinct_nodes_count = 1 < 4`, `has_backup_candidate = false`): must absorb brief
        // overload with up to 2 short same-slot retries instead of returning `SwitchToNextNode`.
        for expected in 1..=2 {
            let action = resolve_unified_pre_commit_failure_inner(
                &pending,
                false,
                false,
                true,
                false,
                50,
                expected as u32,
                expected,
                12,
                1,
                4,
                false,
                0,
                started,
                deadline,
                &cfg,
                &mut retries,
                &mut lease,
                None,
                WireProtocol::OpenAiResponses,
            )
            .await;
            assert!(matches!(action, UnifiedAttemptFailureAction::RetrySameSlot));
            assert_eq!(retries, expected);
        }

        // Third consecutive overload terminates cleanly instead of looping forever.
        let third = resolve_unified_pre_commit_failure_inner(
            &pending,
            false,
            false,
            true,
            false,
            50,
            3,
            3,
            12,
            1,
            4,
            false,
            0,
            started,
            deadline,
            &cfg,
            &mut retries,
            &mut lease,
            None,
            WireProtocol::OpenAiResponses,
        )
        .await;
        assert!(matches!(
            third,
            UnifiedAttemptFailureAction::ReturnImmediate(_)
        ));
    }

    #[tokio::test]
    async fn anthropic_overloaded_529_never_retries_same_slot_when_keep_home_is_off() {
        let pending = PendingAttemptFailure {
            canonical: CanonicalStreamError {
                code: CompactString::const_new("overloaded_error"),
                message: "Overloaded".to_owned(),
                status: 529,
                retryable: true,
                is_context_length_exceeded: false,
            },
            error_class: ErrorClass::Overloaded529,
            scheduler_signature: None,
            retry_after_sec: None,
            client_retry_after_sec: None,
            quota_headers: None,
            cooldown_scope: None,
            retry_same_account: true,
            wording_only_ban: false,
            upstream_reason: None,
            action_url: None,
            html_or_edge_403: false,
            quota_exhausted_confirmed: None,
            auth_dead: false,
            auth_dead_reason: None,
        };
        let cfg = FailoverConfig {
            max_same_account_retries: 3,
            same_account_retry_delay_ms: 1,
            same_account_retry_max_hop_ms: 10_000,
            ..Default::default()
        };
        let started = Instant::now();
        let deadline = started + Duration::from_secs(10);
        let mut retries = 0usize;
        let mut lease = None;

        for has_backup in [true, false] {
            let action = resolve_unified_pre_commit_failure_inner(
                &pending,
                false,
                false,
                true,
                false,
                50,
                1,
                1,
                12,
                1,
                4,
                has_backup,
                0,
                started,
                deadline,
                &cfg,
                &mut retries,
                &mut lease,
                None,
                WireProtocol::Anthropic,
            )
            .await;
            assert!(
                matches!(action, UnifiedAttemptFailureAction::SwitchToNextNode),
                "Anthropic overloaded_error must immediately switch (has_backup={has_backup})"
            );
            assert_eq!(retries, 0);
        }
    }

    #[test]
    fn gemini_admission_unavailable_allows_failover_even_when_unpinned() {
        assert_eq!(
            classify_retryable_gemini_turn_blocked(
                TargetChannel::GeminiCrag,
                503,
                "gemini_admission_unavailable",
                false,
                false,
            ),
            Some((ErrorClass::KernelBusy, true))
        );
        assert_eq!(
            classify_retryable_gemini_turn_blocked(
                TargetChannel::GeminiCrag,
                503,
                "gemini_admission_unavailable",
                true,
                false,
            ),
            Some((ErrorClass::KernelBusy, true))
        );
    }

    #[test]
    fn gemini_operation_busy_only_fails_over_when_account_scoped() {
        assert_eq!(
            classify_retryable_gemini_turn_blocked(
                TargetChannel::GeminiCrag,
                503,
                "gemini_operation_busy",
                false,
                true,
            ),
            None
        );
        assert_eq!(
            classify_retryable_gemini_turn_blocked(
                TargetChannel::GeminiCrag,
                503,
                "gemini_operation_busy",
                false,
                false,
            ),
            Some((ErrorClass::KernelBusy, true))
        );
        assert!(preserves_gemini_tool_continuations_on_blocked(
            "gemini_operation_busy"
        ));
        assert!(preserves_gemini_tool_continuations_on_blocked(
            "gemini_admission_unavailable"
        ));
        assert!(preserves_gemini_tool_continuations_on_blocked(
            crate::craggemini_client::GEMINI_ENV_COLD
        ));
        assert!(preserves_gemini_tool_continuations_on_blocked(
            "gemini_maintenance_draining"
        ));
        assert!(!preserves_gemini_tool_continuations_on_blocked(
            "gemini_submission_uncertain"
        ));
        assert!(!preserves_gemini_tool_continuations_on_blocked(
            "gemini_turn_state_unavailable"
        ));
        assert!(!preserves_gemini_tool_continuations_on_blocked(
            "gemini_environment_conflict"
        ));
    }

    #[test]
    fn selection_notes_carry_the_ttft_shadow() {
        let mut acquired: scheduler_proto::AcquireResponse = serde_json::from_value(serde_json::json!({
            "lease_id": "l1",
            "lease_ttl_ms": 1_000,
            "resolved_pool_id": "google",
            "prompt_policy": scheduler_proto::ResolvedPromptPolicy::default(),
            "stood_in": false,
            "preserve_machine_home": false,
            "session_gate_wait_ms": 0,
            "selected_node": {"node_key": "gemini_env:a", "node_type": "gemini_env", "node_id": "a", "provider": "google", "effective_weight_tier": 1, "sub_weight": 1},
            "explain": scheduler_proto::DecisionExplain::default(),
        }))
        .unwrap();
        assert_eq!(selection_notes(&acquired, false), None);
        acquired.explain.ttft_shadow = Some(scheduler_proto::TtftShadowExplain {
            node: "gemini_env:b".into(),
            node_ttft_ms: Some(5_000),
            selected_ttft_ms: Some(12_000),
            median_ttft_ms: 6_000,
            peers: 9,
            slow: 2,
        });
        let notes: Value =
            serde_json::from_str(&selection_notes(&acquired, false).unwrap()).unwrap();
        assert_eq!(
            notes,
            serde_json::json!([{
                "why": "ttft_shadow", "node": "gemini_env:b", "node_ttft_ms": 5_000,
                "selected_ttft_ms": 12_000, "median_ttft_ms": 6_000, "peers": 9, "slow": 2
            }])
        );
    }

    #[test]
    fn prefill_budget_exceeded_maps_to_503_with_offload_and_retry_after_headers() {
        let err = scheduler_proto::ScheduleError::PrefillBudgetExceeded {
            retry_after_sec: None,
            explain: Box::new(scheduler_proto::DecisionExplain::default()),
        };
        assert_eq!(
            err.code(),
            scheduler_proto::ErrorCode::PrefillBudgetExceeded
        );
        assert_eq!(err.http_status_code(), 503);
        assert_eq!(schedule_busy_retry_after(&err), None);

        for proto in [
            WireProtocol::OpenAiResponses,
            WireProtocol::OpenAiChat,
            WireProtocol::Anthropic,
        ] {
            let resp = prefill_budget_exceeded_response(proto, &err)
                .expect("PrefillBudgetExceeded must render 503 offload response");
            assert_eq!(resp.status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(
                resp.headers
                    .get(HEADER_VM2API_OFFLOAD)
                    .and_then(|v| v.to_str().ok()),
                Some(OFFLOAD_PREFILL_BUDGET_EXCEEDED)
            );
            assert_eq!(
                resp.headers
                    .get(http::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok()),
                Some("1")
            );
        }

        let other = scheduler_proto::ScheduleError::PoolExhausted {
            retry_after_sec: Some(5),
            explain: Box::new(scheduler_proto::DecisionExplain::default()),
        };
        assert!(prefill_budget_exceeded_response(WireProtocol::OpenAiResponses, &other).is_none());
    }
}
