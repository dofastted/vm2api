//! Pre-dispatch ingress routing, cutover/policy gates, session identity, count-tokens short-circuit,
//! pre-dispatch selection gate evaluation, pre-loop policy preparation, and Codex `file_id` ownership pinning.
//!
//! Extracted verbatim from `execute_unified_inner` Step 1a–1e and pre-loop policy setup. All helpers
//! here execute prior to acquiring any scheduler lease or permit.

use super::{
    Arc, Bytes, CanonicalStreamError, CcIdentity, ClaudeAdmissionCheck, ClaudeAdmissionOutcome,
    ClientCancelDropState, ClientClass, ClientOrigin, CompactString, Duration, FailoverConfig,
    FailoverRunner, GatewayError, GeminiToolContinuationEntry, GeminiTransportOverride,
    GeminiWafConfig, GoogleAiPlanConfig, HealthProbeConfig, InboundEndpointKind,
    InboundGateOutcome, Instant, ModelFamily, NativeRedactor, NodeKey, NodeType,
    OfficialCcOriginTier, OfficialCcTier, ParsedInbound, PoolBindingMode, PoolId,
    PreDispatchBodyContext, PreDispatchDecision, PreDispatchInput, ProviderScope,
    RenderedClientResponse, ResolvedRequestLog, StatusCode, ToolContinuationBlockReason,
    UnifiedExecutionOutcome, UnifiedRequestContext, UsageLogRow, Value, WireProtocol,
    blocked_client_for, build_health_probe_target, build_redactor_from_routing,
    classify_model_family_and_virtual_pool, classify_model_family_for_request,
    claude_code_only_from_routing, continuation_binding_matches_inbound,
    decide_health_probe_intercept, derive_gemini_prefix_seed_from_json,
    derive_gemini_stateless_session_id, derive_scoped_gemini_conversation_id,
    detect_warmup_intercept, effective_pre_commit_deadline_ms, effective_target_model_family,
    estimate_anthropic_large_cold, estimate_calibrated_flat_input_tokens,
    evaluate_inbound_gates_from_parts, extract_device_id_from_body,
    extract_inbound_parent_session_id, extract_trailing_tool_result_call_ids,
    flatten_headers_lowercase, format_warmup_sse, has_compact_header, is_count_tokens_enabled,
    is_gemini_scope_model, is_google_ai_plan_model, is_panel_diagnostics_request,
    is_valid_previous_response_id, json, keep_pin_on_model_gate_enabled,
    pool_chain_supports_model_family, quota_group_for_model, quota_reads,
    render_anthropic_count_tokens, render_gemini_count_tokens, render_openai_chat_count_tokens,
    render_responses_input_tokens, render_wire_error_response,
    request_prep::AnthropicPromptRisk,
    request_prep::{api_endpoint_matches_request, pool_chain_gemini_backends},
    resolve_codex_inbound_model_mapping, resolve_gemini_model_group,
    resolve_gemini_transport_override, resolve_google_ai_plan_model,
    resolve_legacy_allowed_node_keys_for_request, resolve_pinned_node_key, resolve_request_log,
    resolve_unified_scheduler_identity, session_affinity_first_enabled,
    tool_continuation_session_scope, warmup_mock_message, with_no_retry_header, write_error_as,
};
use scheduler_core::admission::tenant_owner_mismatch;

/// Default pre-dispatch hard token ceiling for Anthropic/Claude requests (1,000,000 tokens).
/// Configurable via `routing.anthropic.max_context_tokens` (`0` disables the local guard).
pub const DEFAULT_ANTHROPIC_MAX_CONTEXT_TOKENS: u64 = 1_000_000;

const CONTEXT_ESTIMATOR_MAX_JSON_NODES: usize = 250_000;
const CONTEXT_ESTIMATOR_BINARY_MEDIA_TOKENS: u64 = 1_600;

/// Resolves the pre-dispatch Anthropic context-length guard threshold from `routing.json`.
/// Defaults to [`DEFAULT_ANTHROPIC_MAX_CONTEXT_TOKENS`] (`1_000_000`); explicit `0` disables.
pub(crate) fn resolve_anthropic_max_context_tokens(routing_raw: &Value) -> u64 {
    routing_raw
        .pointer("/anthropic/max_context_tokens")
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok()))
        })
        .unwrap_or(DEFAULT_ANTHROPIC_MAX_CONTEXT_TOKENS)
}

#[inline]
fn is_cjk_or_wide_token_char(c: char) -> bool {
    matches!(
        c as u32,
        0x3040..=0x30FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xAC00..=0xD7AF
            | 0xF900..=0xFAFF
            | 0xFF00..=0xFFEF
            | 0x20000..=0x2FA1F
    )
}

#[inline]
fn estimate_conservative_text_tokens(s: &str) -> u64 {
    if s.is_empty() {
        return 0;
    }
    if s.is_ascii() {
        return (s.len() as u64) / 4;
    }
    let mut cjk_chars = 0u64;
    let mut cjk_bytes = 0usize;
    for ch in s.chars() {
        if is_cjk_or_wide_token_char(ch) {
            cjk_chars += 1;
            cjk_bytes += ch.len_utf8();
        }
    }
    let non_cjk_bytes = s.len().saturating_sub(cjk_bytes) as u64;
    cjk_chars.saturating_add(non_cjk_bytes / 4)
}

#[inline]
fn is_data_uri_base64(s: &str) -> bool {
    s.starts_with("data:") && s.contains(";base64,")
}

#[inline]
fn looks_like_base64_blob(s: &str) -> bool {
    if is_data_uri_base64(s) {
        return true;
    }
    if s.len() < 512 {
        return false;
    }
    let mut non_ws = 0usize;
    for &b in s.as_bytes().iter().take(256) {
        if matches!(b, b'\r' | b'\n') {
            continue;
        }
        if b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_') {
            non_ws += 1;
        } else {
            return false;
        }
    }
    non_ws >= 64
}

#[inline]
fn is_binary_media_payload_key(key: &str) -> bool {
    matches!(
        key,
        "data" | "b64_json" | "file_data" | "inline_data" | "image_bytes"
    )
}

#[inline]
fn should_skip_context_key(key: &str) -> bool {
    matches!(
        key,
        "signature"
            | "encrypted_content"
            | "thought_signature"
            | "thoughtSignature"
            | "cache_control"
    )
}

/// Conservative, DoS-bounded pre-dispatch token estimator for inbound Anthropic/Claude requests
/// (covering Anthropic Messages, OpenAI Chat, and OpenAI Responses payloads targeting Claude).
///
/// Design invariants:
/// - Lower-bound conservative density (`cjk_chars + non_cjk_bytes / 4`) so valid 200k–900k
///   requests are NEVER false-rejected.
/// - Images and binary/base64 documents count as a fixed `1_600` tokens (never raw base64 bytes).
/// - Plain-text documents (`source.type == "text"`) are counted as text.
/// - Prior-turn `thinking` / `redacted_thinking` / `reasoning` / `signature` / `encrypted_content`
///   blobs are excluded (matching Anthropic's context accounting).
/// - Iterative stack capped at 250,000 JSON nodes with immediate early-exit once
///   `tokens > early_stop_limit`.
pub(crate) fn estimate_anthropic_context_tokens_conservative(
    body: &Value,
    early_stop_limit: u64,
) -> u64 {
    enum WorkItem<'a> {
        Generic(&'a Value),
        ContentBlock(&'a Value),
        Message(&'a Value),
        ToolDef(&'a Value),
    }

    let Some(root) = body.as_object() else {
        return 0;
    };
    let mut stack: Vec<WorkItem<'_>> = Vec::with_capacity(64);
    if let Some(sys) = root.get("system") {
        match sys {
            Value::Array(arr) => {
                for item in arr {
                    stack.push(WorkItem::ContentBlock(item));
                }
            }
            other => stack.push(WorkItem::Generic(other)),
        }
    }
    if let Some(instr) = root.get("instructions") {
        stack.push(WorkItem::Generic(instr));
    }
    if let Some(tools) = root.get("tools").and_then(Value::as_array) {
        for tool in tools {
            stack.push(WorkItem::ToolDef(tool));
        }
    }
    for msg_key in ["messages", "input", "contents"] {
        if let Some(val) = root.get(msg_key) {
            match val {
                Value::Array(arr) => {
                    for msg in arr {
                        stack.push(WorkItem::Message(msg));
                    }
                }
                Value::String(_) => stack.push(WorkItem::Generic(val)),
                _ => {}
            }
        }
    }

    let mut tokens = 0u64;
    let mut visited = 0usize;

    while let Some(item) = stack.pop() {
        if tokens > early_stop_limit || visited >= CONTEXT_ESTIMATOR_MAX_JSON_NODES {
            break;
        }
        visited += 1;

        match item {
            WorkItem::ToolDef(val) => {
                tokens = tokens.saturating_add(16);
                stack.push(WorkItem::Generic(val));
            }
            WorkItem::Message(val) => match val {
                Value::String(s) => {
                    tokens = tokens.saturating_add(estimate_conservative_text_tokens(s));
                }
                Value::Object(obj) => {
                    tokens = tokens.saturating_add(4);
                    if let Some(ty) = obj.get("type").and_then(Value::as_str) {
                        match ty {
                            "thinking" | "redacted_thinking" | "reasoning" => continue,
                            "function_call" | "custom_tool_call" => {
                                tokens = tokens.saturating_add(16);
                                if let Some(name) = obj.get("name").and_then(Value::as_str) {
                                    tokens = tokens
                                        .saturating_add(estimate_conservative_text_tokens(name));
                                }
                                if let Some(args) =
                                    obj.get("arguments").or_else(|| obj.get("input"))
                                {
                                    stack.push(WorkItem::Generic(args));
                                }
                                continue;
                            }
                            "function_call_output" | "custom_tool_call_output" => {
                                tokens = tokens.saturating_add(12);
                                if let Some(output) = obj.get("output") {
                                    match output {
                                        Value::Array(parts) => {
                                            for part in parts {
                                                stack.push(WorkItem::ContentBlock(part));
                                            }
                                        }
                                        other => stack.push(WorkItem::Generic(other)),
                                    }
                                }
                                continue;
                            }
                            _ => {}
                        }
                    }
                    if let Some(content) = obj.get("content") {
                        match content {
                            Value::String(s) => {
                                tokens =
                                    tokens.saturating_add(estimate_conservative_text_tokens(s));
                            }
                            Value::Array(blocks) => {
                                for blk in blocks {
                                    stack.push(WorkItem::ContentBlock(blk));
                                }
                            }
                            other => stack.push(WorkItem::Generic(other)),
                        }
                    }
                    if let Some(parts) = obj.get("parts").and_then(Value::as_array) {
                        for part in parts {
                            stack.push(WorkItem::ContentBlock(part));
                        }
                    }
                    if let Some(tool_calls) = obj.get("tool_calls").and_then(Value::as_array) {
                        for tc in tool_calls {
                            tokens = tokens.saturating_add(16);
                            stack.push(WorkItem::Generic(tc));
                        }
                    }
                }
                _ => {}
            },
            WorkItem::ContentBlock(val) => match val {
                Value::String(s) => {
                    tokens = tokens.saturating_add(estimate_conservative_text_tokens(s));
                }
                Value::Object(obj) => {
                    let blk_ty = obj.get("type").and_then(Value::as_str).unwrap_or("");
                    match blk_ty {
                        "thinking" | "redacted_thinking" | "reasoning" => continue,
                        "image" | "image_url" | "input_image" => {
                            tokens = tokens.saturating_add(CONTEXT_ESTIMATOR_BINARY_MEDIA_TOKENS);
                            continue;
                        }
                        "document" | "file" | "input_file" => {
                            let is_text_doc = obj
                                .get("source")
                                .and_then(|s| s.get("type"))
                                .and_then(Value::as_str)
                                == Some("text");
                            if is_text_doc {
                                if let Some(text_data) = obj
                                    .get("source")
                                    .and_then(|s| s.get("data"))
                                    .and_then(Value::as_str)
                                {
                                    tokens = tokens.saturating_add(
                                        estimate_conservative_text_tokens(text_data),
                                    );
                                }
                                for meta_k in ["title", "context"] {
                                    if let Some(ms) = obj.get(meta_k).and_then(Value::as_str) {
                                        tokens = tokens
                                            .saturating_add(estimate_conservative_text_tokens(ms));
                                    }
                                }
                            } else {
                                tokens =
                                    tokens.saturating_add(CONTEXT_ESTIMATOR_BINARY_MEDIA_TOKENS);
                            }
                            continue;
                        }
                        "text" | "input_text" | "output_text" => {
                            if let Some(t) = obj.get("text").and_then(Value::as_str) {
                                tokens =
                                    tokens.saturating_add(estimate_conservative_text_tokens(t));
                            }
                            continue;
                        }
                        "tool_use" | "server_tool_use" | "mcp_tool_use" => {
                            tokens = tokens.saturating_add(16);
                            if let Some(name) = obj.get("name").and_then(Value::as_str) {
                                tokens =
                                    tokens.saturating_add(estimate_conservative_text_tokens(name));
                            }
                            if let Some(input) = obj.get("input") {
                                stack.push(WorkItem::Generic(input));
                            }
                            continue;
                        }
                        "tool_result" => {
                            tokens = tokens.saturating_add(12);
                            if let Some(content) = obj.get("content") {
                                match content {
                                    Value::String(s) => {
                                        tokens = tokens
                                            .saturating_add(estimate_conservative_text_tokens(s));
                                    }
                                    Value::Array(inner) => {
                                        for part in inner {
                                            stack.push(WorkItem::ContentBlock(part));
                                        }
                                    }
                                    other => stack.push(WorkItem::Generic(other)),
                                }
                            }
                            continue;
                        }
                        ty if ty.ends_with("_tool_result") || ty == "advisor_redacted_result" => {
                            tokens = tokens.saturating_add(12);
                            if let Some(content) = obj.get("content") {
                                stack.push(WorkItem::Generic(content));
                            }
                            continue;
                        }
                        _ => {
                            // Gemini inlineData / fileData blocks
                            if obj.contains_key("inlineData")
                                || obj.contains_key("inline_data")
                                || obj.contains_key("fileData")
                                || obj.contains_key("file_data")
                            {
                                tokens =
                                    tokens.saturating_add(CONTEXT_ESTIMATOR_BINARY_MEDIA_TOKENS);
                                continue;
                            }
                            stack.push(WorkItem::Generic(val));
                        }
                    }
                }
                _ => {}
            },
            WorkItem::Generic(val) => match val {
                Value::String(s) => {
                    if is_data_uri_base64(s) {
                        tokens = tokens.saturating_add(CONTEXT_ESTIMATOR_BINARY_MEDIA_TOKENS);
                    } else {
                        tokens = tokens.saturating_add(estimate_conservative_text_tokens(s));
                    }
                }
                Value::Array(arr) => {
                    for el in arr {
                        stack.push(WorkItem::Generic(el));
                    }
                }
                Value::Object(map) => {
                    for (k, v) in map {
                        if should_skip_context_key(k) {
                            continue;
                        }
                        if is_binary_media_payload_key(k)
                            && v.as_str().is_some_and(looks_like_base64_blob)
                        {
                            tokens = tokens.saturating_add(CONTEXT_ESTIMATOR_BINARY_MEDIA_TOKENS);
                            continue;
                        }
                        tokens = tokens
                            .saturating_add(estimate_conservative_text_tokens(k).saturating_add(1));
                        stack.push(WorkItem::Generic(v));
                    }
                }
                Value::Number(_) | Value::Bool(_) => {
                    tokens = tokens.saturating_add(1);
                }
                Value::Null => {}
            },
        }
    }

    tokens
}

pub(super) struct PreDispatchIngressState {
    pub(super) parsed_inbound: Arc<ParsedInbound>,
    pub(super) facts: gateway_ir::RoutingFacts,
    pub(super) routing_snap: Arc<gateway_store::RoutingSnapshot>,
    pub(super) log_cfg: ResolvedRequestLog,
    pub(super) panel_diagnostics: bool,
    pub(super) codex_mapped_model: Option<String>,
    pub(super) model_family: ModelFamily,
    pub(super) exclude_gemini_accounts: bool,
    pub(super) gemini_transport_override: Option<GeminiTransportOverride>,
    pub(super) gap_client: Option<Arc<crate::google_ai_plan::GoogleAiPlanClient>>,
    pub(super) gap_config: GoogleAiPlanConfig,
    pub(super) origin_pool_id: PoolId,
    pub(super) effective_device_id: Option<CompactString>,
    pub(super) machine_id: Option<CompactString>,
    pub(super) inbound_body_json_arc: Option<Arc<Value>>,
    pub(super) caller_identity: Option<Arc<CcIdentity>>,
    pub(super) is_auxiliary_or_side_call: bool,
    pub(super) previous_metadata: Option<super::ResponseMetadata>,
    pub(super) has_raw_previous_id: bool,
    pub(super) effective_pre_session_id: Option<CompactString>,
    pub(super) effective_legacy_session_id: Option<CompactString>,
    pub(super) effective_client_session_id: Option<String>,
    pub(super) effective_session_id_source: Option<CompactString>,
    pub(super) effective_parent_session_id: Option<CompactString>,
    pub(super) is_ephemeral_probe: bool,
    pub(super) has_stable_scheduler_session: bool,
    pub(super) continuation_call_ids: Vec<String>,
    pub(super) claude_trailing_tool_ids: Vec<String>,
    pub(super) trailing_tool_result_count: usize,
    pub(super) has_trailing_tool_results: bool,
    pub(super) direct_continuation_binding: Option<GeminiToolContinuationEntry>,
    pub(super) conflicting_continuation_binding: Option<GeminiToolContinuationEntry>,
    pub(super) gemini_prefix_seed: String,
    pub(super) gemini_owner_scope_str: Option<String>,
    pub(super) gemini_ban_model: String,
    pub(super) gemini_ban_session_id: Option<CompactString>,
    pub(super) gemini_system_prefix_key: Option<(CompactString, CompactString)>,
}

pub(super) enum PreDispatchIngressOutcome {
    ShortCircuit(UnifiedExecutionOutcome),
    Continue(Box<PreDispatchIngressState>),
}

impl FailoverRunner {
    pub(super) async fn run_pre_dispatch_ingress(
        &self,
        ctx: &UnifiedRequestContext,
        inbound_proto: WireProtocol,
        parsed: Result<Arc<ParsedInbound>, super::WireError>,
        started_at: Instant,
        cancel_state: &mut ClientCancelDropState,
        ws_replay: Option<super::ResponseMetadata>,
    ) -> Result<PreDispatchIngressOutcome, GatewayError> {
        // Step 1a: Lightweight zero-full-history `RoutingFacts` extraction. The `ParsedInbound`
        // envelope also owns the per-request JSON DOM / normalized-IR caches so every later
        // consumer (gates, logging, refusal memory, billing) shares a single parse.
        let parsed_inbound = match parsed {
            Ok(p) => p,
            Err(e) => {
                return Ok(PreDispatchIngressOutcome::ShortCircuit(
                    UnifiedExecutionOutcome::Immediate(render_wire_error_response(
                        inbound_proto,
                        &e,
                    )),
                ));
            }
        };
        let get_raw_body_json = || -> Option<Arc<Value>> { parsed_inbound.raw_json_arc() };
        let mut facts = parsed_inbound.facts.clone();

        if ctx.endpoint_kind == InboundEndpointKind::OpenAiResponsesWs {
            facts.stream = true;
        }

        let routing_snap = self.fleet_store().routing();
        let vendor = super::request_vendor(
            &ctx.endpoint_kind,
            &facts.requested_model,
            &ctx.api_key,
            self.fleet_store().as_ref(),
        );
        let routing_snap = self.fleet_store().routing_for_vendor(routing_snap, vendor);
        let hp_cfg = HealthProbeConfig::from_routing_json(&routing_snap.raw);
        let log_cfg = resolve_request_log(&routing_snap, &ctx.headers);
        cancel_state.log_cfg = log_cfg;
        cancel_state.requested_model = facts.requested_model.clone();
        cancel_state.stream = facts.stream;
        cancel_state.session_key = facts.session_key.clone();
        cancel_state.parsed_inbound = Some(Arc::clone(&parsed_inbound));
        let panel_diagnostics = is_panel_diagnostics_request(&ctx.api_key, &ctx.headers);

        // Step 1b: Resolve target model family & origin pool (Fail-Closed on unknown model without bound pool).
        let requested_pool_hdr = ctx
            .headers
            .get("x-vm2api-pool")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let explicit_pool = ctx.api_key.resolve_requested_pool_id(requested_pool_hdr);
        let has_virtual_api_pool = self.engine().has_pool("__virtual_api__");
        let key_cat = ctx.api_key.effective_category();

        let can_probe_unrecognized_model = || -> bool {
            if panel_diagnostics
                || !hp_cfg.cache_default.enabled
                || !hp_cfg.intercept_unofficial
                || !ctx.api_key.allows_model(&facts.requested_model)
            {
                return false;
            }
            let Some((hp_proto, model_hint, _, _, _)) =
                build_health_probe_target(&ctx.endpoint_kind, &ctx.path, facts.stream)
            else {
                return false;
            };
            let Some(raw_json) = get_raw_body_json() else {
                return false;
            };
            let official_traffic =
                matches!(facts.client_origin, ClientOrigin::OfficialClaudeCode { .. })
                    .then_some(true);
            decide_health_probe_intercept(
                &ctx.headers,
                &raw_json,
                &routing_snap.raw,
                hp_proto,
                model_hint.as_deref(),
                official_traffic,
            )
            .is_some()
        };

        let codex_mapped_model = if key_cat == "api" && has_virtual_api_pool {
            None
        } else {
            match resolve_codex_inbound_model_mapping(&facts.requested_model, &routing_snap.raw) {
                Ok(mapped) => mapped,
                Err(err) => {
                    return Ok(PreDispatchIngressOutcome::ShortCircuit(
                        UnifiedExecutionOutcome::Immediate(write_error_as(inbound_proto, &err)),
                    ));
                }
            }
        };
        let effective_routing_model = codex_mapped_model
            .as_deref()
            .unwrap_or(facts.requested_model.as_str());

        let (model_family, default_virtual_pool) = match classify_model_family_for_request(
            &ctx.endpoint_kind,
            effective_routing_model,
            &ctx.api_key,
            explicit_pool.as_deref(),
            &routing_snap.raw,
        ) {
            Some(pair) => pair,
            None => {
                if explicit_pool.is_some() {
                    (ModelFamily::Other, "__virtual_claude__")
                } else if key_cat == "api" && has_virtual_api_pool {
                    (ModelFamily::Other, "__virtual_api__")
                } else if can_probe_unrecognized_model() {
                    (ModelFamily::Other, "__virtual_claude__")
                } else {
                    let err = CanonicalStreamError {
                        code: CompactString::const_new("model_not_supported"),
                        message: format!(
                            "Unsupported or unrecognized model `{}`",
                            facts.requested_model
                        ),
                        status: 400,
                        retryable: false,
                        is_context_length_exceeded: false,
                    };
                    return Ok(PreDispatchIngressOutcome::ShortCircuit(
                        UnifiedExecutionOutcome::Immediate(write_error_as(inbound_proto, &err)),
                    ));
                }
            }
        };

        let model_family =
            super::request_prep::bound_api_family(&ctx.api_key, self.fleet_store().as_ref())
                .unwrap_or(model_family);
        if ctx.endpoint_kind == InboundEndpointKind::OpenAiResponsesWs
            && routing_snap.raw.pointer("/websocket/enabled") == Some(&Value::Bool(false))
        {
            let err = CanonicalStreamError {
                code: "websocket_disabled".into(),
                message: "Responses WebSocket is disabled for this provider".into(),
                status: 403,
                retryable: false,
                is_context_length_exceeded: false,
            };
            return Ok(PreDispatchIngressOutcome::ShortCircuit(
                UnifiedExecutionOutcome::Immediate(write_error_as(inbound_proto, &err)),
            ));
        }
        let prefer_virtual_api_pool = has_virtual_api_pool
            && (key_cat == "api"
                || (key_cat == "all"
                    && ctx.api_key.is_resource_tier()
                    && ctx
                        .api_key
                        .constrained_endpoint_pins()
                        .as_ref()
                        .is_some_and(|eps| !eps.is_empty())
                    && if model_family == ModelFamily::Gemini {
                        ctx.api_key
                            .constrained_gemini_env_pins()
                            .as_ref()
                            .is_some_and(Vec::is_empty)
                    } else {
                        ctx.api_key
                            .constrained_vm_pins()
                            .as_ref()
                            .is_some_and(Vec::is_empty)
                    }));
        let gemini_transport_override = resolve_gemini_transport_override(&ctx.path, &ctx.headers);
        let gap_client = self.google_ai_plan_client().cloned();
        let gap_config = gap_client
            .as_ref()
            .map(|c| c.current_config())
            .unwrap_or_else(|| GoogleAiPlanConfig::from_routing_json(&routing_snap.raw));

        // Standalone Google AI Plan access point (`/v1/google-ai-plan/*` or
        // `x-vm2api-gemini-transport: google_ai_plan`) validates authz, model & client upfront and
        // NEVER falls back to Node `.mjs` or CRAGGemini.
        if gemini_transport_override == Some(GeminiTransportOverride::GoogleAiPlanOnly) {
            if !ctx.api_key.has_resource_scope()
                && !panel_diagnostics
                && !ctx.api_key.is_master_session()
            {
                if key_cat == "api" {
                    let err = CanonicalStreamError {
                        code: CompactString::const_new("gemini_key_required"),
                        message:
                            "API-only key is not authorized for Google AI Plan OAuth access point"
                                .to_owned(),
                        status: 403,
                        retryable: false,
                        is_context_length_exceeded: false,
                    };
                    return Ok(PreDispatchIngressOutcome::ShortCircuit(
                        UnifiedExecutionOutcome::Immediate(write_error_as(inbound_proto, &err)),
                    ));
                }
                let default_virtual = CompactString::const_new("__virtual_gemini__");
                let (pool_binding_mode, default_pool_id, allowed_pool_ids) =
                    ctx.api_key.resolve_scheduler_pool_scope(&default_virtual);
                let is_pool_bound = matches!(pool_binding_mode, PoolBindingMode::StrictPool)
                    || !allowed_pool_ids.is_empty()
                    || ctx.api_key.has_pool_binding();
                if let Some(req_pid) = requested_pool_hdr {
                    if is_pool_bound
                        && !allowed_pool_ids.iter().any(|p| p.as_str() == req_pid)
                        && default_pool_id.as_deref() != Some(req_pid)
                    {
                        let err = CanonicalStreamError {
                            code: CompactString::const_new("pool_forbidden"),
                            message: format!("API key cannot access pool '{req_pid}'"),
                            status: 403,
                            retryable: false,
                            is_context_length_exceeded: false,
                        };
                        return Ok(PreDispatchIngressOutcome::ShortCircuit(
                            UnifiedExecutionOutcome::Immediate(write_error_as(inbound_proto, &err)),
                        ));
                    }
                }
                if is_pool_bound || explicit_pool.is_some() {
                    let snap = self.engine().config_snapshot();
                    let resolved_pid = explicit_pool.clone().or(default_pool_id);
                    let pool_err: Option<(&'static str, String)> = match resolved_pid.as_deref() {
                        None => Some((
                            "pool_unavailable",
                            "API key has strict pool binding with no allowed Gemini pool"
                                .to_owned(),
                        )),
                        Some(pid) => match snap.get_pool(pid) {
                            None => Some((
                                "pool_unavailable",
                                format!("Pool '{pid}' is not configured"),
                            )),
                            Some(pool) if !pool.enabled => {
                                Some(("pool_disabled", format!("Pool '{pid}' is disabled")))
                            }
                            Some(pool)
                                if !matches!(
                                    pool.provider_scope,
                                    ProviderScope::Google | ProviderScope::Mixed
                                ) && !pool
                                    .members
                                    .iter()
                                    .any(|m| m.enabled && m.node_type == NodeType::GeminiEnv) =>
                            {
                                Some((
                                    "gemini_key_required",
                                    format!(
                                        "Pool '{pid}' does not provide Gemini / Google AI Plan access"
                                    ),
                                ))
                            }
                            Some(_) => None,
                        },
                    };
                    if let Some((code, message)) = pool_err {
                        let err = CanonicalStreamError {
                            code: CompactString::const_new(code),
                            message,
                            status: 403,
                            retryable: false,
                            is_context_length_exceeded: false,
                        };
                        return Ok(PreDispatchIngressOutcome::ShortCircuit(
                            UnifiedExecutionOutcome::Immediate(write_error_as(inbound_proto, &err)),
                        ));
                    }
                }
            }
            if !is_google_ai_plan_model(&facts.requested_model) {
                let err = CanonicalStreamError {
                    code: CompactString::const_new("model_not_available_on_google_ai_plan"),
                    message: format!(
                        "{} is not available on the Google AI Ultra plan. Choose another model.",
                        facts.requested_model
                    ),
                    status: 400,
                    retryable: false,
                    is_context_length_exceeded: false,
                };
                return Ok(PreDispatchIngressOutcome::ShortCircuit(
                    UnifiedExecutionOutcome::Immediate(write_error_as(inbound_proto, &err)),
                ));
            }
            if gap_client.is_none() {
                let err = CanonicalStreamError {
                    code: CompactString::const_new("google_ai_plan_unavailable"),
                    message: "Google AI Plan client is not initialized on this gateway".to_owned(),
                    status: 503,
                    retryable: false,
                    is_context_length_exceeded: false,
                };
                return Ok(PreDispatchIngressOutcome::ShortCircuit(
                    UnifiedExecutionOutcome::Immediate(write_error_as(inbound_proto, &err)),
                ));
            }
        }

        let mut origin_pool_id: PoolId = explicit_pool.clone().unwrap_or_else(|| {
            if gemini_transport_override == Some(GeminiTransportOverride::GoogleAiPlanOnly) {
                CompactString::const_new("__virtual_gemini__")
            } else if prefer_virtual_api_pool {
                CompactString::const_new("__virtual_api__")
            } else {
                CompactString::from(default_virtual_pool)
            }
        });

        if gemini_transport_override != Some(GeminiTransportOverride::GoogleAiPlanOnly)
            && self
                .fleet_store()
                .scope_overlay()
                .is_some_and(|overlay| overlay.delegate_to_node(model_family))
        {
            return Ok(PreDispatchIngressOutcome::ShortCircuit(
                UnifiedExecutionOutcome::FallbackToNode,
            ));
        }
        let mut resource_nodes: Vec<NodeKey> = Vec::new();
        if ctx.api_key.has_resource_scope() {
            let snapshot = self.engine().config_snapshot();
            let mut routes = ctx.api_key.resource_routes(
                &snapshot.raw,
                requested_pool_hdr,
                Some(model_family),
                gemini_transport_override == Some(GeminiTransportOverride::GoogleAiPlanOnly),
            );
            if let Some(overlay) = self.fleet_store().key_scope(&ctx.api_key, &snapshot.raw) {
                overlay.restrict_routes(&mut routes);
            }
            let Some(first) = routes.first() else {
                let err = CanonicalStreamError {
                    code: "pool_forbidden".into(),
                    message: "No authorized resources for this request".into(),
                    status: 403,
                    retryable: false,
                    is_context_length_exceeded: false,
                };
                return Ok(PreDispatchIngressOutcome::ShortCircuit(
                    UnifiedExecutionOutcome::Immediate(write_error_as(inbound_proto, &err)),
                ));
            };
            origin_pool_id = first.pool_id.clone();
            resource_nodes = routes.into_iter().flat_map(|r| r.node_keys).collect();
        }

        // Step 1c0: `/v1/responses/compact` & `/responses/compact` are strictly Gemini-only.
        // Reject non-Gemini models (`claude-*`, `gpt-*`, etc.) even on `group_type == "gemini"` keys.
        if ctx.endpoint_kind == InboundEndpointKind::OpenAiResponsesCompact
            && !matches!(
                classify_model_family_and_virtual_pool(&ctx.endpoint_kind, &facts.requested_model),
                Some((ModelFamily::Gemini, _))
            )
        {
            let err = CanonicalStreamError {
                code: CompactString::const_new("unsupported_endpoint"),
                message: format!("{} is only supported for Gemini models", ctx.path),
                status: 404,
                retryable: false,
                is_context_length_exceeded: false,
            };
            return Ok(PreDispatchIngressOutcome::ShortCircuit(
                UnifiedExecutionOutcome::Immediate(write_error_as(inbound_proto, &err)),
            ));
        }

        // Step 1c1: Anthropic `/v1/messages/count_tokens` feature gate (`src/server.mjs:2946`).
        // Open by default; disabled only when `routing.compatibility.count_tokens === false`.
        if ctx.endpoint_kind == InboundEndpointKind::AnthropicCountTokens
            && !is_count_tokens_enabled(&routing_snap.raw)
        {
            let err = CanonicalStreamError {
                code: CompactString::const_new("not_found"),
                message: format!("not found: {}", ctx.path),
                status: 404,
                retryable: false,
                is_context_length_exceeded: false,
            };
            return Ok(PreDispatchIngressOutcome::ShortCircuit(
                UnifiedExecutionOutcome::Immediate(write_error_as(inbound_proto, &err)),
            ));
        }

        // Step 1c1b: Unbound key `group_type` platform isolation (`handle-protocol.mjs:2273` &
        // `src/lib/gemini/routes.mjs:6881`), and pool-bound (`strict_pool` / explicit pool)
        // provider-family validation so mismatched requests fail fast with 403 instead of
        // entering the scheduler and returning a misleading `503 pool_exhausted`.
        if !ctx.api_key.has_resource_scope()
            && !panel_diagnostics
            && !ctx.api_key.is_master_session()
        {
            let effective_family = effective_target_model_family(model_family, Some(inbound_proto))
                .unwrap_or(model_family);
            let is_native_gemini_endpoint = gemini_transport_override
                == Some(GeminiTransportOverride::GoogleAiPlanOnly)
                || matches!(
                    ctx.endpoint_kind,
                    InboundEndpointKind::Gemini { .. }
                        | InboundEndpointKind::OpenAiResponsesCompact
                );
            if explicit_pool.is_none() && !ctx.api_key.has_pool_binding() {
                let key_group = ctx.api_key.effective_group_type();
                let group_allows_family = match key_group {
                    "all" => true,
                    "anthropic" => {
                        matches!(effective_family, ModelFamily::Claude | ModelFamily::Other)
                    }
                    "openai" => {
                        matches!(effective_family, ModelFamily::Openai | ModelFamily::Other)
                    }
                    "gemini" => {
                        matches!(effective_family, ModelFamily::Gemini | ModelFamily::Other)
                    }
                    _ => true,
                };
                if !group_allows_family {
                    let (code, message) = if effective_family == ModelFamily::Gemini
                        && key_cat != "api"
                        && is_native_gemini_endpoint
                    {
                        (
                            CompactString::const_new("gemini_key_required"),
                            "This endpoint requires a Gemini or all-access API key.".to_owned(),
                        )
                    } else {
                        (
                            CompactString::const_new("key_group_mismatch"),
                            format!("此密钥仅可调用 {key_group}"),
                        )
                    };
                    let err = CanonicalStreamError {
                        code,
                        message,
                        status: 403,
                        retryable: false,
                        is_context_length_exceeded: false,
                    };
                    return Ok(PreDispatchIngressOutcome::ShortCircuit(
                        UnifiedExecutionOutcome::Immediate(write_error_as(inbound_proto, &err)),
                    ));
                }
            } else if effective_family != ModelFamily::Other
                && !scheduler_core::snapshot::IndexedSnapshot::is_builtin_virtual_pool_id(
                    origin_pool_id.as_str(),
                )
            {
                let (pool_binding_mode, default_pool_id, allowed_pool_ids) =
                    ctx.api_key.resolve_scheduler_pool_scope(&origin_pool_id);
                let scope = scheduler_proto::ApiKeyScope {
                    api_key_id: ctx.api_key.id.clone(),
                    pool_binding_mode,
                    default_pool_id,
                    allowed_pool_ids,
                    ..Default::default()
                };
                let snap = self.engine().config_snapshot();
                if let Ok(pool) = snap.resolve_authorized_pool(origin_pool_id.as_str(), &scope) {
                    if !pool_chain_supports_model_family(
                        &snap,
                        pool,
                        &scope,
                        effective_family,
                        self.fleet_store().as_ref(),
                    ) {
                        let (code, message) = if effective_family == ModelFamily::Gemini
                            && key_cat != "api"
                            && is_native_gemini_endpoint
                        {
                            (
                                CompactString::const_new("gemini_key_required"),
                                format!("Pool '{}' does not provide Gemini access", origin_pool_id),
                            )
                        } else {
                            let family_label = match effective_family {
                                ModelFamily::Claude => "anthropic",
                                ModelFamily::Openai => "openai",
                                ModelFamily::Gemini => "gemini",
                                ModelFamily::Other => "requested",
                            };
                            (
                                CompactString::const_new("pool_unavailable"),
                                format!(
                                    "Pool '{}' has no enabled members for {family_label} models",
                                    origin_pool_id
                                ),
                            )
                        };
                        let err = CanonicalStreamError {
                            code,
                            message,
                            status: 403,
                            retryable: false,
                            is_context_length_exceeded: false,
                        };
                        return Ok(PreDispatchIngressOutcome::ShortCircuit(
                            UnifiedExecutionOutcome::Immediate(write_error_as(inbound_proto, &err)),
                        ));
                    }
                }
            }
        }

        let mut effective_device_id = ctx.device_id.clone();
        if effective_device_id.is_none() {
            if let Some(raw_json) = get_raw_body_json() {
                if let Some(dev) = extract_device_id_from_body(Some(raw_json.as_ref())) {
                    effective_device_id = Some(CompactString::from(dev));
                }
            }
        }
        let mut machine_id = None;
        if model_family == ModelFamily::Openai {
            let identity = crate::CodexInboundIdentity::resolve(
                &ctx.headers,
                parsed_inbound.raw_json().unwrap_or(&Value::Null),
                effective_device_id.as_deref(),
            );
            effective_device_id = identity.device_id;
            machine_id = identity.machine_id;
        }

        // Verify the snapshot before restoring any part of the previous turn.
        let (eff_body, outer_body) = gateway_proto::session_identity::unwrap_ws_response_envelope(
            parsed_inbound.raw_json().unwrap_or(&Value::Null),
        );
        let previous_id = eff_body
            .get("previous_response_id")
            .or_else(|| outer_body.and_then(|o| o.get("previous_response_id")))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let has_raw_previous_id = previous_id.is_some();
        let previous_metadata =
            ws_replay.or_else(|| previous_id.and_then(|id| self.previous_responses().metadata(id)));
        let codex_subscription =
            model_family == ModelFamily::Openai && !prefer_virtual_api_pool && key_cat != "api";
        let unpinned_miss = codex_subscription
            && has_raw_previous_id
            && previous_metadata.is_none()
            && !panel_diagnostics
            && ctx.api_key.allowed_vms.len() != 1;
        if unpinned_miss
            || previous_id.is_some_and(|id| {
                id.starts_with(super::PreviousResponseStore::WS_WARMUP_PREFIX)
                    && !self.previous_responses().contains_fresh(id)
            })
            || previous_metadata.as_ref().is_some_and(|meta| {
                !meta.matches_owner(&ctx.api_key.id, |id| {
                    self.fleet_store().get_vm(id)?.account_id.clone()
                })
            })
        {
            return Ok(PreDispatchIngressOutcome::ShortCircuit(
                super::previous_response_not_found(inbound_proto),
            ));
        }

        // A Gemini model switched off in the panel never reaches a Google account. API endpoints
        // are not covered by that switch, so a key that can reach one keeps the model there.
        // An API key starts from its virtual pool of endpoints, unless it is bound to a pool of its
        // own: that one may hold Google accounts.
        let mut exclude_gemini_accounts = false;
        if matches!(model_family, ModelFamily::Gemini | ModelFamily::Other)
            && (explicit_pool.is_some() || (key_cat != "api" && !prefer_virtual_api_pool))
            && let Some(err) = self.gemini_model_disabled_error(effective_routing_model)
        {
            let (accounts, others) = self.gemini_backends(
                ctx,
                inbound_proto,
                model_family,
                effective_routing_model,
                &origin_pool_id,
                &resource_nodes,
                panel_diagnostics,
            );
            let others = others
                && gemini_transport_override != Some(GeminiTransportOverride::GoogleAiPlanOnly);
            if !others && (accounts || (model_family == ModelFamily::Gemini && key_cat != "api")) {
                return Ok(PreDispatchIngressOutcome::ShortCircuit(
                    UnifiedExecutionOutcome::Immediate(write_error_as(inbound_proto, &err)),
                ));
            }
            exclude_gemini_accounts = true;
        }

        // A disabled legacy converter must reject even a probe-shaped prompt.
        let conversion_disabled = crate::routing_gates::is_codex_completion(ctx, model_family)
            && !crate::routing_gates::codex_conversion_enabled(
                &routing_snap.raw,
                "openai.completions",
            );
        // Step 1c1d: Probe hard-block guard (`health_probe.block`) + cached health-probe
        // short-circuit (`health_probe.cache_default`), executed BEFORE routing gates and
        // scheduler lease acquisition so probes never touch upstream accounts, while
        // requiring model authorization (`allows_model`) upfront so disallowed models still
        // receive the canonical model authorization error instead of a probe-block 403.
        let model_allowed_for_probe = ctx.api_key.allows_model(&facts.requested_model);
        let need_probe_eval = !panel_diagnostics
            && previous_metadata.is_none()
            && model_allowed_for_probe
            && (hp_cfg.block.enabled
                || (!conversion_disabled
                    && hp_cfg.cache_default.enabled
                    && hp_cfg.intercept_unofficial));
        if need_probe_eval {
            let mut official_for_probe =
                matches!(facts.client_origin, ClientOrigin::OfficialClaudeCode { .. })
                    .then_some(true);
            let mut is_claude_desktop_probe = false;
            let mut device_for_probe = effective_device_id.clone();
            if ctx.endpoint_kind == InboundEndpointKind::AnthropicMessages {
                if let Some(raw_json) = parsed_inbound.raw_json().filter(|v| v.is_object()) {
                    match evaluate_inbound_gates_from_parts(
                        &ctx.headers,
                        ctx.raw_body.as_ref(),
                        raw_json,
                        &routing_snap.raw,
                        false,
                        None,
                    ) {
                        InboundGateOutcome::Allowed { verdict, .. } => {
                            if device_for_probe.is_none() {
                                if let Some(ref uid) = verdict.user_id {
                                    if !uid.device_id.is_empty() {
                                        device_for_probe =
                                            Some(CompactString::from(uid.device_id.as_str()));
                                    }
                                }
                            }
                            if verdict.official {
                                official_for_probe = Some(true);
                            }
                        }
                        InboundGateOutcome::ClaudeDesktopProbe => {
                            is_claude_desktop_probe = true;
                        }
                        _ => {}
                    }
                }
            }
            if hp_cfg.block.enabled && !is_claude_desktop_probe {
                if let Some(outcome) = self.try_block_probe(
                    ctx,
                    &parsed_inbound,
                    &facts,
                    log_cfg,
                    device_for_probe.as_deref(),
                    &hp_cfg,
                    official_for_probe,
                    started_at,
                ) {
                    return Ok(PreDispatchIngressOutcome::ShortCircuit(outcome));
                }
            }
            if !conversion_disabled
                && hp_cfg.cache_default.enabled
                && hp_cfg.intercept_unofficial
                && ctx.api_key.allows_model(&facts.requested_model)
            {
                if let Some(outcome) = self.try_short_circuit_health_probe(
                    ctx,
                    &parsed_inbound,
                    &facts,
                    log_cfg,
                    device_for_probe.as_deref(),
                    &routing_snap.raw,
                    official_for_probe,
                    started_at,
                ) {
                    return Ok(PreDispatchIngressOutcome::ShortCircuit(outcome));
                }
            }
        }

        // Step 1c1c: Enforce live `routing.codex.{enabled, protocols, convert, clients}` and
        // `routing.gemini.{enabled, protocols}` policy gates (`handle-codex.mjs:860-904`,
        // `codex-restriction.mjs:11-44`, `gemini/routes.mjs:7054`).
        // Standalone Google AI Plan access point works even when CRAGGemini (`routing.gemini.enabled`) is off.
        if gemini_transport_override != Some(GeminiTransportOverride::GoogleAiPlanOnly) {
            if let Err(err) = crate::routing_gates::request_gate(
                ctx,
                model_family,
                origin_pool_id.as_str(),
                panel_diagnostics,
                &routing_snap.raw,
            ) {
                return Ok(PreDispatchIngressOutcome::ShortCircuit(
                    UnifiedExecutionOutcome::Immediate(write_error_as(inbound_proto, &err)),
                ));
            }
        }

        // Step 1c1e: Enforce `gpt_model_policy.image_tools` on Codex requests carrying an
        // `image_generation` / `image_gen` builtin tool (`handle-codex.mjs:456-464, 920-932`),
        // including continuation turns that omit `tools` and inherit them from `PreviousResponseStore`.
        if codex_subscription {
            if let Some(raw_json) = parsed_inbound.raw_json().filter(|v| v.is_object()) {
                let mut image_tool_models =
                    gateway_ir::collect_image_generation_tool_models(raw_json);
                if raw_json.get("tools").is_none() {
                    if let Some(prev_id) = raw_json
                        .get("previous_response_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| is_valid_previous_response_id(s))
                    {
                        image_tool_models
                            .extend(self.previous_responses().lookup_image_tool_models(prev_id));
                    }
                }
                let known_models: Vec<String> = image_tool_models
                    .into_iter()
                    .filter(|m| gateway_ir::canonical_image_tool_model(m).is_some())
                    .collect();
                if !known_models.is_empty() {
                    let gpt_policy = match self
                        .auth_store()
                        .read_setting_json("gpt_model_policy")
                        .await
                    {
                        Ok(val) => val,
                        Err(err) => {
                            tracing::warn!(
                                error = %err,
                                "failed to read gpt_model_policy for image_generation tool check; failing open"
                            );
                            None
                        }
                    };
                    if let Some(disabled_model) = known_models.into_iter().find(|m| {
                        gateway_ir::is_image_tool_model_enabled(gpt_policy.as_ref(), m)
                            == Some(false)
                    }) {
                        let err = CanonicalStreamError {
                            code: CompactString::const_new("model_disabled"),
                            message: format!(
                                "image_generation model '{disabled_model}' is disabled by gateway GPT model policy"
                            ),
                            status: 400,
                            retryable: false,
                            is_context_length_exceeded: false,
                        };
                        return Ok(PreDispatchIngressOutcome::ShortCircuit(
                            UnifiedExecutionOutcome::Immediate(write_error_as(inbound_proto, &err)),
                        ));
                    }
                }
            }
        }

        // Step 1c2: Inbound dual-gates (`vm2-admission`: Sub2 HMAC+nonce relay, per-pool
        // `claude_client_policy`, `ClaudeDesktopProbe`, `BlockedClient`, `claude_code_only`)
        // across BOTH `/v1/messages` AND `/v1/messages/count_tokens` (+ cross-protocol checks),
        // honoring `#3141` `panelDiagnostics` master-pin bypass and Gemini-scoped key delegation!
        let is_master_admission_key = ctx.api_key.is_master_session()
            || ctx.api_key.role.eq_ignore_ascii_case("master")
            || ctx.api_key.id == "__master__";
        if matches!(
            ctx.endpoint_kind,
            InboundEndpointKind::AnthropicMessages | InboundEndpointKind::AnthropicCountTokens
        ) && !panel_diagnostics
        {
            let is_count = ctx.endpoint_kind == InboundEndpointKind::AnthropicCountTokens;
            if let Some(raw_json) = parsed_inbound.raw_json().filter(|v| v.is_object()) {
                let raw_model = raw_json.get("model").and_then(Value::as_str).unwrap_or("");
                let vm2_admission =
                    self.pre_dispatch()
                        .evaluate_claude_admission(&ClaudeAdmissionCheck {
                            headers: &ctx.headers,
                            body: raw_json,
                            raw_body: ctx.raw_body.as_ref(),
                            method: ctx.method.as_str(),
                            path: ctx.path.as_str(),
                            routing_raw: &routing_snap.raw,
                            is_master_key: is_master_admission_key,
                            resolved_pool_id: Some(origin_pool_id.as_str()),
                            is_anthropic_model: model_family == ModelFamily::Claude,
                            is_count_tokens: is_count,
                            panel_diagnostics,
                            request_id: ctx.request_id.as_str(),
                        });
                match vm2_admission {
                    ClaudeAdmissionOutcome::DesktopProbeAck { body } => {
                        let rendered = RenderedClientResponse::json(
                            StatusCode::OK,
                            Bytes::from(serde_json::to_vec(&body).unwrap_or_default()),
                        );
                        self.record_inbound_gate_log(
                            ctx,
                            &facts,
                            log_cfg,
                            effective_device_id.as_deref(),
                            started_at,
                            raw_json,
                            &rendered,
                            UsageLogRow {
                                final_state: Some("verified".to_owned()),
                                via: Some("desktop-connection-probe".to_owned()),
                                attempt_count: Some(0),
                                stop_reason: Some("end_turn".to_owned()),
                                ..UsageLogRow::default()
                            },
                        );
                        return Ok(PreDispatchIngressOutcome::ShortCircuit(
                            UnifiedExecutionOutcome::Immediate(rendered),
                        ));
                    }
                    ClaudeAdmissionOutcome::Rejected {
                        http_status,
                        code,
                        message,
                        body,
                        final_state,
                        relay_reject,
                    } => {
                        let status =
                            StatusCode::from_u16(http_status).unwrap_or(StatusCode::FORBIDDEN);
                        let rendered = RenderedClientResponse::json(
                            status,
                            Bytes::from(serde_json::to_vec(&body).unwrap_or_default()),
                        );
                        self.record_inbound_gate_log(
                            ctx,
                            &facts,
                            log_cfg,
                            effective_device_id.as_deref(),
                            started_at,
                            raw_json,
                            &rendered,
                            UsageLogRow {
                                final_state: Some(final_state.to_owned()),
                                error_code: Some(code.to_string()),
                                error_message: Some(message),
                                error_details: relay_reject
                                    .map(|r| json!({ "relay_reject": r }).to_string())
                                    .or_else(|| {
                                        (code == "client_version_outdated")
                                            .then(|| body.pointer("/error/details"))
                                            .flatten()
                                            .map(Value::to_string)
                                    }),
                                ..UsageLogRow::default()
                            },
                        );
                        return Ok(PreDispatchIngressOutcome::ShortCircuit(
                            UnifiedExecutionOutcome::Immediate(rendered),
                        ));
                    }
                    ClaudeAdmissionOutcome::Allowed { client_class, .. } => {
                        if matches!(
                            client_class,
                            Some(ClientClass::ClaudeCode | ClientClass::ClaudeDesktop)
                        ) {
                            facts.client_origin = ClientOrigin::OfficialClaudeCode {
                                tier: OfficialCcOriginTier::OfficialDirect,
                                version: None,
                            };
                        }
                        // Authoritative admission already passed (including per-pool overrides,
                        // Sub2 HMAC relay, and OMP). Inspect legacy classifier only for Desktop
                        // probe ack (when policy is off) and OfficialCC tier / device metadata.
                        match evaluate_inbound_gates_from_parts(
                            &ctx.headers,
                            ctx.raw_body.as_ref(),
                            raw_json,
                            &routing_snap.raw,
                            is_count,
                            None,
                        ) {
                            InboundGateOutcome::ClaudeDesktopProbe
                                if model_family == ModelFamily::Claude =>
                            {
                                let body = Bytes::from(
                                    serde_json::to_vec(&json!({
                                        "id": format!("msg_probe_{}", ctx.request_id),
                                        "type": "message",
                                        "role": "assistant",
                                        "model": raw_model,
                                        "content": [{ "type": "text", "text": "OK" }],
                                        "stop_reason": "end_turn",
                                        "stop_sequence": null,
                                        "usage": { "input_tokens": 0, "output_tokens": 0 }
                                    }))
                                    .unwrap_or_default(),
                                );
                                let rendered = RenderedClientResponse::json(StatusCode::OK, body);
                                self.record_inbound_gate_log(
                                    ctx,
                                    &facts,
                                    log_cfg,
                                    effective_device_id.as_deref(),
                                    started_at,
                                    raw_json,
                                    &rendered,
                                    UsageLogRow {
                                        final_state: Some("verified".to_owned()),
                                        via: Some("desktop-connection-probe".to_owned()),
                                        attempt_count: Some(0),
                                        stop_reason: Some("end_turn".to_owned()),
                                        ..UsageLogRow::default()
                                    },
                                );
                                return Ok(PreDispatchIngressOutcome::ShortCircuit(
                                    UnifiedExecutionOutcome::Immediate(rendered),
                                ));
                            }
                            InboundGateOutcome::Allowed { verdict, .. }
                            | InboundGateOutcome::ClaudeCodeOnlyRejected { verdict } => {
                                if effective_device_id.is_none() {
                                    if let Some(ref uid) = verdict.user_id {
                                        if !uid.device_id.is_empty() {
                                            effective_device_id =
                                                Some(CompactString::from(uid.device_id.as_str()));
                                        }
                                    }
                                }
                                if verdict.official {
                                    let ir_tier = match verdict.tier {
                                        OfficialCcTier::OfficialAuxiliary => {
                                            OfficialCcOriginTier::OfficialAuxiliary
                                        }
                                        OfficialCcTier::OfficialProxied => {
                                            OfficialCcOriginTier::OfficialProxied
                                        }
                                        _ => OfficialCcOriginTier::OfficialDirect,
                                    };
                                    facts.client_origin = ClientOrigin::OfficialClaudeCode {
                                        tier: ir_tier,
                                        version: None,
                                    };
                                }
                            }
                            _ => {}
                        }
                    }
                    ClaudeAdmissionOutcome::NotApplicable => {
                        match evaluate_inbound_gates_from_parts(
                            &ctx.headers,
                            ctx.raw_body.as_ref(),
                            raw_json,
                            &routing_snap.raw,
                            is_count,
                            None,
                        ) {
                            InboundGateOutcome::BlockedClient(blocked) => {
                                let body = Bytes::from(
                                    serde_json::to_vec(&json!({
                                        "type": "error",
                                        "error": {
                                            "type": "permission_error",
                                            "code": "client_blocked",
                                            "message": format!("Client {} is not allowed", blocked.label),
                                        }
                                    }))
                                    .unwrap_or_default(),
                                );
                                let rendered =
                                    RenderedClientResponse::json(StatusCode::FORBIDDEN, body);
                                self.record_inbound_gate_log(
                                    ctx,
                                    &facts,
                                    log_cfg,
                                    effective_device_id.as_deref(),
                                    started_at,
                                    raw_json,
                                    &rendered,
                                    UsageLogRow {
                                        final_state: Some("client_blocked".to_owned()),
                                        error_code: Some("client_blocked".to_owned()),
                                        error_message: Some(format!(
                                            "当前不支持 {} 客户端调用 Claude 模型。",
                                            blocked.label
                                        )),
                                        ..UsageLogRow::default()
                                    },
                                );
                                return Ok(PreDispatchIngressOutcome::ShortCircuit(
                                    UnifiedExecutionOutcome::Immediate(rendered),
                                ));
                            }
                            InboundGateOutcome::ClaudeDesktopProbe
                                if model_family == ModelFamily::Claude =>
                            {
                                let body = Bytes::from(
                                    serde_json::to_vec(&json!({
                                        "id": format!("msg_probe_{}", ctx.request_id),
                                        "type": "message",
                                        "role": "assistant",
                                        "model": raw_model,
                                        "content": [{ "type": "text", "text": "OK" }],
                                        "stop_reason": "end_turn",
                                        "stop_sequence": null,
                                        "usage": { "input_tokens": 0, "output_tokens": 0 }
                                    }))
                                    .unwrap_or_default(),
                                );
                                let rendered = RenderedClientResponse::json(StatusCode::OK, body);
                                self.record_inbound_gate_log(
                                    ctx,
                                    &facts,
                                    log_cfg,
                                    effective_device_id.as_deref(),
                                    started_at,
                                    raw_json,
                                    &rendered,
                                    UsageLogRow {
                                        final_state: Some("verified".to_owned()),
                                        via: Some("desktop-connection-probe".to_owned()),
                                        attempt_count: Some(0),
                                        stop_reason: Some("end_turn".to_owned()),
                                        ..UsageLogRow::default()
                                    },
                                );
                                return Ok(PreDispatchIngressOutcome::ShortCircuit(
                                    UnifiedExecutionOutcome::Immediate(rendered),
                                ));
                            }
                            InboundGateOutcome::ClaudeCodeOnlyRejected { verdict }
                                if model_family == ModelFamily::Claude =>
                            {
                                let body = Bytes::from(
                                    serde_json::to_vec(&json!({
                                        "type": "error",
                                        "error": {
                                            "type": "permission_error",
                                            "code": "claude_code_only",
                                            "message": "Only official Claude Code clients are allowed",
                                        }
                                    }))
                                    .unwrap_or_default(),
                                );
                                let rendered =
                                    RenderedClientResponse::json(StatusCode::FORBIDDEN, body);
                                self.record_inbound_gate_log(
                                    ctx,
                                    &facts,
                                    log_cfg,
                                    effective_device_id.as_deref(),
                                    started_at,
                                    raw_json,
                                    &rendered,
                                    UsageLogRow {
                                        final_state: Some("claude_code_only".to_owned()),
                                        error_code: Some("claude_code_only".to_owned()),
                                        error_message: Some(
                                            "当前仅允许官方 Claude Code 客户端调用 Claude 模型。请使用 Claude 官方客户端。"
                                                .to_owned(),
                                        ),
                                        error_details: Some(
                                            json!({ "fail_reasons": verdict.fail_reasons })
                                                .to_string(),
                                        ),
                                        ..UsageLogRow::default()
                                    },
                                );
                                return Ok(PreDispatchIngressOutcome::ShortCircuit(
                                    UnifiedExecutionOutcome::Immediate(rendered),
                                ));
                            }
                            InboundGateOutcome::Allowed { verdict, .. } => {
                                if effective_device_id.is_none() {
                                    if let Some(ref uid) = verdict.user_id {
                                        if !uid.device_id.is_empty() {
                                            effective_device_id =
                                                Some(CompactString::from(uid.device_id.as_str()));
                                        }
                                    }
                                }
                                if verdict.official {
                                    let ir_tier = match verdict.tier {
                                        OfficialCcTier::OfficialAuxiliary => {
                                            OfficialCcOriginTier::OfficialAuxiliary
                                        }
                                        OfficialCcTier::OfficialProxied => {
                                            OfficialCcOriginTier::OfficialProxied
                                        }
                                        _ => OfficialCcOriginTier::OfficialDirect,
                                    };
                                    facts.client_origin = ClientOrigin::OfficialClaudeCode {
                                        tier: ir_tier,
                                        version: None,
                                    };
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        } else if !panel_diagnostics {
            let raw_json_opt = get_raw_body_json();
            let vm2_cross = self
                .pre_dispatch()
                .evaluate_claude_admission(&ClaudeAdmissionCheck {
                    headers: &ctx.headers,
                    body: raw_json_opt.as_deref().unwrap_or(&Value::Null),
                    raw_body: ctx.raw_body.as_ref(),
                    method: ctx.method.as_str(),
                    path: ctx.path.as_str(),
                    routing_raw: &routing_snap.raw,
                    is_master_key: is_master_admission_key,
                    resolved_pool_id: Some(origin_pool_id.as_str()),
                    is_anthropic_model: model_family == ModelFamily::Claude,
                    is_count_tokens: false,
                    panel_diagnostics,
                    request_id: ctx.request_id.as_str(),
                });
            match vm2_cross {
                ClaudeAdmissionOutcome::Rejected {
                    http_status,
                    code,
                    message,
                    ..
                } => {
                    let err = CanonicalStreamError {
                        code,
                        message,
                        status: http_status,
                        retryable: false,
                        is_context_length_exceeded: false,
                    };
                    return Ok(PreDispatchIngressOutcome::ShortCircuit(
                        UnifiedExecutionOutcome::Immediate(write_error_as(inbound_proto, &err)),
                    ));
                }
                ClaudeAdmissionOutcome::Allowed { .. }
                | ClaudeAdmissionOutcome::DesktopProbeAck { .. } => {}
                ClaudeAdmissionOutcome::NotApplicable => {
                    if let Some(ref raw_json) = raw_json_opt {
                        if let Some(blocked) = blocked_client_for(raw_json, &routing_snap.raw) {
                            let err = CanonicalStreamError {
                                code: CompactString::const_new("client_blocked"),
                                message: format!("Client {} is not allowed", blocked.label),
                                status: 403,
                                retryable: false,
                                is_context_length_exceeded: false,
                            };
                            return Ok(PreDispatchIngressOutcome::ShortCircuit(
                                UnifiedExecutionOutcome::Immediate(write_error_as(
                                    inbound_proto,
                                    &err,
                                )),
                            ));
                        }
                    }
                    if model_family == ModelFamily::Claude
                        && claude_code_only_from_routing(&routing_snap.raw)
                    {
                        let err = CanonicalStreamError {
                            code: CompactString::const_new("claude_code_only"),
                            message: "Only official Claude Code clients are allowed".to_owned(),
                            status: 403,
                            retryable: false,
                            is_context_length_exceeded: false,
                        };
                        return Ok(PreDispatchIngressOutcome::ShortCircuit(
                            UnifiedExecutionOutcome::Immediate(write_error_as(inbound_proto, &err)),
                        ));
                    }
                }
            }
        }

        // Step 1c2b: Fallback health-probe short-circuit for non-default paths.
        if !panel_diagnostics && previous_metadata.is_none() {
            let official_traffic =
                matches!(facts.client_origin, ClientOrigin::OfficialClaudeCode { .. })
                    .then_some(true);
            if let Some(outcome) = self.try_short_circuit_health_probe(
                ctx,
                &parsed_inbound,
                &facts,
                log_cfg,
                effective_device_id.as_deref(),
                &routing_snap.raw,
                official_traffic,
                started_at,
            ) {
                return Ok(PreDispatchIngressOutcome::ShortCircuit(outcome));
            }
        }

        // Step 1c3: Anthropic `warmup-intercept` short-circuit (`src/lib/protocol/warmup-intercept.mjs`).
        // Answers warmup / title / haiku-ping probes before account selection without consuming a slot or quota.
        if ctx.endpoint_kind == InboundEndpointKind::AnthropicMessages
            && model_family != ModelFamily::Openai
            && !prefer_virtual_api_pool
            && key_cat != "api"
            && routing_snap
                .raw
                .get("health_probe")
                .and_then(|hp| hp.get("intercept_warmup"))
                .and_then(Value::as_bool)
                != Some(false)
        {
            if let Some(raw_json) = get_raw_body_json() {
                let verified_official =
                    matches!(facts.client_origin, ClientOrigin::OfficialClaudeCode { .. });
                if let Some(warmup_kind) = detect_warmup_intercept(&raw_json, verified_official) {
                    let rendered = if facts.stream {
                        let sse = format_warmup_sse(warmup_kind, &facts.requested_model);
                        let mut headers = http::HeaderMap::new();
                        headers.insert(
                            http::header::CONTENT_TYPE,
                            http::HeaderValue::from_static("text/event-stream; charset=utf-8"),
                        );
                        headers.insert(
                            http::header::CACHE_CONTROL,
                            http::HeaderValue::from_static("no-cache"),
                        );
                        headers.insert(
                            http::header::CONNECTION,
                            http::HeaderValue::from_static("keep-alive"),
                        );
                        RenderedClientResponse {
                            status: StatusCode::OK,
                            headers,
                            body: Bytes::from(sse.into_bytes()),
                        }
                    } else {
                        let mock = warmup_mock_message(warmup_kind, &facts.requested_model);
                        let body = Bytes::from(serde_json::to_vec(&mock).unwrap_or_default());
                        RenderedClientResponse::json(StatusCode::OK, body)
                    };
                    self.record_short_circuit_usage_log(
                        ctx,
                        &facts,
                        log_cfg,
                        effective_device_id.as_deref(),
                        "warmup-intercept",
                        10,
                        warmup_kind.mock_output_tokens() as i64,
                        started_at,
                        &raw_json,
                        Some(&rendered),
                    );
                    return Ok(PreDispatchIngressOutcome::ShortCircuit(
                        UnifiedExecutionOutcome::Immediate(rendered),
                    ));
                }
            }
        }

        // Step 1d: Unified `resolveSchedulerIdentity` across ALL protocols (Anthropic, OpenAI, Gemini)
        // + `#3111` stateless `gemfp_<24hex>` strictly for Gemini refusal-guard ban keys +
        // live `UnifiedInflightGuard` (`routing` phase) + zero-slot-hold `PreDispatchGate`!
        let inbound_body_json_arc = get_raw_body_json();
        let inbound_body_json: &Value = inbound_body_json_arc.as_deref().unwrap_or(&Value::Null);
        let caller_identity = (ctx.endpoint_kind == InboundEndpointKind::AnthropicMessages)
            .then(|| Arc::new(CcIdentity::capture(inbound_body_json, &ctx.headers)));
        let protocol = ctx.endpoint_kind.wire_protocol();
        let inbound_parent_session_id = match protocol {
            WireProtocol::Anthropic if !facts.client_origin.is_verified_official_cc() => None,
            _ => extract_inbound_parent_session_id(
                &ctx.headers,
                inbound_body_json,
                protocol,
                facts.session_key.as_deref().unwrap_or_default(),
            ),
        };
        let is_anthropic_count_tokens =
            ctx.endpoint_kind == InboundEndpointKind::AnthropicCountTokens;
        let machine_id = machine_id.or_else(|| effective_device_id.clone());
        let sched_identity = resolve_unified_scheduler_identity(
            ctx,
            &facts,
            &origin_pool_id,
            machine_id.as_ref(),
            inbound_body_json,
            inbound_parent_session_id.as_ref(),
            is_anthropic_count_tokens,
        );
        let mut effective_pre_session_id = sched_identity.effective_pre_session_id;
        let mut effective_legacy_session_id = sched_identity.legacy_session_id;
        let effective_client_session_id: Option<String> = sched_identity
            .audit_session_id
            .as_ref()
            .map(|s| s.to_string())
            .or_else(|| facts.session_key.clone());
        let mut effective_session_id_source = sched_identity.session_id_source;
        let mut effective_parent_session_id = sched_identity.parent_session_id;
        let mut is_ephemeral_probe = sched_identity.is_ephemeral_probe;
        let mut has_stable_scheduler_session = sched_identity.has_stable_session;
        // Collapse `resp_1 -> resp_2 -> resp_3` `previous_response_id` chains back to the root session.
        // A child thread's continuation may drop its markers and present only the root it
        // belongs to (guardian keeps a `guardian:<root>` cache key but still sends the root
        // `session-id`); the owner-checked response restores the whole child identity.
        if let Some(meta) = previous_metadata.as_ref()
            && let Some(root_sid) = meta.root_session_id.as_ref()
            && (previous_id.is_none()
                || (effective_session_id_source.as_deref() == Some("explicit")
                    && ((previous_id == effective_pre_session_id.as_deref()
                        && previous_id.is_some_and(is_valid_previous_response_id))
                        || meta.subagent_parent.as_ref().is_some_and(|parent| {
                            Some(parent) == effective_pre_session_id.as_ref()
                                || Some(parent.as_str())
                                    == gateway_proto::session_identity::codex_root_session_id(
                                        &ctx.headers,
                                        eff_body,
                                        outer_body,
                                    )
                        }))))
        {
            effective_pre_session_id = Some(root_sid.clone());
            // The chain keeps the identity it was recorded with, child or not.
            if let Some(parent) = meta.subagent_parent.as_ref() {
                effective_session_id_source = Some(CompactString::const_new("subagent"));
                effective_parent_session_id = Some(parent.clone());
            } else if effective_session_id_source.as_deref() == Some("subagent") {
                effective_session_id_source = Some(CompactString::const_new("explicit"));
                effective_parent_session_id = None;
            }
        }
        // Resolve Gemini tool-continuation binding BEFORE `AcquireRequest` so tool-result
        // turns reuse the bound sticky `session_id` and stay on the same CRAGGemini account.
        let is_pre_gemini_compact = ctx.endpoint_kind
            == InboundEndpointKind::OpenAiResponsesCompact
            || has_compact_header(&ctx.headers);
        let (continuation_call_ids, claude_trailing_tool_ids, trailing_tool_result_count) =
            if model_family == ModelFamily::Gemini && !is_pre_gemini_compact {
                let (ids, count) =
                    extract_trailing_tool_result_call_ids(inbound_proto, inbound_body_json);
                (ids, Vec::new(), count)
            } else if model_family == ModelFamily::Claude {
                let (ids, count) =
                    extract_trailing_tool_result_call_ids(inbound_proto, inbound_body_json);
                (Vec::new(), ids, count)
            } else {
                (Vec::new(), Vec::new(), 0)
            };
        let has_trailing_tool_results = trailing_tool_result_count > 0;

        // Local pre-dispatch >1,000,000 token context length guard for Claude/Anthropic requests
        // (runs BEFORE scheduling/upstream dispatch so >1M requests never burn account quota or
        // trigger upstream 400s on Claude OAuth accounts).
        if model_family == ModelFamily::Claude
            && !panel_diagnostics
            && !ctx.endpoint_kind.is_count_tokens()
        {
            let max_ctx_tokens = resolve_anthropic_max_context_tokens(&routing_snap.raw);
            let fast_skip_bytes = max_ctx_tokens.saturating_mul(3) / 2;
            if max_ctx_tokens > 0 && (ctx.raw_body.len() as u64) >= fast_skip_bytes {
                let estimated = estimate_anthropic_context_tokens_conservative(
                    inbound_body_json,
                    max_ctx_tokens,
                );
                if estimated > max_ctx_tokens {
                    let message = format!(
                        "prompt is too long: estimated {estimated} tokens > {max_ctx_tokens} maximum"
                    );
                    let err = CanonicalStreamError {
                        code: CompactString::const_new("context_length_exceeded"),
                        message: message.clone(),
                        status: 400,
                        retryable: false,
                        is_context_length_exceeded: true,
                    };
                    let rendered = with_no_retry_header(write_error_as(inbound_proto, &err));
                    self.record_inbound_gate_log(
                        ctx,
                        &facts,
                        log_cfg,
                        effective_device_id.as_deref(),
                        started_at,
                        inbound_body_json,
                        &rendered,
                        UsageLogRow {
                            final_state: Some("context_length_exceeded".to_owned()),
                            error_code: Some("context_length_exceeded".to_owned()),
                            error_message: Some(message),
                            error_details: Some(
                                json!({
                                    "estimated_tokens": estimated,
                                    "max_context_tokens": max_ctx_tokens,
                                    "raw_body_bytes": ctx.raw_body.len(),
                                })
                                .to_string(),
                            ),
                            ..UsageLogRow::default()
                        },
                    );
                    return Ok(PreDispatchIngressOutcome::ShortCircuit(
                        UnifiedExecutionOutcome::Immediate(rendered),
                    ));
                }
            }
        }

        // Local circuit-breaker for non-authorized Claude tool continuations (stops client retry
        // storms after a refusal / non-tool stop or `"provider stop did not authorize tool continuation"`
        // 400 before spamming CRAG / Anthropic; normal non-tool-result user turns remain unaffected).
        if model_family == ModelFamily::Claude
            && !panel_diagnostics
            && !ctx.endpoint_kind.is_count_tokens()
            && has_trailing_tool_results
        {
            let cont_scope = tool_continuation_session_scope(
                ctx.api_key.id.as_str(),
                effective_pre_session_id.as_deref(),
                facts.session_key.as_deref(),
            );
            if let Some(block_reason) = self.non_resumable_tool_continuations().check_blocked(
                ctx.api_key.id.as_str(),
                cont_scope.as_deref(),
                &claude_trailing_tool_ids,
            ) {
                let (message, details) = match &block_reason {
                    ToolContinuationBlockReason::NonResumableToolId { tool_use_id } => (
                        format!(
                            "tool continuation blocked: previous provider stop did not authorize tool continuation for `{tool_use_id}`; start a new user turn instead of retrying tool_result"
                        ),
                        json!({
                            "reason": "non_resumable_tool_use_id",
                            "tool_use_id": tool_use_id,
                        }),
                    ),
                    ToolContinuationBlockReason::SessionCircuitOpen { retry_after_sec } => (
                        format!(
                            "tool continuation blocked: repeated unauthorized tool continuation attempts in this session; start a new user turn or retry after {retry_after_sec}s"
                        ),
                        json!({
                            "reason": "session_tool_continuation_circuit_open",
                            "retry_after_sec": retry_after_sec,
                        }),
                    ),
                };
                let err = CanonicalStreamError {
                    code: CompactString::const_new("tool_continuation_not_authorized"),
                    message: message.clone(),
                    status: 400,
                    retryable: false,
                    is_context_length_exceeded: false,
                };
                let rendered = with_no_retry_header(write_error_as(inbound_proto, &err));
                self.record_inbound_gate_log(
                    ctx,
                    &facts,
                    log_cfg,
                    effective_device_id.as_deref(),
                    started_at,
                    inbound_body_json,
                    &rendered,
                    UsageLogRow {
                        final_state: Some("tool_continuation_blocked".to_owned()),
                        error_code: Some("tool_continuation_not_authorized".to_owned()),
                        error_message: Some(message),
                        error_details: Some(details.to_string()),
                        ..UsageLogRow::default()
                    },
                );
                return Ok(PreDispatchIngressOutcome::ShortCircuit(
                    UnifiedExecutionOutcome::Immediate(rendered),
                ));
            }
        }
        let raw_direct_continuation = if !continuation_call_ids.is_empty() {
            self.gemini_tool_continuations()
                .resolve_by_call_ids(&continuation_call_ids)
        } else {
            None
        };
        let (direct_continuation_binding, conflicting_continuation_binding) =
            match raw_direct_continuation {
                Some(binding)
                    if continuation_binding_matches_inbound(
                        &binding,
                        &continuation_call_ids,
                        trailing_tool_result_count,
                    ) =>
                {
                    (Some(binding), None)
                }
                Some(conflict) => (None, Some(conflict)),
                None => (None, None),
            };
        if let Some(ref binding) = direct_continuation_binding {
            if let Some(ref sid) = binding.session_id {
                if !sid.is_empty() {
                    effective_pre_session_id = Some(sid.clone());
                    has_stable_scheduler_session = true;
                }
            }
            is_ephemeral_probe = false;
        }

        // Secondary warm-account affinity for Gemini rolling-window / varied-first-user calls that
        // omit an explicit session ID but share a long static systemInstruction (>= 2048 chars).
        // Keeping each call's own derived `session_id` avoids SessionGate FIFO contention while
        // feeding the most recently committed session ID for the same `(api_key, model, sys_fp)`
        // into `legacy_session_id` so the scheduler prefers the warm account when available.
        let gemini_system_prefix_key: Option<(CompactString, CompactString)> = if model_family
            == ModelFamily::Gemini
            && !is_ephemeral_probe
            && !is_pre_gemini_compact
            && direct_continuation_binding.is_none()
            && matches!(
                effective_session_id_source.as_deref(),
                Some("derived_first_turn" | "derived_multi_turn" | "continuity_chain")
            )
            // A shared prompt does not identify a returning session. In balanced
            // pools leave the caller's own v1 fallback intact for sticky migration.
            && self.engine().config_snapshot().get_vendor_pool(&origin_pool_id, model_family)
                .is_some_and(|pool| pool.intra_tier_strategy.canonical() != scheduler_proto::IntraTierStrategy::Balanced)
        {
            gateway_proto::session_identity::static_system_prefix_affinity_key(eff_body).map(
                |sys_fp| {
                    let canon_model = gateway_proto::session_identity::canonical_model_for_session(
                        facts.requested_model.as_str(),
                    );
                    (canon_model, sys_fp)
                },
            )
        } else {
            None
        };
        if let Some((ref canon_model, ref sys_fp)) = gemini_system_prefix_key {
            if let Some(hot_sid) = self.gemini_system_prefix_affinity().lookup(
                ctx.api_key.id.as_str(),
                canon_model.as_str(),
                sys_fp.as_str(),
            ) {
                if effective_pre_session_id.as_ref() != Some(&hot_sid) {
                    effective_legacy_session_id = Some(hot_sid);
                }
            }
        }

        let gemini_prefix_seed = if model_family == ModelFamily::Gemini {
            derive_gemini_prefix_seed_from_json(&ctx.raw_body)
                .unwrap_or_else(|| facts.tail_text_8kb.clone())
        } else {
            String::new()
        };
        let gemini_owner_scope_str = ctx
            .api_key
            .owner_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|o| format!("user:{o}"))
            .or_else(|| {
                ctx.client_ip
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            });
        let gemini_ban_model = if model_family == ModelFamily::Gemini
            && !is_gemini_scope_model(&facts.requested_model)
        {
            let trimmed = facts.requested_model.trim();
            if trimmed.to_ascii_lowercase().starts_with("claude-") {
                format!("anti-{trimmed}")
            } else {
                format!("ag-{trimmed}")
            }
        } else {
            facts.requested_model.clone()
        };
        // Keep `gemfp_<24hex>` strictly for Gemini refusal-guard ban keys (NOT `scheduler_session_id`).
        let gemini_ban_session_id: Option<CompactString> = facts
            .session_key
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(CompactString::from)
            .or_else(|| {
                if model_family == ModelFamily::Gemini {
                    derive_gemini_stateless_session_id(
                        (!ctx.api_key.id.is_empty()).then_some(ctx.api_key.id.as_str()),
                        gemini_owner_scope_str.as_deref(),
                        &gemini_ban_model,
                        Some(ctx.raw_body.as_ref()),
                        &facts.tail_text_8kb,
                    )
                    .map(CompactString::from)
                } else {
                    None
                }
            });
        Ok(PreDispatchIngressOutcome::Continue(Box::new(
            PreDispatchIngressState {
                parsed_inbound,
                facts,
                routing_snap,
                log_cfg,
                panel_diagnostics,
                codex_mapped_model,
                model_family,
                exclude_gemini_accounts,
                gemini_transport_override,
                gap_client,
                gap_config,
                origin_pool_id,
                effective_device_id,
                machine_id,
                inbound_body_json_arc,
                caller_identity,
                is_auxiliary_or_side_call: sched_identity.is_auxiliary_or_side_call,
                previous_metadata,
                has_raw_previous_id,
                effective_pre_session_id,
                effective_legacy_session_id,
                effective_client_session_id,
                effective_session_id_source,
                effective_parent_session_id,
                is_ephemeral_probe,
                has_stable_scheduler_session,
                continuation_call_ids,
                claude_trailing_tool_ids,
                trailing_tool_result_count,
                has_trailing_tool_results,
                direct_continuation_binding,
                conflicting_continuation_binding,
                gemini_prefix_seed,
                gemini_owner_scope_str,
                gemini_ban_model,
                gemini_ban_session_id,
                gemini_system_prefix_key,
            },
        )))
    }

    /// `(Google accounts, anything else)` this Gemini request could be scheduled on.
    #[allow(clippy::too_many_arguments)]
    fn gemini_backends(
        &self,
        ctx: &UnifiedRequestContext,
        inbound_proto: WireProtocol,
        model_family: ModelFamily,
        model: &str,
        origin_pool_id: &PoolId,
        resource_nodes: &[NodeKey],
        panel_diagnostics: bool,
    ) -> (bool, bool) {
        let fleet = self.fleet_store().as_ref();
        let snap = self.engine().config_snapshot();
        let serves = |key: &NodeKey| {
            snap.get_node(key).is_some_and(|node| {
                node.enabled
                    && match node.node_type {
                        NodeType::ApiEndpoint => {
                            fleet.get_api_endpoint(&node.node_id).is_none_or(|ep| {
                                api_endpoint_matches_request(
                                    &ep,
                                    model_family,
                                    Some(inbound_proto),
                                    Some(model),
                                )
                            })
                        }
                        _ => model_family == ModelFamily::Other,
                    }
            })
        };
        let is_account = |key: &NodeKey| key.starts_with("gemini_env:");
        if panel_diagnostics
            && let Some(pin) = resolve_pinned_node_key(&ctx.headers, model_family, fleet)
        {
            return (is_account(&pin), !is_account(&pin));
        }
        if ctx.api_key.has_resource_scope() {
            return (
                resource_nodes.iter().any(is_account),
                resource_nodes.iter().any(|k| !is_account(k) && serves(k)),
            );
        }
        self.pool_backends(
            ctx,
            inbound_proto,
            model_family,
            model,
            origin_pool_id,
            panel_diagnostics,
            &serves,
        )
    }

    /// [`pool_chain_gemini_backends`] with the pools and nodes the acquire request would allow.
    #[allow(clippy::too_many_arguments)]
    fn pool_backends(
        &self,
        ctx: &UnifiedRequestContext,
        inbound_proto: WireProtocol,
        model_family: ModelFamily,
        model: &str,
        origin_pool_id: &PoolId,
        panel_diagnostics: bool,
        serves: &dyn Fn(&NodeKey) -> bool,
    ) -> (bool, bool) {
        let fleet = self.fleet_store().as_ref();
        let snap = self.engine().config_snapshot();
        let (pool_binding_mode, default_pool_id, allowed_pool_ids) =
            ctx.api_key.resolve_scheduler_pool_scope(origin_pool_id);
        // Same rule as the acquire request: a pool-bound key is authorized by its pool alone.
        let allowed = if panel_diagnostics
            || pool_binding_mode == PoolBindingMode::StrictPool
            || !allowed_pool_ids.is_empty()
        {
            Vec::new()
        } else {
            resolve_legacy_allowed_node_keys_for_request(
                &ctx.api_key,
                model_family,
                Some(inbound_proto),
                Some(model),
                fleet,
            )
        };
        let scope = scheduler_proto::ApiKeyScope {
            api_key_id: ctx.api_key.id.clone(),
            pool_binding_mode,
            default_pool_id,
            allowed_pool_ids,
            ..Default::default()
        };
        pool_chain_gemini_backends(&snap, origin_pool_id, &scope, &allowed, serves)
    }

    /// Whether the scheduler could give `node` to this key at all, limits and cooldowns aside.
    fn key_reaches_node(&self, input: &UnifiedLoopPolicyInput<'_>, node: &NodeKey) -> bool {
        let key = &input.ctx.api_key;
        let snap = self.engine().config_snapshot();
        let (owner, strict) = key.resolve_scheduler_owner_scope(false);
        let may_serve = |candidate: &NodeKey| {
            candidate == node
                && snap.get_node(node).is_some_and(|cfg| {
                    let node_owner = cfg.owner_id.as_deref();
                    cfg.enabled && !tenant_owner_mismatch(owner.as_deref(), strict, node_owner)
                })
        };
        let overlay = self.fleet_store().key_scope(key, &snap.raw);
        if overlay.is_some_and(|scope| !scope.nodes.contains(node)) {
            return false;
        }
        if key.has_resource_scope() {
            let requested = input.ctx.headers.get("x-vm2api-pool");
            let requested = requested.and_then(|pool| pool.to_str().ok());
            let family = Some(input.model_family);
            let routes = key.resource_routes(&snap.raw, requested, family, false);
            return routes.iter().flat_map(|r| &r.node_keys).any(may_serve);
        }
        self.pool_backends(
            input.ctx,
            input.inbound_proto,
            input.model_family,
            input.facts.requested_model.as_str(),
            input.origin_pool_id,
            false,
            &may_serve,
        )
        .1
    }

    /// The node for a history whose ciphertext only one account can read. The account comes from
    /// the gateway's own records, never from the client, and only among the nodes this key reaches;
    /// the scheduler still applies every limit and cooldown to it. `None`: any node will do.
    /// `Some(None)`: there is no such node now, so the builder has to refuse a foreign one.
    fn codex_ciphertext_node(
        &self,
        input: &UnifiedLoopPolicyInput<'_>,
        session_id: &CompactString,
        scope: &str,
    ) -> Option<Option<NodeKey>> {
        if input.panel_diagnostics
            || input.inbound_proto != WireProtocol::OpenAiResponses
            || !matches!(input.model_family, ModelFamily::Openai | ModelFamily::Other)
        {
            return None;
        }
        let engine = self.engine();
        // Same account IDs as the attempt's `SlotContext`.
        let account_nodes = || {
            let vms = self.fleet_store().list_vms().into_iter();
            let slots = vms.filter(|vm| vm.node_key.starts_with("codex_vm:"));
            let slots = slots.map(|vm| {
                let account = vm.account_id.as_ref().unwrap_or(&vm.vm_id);
                (vm.node_key.clone(), CompactString::from(account.trim()))
            });
            let endpoints = self.fleet_store().list_api_endpoints().into_iter();
            slots.chain(endpoints.map(|ep| {
                let node = Some(ep.node_key.clone()).filter(|node| !node.is_empty());
                let node = node.unwrap_or_else(|| format!("api_endpoint:{}", ep.id).into());
                (node, ep.id.clone())
            }))
        };
        // Bindings carry no key: one session ID on two nodes tells nothing.
        let session_node = || {
            let query = scheduler_proto::StickyQuery {
                scope_kind: Some(scheduler_proto::StickyScopeKind::Session),
                model_family: Some(input.model_family),
                session_id: Some(session_id.clone()),
                ..Default::default()
            };
            let mut bound = engine.query_sticky(&query).bindings.into_iter();
            let first = bound.next().filter(|b| !b.stood_in)?;
            let same = bound.all(|b| b.node_key == first.node_key && !b.stood_in);
            (same && self.key_reaches_node(input, &first.node_key)).then_some(first.node_key)
        };
        let (body, _) =
            gateway_proto::session_identity::unwrap_ws_response_envelope(input.inbound_body_json);
        let account = gateway_platform::codex_oauth::codex_ciphertext_account(body, scope, || {
            let home = session_node()?;
            account_nodes().find_map(|(node, account)| (node == home).then_some(account))
        })?;
        let mut nodes: Vec<NodeKey> = account_nodes()
            .filter(|(_, holder)| account.as_ref() == Some(holder))
            .map(|(node, _)| node)
            .filter(|node| {
                engine.is_node_effectively_schedulable(node) && self.key_reaches_node(input, node)
            })
            .collect();
        if nodes.len() > 1 {
            // Members of one workspace share its account ID.
            let home = session_node();
            let model = input.effective_routing_model;
            nodes.sort_by_cached_key(|node| {
                let cooling = engine.attempt_cooldown_until(node, model, None, None);
                (cooling, Some(node) != home.as_ref(), node.clone())
            });
        }
        Some(nodes.into_iter().next())
    }

    pub(super) fn render_local_count_tokens(
        &self,
        parsed_inbound: &ParsedInbound,
        ctx: &UnifiedRequestContext,
        inbound_proto: WireProtocol,
        model_family: ModelFamily,
    ) -> Result<UnifiedExecutionOutcome, GatewayError> {
        let mut parsed = match parsed_inbound.parse_owned(&ctx.headers) {
            Ok(r) => r,
            Err(e) => {
                return Ok(UnifiedExecutionOutcome::Immediate(
                    render_wire_error_response(inbound_proto, &e),
                ));
            }
        };
        self.previous_responses().expand_and_finalize(&mut parsed);
        let is_gemini_ct = model_family == ModelFamily::Gemini
            || matches!(ctx.endpoint_kind, InboundEndpointKind::Gemini { .. });
        let tokens = estimate_calibrated_flat_input_tokens(&parsed, is_gemini_ct);
        let rendered = match ctx.endpoint_kind {
            InboundEndpointKind::AnthropicCountTokens => render_anthropic_count_tokens(tokens),
            InboundEndpointKind::OpenAiResponsesInputTokens => {
                render_responses_input_tokens(tokens)
            }
            InboundEndpointKind::Gemini { .. } => render_gemini_count_tokens(tokens),
            _ => render_openai_chat_count_tokens(tokens),
        };
        Ok(UnifiedExecutionOutcome::Immediate(rendered))
    }

    /// Slot holding the Codex files this request references. Unknown IDs pass here because the
    /// request may still go to an API endpoint; sending them to a Codex account is refused later.
    pub(super) async fn resolve_codex_file_pin(
        &self,
        ctx: &UnifiedRequestContext,
        inbound_body_json: &Value,
        inbound_proto: WireProtocol,
        model_family: ModelFamily,
    ) -> Result<Option<NodeKey>, UnifiedExecutionOutcome> {
        if model_family != ModelFamily::Openai {
            return Ok(None);
        }
        let (body, _) =
            gateway_proto::session_identity::unwrap_ws_response_envelope(inbound_body_json);
        let file_ids = crate::codex_uds::extract_referenced_file_ids(body);
        match self
            .codex_file_registry()
            .resolve_owner(&file_ids, ctx.api_key.id.as_str(), true)
            .await
        {
            Ok(owner) => Ok(owner.map(|owner| owner.node_key)),
            Err(err) => {
                let status = err.http_status();
                let (code, message) = match err {
                    GatewayError::Blocked { code, message, .. } => (code, message),
                    other => (CompactString::const_new("api_error"), other.to_string()),
                };
                Err(UnifiedExecutionOutcome::Immediate(write_error_as(
                    inbound_proto,
                    &CanonicalStreamError {
                        code,
                        message,
                        status,
                        retryable: status == 503,
                        is_context_length_exceeded: false,
                    },
                )))
            }
        }
    }

    pub(super) fn evaluate_unified_admission<'a>(
        &self,
        input: PreDispatchGateInput<'a>,
    ) -> PreDispatchGateOutcome<'a> {
        let PreDispatchGateInput {
            ctx,
            facts,
            routing_snap,
            inbound_proto,
            model_family,
            log_cfg,
            panel_diagnostics,
            origin_pool_id,
            effective_pre_session_id,
            effective_device_id,
            gemini_ban_session_id,
            inbound_body_json,
            started_at,
            ingress_started_at,
            ingress_deadline,
            pre_commit_keepalive,
        } = input;

        let flat_hdrs = flatten_headers_lowercase(&ctx.headers);
        let is_auto_mode_classifier = gateway_proto::inbound::is_verified_auto_mode_classifier(
            inbound_body_json,
            facts.client_origin.is_verified_official_cc(),
        );
        let pre_input = PreDispatchInput {
            request_id: ctx.request_id.clone(),
            protocol: CompactString::from(inbound_proto.as_str()),
            model: CompactString::from(facts.requested_model.as_str()),
            api_key: &ctx.api_key,
            resolved_pool_id: Some(origin_pool_id.clone()),
            pool_jev_profile: None,
            session_id: if model_family == ModelFamily::Gemini {
                gemini_ban_session_id.cloned()
            } else {
                effective_pre_session_id.cloned()
            },
            device_id: effective_device_id.cloned(),
            client_ip: ctx.client_ip.clone(),
            headers: flat_hdrs,
            messages_tail_text: facts.tail_text_8kb.clone(),
            refusal_text: gateway_risk::refusal_user_text(inbound_body_json),
            is_auto_mode_classifier,
            account: None,
        };
        let zero_inject = routing_snap
            .raw
            .pointer("/compatibility/craggemini_persona_preset")
            .and_then(Value::as_str)
            .map(|p| {
                let norm = p.trim().to_ascii_lowercase().replace('_', "-");
                matches!(
                    norm.as_str(),
                    "zero" | "0" | "replace" | "zero-inject" | "0-inject" | "0inject"
                )
            })
            .unwrap_or_else(|| {
                routing_snap
                    .raw
                    .pointer("/gemini/prompt_policy/preset")
                    .and_then(Value::as_str)
                    .is_some_and(|p| p.eq_ignore_ascii_case("zero"))
                    || routing_snap
                        .raw
                        .pointer("/crag_gemini/prompt_policy/preset")
                        .and_then(Value::as_str)
                        .is_some_and(|p| p.eq_ignore_ascii_case("zero"))
            });
        let eff_cfg = self.config().resolve_with_routing(&routing_snap.raw);
        let account_cap = eff_cfg.effective_account_cap();
        let max_switches = if model_family == ModelFamily::Gemini {
            eff_cfg.resolve_gemini_max_switches(&routing_snap.raw)
        } else {
            eff_cfg.max_account_switches
        };
        // WebSocket responses run on an already-upgraded socket kept alive with WS Ping frames
        // rather than silent HTTP headers, so they must not hit the 55s silent HTTP proxy cap.
        let has_live_keepalive =
            pre_commit_keepalive || ctx.endpoint_kind == InboundEndpointKind::OpenAiResponsesWs;
        let keepalive_stream = has_live_keepalive && facts.stream && !panel_diagnostics;
        let eff_deadline_ms = if keepalive_stream {
            super::lifecycle::keepalive_deadline_for_family(
                &eff_cfg,
                &routing_snap.raw,
                model_family,
                || {
                    if !crate::gemini_timeout_scope::needs_token_estimate(ctx.raw_body.len()) {
                        return 0;
                    }
                    crate::gemini_timeout_scope::estimate_input_tokens(inbound_body_json)
                },
            )
        } else {
            effective_pre_commit_deadline_ms(eff_cfg.total_retry_deadline_ms, panel_diagnostics)
        };
        let local_deadline =
            ingress_started_at.unwrap_or(started_at) + Duration::from_millis(eff_deadline_ms);
        let deadline = match ingress_deadline {
            Some(d) => d.min(local_deadline),
            None => local_deadline,
        };
        if let Some(PreDispatchDecision::Block {
            http_status,
            code,
            message,
        }) = self.pre_dispatch().evaluate_admission(&pre_input)
        {
            // Admission only rejects models and clients, never a stored refusal.
            let rendered = render_risk_block(inbound_proto, http_status, &code, &message, None);
            let admission_details = serde_json::json!({
                "blocked_by": "admission",
                "ban_scope": "request",
                "ban_reason": code.as_str(),
                "model": pre_input.model.as_str(),
            });
            self.record_pre_dispatch_block_log(
                ctx,
                facts,
                log_cfg,
                effective_pre_session_id.map(CompactString::as_str),
                effective_device_id.map(CompactString::as_str),
                gemini_ban_session_id.map(CompactString::as_str),
                started_at,
                inbound_body_json,
                &code,
                &message,
                &rendered,
                None,
                None,
                Some(&admission_details),
            );
            return PreDispatchGateOutcome::ShortCircuit(UnifiedExecutionOutcome::Immediate(
                rendered,
            ));
        }

        PreDispatchGateOutcome::Continue(Box::new(PreDispatchGateReady {
            pre_input,
            zero_inject,
            is_auto_mode_classifier,
            eff_cfg,
            account_cap,
            max_switches,
            keepalive_stream,
            eff_deadline_ms,
            local_deadline,
            deadline,
        }))
    }

    /// The scope view of the selected account: what the last topology sync published, else what
    /// the runtime record knows. The node decides the platform.
    pub(super) fn selected_scope_account(
        &self,
        node: &scheduler_proto::SelectedNodeInfo,
        vm: Option<&gateway_store::VmRuntimeRecord>,
    ) -> Arc<Value> {
        selected_scope_account(self.fleet_store().as_ref(), node, vm)
    }

    /// Run every risk tier for the selected account.
    pub(super) async fn review_selected_account(
        &self,
        input: SelectedAccountReview<'_>,
    ) -> Result<SelectedAccountVerdict, GatewayError> {
        let SelectedAccountReview {
            pre_input,
            zero_inject,
            ctx,
            parsed_inbound,
            facts,
            routing_snap,
            inbound_proto,
            inbound_body_json,
            panel_diagnostics,
            deadline,
        } = input;
        let openai_flat_ir = if matches!(
            inbound_proto,
            WireProtocol::OpenAiChat | WireProtocol::OpenAiResponses
        ) && self
            .pre_dispatch()
            .applicability(pre_input, panel_diagnostics)
            == super::RiskApplicability::InScope
            && self
                .pre_dispatch()
                .needs_openai_flat(inbound_body_json, ctx.raw_body.len())
        {
            parsed_inbound.normalized(&ctx.headers).ok()
        } else {
            None
        };
        let body_ctx = PreDispatchBodyContext {
            inbound_json: Some(inbound_body_json),
            raw_body: Some(ctx.raw_body.as_ref()),
            method: ctx.method.as_str(),
            path: ctx.path.as_str(),
            official_client: facts.client_origin.is_verified_official_cc(),
            zero_inject,
            panel_diagnostics,
            routing_raw: Some(&routing_snap.raw),
            normalized_flat: openai_flat_ir.as_deref(),
        };
        let Ok(outcome) = tokio::time::timeout_at(
            deadline.into(),
            self.pre_dispatch()
                .evaluate_for_selection_with_guard(pre_input, &body_ctx),
        )
        .await
        else {
            return Ok(SelectedAccountVerdict::TimedOut);
        };
        let (outcome, guard) = outcome?;
        Ok(match outcome.decision {
            PreDispatchDecision::Allow => SelectedAccountVerdict::Allow {
                intercept: outcome.intercept,
                guard,
            },
            PreDispatchDecision::Downgrade {
                pool_id,
                model,
                reason,
            } => {
                let pool_id = pool_id.map(|p| p.as_pool_id().clone());
                let model = model.filter(|m| ctx.api_key.allows_model(m.as_str()));
                let state = match (&pool_id, &model) {
                    (Some(p), Some(m)) => format!("{reason}:pool={p}:model={m}"),
                    (None, Some(m)) => format!("{reason}:model={m}"),
                    _ => reason.to_string(),
                };
                SelectedAccountVerdict::Downgrade {
                    target: JevDowngrade {
                        pool_id,
                        model,
                        state,
                        request_id: CompactString::new(uuid::Uuid::new_v4().to_string()),
                    },
                    intercept: outcome.intercept,
                    guard,
                }
            }
            PreDispatchDecision::Block {
                http_status,
                code,
                message,
            } => {
                if code.as_str() == "refusal_guard" {
                    let kind = outcome.refusal_kind.unwrap_or("unknown");
                    let loop_key = pre_input
                        .session_id
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .or_else(|| {
                            (!pre_input.api_key.id.is_empty())
                                .then_some(pre_input.api_key.id.as_str())
                        });
                    if let Some(key) = loop_key {
                        let now_ms = chrono::Utc::now().timestamp_millis();
                        if let Some(hits) = record_refusal_loop_hit(key, now_ms) {
                            tracing::warn!(
                                target: "vm2api::risk",
                                loop_key = %key,
                                api_key_id = %pre_input.api_key.id,
                                refusal_kind = kind,
                                hits_in_10m = hits,
                                "client retry loop amplifying refusal_guard 400; treat x-should-retry=false / x-vm2-retryable=false as non-retryable"
                            );
                        }
                    }
                }
                SelectedAccountVerdict::Block {
                    rendered: render_risk_block(
                        inbound_proto,
                        http_status,
                        &code,
                        &message,
                        outcome.refusal_kind,
                    ),
                    code,
                    message,
                    intercept: outcome.intercept,
                    labels: outcome.block_labels,
                    block_details: outcome.block_details,
                }
            }
        })
    }

    pub(super) async fn prepare_unified_loop_policy<'a>(
        &self,
        input: UnifiedLoopPolicyInput<'a>,
    ) -> Result<UnifiedLoopPolicy<'a>, UnifiedExecutionOutcome> {
        let session_id = input
            .effective_pre_session_id
            .cloned()
            .unwrap_or_else(|| CompactString::from(uuid::Uuid::new_v4().to_string()));
        // A generated ID never comes back.
        let ciphertext_scope = if input.has_stable_scheduler_session {
            gateway_proto::wire::openai_responses::codex_ciphertext_scope(
                &input.ctx.api_key.id,
                &session_id,
            )
        } else {
            CompactString::default()
        };
        let ciphertext_node = self.codex_ciphertext_node(&input, &session_id, &ciphertext_scope);
        let UnifiedLoopPolicyInput {
            ctx,
            previous_metadata,
            has_previous_response_id,
            parsed_inbound,
            facts,
            routing_snap,
            inbound_proto,
            model_family,
            gemini_transport_override,
            origin_pool_id,
            effective_routing_model,
            effective_pre_session_id: _,
            effective_session_id_source,
            inbound_body_json,
            panel_diagnostics,
            is_ephemeral_probe,
            has_stable_scheduler_session,
            direct_continuation_conversation_id,
            account_cap,
            max_switches,
            eff_cfg,
        } = input;

        let (redaction_enabled, native_redactor) = build_redactor_from_routing(&routing_snap.raw);
        let gemini_waf_cfg = GeminiWafConfig::from_routing_json(&routing_snap.raw);
        let official_cc_passthrough_enabled = routing_snap
            .raw
            .get("compatibility")
            .and_then(|c| c.get("official_cc_passthrough"))
            .and_then(Value::as_bool)
            == Some(true);
        let global_persona_preset = routing_snap
            .raw
            .get("compatibility")
            .and_then(|c| {
                c.get("persona_preset")
                    .or_else(|| c.get("crag_persona_preset"))
            })
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let materialize_images_cfg = routing_snap
            .raw
            .get("compatibility")
            .and_then(|c| c.get("materialize_remote_images"))
            .and_then(Value::as_bool)
            .unwrap_or(true);

        let codex_file_pin = self
            .resolve_codex_file_pin(ctx, inbound_body_json, inbound_proto, model_family)
            .await?;

        let pinned_node_key = if panel_diagnostics {
            resolve_pinned_node_key(&ctx.headers, model_family, self.fleet_store().as_ref())
        } else {
            None
        };
        let codex_response_owner = previous_metadata.and_then(|meta| meta.codex_owner.as_ref());
        if let Some(owner) = codex_response_owner {
            if model_family != ModelFamily::Openai
                || codex_file_pin
                    .as_ref()
                    .is_some_and(|key| *key != owner.node_key)
                || pinned_node_key
                    .as_ref()
                    .is_some_and(|key| key != owner.node_key)
            {
                return Err(super::previous_response_not_found(inbound_proto));
            }
        }
        let codex_slot_pin =
            codex_file_pin.or_else(|| codex_response_owner.map(|owner| owner.node_key.clone()));
        let max_attempts = if pinned_node_key.is_some() || codex_slot_pin.is_some() {
            1
        } else {
            eff_cfg.max_total_attempts.max(1)
        };
        // Another account would only refuse such a history and hide what its own one answered.
        // Resending to the same one stays possible.
        let one_node = codex_slot_pin.is_some() || ciphertext_node.is_some();
        let codex_slot_pin = codex_slot_pin.or(ciphertext_node.flatten());
        let effective_node_cap = if pinned_node_key.is_some() || one_node {
            1
        } else {
            account_cap.min(max_switches.saturating_add(1))
        };
        let codex_skip_session_gate = model_family == ModelFamily::Openai
            && routing_snap
                .raw
                .get("codex")
                .and_then(|c| c.get("skip_session_gate"))
                .and_then(Value::as_bool)
                == Some(true)
            && !has_previous_response_id;
        let is_derived_session = matches!(
            effective_session_id_source.map(CompactString::as_str),
            Some(
                "derived_first_turn" | "derived_multi_turn" | "derived_digest" | "continuity_chain"
            )
        );
        // Decouple derived stateless cache affinity from strict concurrency-1 FIFO serialization
        // across Gemini, OpenAI-Codex, and Claude (unless `routing.<platform>.gate_derived_sessions`
        // opts back in or the turn carries a stateful `previous_response_id`).
        let gate_derived_sessions = match model_family {
            ModelFamily::Gemini => {
                routing_snap
                    .raw
                    .get("gemini")
                    .and_then(|g| g.get("gate_derived_sessions"))
                    .and_then(Value::as_bool)
                    == Some(true)
            }
            ModelFamily::Openai => {
                routing_snap
                    .raw
                    .get("codex")
                    .and_then(|c| c.get("gate_derived_sessions"))
                    .and_then(Value::as_bool)
                    == Some(true)
            }
            ModelFamily::Claude => {
                routing_snap
                    .raw
                    .get("claude")
                    .and_then(|c| c.get("gate_derived_sessions"))
                    .and_then(Value::as_bool)
                    == Some(true)
            }
            ModelFamily::Other => false,
        };
        let derived_skip_session_gate =
            is_derived_session && !gate_derived_sessions && !has_previous_response_id;

        let keep_pin_on_model_gate = keep_pin_on_model_gate_enabled(&routing_snap.raw);
        let session_affinity_first = session_affinity_first_enabled(&routing_snap.raw);
        let anthropic_prompt_risk = (model_family == ModelFamily::Claude).then(|| {
            estimate_anthropic_large_cold(
                ctx.raw_body.len(),
                parsed_inbound.raw_json(),
                &routing_snap.raw,
            )
        });
        let quota_turn = anthropic_prompt_risk.and_then(|risk| {
            if ctx.endpoint_kind != InboundEndpointKind::AnthropicMessages
                || !has_stable_scheduler_session
                || is_ephemeral_probe
                || panel_diagnostics
                || ctx.api_key.id.is_empty()
                || session_id.is_empty()
                || risk.threshold == 0
                || risk.full < risk.threshold
                || routing_snap.raw.pointer("/quota/guard_large_cold") == Some(&Value::Bool(false))
            {
                return None;
            }
            quota_reads::QuotaTurn::prepare(
                &self.quota_reads,
                &(
                    &ctx.api_key.owner_id,
                    &ctx.api_key.id,
                    origin_pool_id,
                    routing_snap.version,
                    self.engine().config_snapshot().config_version(),
                    &session_id,
                    &facts.requested_model,
                ),
                inbound_body_json,
                risk.threshold,
                self.engine().now_ms(),
            )
        });
        let gemini_quota_group = if model_family == ModelFamily::Gemini {
            quota_group_for_model(facts.requested_model.as_str())
        } else {
            None
        };
        let gemini_model_group = if model_family == ModelFamily::Gemini {
            resolve_gemini_model_group(
                self.fleet_store().as_ref(),
                facts.requested_model.as_str(),
                None,
            )
        } else {
            None
        };
        let gap_canonical_model =
            resolve_google_ai_plan_model(facts.requested_model.as_str()).map(|(spec, _)| spec.id);
        let sched_model: std::borrow::Cow<'_, str> = if model_family == ModelFamily::Openai {
            std::borrow::Cow::Borrowed(effective_routing_model)
        } else if model_family == ModelFamily::Claude {
            gateway_proto::normalize_claude_dotted_model_alias(facts.requested_model.as_str())
        } else if gemini_transport_override != Some(GeminiTransportOverride::CragGeminiOnly)
            || gap_canonical_model == Some("gemini-helium")
        {
            std::borrow::Cow::Borrowed(
                gap_canonical_model.unwrap_or(facts.requested_model.as_str()),
            )
        } else {
            std::borrow::Cow::Borrowed(facts.requested_model.as_str())
        };

        let scheduler_request_id = if model_family == ModelFamily::Gemini {
            CompactString::new(uuid::Uuid::new_v4().to_string())
        } else {
            ctx.request_id.clone()
        };
        // Scope Gemini turn serialization keys with `account_id = ""` so cross-account
        // failover keeps the exact same lock identity. When derived sessions skip SessionGate,
        // lock only the resolved direct continuation `conversation_id` so parallel branches
        // sharing a derived `scheduler_session_id` run concurrently while the same branch still
        // serializes. Explicit/gated sessions keep `session_id` AND also lock any resolved
        // `conversation_id` so mixed derived/explicit continuations share a common lock key.
        let direct_conv_id = direct_continuation_conversation_id
            .map(str::trim)
            .filter(|id| !id.is_empty());
        let turn_sessions = if model_family == ModelFamily::Gemini
            && !is_ephemeral_probe
            && (has_stable_scheduler_session || direct_conv_id.is_some())
        {
            let owner = ctx
                .api_key
                .owner_id
                .as_deref()
                .filter(|id| !id.is_empty() && *id != gateway_store::PLATFORM_OWNER_SENTINEL)
                .map(|id| format!("user:{id}"));
            let api_key = if ctx.api_key.id.is_empty() {
                "anon"
            } else {
                ctx.api_key.id.as_str()
            };
            let scope = |seed: &str| {
                derive_scoped_gemini_conversation_id(
                    owner.as_deref(),
                    Some(origin_pool_id.as_str()),
                    Some(api_key),
                    "",
                    seed,
                )
            };
            let mut keys = Vec::with_capacity(2);
            if has_stable_scheduler_session && !derived_skip_session_gate {
                keys.push(scope(session_id.as_str()));
            }
            if let Some(conv_id) = direct_conv_id {
                let conv_key = scope(conv_id);
                if !keys.contains(&conv_key) {
                    keys.push(conv_key);
                }
            }
            keys
        } else {
            Vec::new()
        };

        Ok(UnifiedLoopPolicy {
            redaction_enabled,
            native_redactor,
            gemini_waf_cfg,
            official_cc_passthrough_enabled,
            global_persona_preset,
            materialize_images_cfg,
            session_id,
            ciphertext_scope,
            codex_slot_pin,
            pinned_node_key,
            effective_node_cap,
            max_attempts,
            codex_skip_session_gate,
            derived_skip_session_gate,
            keep_pin_on_model_gate,
            session_affinity_first,
            anthropic_prompt_risk,
            quota_turn,
            gemini_quota_group,
            gemini_model_group,
            gap_canonical_model,
            sched_model,
            scheduler_request_id,
            turn_sessions,
        })
    }
}

pub(super) struct PreDispatchGateInput<'a> {
    pub(super) ctx: &'a UnifiedRequestContext,
    pub(super) facts: &'a gateway_ir::RoutingFacts,
    pub(super) routing_snap: &'a gateway_store::RoutingSnapshot,
    pub(super) inbound_proto: WireProtocol,
    pub(super) model_family: ModelFamily,
    pub(super) log_cfg: ResolvedRequestLog,
    pub(super) panel_diagnostics: bool,
    pub(super) origin_pool_id: &'a PoolId,
    pub(super) effective_pre_session_id: Option<&'a CompactString>,
    pub(super) effective_device_id: Option<&'a CompactString>,
    pub(super) gemini_ban_session_id: Option<&'a CompactString>,
    pub(super) inbound_body_json: &'a Value,
    pub(super) started_at: Instant,
    pub(super) ingress_started_at: Option<Instant>,
    pub(super) ingress_deadline: Option<Instant>,
    pub(super) pre_commit_keepalive: bool,
}

/// A JEV verdict that sends the request elsewhere instead of blocking it.
pub(super) struct JevDowngrade {
    pub(super) pool_id: Option<PoolId>,
    pub(super) model: Option<CompactString>,
    pub(super) state: String,
    /// The scheduler keys leases by `(request_id, attempt_no)`, so the reselection needs its own.
    pub(super) request_id: CompactString,
}

pub(super) enum SelectedAccountVerdict {
    Allow {
        intercept: Option<String>,
        guard: Option<gateway_risk::PreflightConcurrencyGuard>,
    },
    Downgrade {
        target: JevDowngrade,
        intercept: Option<String>,
        guard: Option<gateway_risk::PreflightConcurrencyGuard>,
    },
    Block {
        rendered: RenderedClientResponse,
        code: CompactString,
        message: String,
        intercept: Option<String>,
        /// `via` / `final_state` of the usage row when the gate names them.
        labels: Option<gateway_risk::BlockLabels>,
        /// Structured metadata explaining specifically what was blocked.
        block_details: Option<Value>,
    },
    TimedOut,
}

pub(super) struct SelectedAccountReview<'a> {
    pub(super) pre_input: &'a PreDispatchInput<'a>,
    pub(super) zero_inject: bool,
    pub(super) ctx: &'a UnifiedRequestContext,
    pub(super) parsed_inbound: &'a ParsedInbound,
    pub(super) facts: &'a gateway_ir::RoutingFacts,
    pub(super) routing_snap: &'a gateway_store::RoutingSnapshot,
    pub(super) inbound_proto: WireProtocol,
    pub(super) inbound_body_json: &'a Value,
    pub(super) panel_diagnostics: bool,
    pub(super) deadline: Instant,
}

/// See [`UnifiedUpstreamRunner::selected_scope_account`].
pub fn selected_scope_account(
    fleet: &dyn gateway_store::FleetSnapshotStore,
    node: &scheduler_proto::SelectedNodeInfo,
    vm: Option<&gateway_store::VmRuntimeRecord>,
) -> Arc<Value> {
    let platform = match node.node_type {
        NodeType::ClaudeVm => "anthropic",
        NodeType::CodexVm => "openai",
        NodeType::GeminiEnv => "google",
        NodeType::ApiEndpoint => match node.provider {
            scheduler_proto::Provider::Anthropic => "anthropic",
            scheduler_proto::Provider::Openai => "openai",
            scheduler_proto::Provider::Google => "google",
            scheduler_proto::Provider::ApiCustom => "api",
        },
    };
    if let Some(account) = fleet.scope_account(node.node_key.as_str()) {
        if account.get("platform").and_then(Value::as_str) == Some(platform) {
            return account;
        }
        let mut account = (*account).clone();
        account["platform"] = Value::from(platform);
        return Arc::new(account);
    }
    let plan = vm.and_then(|v| v.plan_tier.as_deref());
    Arc::new(serde_json::json!({
        "id": node.node_id.as_str(),
        "account_id": vm.and_then(|v| v.account_id.as_deref()),
        "platform": platform,
        "account_tier": plan,
        "plan_type": plan,
    }))
}

fn render_risk_block(
    proto: WireProtocol,
    http_status: u16,
    code: &CompactString,
    message: &str,
    refusal_kind: Option<&'static str>,
) -> RenderedClientResponse {
    let effective_message = if message.trim().is_empty() {
        if code.as_str() == "refusal_guard" {
            "Request blocked by the refusal guard.".to_owned()
        } else {
            format!("Request blocked by gateway policy ({code}).")
        }
    } else {
        message.to_owned()
    };
    let mut rendered = write_error_as(
        proto,
        &CanonicalStreamError {
            code: code.clone(),
            message: effective_message,
            status: http_status,
            retryable: false,
            is_context_length_exceeded: false,
        },
    );
    if matches!(
        code.as_str(),
        "refusal_guard"
            | "client_protocol_400_guard"
            | "gemini_429_stop_loss"
            | "duplicate_request_blocked"
            | "upstream_400_replay"
    ) {
        rendered = with_no_retry_header(rendered);
        rendered.headers.insert(
            http::header::HeaderName::from_static("x-vm2-retryable"),
            http::HeaderValue::from_static("false"),
        );
    }
    if code.as_str() == "refusal_guard"
        && let Some(kind) = refusal_kind
    {
        rendered.headers.insert(
            http::header::HeaderName::from_static("x-vm2-refusal-kind"),
            http::HeaderValue::from_static(kind),
        );
    }
    if http_status == 429 {
        let retry_after = extract_429_retry_after_secs(code, message);
        if let Ok(hv) = http::HeaderValue::from_str(&retry_after.to_string()) {
            rendered.headers.insert(http::header::RETRY_AFTER, hv);
        }
    }
    rendered
}

pub(super) struct PreDispatchGateReady<'a> {
    /// Gate input without an account; the attempt loop fills in what the scheduler selected.
    pub(super) pre_input: PreDispatchInput<'a>,
    pub(super) zero_inject: bool,
    pub(super) is_auto_mode_classifier: bool,
    pub(super) eff_cfg: FailoverConfig,
    pub(super) account_cap: usize,
    pub(super) max_switches: usize,
    /// The client gets heartbeats before the first byte, so the long pre-commit deadline applies.
    pub(super) keepalive_stream: bool,
    pub(super) eff_deadline_ms: u64,
    pub(super) local_deadline: Instant,
    pub(super) deadline: Instant,
}

fn extract_429_retry_after_secs(code: &str, message: &str) -> u64 {
    if code == "concurrency_limit_exceeded" {
        return 1;
    }
    if let Some(pos) = message.find("请 ") {
        let rest = &message[pos + "请 ".len()..];
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(secs) = digits.parse::<u64>() {
            if secs >= 1 {
                return secs.min(3600);
            }
        }
    }
    60
}

pub(super) enum PreDispatchGateOutcome<'a> {
    ShortCircuit(UnifiedExecutionOutcome),
    Continue(Box<PreDispatchGateReady<'a>>),
}

pub(super) struct UnifiedLoopPolicyInput<'a> {
    pub(super) ctx: &'a UnifiedRequestContext,
    pub(super) previous_metadata: Option<&'a super::ResponseMetadata>,
    pub(super) has_previous_response_id: bool,
    pub(super) parsed_inbound: &'a ParsedInbound,
    pub(super) facts: &'a gateway_ir::RoutingFacts,
    pub(super) routing_snap: &'a gateway_store::RoutingSnapshot,
    pub(super) inbound_proto: WireProtocol,
    pub(super) model_family: ModelFamily,
    pub(super) gemini_transport_override: Option<GeminiTransportOverride>,
    pub(super) origin_pool_id: &'a PoolId,
    pub(super) effective_routing_model: &'a str,
    pub(super) effective_pre_session_id: Option<&'a CompactString>,
    pub(super) effective_session_id_source: Option<&'a CompactString>,
    pub(super) inbound_body_json: &'a Value,
    pub(super) panel_diagnostics: bool,
    pub(super) is_ephemeral_probe: bool,
    pub(super) has_stable_scheduler_session: bool,
    pub(super) direct_continuation_conversation_id: Option<&'a str>,
    pub(super) account_cap: usize,
    pub(super) max_switches: usize,
    pub(super) eff_cfg: &'a FailoverConfig,
}

pub(super) struct UnifiedLoopPolicy<'a> {
    pub(super) redaction_enabled: bool,
    pub(super) native_redactor: NativeRedactor,
    pub(super) gemini_waf_cfg: GeminiWafConfig,
    pub(super) official_cc_passthrough_enabled: bool,
    pub(super) global_persona_preset: Option<String>,
    pub(super) materialize_images_cfg: bool,
    pub(super) session_id: CompactString,
    pub(super) ciphertext_scope: CompactString,
    pub(super) codex_slot_pin: Option<NodeKey>,
    pub(super) pinned_node_key: Option<NodeKey>,
    pub(super) effective_node_cap: usize,
    pub(super) max_attempts: usize,
    pub(super) codex_skip_session_gate: bool,
    pub(super) derived_skip_session_gate: bool,
    pub(super) keep_pin_on_model_gate: bool,
    pub(super) session_affinity_first: bool,
    pub(super) anthropic_prompt_risk: Option<AnthropicPromptRisk>,
    pub(super) quota_turn: Option<quota_reads::QuotaTurn>,
    pub(super) gemini_quota_group: Option<CompactString>,
    pub(super) gemini_model_group: Option<CompactString>,
    pub(super) gap_canonical_model: Option<&'static str>,
    pub(super) sched_model: std::borrow::Cow<'a, str>,
    pub(super) scheduler_request_id: CompactString,
    pub(super) turn_sessions: Vec<String>,
}

const REFUSAL_LOOP_WINDOW_MS: i64 = 10 * 60 * 1000;
const REFUSAL_LOOP_WARN_THRESHOLD: u32 = 10;
const REFUSAL_LOOP_WARN_EVERY: u32 = 50;
const REFUSAL_LOOP_MAX_ENTRIES: usize = 4096;

static REFUSAL_LOOP_TRACKER: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<String, (i64, u32)>>,
> = std::sync::OnceLock::new();

/// Records a `refusal_guard` 400 hit for `key` in a 10-minute window.
/// Returns `Some(hits)` when an operator loop-amplification warning should be emitted
/// (at 10 hits, and every 50 hits thereafter).
pub(super) fn record_refusal_loop_hit(key: &str, now_ms: i64) -> Option<u32> {
    let mutex = REFUSAL_LOOP_TRACKER
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut map = mutex.lock().ok()?;
    if map.len() >= REFUSAL_LOOP_MAX_ENTRIES {
        map.retain(|_, (start_ms, _)| now_ms.saturating_sub(*start_ms) < REFUSAL_LOOP_WINDOW_MS);
        if map.len() >= REFUSAL_LOOP_MAX_ENTRIES {
            map.clear();
        }
    }
    let entry = map.entry(key.to_owned()).or_insert((now_ms, 0));
    if now_ms.saturating_sub(entry.0) >= REFUSAL_LOOP_WINDOW_MS {
        entry.0 = now_ms;
        entry.1 = 1;
        return None;
    }
    entry.1 = entry.1.saturating_add(1);
    if entry.1 == REFUSAL_LOOP_WARN_THRESHOLD
        || (entry.1 > REFUSAL_LOOP_WARN_THRESHOLD && entry.1 % REFUSAL_LOOP_WARN_EVERY == 0)
    {
        Some(entry.1)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_429_retry_after_parses_seconds_and_clamps_bounds() {
        assert_eq!(
            extract_429_retry_after_secs(
                "rate_limit_exceeded",
                "请求频率超出前置限制，请 17 秒后重试。"
            ),
            17
        );
        assert_eq!(
            extract_429_retry_after_secs(
                "rate_limit_exceeded",
                "请求频率超出前置限制，请 99999 秒后重试。"
            ),
            3600
        );
        assert_eq!(
            extract_429_retry_after_secs("concurrency_limit_exceeded", "too many in flight"),
            1
        );
        assert_eq!(
            extract_429_retry_after_secs("rate_limit_exceeded", "no digits here"),
            60
        );
    }

    #[test]
    fn no_retry_header_sets_x_should_retry_false() {
        let rendered =
            RenderedClientResponse::json(http::StatusCode::BAD_REQUEST, bytes::Bytes::new());
        let tagged = with_no_retry_header(rendered);
        assert_eq!(
            tagged
                .headers
                .get("x-should-retry")
                .and_then(|v| v.to_str().ok()),
            Some("false")
        );
    }

    #[test]
    fn anthropic_context_length_estimator_rejects_over_1m_and_preserves_valid_large_requests() {
        assert_eq!(
            resolve_anthropic_max_context_tokens(&json!({})),
            DEFAULT_ANTHROPIC_MAX_CONTEXT_TOKENS
        );
        assert_eq!(
            resolve_anthropic_max_context_tokens(
                &json!({ "anthropic": { "max_context_tokens": 0 } })
            ),
            0
        );
        assert_eq!(
            resolve_anthropic_max_context_tokens(
                &json!({ "anthropic": { "max_context_tokens": 500_000 } })
            ),
            500_000
        );

        let limit = DEFAULT_ANTHROPIC_MAX_CONTEXT_TOKENS;

        // 1. Valid 200k and 900k ASCII prompts must NOT be false-rejected.
        let ok_200k = json!({
            "model": "claude-sonnet-5-5",
            "messages": [{ "role": "user", "content": "a".repeat(800_000) }]
        });
        assert!(estimate_anthropic_context_tokens_conservative(&ok_200k, limit) <= limit);

        let ok_900k = json!({
            "model": "claude-sonnet-5-5",
            "messages": [{ "role": "user", "content": "b".repeat(3_600_000) }]
        });
        let est_900k = estimate_anthropic_context_tokens_conservative(&ok_900k, limit);
        assert!(
            (850_000..=limit).contains(&est_900k),
            "900k ASCII prompt should estimate ~900k without false rejection, got {est_900k}"
        );

        // 2. >1M ASCII prompt is rejected locally.
        let over_1m_ascii = json!({
            "model": "claude-sonnet-5-5",
            "messages": [{ "role": "user", "content": "x".repeat(4_200_000) }]
        });
        assert!(
            estimate_anthropic_context_tokens_conservative(&over_1m_ascii, limit) > limit,
            ">1M ASCII prompt must exceed 1,000,000 token threshold"
        );

        // 3. >1M CJK prompt is rejected locally (each CJK char ~1 token, NOT bytes/4).
        let over_1m_cjk = json!({
            "model": "claude-sonnet-5-5",
            "messages": [{ "role": "user", "content": "中".repeat(1_050_000) }]
        });
        assert!(
            estimate_anthropic_context_tokens_conservative(&over_1m_cjk, limit) > limit,
            ">1M CJK prompt must exceed 1,000,000 token threshold"
        );

        // 4. Huge base64 PNG/PDF + large thinking/signature blobs do NOT cause false rejection!
        let huge_base64 = "QUFB".repeat(2_000_000); // 8 MB base64 image (~2M bytes/4 if wrongly counted as text)
        let huge_sig = "S".repeat(5_000_000);
        let media_and_thinking = json!({
            "model": "claude-opus-5-5",
            "messages": [
                {
                    "role": "user",
                    "content": [
                        { "type": "text", "text": "Describe these files." },
                        { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": huge_base64 } },
                        { "type": "document", "source": { "type": "base64", "media_type": "application/pdf", "data": huge_base64 } }
                    ]
                },
                {
                    "role": "assistant",
                    "content": [
                        { "type": "thinking", "thinking": huge_sig, "signature": huge_sig },
                        { "type": "redacted_thinking", "data": huge_sig },
                        { "type": "text", "text": "Done." }
                    ]
                }
            ]
        });
        let est_media = estimate_anthropic_context_tokens_conservative(&media_and_thinking, limit);
        assert!(
            est_media < 10_000,
            "base64 media + prior thinking/signatures must not inflate context estimate: {est_media}"
        );

        // 5. Large tool definitions + tool_result text combined over 1M triggers rejection.
        let large_tool_desc = "t".repeat(2_200_000);
        let large_tool_result = "r".repeat(2_200_000);
        let over_1m_tools = json!({
            "model": "claude-sonnet-5-5",
            "tools": [{
                "name": "huge_tool",
                "description": large_tool_desc,
                "input_schema": { "type": "object", "properties": {} }
            }],
            "messages": [
                { "role": "user", "content": "run" },
                { "role": "assistant", "content": [{ "type": "tool_use", "id": "toolu_1", "name": "huge_tool", "input": {} }] },
                { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "toolu_1", "content": large_tool_result }] }
            ]
        });
        assert!(
            estimate_anthropic_context_tokens_conservative(&over_1m_tools, limit) > limit,
            "combined tools + tool_result exceeding 1M must trigger guard"
        );

        // 6. Long whitespace-free strings in `instructions` / `tool_use.input` are NOT misclassified
        //    as base64 blobs, while `data:*;base64,...` data URIs and `b64_json` fields ARE capped.
        let minified_over_1m = json!({
            "model": "claude-sonnet-5-5",
            "instructions": "A".repeat(4_200_000),
            "messages": [{ "role": "user", "content": "ok" }]
        });
        assert!(
            estimate_anthropic_context_tokens_conservative(&minified_over_1m, limit) > limit,
            "whitespace-free instructions over 1M must not bypass guard as base64"
        );
        let mime_wrapped_b64 = format!("{}\r\n", "QUFB".repeat(19)).repeat(80_000);
        let data_uri_media = json!({
            "model": "claude-sonnet-5-5",
            "messages": [{
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "toolu_img",
                    "content": [{
                        "type": "custom_blob",
                        "url": format!("data:image/png;base64,{}", "QUFB".repeat(1_500_000)),
                        "b64_json": "QUFB".repeat(1_500_000),
                        "data": mime_wrapped_b64
                    }]
                }]
            }]
        });
        assert!(
            estimate_anthropic_context_tokens_conservative(&data_uri_media, limit) < 10_000,
            "data URI, b64_json, and MIME-wrapped base64 must be capped as fixed media tokens"
        );
    }

    /// Every wording of a stored-match kind, including the standalone ones: the header carries the
    /// kind the gate matched and never one guessed from the text.
    #[test]
    fn refusal_kind_header_follows_the_match_not_the_wording() {
        use serde_json::json;
        use vm2_risk::copy::{RefusalMatch, refusal_guard_error};

        let row =
            |v: serde_json::Value| vm2_jscompat::json::parse(&v.to_string()).expect("row json");
        let cases = [
            ("exact", None, None),
            ("similar", Some(0.97), None),
            ("session", None, None),
            ("session", None, Some(json!({ "reason": "jev:abuse" }))),
            ("device", None, None),
            (
                "device",
                None,
                Some(json!({ "subject_kind": "session", "reason": "jev:abuse" })),
            ),
            ("cooldown", None, None),
        ];
        for (kind, score, fields) in cases {
            let hit = RefusalMatch {
                kind: kind.into(),
                device_id: "dev-1".into(),
                fingerprint: None,
                score,
                row: fields.map(row),
            };
            let error = refusal_guard_error(None, &hit);
            let message = error.message();
            let rendered = render_risk_block(
                WireProtocol::Anthropic,
                error.status,
                &CompactString::const_new("refusal_guard"),
                &message,
                Some(kind),
            );
            assert_eq!(rendered.headers["x-vm2-refusal-kind"], kind, "{message}");
        }
    }

    #[test]
    fn record_refusal_loop_hit_warns_at_threshold() {
        let key = "test-loop-session-p2";
        let base = 1_700_000_000_000i64;
        for i in 1..10 {
            assert_eq!(record_refusal_loop_hit(key, base + i * 1000), None);
        }
        assert_eq!(record_refusal_loop_hit(key, base + 10_000), Some(10));
        assert_eq!(record_refusal_loop_hit(key, base + 11_000), None);
    }
}
