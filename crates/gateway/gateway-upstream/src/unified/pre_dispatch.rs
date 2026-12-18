//! Pre-dispatch ingress routing, cutover/policy gates, session identity, count-tokens short-circuit,
//! and Codex `file_id` ownership pinning.
//!
//! Extracted verbatim from `execute_unified_inner` Step 1a–1e. All helpers here are strictly
//! synchronous (zero `.await` points) and execute prior to acquiring any scheduler lease or permit.

use super::{
    Arc, Bytes, CanonicalStreamError, CcIdentity, ClaudeAdmissionCheck, ClaudeAdmissionOutcome,
    ClientCancelDropState, ClientClass, ClientOrigin, CompactString, FailoverRunner, GatewayError,
    GeminiToolContinuationEntry, GeminiTransportOverride, GoogleAiPlanConfig, HealthProbeConfig,
    InboundEndpointKind, InboundGateOutcome, Instant, ModelFamily, NodeKey, NodeType,
    OfficialCcOriginTier, OfficialCcTier, ParsedInbound, PoolBindingMode, PoolId, ProviderScope,
    RenderedClientResponse, ResolvedRequestLog, StatusCode, UnifiedExecutionOutcome,
    UnifiedRequestContext, UsageLogRow, Value, WireProtocol, blocked_client_for,
    build_health_probe_target, classify_model_family_and_virtual_pool,
    classify_model_family_for_request, claude_code_only_from_routing,
    decide_health_probe_intercept, derive_gemini_prefix_seed_from_json,
    derive_gemini_stateless_session_id, detect_warmup_intercept,
    estimate_calibrated_flat_input_tokens, evaluate_inbound_gates_from_parts,
    extract_device_id_from_body, extract_inbound_parent_session_id,
    extract_trailing_tool_result_call_ids, format_warmup_sse, has_compact_header,
    is_count_tokens_enabled, is_gemini_scope_model, is_google_ai_plan_model,
    is_panel_diagnostics_request, is_valid_previous_response_id, json,
    render_anthropic_count_tokens, render_gemini_count_tokens, render_openai_chat_count_tokens,
    render_responses_input_tokens, render_wire_error_response, resolve_codex_inbound_model_mapping,
    resolve_gemini_transport_override, resolve_request_log, resolve_unified_scheduler_identity,
    warmup_mock_message, write_error_as,
};

pub(super) struct PreDispatchIngressState {
    pub(super) parsed_inbound: Arc<ParsedInbound>,
    pub(super) facts: gateway_ir::RoutingFacts,
    pub(super) routing_snap: Arc<gateway_store::RoutingSnapshot>,
    pub(super) log_cfg: ResolvedRequestLog,
    pub(super) panel_diagnostics: bool,
    pub(super) codex_mapped_model: Option<String>,
    pub(super) model_family: ModelFamily,
    pub(super) gemini_transport_override: Option<GeminiTransportOverride>,
    pub(super) gap_client: Option<Arc<crate::google_ai_plan::GoogleAiPlanClient>>,
    pub(super) gap_config: GoogleAiPlanConfig,
    pub(super) origin_pool_id: PoolId,
    pub(super) effective_device_id: Option<CompactString>,
    pub(super) machine_id: Option<CompactString>,
    pub(super) inbound_body_json_arc: Option<Arc<Value>>,
    pub(super) caller_identity: Option<Arc<CcIdentity>>,
    pub(super) effective_pre_session_id: Option<CompactString>,
    pub(super) effective_legacy_session_id: Option<CompactString>,
    pub(super) effective_client_session_id: Option<String>,
    pub(super) effective_session_id_source: Option<CompactString>,
    pub(super) effective_parent_session_id: Option<CompactString>,
    pub(super) is_ephemeral_probe: bool,
    pub(super) has_stable_scheduler_session: bool,
    pub(super) continuation_call_ids: Vec<String>,
    pub(super) trailing_tool_result_count: usize,
    pub(super) has_trailing_tool_results: bool,
    pub(super) direct_continuation_binding: Option<GeminiToolContinuationEntry>,
    pub(super) gemini_prefix_seed: String,
    pub(super) gemini_owner_scope_str: Option<String>,
    pub(super) gemini_ban_model: String,
    pub(super) gemini_ban_session_id: Option<CompactString>,
    pub(super) afo_buyer_scope: Option<gateway_store::AfoBuyerScope>,
}

pub(super) enum PreDispatchIngressOutcome {
    ShortCircuit(UnifiedExecutionOutcome),
    Continue(Box<PreDispatchIngressState>),
}

impl FailoverRunner {
    pub(super) fn run_pre_dispatch_ingress(
        &self,
        ctx: &UnifiedRequestContext,
        inbound_proto: WireProtocol,
        started_at: Instant,
        cancel_state: &mut ClientCancelDropState,
    ) -> Result<PreDispatchIngressOutcome, GatewayError> {
        // Step 1a: Lightweight zero-full-history `RoutingFacts` extraction. The `ParsedInbound`
        // envelope also owns the per-request JSON DOM / normalized-IR caches so every later
        // consumer (gates, logging, refusal memory, billing) shares a single parse.
        let parsed_inbound = match ParsedInbound::from_raw(
            ctx.endpoint_kind.clone(),
            ctx.raw_body.clone(),
            &ctx.headers,
        ) {
            Ok(p) => Arc::new(p),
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
        let afo_snap = self.fleet_store().afo_runtime();
        let afo_buyer_scope = if panel_diagnostics {
            None
        } else {
            afo_snap.resolve_buyer_scope(
                &ctx.api_key,
                &self.fleet_store().list_vms(),
                &self.fleet_store().list_api_endpoints(),
            )
        };
        let key_cat = afo_buyer_scope
            .as_ref()
            .map(|s| s.category)
            .unwrap_or_else(|| ctx.api_key.effective_category());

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

        let codex_mapped_model = if key_cat == "api"
            && (has_virtual_api_pool || afo_buyer_scope.is_some())
        {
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

        let classified_family = if key_cat == "api" && afo_buyer_scope.is_some() {
            classify_model_family_and_virtual_pool(&ctx.endpoint_kind, &facts.requested_model)
        } else {
            classify_model_family_for_request(
                &ctx.endpoint_kind,
                effective_routing_model,
                &ctx.api_key,
                explicit_pool.as_deref(),
                &routing_snap.raw,
            )
        };
        let (model_family, default_virtual_pool) = match classified_family {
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

        let prefer_virtual_api_pool = has_virtual_api_pool
            && (key_cat == "api"
                || if let Some(ref scope) = afo_buyer_scope {
                    key_cat == "all"
                        && !scope.allowed_endpoints.is_empty()
                        && if model_family == ModelFamily::Gemini {
                            scope.allowed_gemini_envs.is_empty()
                        } else {
                            scope.allowed_vms.is_empty()
                        }
                } else {
                    key_cat == "all"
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
                        }
                });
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
            if !panel_diagnostics && !ctx.api_key.is_master_session() {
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

        let origin_pool_id: PoolId = explicit_pool.clone().unwrap_or_else(|| {
            if gemini_transport_override == Some(GeminiTransportOverride::GoogleAiPlanOnly) {
                CompactString::const_new("__virtual_gemini__")
            } else if prefer_virtual_api_pool {
                CompactString::const_new("__virtual_api__")
            } else {
                CompactString::from(default_virtual_pool)
            }
        });

        // Step 1c: Platform cutover gate — smoothly fall back to hosted Node `:8788` if target
        // platform is not enabled in `KIN_RUST_DATAPLANE_PLATFORMS` (evaluated BEFORE inbound
        // policy gates so disabled platforms transparently delegate to Node).
        // Standalone Google AI Plan access point is strictly Rust-native and never falls back to Node.
        if gemini_transport_override != Some(GeminiTransportOverride::GoogleAiPlanOnly)
            && !ctx
                .enabled_platforms
                .allows_family_or_api(model_family, ctx.enabled_platforms.api)
        {
            return Ok(PreDispatchIngressOutcome::ShortCircuit(
                UnifiedExecutionOutcome::FallbackToNode,
            ));
        }

        // Step 1c-afo: When AFO `gemini_mock` is explicitly enabled (dev/staging), delegate
        // non-API Gemini requests to hosted Node's `handleGeminiMockPublic`.
        if afo_snap.gemini_mock
            && model_family == ModelFamily::Gemini
            && key_cat != "api"
            && !prefer_virtual_api_pool
        {
            return Ok(PreDispatchIngressOutcome::ShortCircuit(
                UnifiedExecutionOutcome::FallbackToNode,
            ));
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
        // `src/lib/gemini/routes.mjs:6881`). Pool-bound keys authorize via pool membership.
        if !panel_diagnostics
            && !ctx.api_key.is_master_session()
            && explicit_pool.is_none()
            && !ctx.api_key.has_pool_binding()
        {
            let key_group = ctx.api_key.effective_group_type();
            let group_allows_family = match key_group {
                "all" => true,
                "anthropic" => matches!(model_family, ModelFamily::Claude | ModelFamily::Other),
                "openai" => matches!(model_family, ModelFamily::Openai | ModelFamily::Other),
                "gemini" => matches!(model_family, ModelFamily::Gemini | ModelFamily::Other),
                _ => true,
            };
            if !group_allows_family {
                let (code, message) = if model_family == ModelFamily::Gemini
                    && key_cat != "api"
                    && (gemini_transport_override
                        == Some(GeminiTransportOverride::GoogleAiPlanOnly)
                        || matches!(
                            ctx.endpoint_kind,
                            InboundEndpointKind::Gemini { .. }
                                | InboundEndpointKind::OpenAiResponsesCompact
                        )) {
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

        // Step 1c1d: When global `health_probe.cache_default` is enabled, short-circuit probes
        // BEFORE client/protocol routing gates (`codex`, `gemini`, `blocked_client`, `claude_code_only`)
        // while preserving API key authz (`group_type`, `allowed_models`) and official-CC exclusions.
        if !panel_diagnostics
            && hp_cfg.cache_default.enabled
            && hp_cfg.intercept_unofficial
            && ctx.api_key.allows_model(&facts.requested_model)
        {
            let mut official_for_probe =
                matches!(facts.client_origin, ClientOrigin::OfficialClaudeCode { .. })
                    .then_some(true);
            let mut device_for_probe = effective_device_id.clone();
            if ctx.endpoint_kind == InboundEndpointKind::AnthropicMessages {
                if let Some(raw_json) = parsed_inbound.raw_json().filter(|v| v.is_object()) {
                    if let InboundGateOutcome::Allowed { verdict, .. } =
                        evaluate_inbound_gates_from_parts(
                            &ctx.headers,
                            ctx.raw_body.as_ref(),
                            raw_json,
                            &routing_snap.raw,
                            false,
                            None,
                        )
                    {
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
                }
            }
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

        // Step 1c1c: Enforce live `routing.codex.{enabled, protocols, convert, clients}` and
        // `routing.gemini.{enabled, protocols}` policy gates (`handle-codex.mjs:860-904`,
        // `codex-restriction.mjs:11-44`, `gemini/routes.mjs:7054`).
        // Standalone Google AI Plan access point works even when CRAGGemini (`routing.gemini.enabled`) is off.
        if gemini_transport_override != Some(GeminiTransportOverride::GoogleAiPlanOnly) {
            if let Err(err) = crate::routing_gates::evaluate_platform_routing_gates(
                model_family,
                &ctx.endpoint_kind,
                origin_pool_id.as_str(),
                panel_diagnostics,
                &ctx.headers,
                &ctx.raw_body,
                &routing_snap.raw,
            ) {
                return Ok(PreDispatchIngressOutcome::ShortCircuit(
                    UnifiedExecutionOutcome::Immediate(write_error_as(inbound_proto, &err)),
                ));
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
                                    .map(|r| json!({ "relay_reject": r }).to_string()),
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
                                            "code": "blocked_client",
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
                                code: CompactString::const_new("blocked_client"),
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
        if !panel_diagnostics {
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
        let inbound_parent_session_id =
            extract_inbound_parent_session_id(&ctx.headers, inbound_body_json);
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
        let effective_legacy_session_id = sched_identity.legacy_session_id;
        let effective_client_session_id: Option<String> = sched_identity
            .audit_session_id
            .as_ref()
            .map(|s| s.to_string())
            .or_else(|| facts.session_key.clone());
        let effective_session_id_source = sched_identity.session_id_source;
        let effective_parent_session_id = sched_identity.parent_session_id;
        let mut is_ephemeral_probe = sched_identity.is_ephemeral_probe;
        let mut has_stable_scheduler_session = sched_identity.has_stable_session;
        // Collapse `resp_1 -> resp_2 -> resp_3` `previous_response_id` chains back to the root session.
        if effective_session_id_source.as_deref() == Some("explicit") {
            if let Some(prev_id) = effective_pre_session_id
                .as_deref()
                .filter(|s| is_valid_previous_response_id(s))
            {
                if let Some(root_sid) = self.previous_responses().lookup_session_root(prev_id) {
                    effective_pre_session_id = Some(root_sid);
                }
            }
        }
        // Resolve Gemini tool-continuation binding BEFORE `AcquireRequest` so tool-result
        // turns reuse the bound sticky `session_id` and stay on the same CRAGGemini account.
        let is_pre_gemini_compact = ctx.endpoint_kind
            == InboundEndpointKind::OpenAiResponsesCompact
            || has_compact_header(&ctx.headers);
        let (continuation_call_ids, trailing_tool_result_count) =
            if model_family == ModelFamily::Gemini && !is_pre_gemini_compact {
                extract_trailing_tool_result_call_ids(inbound_proto, inbound_body_json)
            } else {
                (Vec::new(), 0)
            };
        let has_trailing_tool_results = trailing_tool_result_count > 0;
        let direct_continuation_binding = if !continuation_call_ids.is_empty() {
            self.gemini_tool_continuations()
                .resolve_by_call_ids(&continuation_call_ids)
        } else {
            None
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
                gemini_transport_override,
                gap_client,
                gap_config,
                origin_pool_id,
                effective_device_id,
                machine_id,
                inbound_body_json_arc,
                caller_identity,
                effective_pre_session_id,
                effective_legacy_session_id,
                effective_client_session_id,
                effective_session_id_source,
                effective_parent_session_id,
                is_ephemeral_probe,
                has_stable_scheduler_session,
                continuation_call_ids,
                trailing_tool_result_count,
                has_trailing_tool_results,
                direct_continuation_binding,
                gemini_prefix_seed,
                gemini_owner_scope_str,
                gemini_ban_model,
                gemini_ban_session_id,
                afo_buyer_scope,
            },
        )))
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

    pub(super) fn resolve_codex_file_pin(
        &self,
        ctx: &UnifiedRequestContext,
        inbound_body_json: &Value,
        inbound_proto: WireProtocol,
        model_family: ModelFamily,
    ) -> Result<Option<NodeKey>, UnifiedExecutionOutcome> {
        let mut file_pinned_node_key: Option<NodeKey> = None;
        for fid in crate::codex_uds::extract_referenced_file_ids(inbound_body_json) {
            match self
                .codex_file_registry()
                .lookup_checked(&fid, ctx.api_key.id.as_str())
            {
                crate::codex_uds::CodexFileLookupResult::NotTracked => {}
                crate::codex_uds::CodexFileLookupResult::ForbiddenOwner => {
                    let err = CanonicalStreamError {
                        code: CompactString::const_new("file_access_denied"),
                        message: format!(
                            "Referenced file_id '{fid}' does not belong to this API key"
                        ),
                        status: 403,
                        retryable: false,
                        is_context_length_exceeded: false,
                    };
                    return Err(UnifiedExecutionOutcome::Immediate(write_error_as(
                        inbound_proto,
                        &err,
                    )));
                }
                crate::codex_uds::CodexFileLookupResult::Owned(rec) => {
                    if let Some(ref existing) = file_pinned_node_key {
                        if *existing != rec.node_key {
                            let err = CanonicalStreamError {
                                code: CompactString::const_new("conflicting_file_accounts"),
                                message: "Referenced file_ids belong to different Codex accounts and cannot be combined in one request".to_owned(),
                                status: 400,
                                retryable: false,
                                is_context_length_exceeded: false,
                            };
                            return Err(UnifiedExecutionOutcome::Immediate(write_error_as(
                                inbound_proto,
                                &err,
                            )));
                        }
                    } else {
                        file_pinned_node_key = Some(rec.node_key);
                    }
                }
            }
        }
        Ok(if model_family == ModelFamily::Openai {
            file_pinned_node_key
        } else {
            None
        })
    }
}
