//! Shared P2 action-route helpers: decompression, pre-dispatch gate, acquire, failure
//! classification, redaction, concurrency recheck, and billing/observability logging.

use super::image_routes::{ImageRoute, ImageRouteError};
use crate::decompress::{DecompressError, decompress_request_body_if_encoded};
use crate::handover::InflightGuard;
use crate::proxy::{
    GatewayDataPlane, GatewayHttpState, current_time_ms, extract_api_key_token_with_uri,
    extract_client_ip, extract_device_id, flatten_headers_lowercase, localized_error_response,
    pool_busy_response,
};
use axum::Json;
use axum::extract::Request;
use axum::http::header::{self, HeaderValue};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use compact_str::CompactString;
use gateway_ir::{AttemptIdMap, WireProtocol};
use gateway_platform::codex_oauth::CodexKeyScope;
use gateway_risk::{
    PreDispatchBodyContext, PreDispatchDecision, PreDispatchInput, RiskApplicability,
};
use gateway_store::{
    ApiKeyAuthRecord, BillingDelta, ConcurrencyPermit, CredentialLifecycleDelta, MASTER_API_KEY_ID,
    PANEL_SESSION_KEY_PREFIX, QuotaCheckVerdict, StoreError, UsageLogRow, VmRuntimeRecord,
    check_api_key_quota,
};
use gateway_upstream::{
    CodexInboundIdentity, DebugOutboundCapture, DebugRecordInput, DebugResponseCapture,
    ImageUsageInput, LeaseGuard, UnifiedCostBreakdown, UnifiedPricingInput,
    build_redactor_from_routing, build_request_debug_row, compute_model_mismatch,
    emit_sideband_observability_with_billing, extract_upstream_error_type, format_utc_rfc3339_ms,
    group_id_for_log, resolve_request_log, round8, should_force_sync_flush_for_request,
    summarize_schedule_error,
};
use scheduler_core::admission::image_free_plan;
use scheduler_core::snapshot::IndexedSnapshot;
use scheduler_proto::{
    AcquireRequest, AcquireResponse, ApiKeyScope, BackendNodeConfig, ErrorClass, FailureReport,
    ModelFamily, NodeKey, PoolBindingMode, ScheduleError,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

// ============================================================================
// P2 Native Action Routes: `POST /v1/alpha/search` & `POST /v1/images/*`
// ============================================================================

static P2_SEQ: AtomicU64 = AtomicU64::new(1);
pub(super) const MAX_ACTION_RESPONSE_BYTES: usize = 32 * 1024 * 1024;

pub(super) fn header_trimmed(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn api_key_kind_label(api_key: &ApiKeyAuthRecord) -> &'static str {
    if api_key.id == MASTER_API_KEY_ID {
        "master"
    } else if api_key.id.starts_with(PANEL_SESSION_KEY_PREFIX) {
        "panel"
    } else {
        "managed"
    }
}

fn read_request_plain_bytes_err(err: DecompressError) -> Response {
    match err {
        DecompressError::PayloadTooLarge(max_bytes) => localized_error_response(
            WireProtocol::OpenAiResponses,
            413,
            "payload_too_large",
            format!("decompressed request body exceeds {max_bytes} bytes"),
        ),
        DecompressError::UnsupportedEncoding(enc) => localized_error_response(
            WireProtocol::OpenAiResponses,
            415,
            "unsupported_content_encoding",
            format!("unsupported Content-Encoding `{enc}`"),
        ),
        e => localized_error_response(
            WireProtocol::OpenAiResponses,
            400,
            "invalid_compressed_body",
            e.to_string(),
        ),
    }
}

pub(crate) async fn read_decompressed_request_parts(
    state: &GatewayHttpState,
    routing_raw: &Value,
    req: Request,
    deadline: tokio::time::Instant,
    deadline_ms: u64,
) -> Result<(axum::http::request::Parts, Bytes), Response> {
    let body_limit =
        crate::config::resolve_inbound_body_limit_bytes(routing_raw, state.max_body_bytes);
    let (mut parts, body) = req.into_parts();
    let raw_bytes =
        match tokio::time::timeout_at(deadline, axum::body::to_bytes(body, body_limit)).await {
            Ok(Ok(b)) => b,
            Ok(Err(e)) => {
                return Err(crate::proxy::body_read_error_response(
                    WireProtocol::OpenAiResponses,
                    e,
                    body_limit,
                ));
            }
            Err(_) => {
                return Err(localized_error_response(
                    WireProtocol::OpenAiResponses,
                    504,
                    "gateway_timeout",
                    format!(
                        "Pre-commit deadline ({deadline_ms}ms) exceeded while reading request body"
                    ),
                ));
            }
        };
    let plain_bytes = decompress_request_body_if_encoded(&mut parts.headers, raw_bytes, body_limit)
        .map_err(read_request_plain_bytes_err)?;
    Ok((parts, plain_bytes))
}

pub(super) fn parse_json_object_or_400(plain_bytes: &[u8]) -> Result<Value, Response> {
    if plain_bytes.is_empty() {
        return Ok(Value::Object(Default::default()));
    }
    match serde_json::from_slice::<Value>(plain_bytes) {
        Ok(v) if v.is_object() => Ok(v),
        Ok(_) => Err(localized_error_response(
            WireProtocol::OpenAiResponses,
            400,
            "invalid_json",
            "Request body must be a JSON object",
        )),
        Err(e) => Err(localized_error_response(
            WireProtocol::OpenAiResponses,
            400,
            "invalid_json",
            format!("Invalid JSON body: {e}"),
        )),
    }
}

pub(super) fn clamp_utf8_tail_8kb(mut s: String) -> String {
    if s.len() > 8192 {
        let mut start = s.len() - 8192;
        while start < s.len() && !s.is_char_boundary(start) {
            start += 1;
        }
        s = s[start..].to_owned();
    }
    s
}

fn push_query_item(out: &mut Vec<String>, val: &Value) {
    if let Some(s) = val.as_str() {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            out.push(trimmed.to_owned());
        }
        return;
    }
    if let Some(obj) = val.as_object() {
        if let Some(q) = obj.get("q").and_then(Value::as_str).map(str::trim) {
            if !q.is_empty() {
                out.push(q.to_owned());
            }
        }
        if let Some(query) = obj.get("query").and_then(Value::as_str).map(str::trim) {
            if !query.is_empty() {
                out.push(query.to_owned());
            }
        }
    }
}

fn push_content_text(out: &mut Vec<String>, val: &Value) {
    if let Some(s) = val.as_str() {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            out.push(trimmed.to_owned());
        }
        return;
    }
    if let Some(arr) = val.as_array() {
        for item in arr {
            push_content_text(out, item);
        }
        return;
    }
    if let Some(obj) = val.as_object() {
        if let Some(t) = obj.get("type").and_then(Value::as_str) {
            if !t.is_empty() && !matches!(t, "text" | "input_text" | "message") {
                return;
            }
        }
        if let Some(text) = obj.get("text").and_then(Value::as_str).map(str::trim) {
            if !text.is_empty() {
                out.push(text.to_owned());
            }
        } else if let Some(content) = obj.get("content") {
            push_content_text(out, content);
        }
    }
}

/// Extract user-facing prompt / search-query text for `PreDispatchGate` matching Node
/// `jevDocument` (`src/lib/protocol/jev-intercept.mjs:1832-1857, 2002-2038`), preventing
/// trailing base64 image/mask uploads (`images`, `image`, `mask`, `reference_images`) from
/// pushing `prompt` out of the 8 KiB pre-dispatch window on `/v1/images/edits`.
pub(super) fn extract_action_pre_dispatch_text(body: &Value) -> (String, bool) {
    let Some(obj) = body.as_object() else {
        return (serde_json::to_string(body).unwrap_or_default(), false);
    };
    let mut parts: Vec<String> = Vec::new();
    for field in ["prompt", "negative_prompt"] {
        if let Some(s) = obj.get(field).and_then(Value::as_str).map(str::trim) {
            if !s.is_empty() {
                parts.push(s.to_owned());
            }
        }
    }
    if let Some(messages) = obj.get("messages").and_then(Value::as_array) {
        for (idx, msg) in messages.iter().enumerate() {
            let role = msg
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_ascii_lowercase();
            if role == "user"
                || ((role == "assistant" || role == "model") && idx + 1 == messages.len())
            {
                if let Some(c) = msg.get("content") {
                    push_content_text(&mut parts, c);
                }
            }
        }
    }
    if let Some(input_val) = obj.get("input") {
        push_content_text(&mut parts, input_val);
    }
    if let Some(q) = obj.get("query") {
        push_query_item(&mut parts, q);
    }
    if let Some(q) = obj.get("q") {
        push_query_item(&mut parts, q);
    }
    if let Some(queries) = obj.get("queries").and_then(Value::as_array) {
        for item in queries {
            push_query_item(&mut parts, item);
        }
    }
    if let Some(cmds) = obj.get("commands").and_then(Value::as_object) {
        for key in ["search_query", "open"] {
            if let Some(arr) = cmds.get(key).and_then(Value::as_array) {
                for item in arr {
                    push_query_item(&mut parts, item);
                }
            }
        }
    }
    if !parts.is_empty() {
        return (parts.join("\n"), true);
    }
    let mut stripped = serde_json::Map::with_capacity(obj.len());
    for (k, v) in obj {
        if matches!(
            k.as_str(),
            "image" | "image[]" | "images" | "mask" | "reference_images" | "b64_json"
        ) {
            continue;
        }
        stripped.insert(k.clone(), v.clone());
    }
    (
        serde_json::to_string(&Value::Object(stripped)).unwrap_or_default(),
        false,
    )
}

/// Risk review of an action request. Admission runs up front; the tiers run once the scheduler has
/// picked an account, because only that account decides whether they apply.
pub(super) struct ActionRisk<'a> {
    input: PreDispatchInput<'a>,
    panel_diagnostics: bool,
    /// Scope platform this request already passed the tiers on.
    reviewed: Option<&'static str>,
    downgrade: Option<ActionDowngrade>,
    /// Concurrency slot of the risk policy, held for the whole request.
    pub(super) guard: Option<gateway_risk::PreflightConcurrencyGuard>,
}

struct ActionDowngrade {
    pool_id: CompactString,
    /// The scheduler keys leases by `(request_id, attempt_no)`, so the reselection needs its own.
    request_id: CompactString,
}

impl<'a> ActionRisk<'a> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn admit(
        dp: &GatewayDataPlane,
        api_key: &'a ApiKeyAuthRecord,
        headers: &HeaderMap,
        request_id: &CompactString,
        protocol: &'static str,
        model: &str,
        pool: &str,
        family: ModelFamily,
        body: &Value,
    ) -> Result<Self, Response> {
        let device_id = if family == ModelFamily::Openai {
            CodexInboundIdentity::resolve(headers, body, None).device_id
        } else {
            extract_device_id(headers, None)
        };
        let session_id = header_trimmed(headers, "x-session-id")
            .or_else(|| header_trimmed(headers, "session_id"))
            .map(CompactString::from);
        let (action_text, has_prompt) = extract_action_pre_dispatch_text(body);
        let refusal_text = if body.get("messages").is_some() || body.get("input").is_some() {
            gateway_risk::refusal_user_text(body)
        } else {
            (has_prompt && action_text.len() <= 8192).then(|| action_text.clone())
        };
        let input = PreDispatchInput {
            request_id: request_id.clone(),
            protocol: CompactString::from(protocol),
            model: CompactString::from(model),
            api_key,
            resolved_pool_id: Some(CompactString::from(pool)),
            pool_jev_profile: None,
            session_id,
            device_id,
            client_ip: extract_client_ip(headers),
            headers: flatten_headers_lowercase(headers),
            refusal_text,
            messages_tail_text: clamp_utf8_tail_8kb(action_text),
            is_auto_mode_classifier: false,
            account: None,
        };
        if let Some(PreDispatchDecision::Block {
            http_status,
            code,
            message,
        }) = dp.pre_dispatch.evaluate_admission(&input)
        {
            return Err(action_block_response(http_status, &code, &message));
        }
        Ok(Self {
            panel_diagnostics: gateway_upstream::unified::is_panel_diagnostics_request(
                api_key, headers,
            ),
            input,
            reviewed: None,
            downgrade: None,
            guard: None,
        })
    }

    /// Request id the scheduler should see.
    pub(super) fn scheduler_request_id(&self) -> CompactString {
        self.downgrade
            .as_ref()
            .map_or(&self.input.request_id, |d| &d.request_id)
            .clone()
    }

    pub(super) fn downgrade_pool_id(&self) -> Option<CompactString> {
        self.downgrade.as_ref().map(|d| d.pool_id.clone())
    }

    /// Review the selected account before anything is sent to it. `Ok(false)` asks for one
    /// reselection in the downgrade pool; that and a block release the lease here.
    pub(super) async fn review(
        &mut self,
        dp: &GatewayDataPlane,
        acquired: &AcquireResponse,
        lease: &mut Option<LeaseGuard>,
        deadline: tokio::time::Instant,
    ) -> Result<bool, Response> {
        let node = &acquired.selected_node;
        let vm = dp.fleet_store.get_vm(node.node_id.as_str());
        self.input.account = Some(gateway_upstream::unified::selected_scope_account(
            dp.fleet_store.as_ref(),
            node,
            vm.as_deref(),
        ));
        self.input.pool_jev_profile = dp
            .engine
            .config_snapshot()
            .get_pool(acquired.resolved_pool_id.as_str())
            .map(|p| p.jev_profile);
        self.input.resolved_pool_id = Some(acquired.resolved_pool_id.clone());
        let platform = gateway_risk::account_platform(self.input.account.as_deref());
        if self.downgrade.is_some()
            || self.reviewed == Some(platform)
            || dp
                .pre_dispatch
                .applicability(&self.input, self.panel_diagnostics)
                != RiskApplicability::InScope
        {
            return Ok(true);
        }
        self.guard = None;
        let context = PreDispatchBodyContext {
            inbound_json: None,
            raw_body: None,
            method: "POST",
            path: "",
            official_client: false,
            zero_inject: false,
            panel_diagnostics: self.panel_diagnostics,
            routing_raw: None,
            normalized_flat: None,
        };
        let result = tokio::time::timeout_at(
            deadline,
            dp.pre_dispatch
                .evaluate_for_selection_with_guard(&self.input, &context),
        )
        .await;
        let rejected = match result {
            Ok(Ok((outcome, guard))) => match outcome.decision {
                PreDispatchDecision::Allow => {
                    self.reviewed = Some(platform);
                    self.guard = guard;
                    return Ok(true);
                }
                // A dedicated image key is priced and bound to one pool and model: only a downgrade
                // that keeps both may go on.
                PreDispatchDecision::Downgrade { pool_id, model, .. }
                    if self.input.api_key.key_mode == gateway_store::KeyMode::ImageOnly =>
                {
                    if pool_id.is_none_or(|p| {
                        Some(p.as_pool_id()) == self.input.resolved_pool_id.as_ref()
                    }) && model.is_none_or(|m| m == self.input.model)
                    {
                        self.reviewed = Some(platform);
                        self.guard = guard;
                        return Ok(true);
                    }
                    Some(ImageRouteError::PolicyConflict.into_response())
                }
                PreDispatchDecision::Downgrade { pool_id, .. } => {
                    self.guard = guard;
                    let Some(pool_id) = pool_id else {
                        self.reviewed = Some(platform);
                        return Ok(true);
                    };
                    self.downgrade = Some(ActionDowngrade {
                        pool_id: pool_id.as_pool_id().clone(),
                        request_id: format!("{}-downgrade", self.input.request_id).into(),
                    });
                    None
                }
                PreDispatchDecision::Block {
                    http_status,
                    code,
                    message,
                } => Some(action_block_response(http_status, &code, &message)),
            },
            Ok(Err(e)) => Some(localized_error_response(
                WireProtocol::OpenAiResponses,
                503,
                "risk_gate_unavailable",
                e.to_string(),
            )),
            Err(_) => Some(localized_error_response(
                WireProtocol::OpenAiResponses,
                504,
                "action_deadline_exceeded",
                "Request exceeded action retry deadline in pre-dispatch gate",
            )),
        };
        if let Some(lease) = lease.take() {
            let _ = lease.release_aborted(Some("risk_guard".into()));
        }
        rejected.map_or(Ok(false), Err)
    }
}

fn action_block_response(http_status: u16, code: &str, message: &str) -> Response {
    let mut resp = (
        StatusCode::from_u16(http_status).unwrap_or(StatusCode::TOO_MANY_REQUESTS),
        Json(json!({
            "error": {
                "type": if http_status == 403 { "permission_error" } else if http_status == 429 { "rate_limit_error" } else { "invalid_request_error" },
                "code": code,
                "message": message,
            }
        })),
    )
        .into_response();
    if http_status == 429 {
        resp.headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
    }
    resp
}

/// Time an image request may still wait for accounts, over all of its attempts.
pub(super) struct QueueBudget(Option<Duration>);

impl QueueBudget {
    pub(super) fn new(protocol: &str) -> Self {
        let max = Duration::from_millis(gateway_upstream::IMAGE_QUEUE_WAIT_MAX_MS);
        Self((protocol == "openai.images").then_some(max))
    }

    pub(super) fn spent(&self) -> bool {
        self.0.is_some_and(|left| left.is_zero())
    }

    /// The next wait. A spent budget still leaves time to take an account which is free.
    pub(super) fn wait_ms(&self, remaining_ms: u64) -> u64 {
        self.0.map_or(remaining_ms, |left| {
            remaining_ms.min(left.as_millis().max(1_000) as u64)
        })
    }

    pub(super) fn charge(&mut self, since: tokio::time::Instant) {
        if let Some(left) = &mut self.0 {
            *left = left.saturating_sub(since.elapsed());
        }
    }
}

pub(crate) struct ActionAcquireSpec<'a> {
    pub(crate) request_id: CompactString,
    pub(crate) image_route: Option<&'a ImageRoute>,
    pub(crate) codex_body: Option<&'a Value>,
    pub(crate) attempt_no: u32,
    pub(crate) model_family: ModelFamily,
    pub(crate) protocol: &'static str,
    pub(crate) model: &'a str,
    pub(crate) default_pool: &'a str,
    pub(crate) jev_downgrade_pool_id: Option<CompactString>,
    pub(crate) exclude_nodes: Vec<NodeKey>,
    pub(crate) transient_tried_nodes: Vec<NodeKey>,
    pub(crate) force_no_queue: bool,
    pub(crate) session_id_override: Option<CompactString>,
    pub(crate) max_wait_ms: Option<u64>,
}

pub(super) fn resolve_action_session_identity(
    headers: &HeaderMap,
    session_id_override: Option<CompactString>,
    request_id: &CompactString,
) -> (CompactString, bool) {
    let image_turn_id = header_trimmed(headers, "x-codex-image-turn-id");
    let session_id = session_id_override
        .or_else(|| {
            image_turn_id
                .as_deref()
                .map(|tid| gateway_proto::uuid_from_seed(&format!("codex-image-turn:{tid}")))
        })
        .or_else(|| header_trimmed(headers, "x-session-id").map(CompactString::from))
        .unwrap_or_else(|| request_id.clone());
    let is_ephemeral_probe = image_turn_id.is_none();
    (session_id, is_ephemeral_probe)
}

pub(super) fn requested_image_count_for_action(protocol: &str, body: Option<&Value>) -> u32 {
    if protocol != "openai.images" {
        return 0;
    }
    body.and_then(|b| b.get("n"))
        .and_then(Value::as_u64)
        .map(|n| n.clamp(1, 100) as u32)
        .unwrap_or(1)
}

pub(crate) fn build_action_acquire_request(
    dp: &GatewayDataPlane,
    api_key: &ApiKeyAuthRecord,
    headers: &HeaderMap,
    spec: ActionAcquireSpec<'_>,
) -> Result<AcquireRequest, ImageRouteError> {
    let ActionAcquireSpec {
        image_route,
        request_id,
        codex_body,
        attempt_no,
        model_family,
        protocol,
        model,
        default_pool,
        jev_downgrade_pool_id,
        exclude_nodes,
        transient_tried_nodes,
        force_no_queue,
        session_id_override,
        max_wait_ms,
    } = spec;
    let mut min_config_version = dp.failover.config().min_config_version;
    let (mut origin_pool_id, mut api_key_scope) = match (api_key.key_mode, image_route) {
        (gateway_store::KeyMode::Standard, None) => {
            standard_action_scope(dp, api_key, headers, default_pool, model_family)
        }
        (gateway_store::KeyMode::ImageOnly, Some(route))
            if !route.eligible_node_keys.is_empty()
                && model == route.canonical_id
                && model_family == route.family =>
        {
            route.check_downgrade(jev_downgrade_pool_id.as_deref(), None)?;
            if dp.engine.config_snapshot().config_version() != route.config_version {
                return Err(ImageRouteError::Unavailable);
            }
            min_config_version = min_config_version.max(route.config_version);
            let pool = &route.chosen_pool_id;
            (
                pool.clone(),
                ApiKeyScope {
                    api_key_id: api_key.id.clone(),
                    pool_binding_mode: PoolBindingMode::StrictPool,
                    default_pool_id: Some(pool.clone()),
                    allowed_pool_ids: vec![pool.clone()],
                    allowed_models: vec![model.into()],
                    resource_routes: Vec::new(),
                    image_model_ids: Some(route.model_ids.clone()),
                    owner_id: Some(route.owner.clone()),
                    strict_tenant_only: true,
                    allowed_node_keys: route.eligible_node_keys.clone(),
                },
            )
        }
        _ => return Err(ImageRouteError::PolicyConflict),
    };
    if let Some(overlay) = dp
        .fleet_store
        .scope_overlay()
        .and_then(|ext| ext.resolve(api_key, &dp.engine.config_snapshot().raw))
    {
        overlay.narrow(&mut api_key_scope);
        if api_key.has_resource_scope() {
            (origin_pool_id, api_key_scope) = api_key.resource_scheduler_scope(
                std::mem::take(&mut api_key_scope.resource_routes),
                api_key_scope,
            );
        }
    }
    let no_queue = force_no_queue
        || header_trimmed(headers, "x-no-queue")
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        || header_trimmed(headers, "x-vm2api-queue")
            .or_else(|| header_trimmed(headers, "x-allow-queue"))
            .is_some_and(|v| v == "0" || v.eq_ignore_ascii_case("false"));
    let (session_id, is_ephemeral_probe) =
        resolve_action_session_identity(headers, session_id_override, &request_id);

    Ok(AcquireRequest {
        request_id,
        attempt_no,
        controller_epoch: dp.failover.config().controller_epoch.clone(),
        min_config_version,
        origin_pool_id,
        jev_downgrade_pool_id,
        api_key_scope,
        model: CompactString::from(model),
        model_family,
        protocol: CompactString::from(protocol),
        machine_id: if model_family == ModelFamily::Openai && attempt_no == 1 {
            CodexInboundIdentity::resolve(headers, codex_body.unwrap_or(&Value::Null), None)
                .machine_id
        } else {
            None
        },
        session_id,
        raw_session_id: None,
        legacy_session_id: None,
        session_id_source: None,
        parent_session_id: None,
        is_ephemeral_probe,
        no_queue,
        is_admin_diagnostic: false,
        pin_node_key: None,
        exclude_nodes,
        transient_tried_nodes,
        keep_pin_on_model_gate: false,
        model_gated_node_keys: Vec::new(),
        skip_session_gate: false,
        session_affinity_first: true,
        continuing_node_keys: Vec::new(),
        quota_group: None,
        is_large_cold: false,
        estimated_uncached_tokens: None,
        is_fable_model: false,
        model_group: None,
        bypass_model_group_quota: false,
        max_wait_ms: if protocol == "openai.images" {
            // The image deadline covers a long generation, not a long queue.
            max_wait_ms.map(|ms| ms.min(gateway_upstream::IMAGE_QUEUE_WAIT_MAX_MS))
        } else {
            max_wait_ms
        },
        requested_image_count: requested_image_count_for_action(protocol, codex_body),
        ..Default::default()
    })
}

fn standard_action_scope(
    dp: &GatewayDataPlane,
    api_key: &ApiKeyAuthRecord,
    headers: &HeaderMap,
    default_pool: &str,
    model_family: ModelFamily,
) -> (CompactString, ApiKeyScope) {
    let (owner_id_opt, owner_strict) = api_key.resolve_scheduler_owner_scope(false);
    let default_pool_cs = CompactString::from(default_pool);
    let (pool_binding_mode, default_pool_id, allowed_pool_ids) =
        api_key.resolve_scheduler_pool_scope(&default_pool_cs);
    let requested_hdr = header_trimmed(headers, "x-vm2api-pool");
    if api_key.has_resource_scope() {
        let routes = api_key.resource_routes(
            &dp.engine.config_snapshot().raw,
            requested_hdr.as_deref(),
            Some(model_family),
            true,
        );
        return api_key.resource_scheduler_scope(
            routes,
            ApiKeyScope {
                allowed_models: api_key.allowed_models.clone(),
                ..Default::default()
            },
        );
    }
    let origin_pool_id = api_key
        .resolve_requested_pool_id(requested_hdr.as_deref())
        .unwrap_or(default_pool_cs);
    let is_managed_pool =
        matches!(pool_binding_mode, PoolBindingMode::StrictPool) || !allowed_pool_ids.is_empty();
    let allowed_node_keys: Vec<NodeKey> = if !is_managed_pool {
        if model_family == ModelFamily::Gemini {
            match api_key.constrained_gemini_env_pins() {
                Some(envs) if envs.is_empty() => {
                    vec![CompactString::const_new("__no_eligible_node__")]
                }
                Some(envs) => envs
                    .iter()
                    .map(|id| {
                        if id.contains(':') {
                            id.clone()
                        } else {
                            CompactString::from(format!("gemini_env:{id}"))
                        }
                    })
                    .collect(),
                None => Vec::new(),
            }
        } else {
            match api_key.constrained_vm_pins() {
                Some(vms) if vms.is_empty() => {
                    vec![CompactString::const_new("__no_eligible_node__")]
                }
                Some(vms) => {
                    let mut keys: Vec<NodeKey> = Vec::with_capacity(vms.len());
                    for id in &vms {
                        let resolved = if id.contains(':') {
                            id.clone()
                        } else if let Some(rec) = dp.fleet_store.get_vm(id.as_str()) {
                            if !rec.node_key.is_empty() {
                                rec.node_key.clone()
                            } else {
                                CompactString::from(format!("codex_vm:{id}"))
                            }
                        } else {
                            CompactString::from(format!("codex_vm:{id}"))
                        };
                        if !keys.contains(&resolved) {
                            keys.push(resolved);
                        }
                    }
                    if keys.is_empty() {
                        keys.push(CompactString::const_new("__no_eligible_node__"));
                    }
                    keys
                }
                None => Vec::new(),
            }
        }
    } else {
        Vec::new()
    };
    (
        origin_pool_id,
        ApiKeyScope {
            resource_routes: Vec::new(),
            image_model_ids: None,
            api_key_id: api_key.id.clone(),
            pool_binding_mode,
            default_pool_id,
            allowed_pool_ids,
            allowed_models: api_key.allowed_models.clone(),
            owner_id: owner_id_opt,
            strict_tenant_only: owner_strict,
            allowed_node_keys,
        },
    )
}

pub(crate) fn schedule_error_to_response(err: ScheduleError) -> Response {
    let (summary, details_json) = summarize_schedule_error(&err);
    if err.explain().is_some_and(|e| e.daily_image_limit_exhausted) {
        tracing::warn!(error_code = "daily_image_limit", excluded_summary = %summary, "scheduler rejected request");
        let mut resp = localized_error_response(
            WireProtocol::OpenAiResponses,
            429,
            "daily_image_limit",
            "今日剩余生图额度不足，请减少张数或等每日重置后再试。Daily image generation limit reached; request fewer images or try again after the daily reset.",
        );
        if let Some(sec) = err.retry_after_sec() {
            resp.headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(sec));
        }
        return resp;
    }
    if let Some(sec) = gateway_upstream::schedule_busy_retry_after(&err) {
        tracing::warn!(error_code = err.code().as_str(), excluded_summary = %summary, "scheduler rejected request");
        return pool_busy_response(WireProtocol::OpenAiResponses, sec);
    }
    let is_model_unsupported = matches!(
        &err,
        ScheduleError::PoolExhausted { explain, .. }
            if !explain.excluded.is_empty()
                && explain.order.is_empty()
                && explain
                    .excluded
                    .iter()
                    .all(|e| e.reason == scheduler_proto::ExcludeReason::ModelUnsupported)
    );
    let (status, code_str) = if is_model_unsupported {
        (404, "model_not_found".to_owned())
    } else {
        (err.http_status_code(), summary)
    };
    let body = json!({
        "error": {
            "type": if status == 403 { "permission_error" } else if status == 429 { "rate_limit_error" } else if status >= 500 { "api_error" } else { "invalid_request_error" },
            "code": code_str,
            "message": err.to_string(),
            "details": details_json,
        }
    });
    let mut resp = (
        StatusCode::from_u16(status).unwrap_or(StatusCode::SERVICE_UNAVAILABLE),
        Json(body),
    )
        .into_response();
    if let Some(sec) = err.retry_after_sec() {
        if let Ok(hv) = HeaderValue::from_str(&sec.to_string()) {
            resp.headers_mut().insert(header::RETRY_AFTER, hv);
        }
    }
    resp
}

pub(super) fn codex_vm_is_free_plan(vm: &VmRuntimeRecord) -> bool {
    vm.plan_tier
        .as_deref()
        .is_some_and(|t| t.eq_ignore_ascii_case("free"))
}

/// Whether a Codex slot is on the free plan. `None` while no source names its plan yet.
pub(crate) fn codex_free_plan(
    config: &IndexedSnapshot,
    node: &BackendNodeConfig,
    vm: &VmRuntimeRecord,
) -> Option<bool> {
    if image_free_plan(node.plan_tier.as_deref()) || codex_vm_is_free_plan(vm) {
        return Some(true);
    }
    [node.plan_tier.as_deref(), vm.plan_tier.as_deref()]
        .into_iter()
        .flatten()
        .any(|t| !t.trim().is_empty() && !t.eq_ignore_ascii_case("unknown"))
        .then(|| {
            config.get_node_rt(&node.node_key).is_some_and(|runtime| {
                let live = runtime.inner.lock();
                live.plan_tier_live_authoritative
                    && image_free_plan(live.plan_tier_override.as_deref())
            })
        })
}

pub(crate) async fn resolve_codex_env_generation(
    dp: &GatewayDataPlane,
    vm: &VmRuntimeRecord,
) -> u64 {
    if let Ok(Some(extra)) = dp
        .auth_store
        .load_account_extra_json(vm.account_id.as_deref(), Some(vm.vm_id.as_str()))
        .await
    {
        if let Some(env_gen) = extra
            .get("codex")
            .and_then(|c| c.get("env_generation"))
            .and_then(Value::as_u64)
            .or_else(|| extra.get("env_generation").and_then(Value::as_u64))
        {
            return env_gen.max(1);
        }
    }
    1
}

/// Shared `kin-codex-kernel` registers accounts by slot `vm_id`
/// (`codex_supervisor::build_shared_account_spec`), matching `dispatch_responses`.
/// Fall back to `account_id` only when `vm_id` is blank.
pub(crate) fn codex_account_ref(vm: &VmRuntimeRecord) -> &str {
    let vm_id = vm.vm_id.trim();
    if !vm_id.is_empty() {
        vm_id
    } else {
        vm.account_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("")
    }
}

/// Billing/logging account identity for a Codex slot (`usage_logs.account_id` /
/// `final_account_id`): prefer the upstream ChatGPT account ID (`vm.account_id`) and fall back
/// to `vm_id` only when absent — matching `unified.rs:912` and distinct from
/// [`codex_account_ref`], which addresses the shared kernel's slot-keyed registry.
pub(crate) fn codex_billing_account_id(vm: &VmRuntimeRecord) -> String {
    vm.account_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| vm.vm_id.trim())
        .to_owned()
}

pub(super) fn action_failure_report(
    status: u16,
    code: Option<&str>,
    msg: Option<&str>,
    retry_after: Option<u64>,
    exit_id: Option<String>,
    quota_headers: Option<scheduler_proto::QuotaHeaders>,
) -> FailureReport {
    let error_class = match status {
        429 => ErrorClass::RateLimit429,
        529 => ErrorClass::Overloaded529,
        504 => ErrorClass::Timeout,
        401 | 403 => ErrorClass::AuthError,
        402 => ErrorClass::QuotaExhausted,
        400..=499 => ErrorClass::Client4xx,
        0 => ErrorClass::Transport,
        _ => ErrorClass::Server5xx,
    };
    FailureReport {
        http_status: status,
        error_class,
        error_signature: code.map(str::to_owned),
        error_message: msg.map(str::to_owned),
        retry_after_sec: retry_after,
        quota_headers,
        cooldown_scope: None,
        exit_id,
        ..Default::default()
    }
}

pub(super) fn is_failoverable_action_status(status: StatusCode) -> bool {
    let code = status.as_u16();
    matches!(code, 401 | 402 | 403 | 429 | 500..=599)
}

/// Failover gate for Gemini `/v1/images/generations` and `/v1/images/edits`.
/// Mirrors `scheduler.mjs` (`scheduler.images`): honors explicit `failoverable: true`
/// on HTTP 404 (e.g. `craggemini` `model_not_found` / `gemini_model_unavailable` when
/// one account lacks entitlement for a dedicated image model) while still failing closed
/// on non-failoverable 404s, 400s, or explicit `failoverable: false`.
pub(super) fn is_failoverable_gemini_image_response(
    status: StatusCode,
    headers: &HeaderMap,
    raw_text: &str,
) -> bool {
    if status.is_success() {
        return false;
    }
    let explicit =
        gateway_upstream::quota_headers::should_failover_header_or_body(headers, Some(raw_text));
    if explicit == Some(false) {
        return false;
    }
    if is_failoverable_action_status(status) {
        return true;
    }
    status == StatusCode::NOT_FOUND && explicit == Some(true)
}

pub(super) fn parse_retry_after_header(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&n| n > 0)
}

pub(super) fn classify_action_failed_node(
    node_key: NodeKey,
    status_u16: u16,
    queue_recovered: bool,
    counts: &std::collections::HashMap<NodeKey, usize>,
    hard: &mut Vec<NodeKey>,
    transient: &mut Vec<NodeKey>,
) {
    let is_hard = matches!(status_u16, 401 | 403 | 404);
    let repeat_exhausted = queue_recovered || counts.get(&node_key).copied().unwrap_or(0) >= 2;
    if is_hard || repeat_exhausted {
        if !hard.contains(&node_key) {
            hard.push(node_key);
        }
    } else if !transient.contains(&node_key) {
        transient.push(node_key);
    }
}

pub(super) fn codex_workspace_privacy_enabled(dp: &GatewayDataPlane) -> bool {
    let routing = dp
        .fleet_store
        .routing_for_vendor(dp.fleet_store.routing(), "openai");
    gateway_proto::is_codex_workspace_privacy_enabled(&routing.raw)
}

pub(super) fn build_sanitized_codex_op_headers(
    headers: &HeaderMap,
    sanitize_identity: bool,
    strip_workspace_metadata: bool,
    vm_id: &str,
    key_scope: Option<CodexKeyScope<'_>>,
) -> BTreeMap<String, String> {
    let mut op_headers = BTreeMap::new();
    if let Some(v) = header_trimmed(headers, "x-codex-turn-metadata")
        && let Ok(mut turn) = serde_json::from_str::<Value>(&v)
        && turn.is_object()
    {
        // Search and image ops have no installation header. The kernel replaces a UUID
        // in turn metadata with the current account's device_id, including on failover.
        let installation = turn["installation_id"]
            .as_str()
            .map(str::trim)
            .filter(|id| gateway_platform::codex_oauth::looks_like_uuid(id))
            .map(str::to_owned);
        gateway_platform::codex_oauth::strip_codex_account_op_identity(&mut turn);
        if let Some(id) = installation {
            turn["installation_id"] = Value::String(id);
        }
        if let Some(obj) = turn.as_object_mut() {
            if sanitize_identity {
                for k in ["turn_id", "thread_id", "session_id", "window_id"] {
                    obj.remove(k);
                }
            }
            if strip_workspace_metadata {
                gateway_platform::codex_oauth::strip_codex_workspace_keys(obj);
            }
        }
        if let Some(scope) = key_scope {
            scope.metadata(&mut turn);
        }
        op_headers.insert("x-codex-turn-metadata".to_owned(), turn.to_string());
    }
    if let Some(v) = header_trimmed(headers, "x-codex-image-turn-id") {
        let turn_val = if sanitize_identity {
            gateway_proto::uuid_from_seed(&format!("codex-image-turn:{v}:{vm_id}")).to_string()
        } else {
            v
        };
        op_headers.insert("x-codex-image-turn-id".to_owned(), turn_val);
    }
    op_headers
}

pub(super) fn desensitize_action_terminal_outcome(
    status: StatusCode,
    headers: &mut HeaderMap,
    payload: &mut Value,
    panel_diagnostics: bool,
) -> StatusCode {
    if panel_diagnostics {
        return status;
    }
    if status == StatusCode::UNAUTHORIZED {
        tracing::warn!(
            upstream_status = 401,
            "desensitizing exhausted upstream 401 to 503 pool_unavailable on action route"
        );
        *payload = json!({
            "error": {
                "type": "api_error",
                "code": "pool_unavailable",
                "message": "Upstream account pool is temporarily unavailable; please retry shortly.",
            }
        });
        return StatusCode::SERVICE_UNAVAILABLE;
    }
    if !matches!(status.as_u16(), 429 | 529) {
        return status;
    }
    let ra = parse_retry_after_header(headers).unwrap_or(5).max(1);
    if let Ok(hv) = HeaderValue::from_str(&ra.to_string()) {
        headers.insert(header::RETRY_AFTER, hv);
    }
    *payload = json!({
        "error": {
            "type": "rate_limit_error",
            "code": "pool_overloaded",
            "message": gateway_upstream::CLIENT_POOL_BUSY_MESSAGE,
        }
    });
    StatusCode::TOO_MANY_REQUESTS
}

pub(super) fn prepare_redacted_action_body(
    routing: &Value,
    outbound: &mut Value,
) -> Result<(bool, AttemptIdMap), Response> {
    let (enabled, redactor) = build_redactor_from_routing(routing);
    let mut id_map = AttemptIdMap::new();
    if enabled {
        if let Err(e) = redactor.redact_json_value(outbound, &mut id_map) {
            return Err(localized_error_response(
                WireProtocol::OpenAiResponses,
                503,
                "redaction_failed_closed",
                e.to_string(),
            ));
        }
    }
    Ok((enabled, id_map))
}

/// How a Codex media call is charged.
#[derive(Clone, Copy, Debug)]
pub(crate) enum MediaBilling {
    /// Only the usage row: no money, and nothing off the key's request quota.
    LogOnly,
    /// `price` USD once the call succeeds. It also uses one request, even at price 0.
    PerCall { key: &'static str, price: f64 },
}

fn media_cost(
    billing: MediaBilling,
    operation: &str,
    status: u16,
    rate_multiplier: f64,
) -> UnifiedCostBreakdown {
    let (total, version) = match billing {
        MediaBilling::PerCall { key, price } if status < 300 => {
            (price, Some(format!("codex.media_prices.{key}={price}")))
        }
        _ => (0.0, None),
    };
    let multiplier = if rate_multiplier.is_finite() && rate_multiplier > 0.0 {
        rate_multiplier
    } else {
        1.0
    };
    UnifiedCostBreakdown {
        known: true,
        pricing_model: Some(operation.to_owned()),
        price_source: Some(vm2_core::routing::MEDIA_PRICE_SOURCE.to_owned()),
        price_version: version,
        total_cost: round8(total),
        actual_cost: round8(total * multiplier),
        ..Default::default()
    }
}

pub(crate) struct ActionBillingLogSpec<'a> {
    pub(crate) request_id: &'a CompactString,
    pub(crate) method: &'static str,
    pub(crate) path: &'a str,
    pub(crate) protocol: &'static str,
    pub(crate) via: &'static str,
    pub(crate) req_model: &'a str,
    pub(crate) up_model: &'a str,
    pub(crate) vm_id: Option<&'a str>,
    pub(crate) account_id: Option<&'a str>,
    pub(crate) status: u16,
    pub(crate) attempt_count: i32,
    pub(crate) duration_ms: i64,
    pub(crate) usage_json: Option<&'a Value>,
    pub(crate) is_images: bool,
    /// Images a Codex account produced; the daily limit is restored from it after a restart.
    pub(crate) codex_images: Option<u32>,
    /// Set by the Codex media routes only; every other action leaves it empty.
    pub(crate) media: Option<MediaBilling>,
    pub(crate) inbound_val: Option<&'a Value>,
    pub(crate) outbound_val: Option<&'a Value>,
    pub(crate) response_val: Option<&'a Value>,
    pub(crate) response_headers: Option<&'a HeaderMap>,
    pub(crate) error_code: Option<String>,
    pub(crate) error_message: Option<String>,
}

pub(super) async fn acquire_action_conc_and_recheck_quota(
    dp: &GatewayDataPlane,
    headers: &HeaderMap,
    uri: &axum::http::Uri,
    api_key: ApiKeyAuthRecord,
    proto: WireProtocol,
) -> Result<(ConcurrencyPermit, ApiKeyAuthRecord), Response> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(3_000);
    let mut waited = false;
    let permit = loop {
        match dp
            .auth_store
            .acquire_key_and_user_concurrency(
                api_key.id.as_str(),
                api_key.max_concurrency.unwrap_or(0),
                api_key.owner_id.as_deref(),
                api_key.effective_owner_max_concurrency(),
            )
            .await
        {
            Ok(p) => break p,
            Err(StoreError::ConcurrencyLimitExceeded { max, .. }) => {
                waited = true;
                if tokio::time::Instant::now() < deadline {
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                    continue;
                }
                let mut resp = localized_error_response(
                    proto,
                    429,
                    "concurrency_limit_exceeded",
                    format!("API key max concurrency ({max}) exceeded"),
                );
                resp.headers_mut()
                    .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
                return Err(resp);
            }
            Err(StoreError::UserConcurrencyLimitExceeded { max, .. }) => {
                waited = true;
                if tokio::time::Instant::now() < deadline {
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                    continue;
                }
                let mut resp = localized_error_response(
                    proto,
                    429,
                    "user_concurrency_limit",
                    format!("User max concurrency ({max}) exceeded"),
                );
                resp.headers_mut()
                    .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
                return Err(resp);
            }
            Err(_) => {
                return Err(localized_error_response(
                    proto,
                    503,
                    "concurrency_limiter_unavailable",
                    "Concurrency limiter unavailable",
                ));
            }
        }
    };

    if api_key.is_master_session() {
        return Ok((permit, api_key));
    }
    let has_conc_limit =
        api_key.max_concurrency.unwrap_or(0) > 0 || api_key.effective_owner_max_concurrency() > 0;
    if !waited && !has_conc_limit {
        return Ok((permit, api_key));
    }

    // After waiting on concurrency, re-check key auth/quota so usage staged by an earlier
    // request before dropping its permit blocks a queued waiter before dispatching upstream.
    let raw_key = extract_api_key_token_with_uri(headers, Some(uri)).unwrap_or_default();
    let fresh = match dp.auth_store.authenticate_api_key(&raw_key).await {
        Ok(Some(rec)) => rec,
        Ok(None) => {
            drop(permit);
            return Err(localized_error_response(
                proto,
                401,
                "invalid_api_key",
                "Invalid API key",
            ));
        }
        Err(_) => {
            drop(permit);
            return Err(localized_error_response(
                proto,
                503,
                "auth_unavailable",
                "Authentication service unavailable",
            ));
        }
    };
    if fresh.id != api_key.id || fresh.key_mode != api_key.key_mode {
        return Err(crate::proxy::image_forbidden());
    }
    let now_ms = current_time_ms();
    match check_api_key_quota(&fresh, now_ms) {
        QuotaCheckVerdict::Allowed => Ok((permit, fresh)),
        QuotaCheckVerdict::StatusDisabled { status } => {
            drop(permit);
            Err(localized_error_response(
                proto,
                403,
                "api_key_disabled",
                format!("API key status is {status}"),
            ))
        }
        QuotaCheckVerdict::Expired { expires_at } => {
            drop(permit);
            Err(localized_error_response(
                proto,
                403,
                "api_key_expired",
                format!("API key expired at {expires_at}"),
            ))
        }
        QuotaCheckVerdict::RequestsQuotaExhausted { limit, used } => {
            drop(permit);
            Err(localized_error_response(
                proto,
                429,
                "api_key_quota_exhausted",
                format!("API key request quota exhausted ({used}/{limit})"),
            ))
        }
        QuotaCheckVerdict::UsdQuotaExhausted { .. } => {
            drop(permit);
            Err(localized_error_response(
                proto,
                429,
                "quota_exhausted",
                "API key quota exhausted",
            ))
        }
        QuotaCheckVerdict::WindowExceeded {
            window,
            reset_at_ms,
            ..
        } => {
            drop(permit);
            let retry_after = reset_at_ms.saturating_sub(now_ms).div_ceil(1_000).max(1);
            let mut resp = localized_error_response(
                proto,
                429,
                "rate_limit_exceeded",
                format!("API key {window} spend limit exceeded"),
            );
            if let Ok(val) = HeaderValue::from_str(&retry_after.to_string()) {
                resp.headers_mut().insert(header::RETRY_AFTER, val);
            }
            Err(resp)
        }
    }
}

/// `usage_logs.image_usage`: the upstream usage object, plus `generated_images` when the count is
/// not one (the count a row without the field stands for).
pub(super) fn logged_image_usage(usage: Option<&Value>, images: Option<u32>) -> Option<String> {
    let Some(n) = images.filter(|&n| n != 1) else {
        return usage.map(|v| serde_json::to_string(v).unwrap_or_default());
    };
    let mut fields = usage
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    fields.insert("generated_images".to_owned(), json!(n));
    Some(Value::Object(fields).to_string())
}

pub(crate) async fn record_action_billing_and_log(
    dp: &GatewayDataPlane,
    api_key: &ApiKeyAuthRecord,
    headers: &HeaderMap,
    mut conc: Option<ConcurrencyPermit>,
    inflight: InflightGuard,
    req_deadline: tokio::time::Instant,
    spec: ActionBillingLogSpec<'_>,
) {
    let ActionBillingLogSpec {
        request_id,
        method,
        path,
        protocol,
        via,
        req_model,
        up_model,
        vm_id,
        account_id,
        status,
        attempt_count,
        duration_ms,
        usage_json,
        is_images,
        codex_images,
        media,
        inbound_val,
        outbound_val,
        response_val,
        response_headers,
        error_code,
        error_message,
    } = spec;
    let now_ms = current_time_ms();
    let cost = if let Some(billing) = media {
        Some(media_cost(
            billing,
            up_model,
            status,
            api_key.rate_multiplier,
        ))
    } else if is_images
        && status < 300
        && let Some(usage) = usage_json
    {
        let at = now_ms as i64;
        Some(
            dp.price_catalog
                .standard_image_cost(api_key, up_model, usage, at)
                .unwrap_or_else(|| {
                    // Non-registry aliases and custom prices still use the catalog resolver.
                    dp.price_catalog.calculate_cost(
                        up_model,
                        &UnifiedPricingInput {
                            image: Some(ImageUsageInput::from_usage_json(
                                usage,
                                Some(up_model.to_owned()),
                                true,
                            )),
                            ..Default::default()
                        },
                        api_key.rate_multiplier,
                        at,
                    )
                }),
        )
    } else {
        None
    };

    let actual_cost = cost.as_ref().map(|c| c.actual_cost).unwrap_or(0.0);
    if status < 300
        && !matches!(media, Some(MediaBilling::LogOnly))
        && (actual_cost > 0.0
            || api_key.effective_quota_requests() > 0
            || dp.auth_store.has_request_reservation())
    {
        let force_sync = should_force_sync_flush_for_request(api_key, actual_cost, 1, now_ms);
        let delta = BillingDelta {
            api_key_id: api_key.id.clone(),
            requests: 1,
            tokens_in: 0,
            tokens_out: 0,
            cache_read: 0,
            cache_write: 0,
            cost_usd: actual_cost,
            now_ms,
            force_sync_flush: force_sync,
        };
        let staged = dp.auth_store.stage_billing_overlay(&delta);
        drop(conc.take());
        let auth_store = Arc::clone(&dp.auth_store);
        let mut billing_task = tokio::spawn(async move {
            let _inflight = inflight;
            let _ = auth_store
                .record_billing_delta_with_stage(delta, staged)
                .await;
        });
        const MAX_PRE_RESPONSE_BILLING_WAIT_MS: u64 = 500;
        let billing_wait_until = std::cmp::min(
            req_deadline,
            tokio::time::Instant::now() + Duration::from_millis(MAX_PRE_RESPONSE_BILLING_WAIT_MS),
        );
        if tokio::time::Instant::now() < billing_wait_until {
            let _ = tokio::time::timeout_at(billing_wait_until, &mut billing_task).await;
        }
    } else {
        drop(conc.take());
        drop(inflight);
    }

    let is_billed = status < 300 && !matches!(media, Some(MediaBilling::LogOnly));
    let is_image_billed = is_billed
        && (is_images
            || cost
                .as_ref()
                .is_some_and(|c| c.image_cost.unwrap_or(0.0) > 0.0));
    let is_gemini_via = via.eq_ignore_ascii_case("craggemini")
        || via.eq_ignore_ascii_case("gemini-images")
        || via.eq_ignore_ascii_case("gemini_api_key");
    let logged_vm_id = vm_id.and_then(|v| {
        let normalized = if is_gemini_via {
            gateway_store::canonical_gemini_vm_id(v)
        } else {
            v.trim().to_owned()
        };
        (!normalized.is_empty()).then_some(normalized)
    });
    let is_codex_via = via.to_ascii_lowercase().starts_with("codex");
    let logged_usage_account_id = if is_gemini_via {
        let normalized = gateway_store::canonical_gemini_usage_account_id(
            vm_id.unwrap_or(""),
            account_id.unwrap_or(""),
        );
        (!normalized.is_empty()).then_some(normalized)
    } else if is_codex_via {
        let normalized = gateway_store::canonical_openai_usage_account_id(
            vm_id.unwrap_or(""),
            account_id.unwrap_or(""),
        );
        (!normalized.is_empty()).then_some(normalized)
    } else {
        account_id.map(str::to_owned)
    };

    let log_cfg = resolve_request_log(&dp.fleet_store.routing(), headers);
    if log_cfg.is_off() {
        if let Some(obs) = dp.observability.as_ref() {
            let minimal_row = UsageLogRow {
                created_at: format_utc_rfc3339_ms(now_ms),
                status: Some(status as i32),
                upstream_status: Some(status as i32),
                duration_ms: Some(duration_ms),
                vm_id: logged_vm_id,
                vm_owner_user_id: dp.engine.resolve_vm_owner_user_id(vm_id),
                account_id: account_id.map(str::to_owned),
                final_account_id: account_id.map(str::to_owned),
                usage_account_id: logged_usage_account_id,
                via: Some(via.to_owned()),
                error_code: error_code.clone(),
                image_cost: cost.as_ref().and_then(|c| c.image_cost),
                total_cost: cost.as_ref().map(|c| c.total_cost),
                actual_cost: cost.as_ref().map(|c| c.actual_cost),
                ..UsageLogRow::default()
            };
            if let Some(delta) = CredentialLifecycleDelta::from_usage_log_with_billing(
                &minimal_row,
                Some(is_billed),
                is_image_billed,
            ) {
                obs.record_lifecycle_delta(delta);
            }
        }
        return;
    }

    let upstream_type = if status < 300 {
        None
    } else {
        error_message
            .as_deref()
            .and_then(extract_upstream_error_type)
    };
    let row = UsageLogRow {
        id: format!("{request_id}_{}", P2_SEQ.fetch_add(1, Ordering::Relaxed)),
        request_id: request_id.to_string(),
        created_at: format_utc_rfc3339_ms(now_ms),
        log_mode: Some(log_cfg.as_str().to_owned()),
        method: Some(method.to_owned()),
        path: Some(path.to_owned()),
        protocol: Some(protocol.to_owned()),
        model: (!req_model.is_empty()).then(|| req_model.to_owned()),
        requested_model: (!req_model.is_empty()).then(|| req_model.to_owned()),
        upstream_model: (!up_model.is_empty()).then(|| up_model.to_owned()),
        model_mismatch: compute_model_mismatch(req_model, up_model),
        stream: Some(0),
        status: Some(status as i32),
        upstream_status: Some(status as i32),
        duration_ms: Some(duration_ms),
        api_key_kind: Some(api_key_kind_label(api_key).to_owned()),
        api_key_id: Some(api_key.id.to_string()),
        user_id: api_key.owner_id.as_ref().map(|s| s.to_string()),
        vm_owner_user_id: dp
            .engine
            .resolve_vm_owner_user_id(logged_vm_id.as_deref().or(vm_id)),
        group_id: group_id_for_log(api_key),
        vm_id: logged_vm_id,
        account_id: account_id.map(str::to_owned),
        final_account_id: account_id.map(str::to_owned),
        usage_account_id: logged_usage_account_id,
        via: Some(via.to_owned()),
        upstream_type,
        final_state: Some(
            if status < 300 {
                "verified"
            } else if media.is_some() && status == 499 {
                "cancelled"
            } else {
                "upstream_error"
            }
            .to_owned(),
        ),
        attempt_count: Some(attempt_count),
        image_cost: cost.as_ref().filter(|c| c.known).and_then(|c| c.image_cost),
        image_usage: if is_images
            && status < 300
            && media.is_none()
            && (!cost.as_ref().is_some_and(|c| c.known)
                || usage_json.is_some_and(ImageUsageInput::cache_count_omitted))
        {
            let mut fields = usage_json
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            fields.insert("image_usage_incomplete".to_owned(), Value::Bool(true));
            logged_image_usage(Some(&Value::Object(fields)), codex_images)
        } else {
            logged_image_usage(usage_json, codex_images)
        },
        total_cost: cost.as_ref().filter(|c| c.known).map(|c| c.total_cost),
        actual_cost: cost.as_ref().filter(|c| c.known).map(|c| c.actual_cost),
        pricing_model: cost.as_ref().map(|c| c.db_pricing_model().to_owned()),
        price_source: cost
            .as_ref()
            .filter(|c| c.known)
            .and_then(|c| c.price_source.clone()),
        price_version: cost
            .as_ref()
            .filter(|c| c.known)
            .and_then(|c| c.price_version.clone()),
        rate_multiplier: Some(api_key.rate_multiplier),
        inbound_device_id: if via.starts_with("codex-") {
            CodexInboundIdentity::resolve(headers, inbound_val.unwrap_or(&Value::Null), None)
                .device_id
        } else {
            extract_device_id(headers, None)
        }
        .map(|s| s.to_string()),
        ip_address: extract_client_ip(headers).map(|s| s.to_string()),
        user_agent: header_trimmed(headers, "user-agent"),
        error_code,
        error_message,
        ..UsageLogRow::default()
    };
    if log_cfg.is_debug() {
        let outbound =
            (log_cfg.capture_outbound && outbound_val.is_some()).then(|| DebugOutboundCapture {
                body: outbound_val.cloned(),
                body_source: Some("gateway"),
                headers: None,
                cli_final_headers: None,
            });
        let response = response_val.map(|val| {
            let empty_hdrs = HeaderMap::new();
            let resp_hdrs = response_headers.unwrap_or(&empty_hdrs);
            let body_bytes = serde_json::to_vec(val).unwrap_or_default();
            DebugResponseCapture::from_bytes(
                status,
                resp_hdrs,
                &body_bytes,
                log_cfg.max_debug_body_chars,
            )
        });
        dp.log_sink.enqueue_debug(build_request_debug_row(
            &row,
            DebugRecordInput {
                log_cfg,
                inbound_headers: headers,
                inbound_body: inbound_val,
                outbound,
                response,
                hop_meta: None,
            },
        ));
    }
    if let Some(obs) = dp.observability.as_ref() {
        emit_sideband_observability_with_billing(
            obs,
            &row,
            now_ms,
            inbound_val,
            Some(is_billed),
            is_image_billed,
        );
    }
    dp.log_sink.enqueue_usage(row);
}

pub(crate) fn action_timeouts_for_codex(dp: &GatewayDataPlane) -> (Duration, Duration, usize) {
    let routing = dp
        .fleet_store
        .routing_for_vendor(dp.fleet_store.routing(), "openai");
    let cfg = dp.failover.config().resolve_with_routing(&routing.raw);
    let max_attempts = cfg
        .max_account_switches
        .saturating_add(1)
        .min(cfg.max_total_attempts.max(1))
        .min(cfg.effective_account_cap())
        .clamp(1, 16);
    (
        Duration::from_millis(cfg.first_byte_timeout_ms.max(1)),
        Duration::from_millis(cfg.stream_idle_timeout_ms.max(1)),
        max_attempts,
    )
}

#[cfg(test)]
mod action_desensitize_tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn image_attempts_share_one_queue_budget() {
        let mut queue = QueueBudget::new("openai.images");
        assert_eq!(queue.wait_ms(300_000), 55_000);
        for left in [15_000, 1_000] {
            let since = tokio::time::Instant::now();
            tokio::time::sleep(Duration::from_secs(40)).await;
            queue.charge(since);
            assert_eq!(queue.wait_ms(300_000), left);
        }
        assert!(queue.spent());
        assert_eq!(queue.wait_ms(200), 200);
        assert_eq!(QueueBudget::new("openai.search").wait_ms(120_000), 120_000);
    }

    #[test]
    fn desensitize_action_terminal_outcome_maps_401_to_503_pool_unavailable() {
        let mut headers = HeaderMap::new();
        let mut payload = json!({
            "error": { "type": "authentication_error", "message": "token_expired" }
        });
        let status = desensitize_action_terminal_outcome(
            StatusCode::UNAUTHORIZED,
            &mut headers,
            &mut payload,
            false,
        );
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            payload.pointer("/error/code").and_then(Value::as_str),
            Some("pool_unavailable")
        );

        let mut diag_payload = json!({
            "error": { "type": "authentication_error", "message": "token_expired" }
        });
        let diag_status = desensitize_action_terminal_outcome(
            StatusCode::UNAUTHORIZED,
            &mut headers,
            &mut diag_payload,
            true,
        );
        assert_eq!(diag_status, StatusCode::UNAUTHORIZED);
    }
}
