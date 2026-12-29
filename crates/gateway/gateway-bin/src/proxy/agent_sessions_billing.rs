use super::{GatewayDataPlane, current_time_ms};
use crate::handover::InflightGuard;
use axum::body::Body;
use bytes::Bytes;
use compact_str::CompactString;
use futures_util::stream;
use gateway_store::{ApiKeyAuthRecord, BillingDelta, CredentialLifecycleDelta, UsageLogRow};
use gateway_upstream::{
    AgentSessionStreamEvent, AgentSessionTerminalUsage, DebugOutboundCapture, DebugRecordInput,
    DebugResponseCapture, LeaseGuard, PricingChannelContext, ResolvedRequestLog,
    UnifiedPricingInput, api_key_kind_for_log, build_request_debug_row, compute_model_mismatch,
    emit_sideband_observability_with_billing, extract_upstream_error_type, format_utc_rfc3339_ms,
    group_id_for_log, should_force_sync_flush,
};
use scheduler_proto::{ErrorClass, FailureReport, ReleaseOutcome};
use serde_json::json;
use std::convert::Infallible;
use std::time::Instant;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct AgentSessionExtraBilling {
    pub(super) cache_creation_5m_tokens: u64,
    pub(super) cache_creation_1h_tokens: u64,
    pub(super) cache_ttl: Option<gateway_proto::CacheTtl>,
    pub(super) speed: Option<String>,
    pub(super) service_tier: Option<String>,
    pub(super) upstream_service_tier: Option<String>,
    pub(super) web_search_requests: u32,
}

fn parse_agent_cache_ttl(raw: &str) -> Option<gateway_proto::CacheTtl> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1h" => Some(gateway_proto::CacheTtl::OneHour),
        "5m" => Some(gateway_proto::CacheTtl::FiveMin),
        _ => None,
    }
}

fn json_u64_either(obj: &serde_json::Map<String, serde_json::Value>, k1: &str, k2: &str) -> u64 {
    obj.get(k1)
        .or_else(|| obj.get(k2))
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0)
}

impl AgentSessionExtraBilling {
    pub(super) fn from_inbound_json(body: &serde_json::Value) -> Self {
        let mut out = Self::default();
        out.merge_from_inbound_json(body);
        out
    }

    pub(super) fn from_response_json(val: &serde_json::Value) -> Self {
        let mut out = Self::default();
        out.merge_from_response_json(val);
        out
    }

    fn merge_from_inbound_json(&mut self, body: &serde_json::Value) {
        if let Some(ttl) = body
            .get("cache_ttl")
            .and_then(serde_json::Value::as_str)
            .and_then(parse_agent_cache_ttl)
        {
            self.cache_ttl = Some(ttl);
        }
        if let Some(sp) = body
            .get("speed")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.speed = Some(sp.to_owned());
        }
        if let Some(st) = body
            .get("service_tier")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.service_tier = Some(st.to_owned());
        }
    }

    fn merge_from_response_json(&mut self, val: &serde_json::Value) {
        let Some(obj) = val.as_object() else {
            return;
        };
        if let Some(st) = obj
            .get("service_tier")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.service_tier = Some(st.to_owned());
            self.upstream_service_tier = Some(st.to_owned());
        }
        if let Some(sp) = obj
            .get("speed")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.speed = Some(sp.to_owned());
        }
        if let Some(ttl) = obj
            .get("cache_ttl")
            .and_then(serde_json::Value::as_str)
            .and_then(parse_agent_cache_ttl)
        {
            self.cache_ttl = Some(ttl);
        }

        let raw_usage = obj
            .get("usage")
            .or_else(|| obj.get("message").and_then(|m| m.get("usage")))
            .and_then(serde_json::Value::as_object);
        let mut saw_top_cache_split = false;
        if let Some(u) = raw_usage {
            if let Some(cc) = u
                .get("cache_creation")
                .or_else(|| u.get("cacheCreation"))
                .and_then(serde_json::Value::as_object)
            {
                let c5 = json_u64_either(cc, "ephemeral_5m_input_tokens", "ephemeral5mInputTokens");
                let c1 = json_u64_either(cc, "ephemeral_1h_input_tokens", "ephemeral1hInputTokens");
                if c5 > 0 {
                    self.cache_creation_5m_tokens = c5;
                    saw_top_cache_split = true;
                }
                if c1 > 0 {
                    self.cache_creation_1h_tokens = c1;
                    saw_top_cache_split = true;
                }
            }
            let direct_5m = json_u64_either(u, "cache_creation_5m_tokens", "cacheCreation5mTokens");
            let direct_1h = json_u64_either(u, "cache_creation_1h_tokens", "cacheCreation1hTokens");
            if direct_5m > 0 {
                self.cache_creation_5m_tokens = direct_5m;
                saw_top_cache_split = true;
            }
            if direct_1h > 0 {
                self.cache_creation_1h_tokens = direct_1h;
                saw_top_cache_split = true;
            }
            if let Some(ttl) = u
                .get("cache_ttl")
                .or_else(|| u.get("cacheTtl"))
                .and_then(serde_json::Value::as_str)
                .and_then(parse_agent_cache_ttl)
            {
                self.cache_ttl = Some(ttl);
            }
            if let Some(st) = u
                .get("service_tier")
                .or_else(|| u.get("serviceTier"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                self.service_tier = Some(st.to_owned());
                self.upstream_service_tier = Some(st.to_owned());
            }
            if let Some(sp) = u
                .get("speed")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                self.speed = Some(sp.to_owned());
            }
            let ws = u
                .get("server_tool_use")
                .or_else(|| u.get("serverToolUse"))
                .and_then(serde_json::Value::as_object)
                .map(|s| json_u64_either(s, "web_search_requests", "webSearchRequests"))
                .unwrap_or(0)
                .max(json_u64_either(
                    u,
                    "web_search_requests",
                    "webSearchRequests",
                ));
            if ws > 0 {
                self.web_search_requests =
                    self.web_search_requests.max(ws.min(u32::MAX as u64) as u32);
            }
        }

        if let Some(mu_map) = obj.get("modelUsage").and_then(serde_json::Value::as_object) {
            let mut sum_5m = 0u64;
            let mut sum_1h = 0u64;
            let mut sum_ws = 0u64;
            for row_val in mu_map.values() {
                let Some(row) = row_val.as_object() else {
                    continue;
                };
                if let Some(cc) = row
                    .get("cache_creation")
                    .or_else(|| row.get("cacheCreation"))
                    .and_then(serde_json::Value::as_object)
                {
                    sum_5m = sum_5m.saturating_add(json_u64_either(
                        cc,
                        "ephemeral_5m_input_tokens",
                        "ephemeral5mInputTokens",
                    ));
                    sum_1h = sum_1h.saturating_add(json_u64_either(
                        cc,
                        "ephemeral_1h_input_tokens",
                        "ephemeral1hInputTokens",
                    ));
                }
                sum_5m = sum_5m.saturating_add(json_u64_either(
                    row,
                    "cache_creation_5m_tokens",
                    "cacheCreation5mTokens",
                ));
                sum_1h = sum_1h.saturating_add(json_u64_either(
                    row,
                    "cache_creation_1h_tokens",
                    "cacheCreation1hTokens",
                ));
                let row_ws = row
                    .get("server_tool_use")
                    .or_else(|| row.get("serverToolUse"))
                    .and_then(serde_json::Value::as_object)
                    .map(|s| json_u64_either(s, "web_search_requests", "webSearchRequests"))
                    .unwrap_or(0)
                    .max(json_u64_either(
                        row,
                        "web_search_requests",
                        "webSearchRequests",
                    ));
                sum_ws = sum_ws.saturating_add(row_ws);
            }
            if !saw_top_cache_split {
                if sum_5m > 0 {
                    self.cache_creation_5m_tokens = sum_5m;
                }
                if sum_1h > 0 {
                    self.cache_creation_1h_tokens = sum_1h;
                }
            }
            if sum_ws > 0 {
                self.web_search_requests = self
                    .web_search_requests
                    .max(sum_ws.min(u32::MAX as u64) as u32);
            }
        }
    }

    fn merge_override(&mut self, other: &Self) {
        if other.cache_creation_5m_tokens > 0 {
            self.cache_creation_5m_tokens = other.cache_creation_5m_tokens;
        }
        if other.cache_creation_1h_tokens > 0 {
            self.cache_creation_1h_tokens = other.cache_creation_1h_tokens;
        }
        if other.cache_ttl.is_some() {
            self.cache_ttl = other.cache_ttl;
        }
        if other.speed.is_some() {
            self.speed = other.speed.clone();
        }
        if other.service_tier.is_some() {
            self.service_tier = other.service_tier.clone();
        }
        if other.upstream_service_tier.is_some() {
            self.upstream_service_tier = other.upstream_service_tier.clone();
        }
        self.web_search_requests = self.web_search_requests.max(other.web_search_requests);
    }
}

#[derive(Default)]
pub(super) struct AgentSessionExtraBillingObserver {
    line_buf: Vec<u8>,
    oversized: bool,
    pub(super) extra: AgentSessionExtraBilling,
}

impl AgentSessionExtraBillingObserver {
    pub(super) fn observe_bytes(&mut self, chunk: &[u8]) {
        for part in chunk.split_inclusive(|b| *b == b'\n') {
            self.oversized |= self.line_buf.len() + part.len() > 64 * 1024;
            if !self.oversized {
                self.line_buf.extend_from_slice(part);
            }
            if part.ends_with(b"\n") {
                self.flush_line();
            }
        }
    }

    pub(super) fn finish(&mut self) {
        if !self.line_buf.is_empty() {
            self.flush_line();
        }
    }

    fn flush_line(&mut self) {
        if !self.oversized {
            if let Ok(line) = std::str::from_utf8(&self.line_buf) {
                let trimmed = line.trim();
                let payload = trimmed
                    .strip_prefix("data:")
                    .map(str::trim)
                    .unwrap_or(trimmed);
                if payload.starts_with('{')
                    && (payload.contains("\"usage\"")
                        || payload.contains("\"modelUsage\"")
                        || payload.contains("cache_creation")
                        || payload.contains("cacheCreation")
                        || payload.contains("web_search_requests")
                        || payload.contains("webSearchRequests")
                        || payload.contains("service_tier")
                        || payload.contains("serviceTier")
                        || payload.contains("\"speed\"")
                        || payload.contains("cache_ttl")
                        || payload.contains("cacheTtl"))
                {
                    if let Ok(val) = serde_json::from_str::<serde_json::Value>(payload) {
                        self.extra.merge_from_response_json(&val);
                    }
                }
            }
        }
        self.line_buf.clear();
        self.oversized = false;
    }
}

pub(super) struct AgentSessionBillingCtx {
    pub(super) dp: GatewayDataPlane,
    pub(super) request_id: CompactString,
    pub(super) api_key: ApiKeyAuthRecord,
    pub(super) requested_model: String,
    pub(super) public_session_id: String,
    pub(super) kernel_session_id: String,
    pub(super) vm_id: String,
    pub(super) account_id: Option<String>,
    pub(super) stream: bool,
    pub(super) client_ip: Option<String>,
    pub(super) user_agent: Option<String>,
    pub(super) inbound_body: serde_json::Value,
    pub(super) inbound_headers: http::HeaderMap,
    pub(super) outbound_body: Option<serde_json::Value>,
    pub(super) log_cfg: ResolvedRequestLog,
    pub(super) started_at: Instant,
}

impl AgentSessionBillingCtx {
    pub(super) async fn record_outcome(
        &self,
        status: u16,
        usage: Option<&AgentSessionTerminalUsage>,
        extra: Option<&AgentSessionExtraBilling>,
        error_code: Option<&str>,
        error_message: Option<&str>,
        response_capture: Option<DebugResponseCapture>,
    ) {
        let now_ms = current_time_ms();
        let duration_ms = self.started_at.elapsed().as_millis() as i64;
        let resolved_model = usage
            .and_then(|u| u.model.as_deref())
            .filter(|m| !m.trim().is_empty())
            .unwrap_or(if self.requested_model.trim().is_empty() {
                "claude-sonnet-4-6"
            } else {
                self.requested_model.as_str()
            });

        let (in_tok, out_tok, cr_tok, cc_tok, official_cost, is_err, stop_reason) = match usage {
            Some(u) => (
                u.input_tokens,
                u.output_tokens,
                u.cache_read_tokens,
                u.cache_creation_tokens,
                u.official_cost_usd,
                u.is_error,
                u.subtype.clone(),
            ),
            None => (
                0,
                0,
                0,
                0,
                None,
                status >= 400 || error_code.is_some(),
                None,
            ),
        };

        let mut eff_extra = AgentSessionExtraBilling::from_inbound_json(&self.inbound_body);
        if let Some(ex) = extra {
            eff_extra.merge_override(ex);
        }
        let eff_speed = eff_extra.speed.clone().or_else(|| {
            eff_extra
                .service_tier
                .as_deref()
                .is_some_and(|st| {
                    let lower = st.trim().to_ascii_lowercase();
                    lower == "priority" || lower == "fast"
                })
                .then(|| "fast".to_owned())
        });

        let pricing_in = UnifiedPricingInput {
            input_tokens: in_tok,
            output_tokens: out_tok,
            cache_read_tokens: cr_tok,
            cache_creation_tokens: cc_tok,
            cache_creation_5m_tokens: eff_extra.cache_creation_5m_tokens,
            cache_creation_1h_tokens: eff_extra.cache_creation_1h_tokens,
            cache_ttl: eff_extra.cache_ttl,
            web_search_requests: eff_extra.web_search_requests,
            speed: eff_speed,
            service_tier: eff_extra.service_tier.clone(),
            channel: PricingChannelContext {
                via: Some("crag-agent-sessions".to_owned()),
                auth_method: None,
            },
            ..UnifiedPricingInput::default()
        };
        let mut cost = self.dp.price_catalog.calculate_cost(
            resolved_model,
            &pricing_in,
            self.api_key.rate_multiplier,
            now_ms as i64,
        );
        if !cost.known && !self.requested_model.is_empty() && self.requested_model != resolved_model
        {
            let fallback_cost = self.dp.price_catalog.calculate_cost(
                self.requested_model.as_str(),
                &pricing_in,
                self.api_key.rate_multiplier,
                now_ms as i64,
            );
            if fallback_cost.known {
                cost = fallback_cost;
            }
        }
        let has_official_cost = official_cost.is_some_and(|c| c.is_finite() && c > 0.0);
        if let Some(off) = official_cost.filter(|c| c.is_finite() && *c > 0.0) {
            let mult = if self.api_key.rate_multiplier.is_finite()
                && self.api_key.rate_multiplier >= 0.0
            {
                self.api_key.rate_multiplier
            } else {
                1.0
            };
            cost.total_cost = off;
            cost.actual_cost = (off * mult * 1_000_000.0).round() / 1_000_000.0;
        }

        let has_billable = in_tok > 0
            || out_tok > 0
            || cr_tok > 0
            || cc_tok > 0
            || eff_extra.web_search_requests > 0
            || cost.actual_cost > 0.0;
        // A confirmed zero-token result still consumes one capped request.
        // An HTTP 200 followed only by keepalives/EOF provides no such evidence.
        let completed = (200..300).contains(&status)
            && !is_err
            && error_code.is_none()
            && (!self.stream || usage.is_some());
        if has_billable
            || (completed
                && (self.api_key.needs_request_hold()
                    || self.dp.auth_store.has_request_reservation()))
        {
            let force_sync_flush = should_force_sync_flush(&self.api_key, cost.actual_cost, now_ms);
            let _ = self
                .dp
                .auth_store
                .record_billing_delta(BillingDelta {
                    api_key_id: self.api_key.id.clone(),
                    requests: 1,
                    tokens_in: in_tok,
                    tokens_out: out_tok,
                    cache_read: cr_tok,
                    cache_write: cc_tok,
                    cost_usd: cost.actual_cost,
                    now_ms,
                    force_sync_flush,
                })
                .await;
        }

        let is_billed = has_billable || completed;
        if self.log_cfg.is_off() {
            if let Some(obs) = self.dp.observability.as_ref() {
                let minimal_row = UsageLogRow {
                    created_at: format_utc_rfc3339_ms(now_ms),
                    status: Some(status as i32),
                    upstream_status: Some(status as i32),
                    duration_ms: Some(duration_ms),
                    vm_id: Some(self.vm_id.clone()),
                    account_id: self.account_id.clone(),
                    final_account_id: self.account_id.clone(),
                    vm_owner_user_id: self
                        .dp
                        .engine
                        .resolve_vm_owner_user_id(Some(self.vm_id.as_str())),
                    via: Some("crag-agent-sessions".to_owned()),
                    error_code: error_code.map(str::to_owned),
                    input_tokens: in_tok as i64,
                    output_tokens: out_tok as i64,
                    cache_read_tokens: cr_tok as i64,
                    cache_creation_tokens: Some(cc_tok as i64),
                    total_cost: cost.known.then_some(cost.total_cost),
                    actual_cost: cost.known.then_some(cost.actual_cost),
                    ..UsageLogRow::default()
                };
                if let Some(delta) = CredentialLifecycleDelta::from_usage_log_with_billing(
                    &minimal_row,
                    Some(is_billed),
                    false,
                ) {
                    obs.record_lifecycle_delta(delta);
                }
            }
            return;
        }
        let final_state = if is_err || status >= 400 {
            "error"
        } else {
            "verified"
        };
        let upstream_type = if is_err || status >= 400 {
            error_message.and_then(extract_upstream_error_type)
        } else {
            None
        };
        // Agent sessions expose no final transformed payload; preserve caller intent only.
        let reasoning_effort =
            gateway_upstream::reasoning_effort_of_inbound(&self.inbound_body).map(str::to_owned);
        let row = UsageLogRow {
            id: self.request_id.to_string(),
            request_id: self.request_id.to_string(),
            created_at: format_utc_rfc3339_ms(now_ms),
            log_mode: Some(self.log_cfg.as_str().to_owned()),
            method: Some("POST".to_owned()),
            path: Some("/v1/agent/sessions".to_owned()),
            protocol: Some("anthropic.agent_sessions".to_owned()),
            model: Some(resolved_model.to_owned()),
            stream: Some(i32::from(self.stream)),
            status: Some(status as i32),
            duration_ms: Some(duration_ms),
            api_key_kind: Some(api_key_kind_for_log(&self.api_key).to_owned()),
            api_key_id: Some(self.api_key.id.to_string()),
            vm_id: Some(self.vm_id.clone()),
            account_id: self.account_id.clone(),
            input_tokens: in_tok as i64,
            output_tokens: out_tok as i64,
            error_code: error_code.map(str::to_owned),
            error_message: error_message.map(str::to_owned),
            user_agent: self.user_agent.clone(),
            ip_address: self.client_ip.clone(),
            via: Some("crag-agent-sessions".to_owned()),
            cache_read_tokens: cr_tok as i64,
            cache_creation_tokens: Some(cc_tok as i64),
            cache_creation_5m_tokens: cost.cache_creation_5m_tokens as i64,
            cache_creation_1h_tokens: cost.cache_creation_1h_tokens as i64,
            requested_model: (!self.requested_model.is_empty())
                .then(|| self.requested_model.clone()),
            upstream_model: Some(resolved_model.to_owned()),
            model_mismatch: (!self.requested_model.is_empty())
                .then(|| compute_model_mismatch(self.requested_model.as_str(), resolved_model))
                .flatten(),
            stop_reason,
            attempt_count: Some(1),
            final_state: Some(final_state.to_owned()),
            final_account_id: self.account_id.clone(),
            usage_account_id: self.account_id.clone(),
            input_cost: cost.known.then_some(cost.input_cost),
            output_cost: cost.known.then_some(cost.output_cost),
            cache_read_cost: cost.known.then_some(cost.cache_read_cost),
            cache_creation_cost: cost.known.then_some(cost.cache_creation_cost),
            web_search_requests: cost.web_search_requests as i32,
            web_search_cost: cost.known.then_some(cost.web_search_cost),
            total_cost: (cost.known || has_official_cost).then_some(cost.total_cost),
            pricing_model: {
                let pm = cost.db_pricing_model();
                (!pm.is_empty()).then(|| pm.to_owned())
            },
            price_source: cost.known.then_some(cost.price_source).flatten(),
            price_version: cost.known.then_some(cost.price_version).flatten(),
            user_id: self.api_key.owner_id.as_ref().map(|s| s.to_string()),
            actual_cost: (cost.known || has_official_cost).then_some(cost.actual_cost),
            rate_multiplier: Some(cost.effective_rate_multiplier),
            service_tier: cost.service_tier.clone(),
            upstream_service_tier: eff_extra.upstream_service_tier.clone(),
            speed: Some(cost.speed.clone()),
            long_context: Some(i32::from(cost.long_context)),
            session_id: Some(self.public_session_id.clone()),
            outbound_session_id: Some(self.kernel_session_id.clone()),
            scheduler_session_id: Some(self.kernel_session_id.clone()),
            reasoning_effort,
            vm_owner_user_id: self
                .dp
                .engine
                .resolve_vm_owner_user_id(Some(self.vm_id.as_str())),
            group_id: group_id_for_log(&self.api_key),
            upstream_status: Some(status as i32),
            upstream_type,
            ..UsageLogRow::default()
        };

        if self.log_cfg.is_debug() {
            let outbound = self.log_cfg.capture_outbound.then(|| DebugOutboundCapture {
                body: self.outbound_body.clone(),
                body_source: Some("gateway"),
                headers: None,
                cli_final_headers: None,
            });
            self.dp.log_sink.enqueue_debug(build_request_debug_row(
                &row,
                DebugRecordInput {
                    log_cfg: self.log_cfg,
                    inbound_headers: &self.inbound_headers,
                    inbound_body: Some(&self.inbound_body),
                    outbound,
                    response: response_capture,
                    hop_meta: None,
                },
            ));
        }
        if let Some(obs) = self.dp.observability.as_ref() {
            emit_sideband_observability_with_billing(
                obs,
                &row,
                now_ms,
                Some(&self.inbound_body),
                Some(is_billed),
                false,
            );
        }
        self.dp.log_sink.enqueue_usage(row);
    }
}

#[async_trait::async_trait]
pub(super) trait AgentSessionOutcomeRecorder: Send {
    async fn record_outcome(
        &self,
        status: u16,
        usage: Option<&AgentSessionTerminalUsage>,
        extra: Option<&AgentSessionExtraBilling>,
        error_code: Option<&str>,
        error_message: Option<&str>,
        response_capture: Option<DebugResponseCapture>,
    );
}

#[async_trait::async_trait]
impl AgentSessionOutcomeRecorder for AgentSessionBillingCtx {
    async fn record_outcome(
        &self,
        status: u16,
        usage: Option<&AgentSessionTerminalUsage>,
        extra: Option<&AgentSessionExtraBilling>,
        error_code: Option<&str>,
        error_message: Option<&str>,
        response_capture: Option<DebugResponseCapture>,
    ) {
        AgentSessionBillingCtx::record_outcome(
            self,
            status,
            usage,
            extra,
            error_code,
            error_message,
            response_capture,
        )
        .await;
    }
}

struct AgentStreamState<B: AgentSessionOutcomeRecorder> {
    rx: tokio::sync::mpsc::Receiver<AgentSessionStreamEvent>,
    pending_first_event: Option<AgentSessionStreamEvent>,
    first_chunk_ms: Option<u64>,
    guard: Option<LeaseGuard>,
    exit_id: Option<String>,
    _inflight: InflightGuard,
    _conc_permit: gateway_store::ConcurrencyPermit,
    billing: B,
    started_at: Instant,
    debug_resp_tap: Option<DebugResponseCapture>,
    extra_observer: AgentSessionExtraBillingObserver,
    status: u16,
    billed: bool,
    finished: bool,
}

#[inline]
pub(super) fn agent_stream_initial_first_chunk_ms(
    first_event: Option<&AgentSessionStreamEvent>,
    started_at: Instant,
) -> Option<u64> {
    matches!(first_event, Some(AgentSessionStreamEvent::Chunk(_)))
        .then(|| started_at.elapsed().as_millis() as u64)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_agent_session_body_stream<B: AgentSessionOutcomeRecorder + 'static>(
    rx: tokio::sync::mpsc::Receiver<AgentSessionStreamEvent>,
    pending_first_event: Option<AgentSessionStreamEvent>,
    first_chunk_ms: Option<u64>,
    guard: LeaseGuard,
    exit_id: Option<String>,
    inflight: InflightGuard,
    conc_permit: gateway_store::ConcurrencyPermit,
    billing: B,
    started_at: Instant,
    debug_resp_tap: Option<DebugResponseCapture>,
    status: u16,
) -> Body {
    let init_state = AgentStreamState {
        rx,
        pending_first_event,
        first_chunk_ms,
        guard: Some(guard),
        exit_id,
        _inflight: inflight,
        _conc_permit: conc_permit,
        billing,
        started_at,
        debug_resp_tap,
        extra_observer: AgentSessionExtraBillingObserver::default(),
        status,
        billed: false,
        finished: false,
    };

    let body_stream = stream::unfold(init_state, |mut st| async move {
        if st.finished {
            return None;
        }
        loop {
            let next_ev = if let Some(ev) = st.pending_first_event.take() {
                Some(ev)
            } else {
                st.rx.recv().await
            };
            match next_ev {
                Some(AgentSessionStreamEvent::Chunk(bytes)) => {
                    if st.first_chunk_ms.is_none() {
                        st.first_chunk_ms = Some(st.started_at.elapsed().as_millis() as u64);
                    }
                    st.extra_observer.observe_bytes(&bytes);
                    if let Some(tap) = st.debug_resp_tap.as_mut() {
                        tap.push_bytes(&bytes);
                    }
                    return Some((Ok::<Bytes, Infallible>(bytes), st));
                }
                Some(AgentSessionStreamEvent::TerminalUsage(usage)) => {
                    if !st.billed {
                        st.billed = true;
                        let ttft_ms = st.first_chunk_ms;
                        if let Some(g) = st.guard.take() {
                            if usage.is_error || st.status >= 400 {
                                let _ = g.release_failure(
                                    ReleaseOutcome::Error,
                                    FailureReport {
                                        http_status: st.status,
                                        error_class: ErrorClass::Server5xx,
                                        error_signature: Some(
                                            "agent_session_terminal_error".to_owned(),
                                        ),
                                        error_message: usage.subtype.clone(),
                                        retry_after_sec: None,
                                        quota_headers: None,
                                        cooldown_scope: None,
                                        exit_id: st.exit_id.clone(),
                                        ..Default::default()
                                    },
                                    ttft_ms,
                                );
                            } else {
                                let total_tok = usage.input_tokens
                                    + usage.output_tokens
                                    + usage.cache_read_tokens
                                    + usage.cache_creation_tokens;
                                let _ = g.release_ok(ttft_ms, Some(total_tok), None);
                            }
                        }
                        st.extra_observer.finish();
                        st.billing
                            .record_outcome(
                                st.status,
                                Some(&usage),
                                Some(&st.extra_observer.extra),
                                usage.is_error.then_some("agent_session_error"),
                                None,
                                st.debug_resp_tap.take(),
                            )
                            .await;
                    }
                }
                Some(AgentSessionStreamEvent::Error {
                    status: err_status,
                    code,
                    message,
                }) => {
                    st.finished = true;
                    let frame = format!(
                        "{}\n",
                        json!({
                            "type": "error",
                            "error": { "code": code, "message": message }
                        })
                    );
                    if let Some(tap) = st.debug_resp_tap.as_mut() {
                        tap.status = err_status;
                        tap.push_bytes(frame.as_bytes());
                    }
                    if !st.billed {
                        st.billed = true;
                        if let Some(g) = st.guard.take() {
                            let _ = g.release_failure(
                                ReleaseOutcome::Error,
                                FailureReport {
                                    http_status: err_status,
                                    error_class: ErrorClass::Server5xx,
                                    error_signature: Some(code.to_string()),
                                    error_message: Some(message.clone()),
                                    retry_after_sec: None,
                                    quota_headers: None,
                                    cooldown_scope: None,
                                    exit_id: st.exit_id.clone(),
                                    ..Default::default()
                                },
                                None,
                            );
                        }
                        st.billing
                            .record_outcome(
                                err_status,
                                None,
                                None,
                                Some(code.as_str()),
                                Some(message.as_str()),
                                st.debug_resp_tap.take(),
                            )
                            .await;
                    }
                    return Some((Ok::<Bytes, Infallible>(Bytes::from(frame)), st));
                }
                None => {
                    st.finished = true;
                    if let Some(g) = st.guard.take() {
                        let _ =
                            g.release_aborted(Some("agent stream eof before terminal".to_owned()));
                    }
                    if !st.billed {
                        st.billed = true;
                        st.billing
                            .record_outcome(
                                if st.status < 400 { 502 } else { st.status },
                                None,
                                None,
                                Some("agent_stream_incomplete"),
                                Some("Agent stream ended before a terminal event"),
                                st.debug_resp_tap.take(),
                            )
                            .await;
                    }
                    return None;
                }
            }
        }
    });

    Body::from_stream(body_stream)
}
