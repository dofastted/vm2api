use super::{
    AnthropicApiDirectBuilder, AnyUpstreamDecoder, ApiEndpointRecord, Arc, AttemptDraft, BTreeMap,
    Bytes, CcNativeBuildOptions, CcNativeBuilder, CcPromptSectionsConfig, CcZeroBillingConfig,
    ClaudeUpstreamEventDecoder, ClientOrigin, CodexKernelEnvelopeConfig, CodexOAuthBuilder,
    CompactString, CragDispatchRequest, CragPromptSpec, DEFAULT_CRAG_MESSAGES_PATH,
    DebugOutboundCapture, DispatchedAttemptMeta, Duration, FailoverConfig, FailoverRunner,
    FlatBlock, GatewayError, GeminiApiDirectBuilder, GeminiNativeBuilder,
    GeminiUpstreamEventDecoder, GoogleAiPlanConfig, GoogleInteractionsBuilder,
    GoogleInteractionsUpstreamEventDecoder, HeaderMap, Instant, OfficialCcOriginTier,
    OpenAiApiDirectBuilder, OpenAiApiDirectPayload, OpenAiChatUpstreamEventDecoder,
    OpenAiDirectWireMode, OutboundSessionInput, ParsedInbound, PersonaHideConfig, PlatformBuilder,
    PromptPolicySource, ProtoCacheTtl, ResolvedPromptPolicy, ResponsesUpstreamEventDecoder,
    SelectedSubKey, SlotContext, StatusCode, SystemPromptMode, TargetChannel, UnifiedRawStream,
    UnifiedRequestContext, UpstreamStreamError, Value, WireProtocol, build_cc_persona_mask_audit,
    build_unified_outbound_epoch, codex_kernel_options_from_routing, correlation_id,
    draft_has_video, eager_tool_streaming_enabled, effective_api_direct_cache_ttl,
    ensure_uuid_v4_installation_id, extract_session_id_from_anthropic_body,
    extract_session_id_from_metadata, flatten_headers_lowercase, normalize_reasoning_effort,
    outbound_session_mode_from_routing, parse_gemini_endpoint_path, proto_to_ir_cache_ttl,
    resolve_anthropic_logged_reasoning_effort, resolve_codex_logged_reasoning_effort,
    resolve_effective_prompt_mask_enabled, resolve_gemini_default_google_search,
    resolve_gemini_logged_reasoning_effort, resolve_outbound_session_id, resolve_proto_cache_ttl,
    session_context_discriminator, session_id_for_log, third_party_request_has_zero_cache_signals,
    uuid_from_seed, vm_accepts_caller_cwd, vm_crag_body_caps, vm_supports_count_tokens_prompt_spec,
    vm_supports_request_cache_ttl_none,
};
use gateway_platform::codex_oauth::CodexKeyScope;
use gateway_proto::session_identity::{
    extract_direct_caller_session, is_valid_previous_response_id, unwrap_ws_response_envelope,
};

pub(super) fn uses_caller_body(ep: &ApiEndpointRecord) -> bool {
    ep.body_policy
        .as_ref()
        .and_then(|v| v.as_str().or_else(|| v.get("mode").and_then(Value::as_str)))
        .is_some_and(|p| p.trim().eq_ignore_ascii_case("caller"))
}

const SIWC_UNSUPPORTED_FIELDS: [&str; 22] = [
    "background",
    "conversation",
    "max_output_tokens",
    "max_tool_calls",
    "metadata",
    "moderation",
    "multi_agent",
    "prompt",
    "prompt_cache_retention",
    "safety_identifier",
    "temperature",
    "top_logprobs",
    "top_p",
    "truncation",
    "user",
    "audio",
    "video",
    "computer_use_preview",
    "file_search",
    "programmatic_tool_calling",
    // here so a translation cannot silently change the caller's requested behavior.
    "max_tokens",
    "max_completion_tokens",
];

fn siwc_unsupported_media(draft: &AttemptDraft) -> Option<String> {
    for item in draft.items() {
        match &item.block {
            FlatBlock::Media(media) => match media.kind {
                gateway_ir::MediaKind::Audio => return Some("input.audio".to_owned()),
                gateway_ir::MediaKind::Video => return Some("input.video".to_owned()),
                gateway_ir::MediaKind::Image | gateway_ir::MediaKind::Document => {}
            },
            FlatBlock::ToolResult { attachments, .. } => {
                for media in attachments {
                    match media.kind {
                        gateway_ir::MediaKind::Audio => {
                            return Some("input.audio".to_owned());
                        }
                        gateway_ir::MediaKind::Video => {
                            return Some("input.video".to_owned());
                        }
                        gateway_ir::MediaKind::Image | gateway_ir::MediaKind::Document => {}
                    }
                }
            }
            _ => {}
        }
    }
    None
}

fn siwc_unsupported_tool_type(tool: &Value) -> Option<String> {
    let tool_type = tool.get("type").and_then(Value::as_str).unwrap_or("");
    if tool_type == "namespace" {
        return tool
            .get("tools")
            .and_then(Value::as_array)
            .and_then(|tools| tools.iter().find_map(siwc_unsupported_tool_type));
    }
    if matches!(tool_type, "function" | "custom" | "web_search")
        || tool_type.starts_with("web_search_")
    {
        return None;
    }
    matches!(
        tool_type,
        "image_generation"
            | "file_search"
            | "code_interpreter"
            | "computer_use_preview"
            | "computer_use"
            | "mcp"
            | "hosted_mcp"
            | "tool_search"
            | "programmatic_tool_calling"
    )
    .then(|| format!("tools.{tool_type}"))
}

fn siwc_unsupported_capability(inbound: Option<&Value>, draft: &AttemptDraft) -> Option<String> {
    if let Some(media) = siwc_unsupported_media(draft) {
        return Some(media);
    }
    siwc_request_capability_error(inbound?, false, draft.passthrough().responses_prev_expanded)
}

fn siwc_input_contains_video(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.iter().any(siwc_input_contains_video),
        Value::Object(object) => {
            object
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|kind| matches!(kind, "input_video" | "video" | "video_url"))
                || object.contains_key("video_url")
                || object.values().any(siwc_input_contains_video)
        }
        _ => false,
    }
}

fn siwc_unsupported_body_field(body: &Value) -> Option<String> {
    let body = body.as_object()?;
    SIWC_UNSUPPORTED_FIELDS
        .iter()
        .find(|field| body.contains_key(**field))
        .map(|field| (*field).to_owned())
        .or_else(|| {
            body.get("tools")
                .and_then(Value::as_array)
                .and_then(|tools| tools.iter().find_map(siwc_unsupported_tool_type))
        })
        .or_else(|| {
            body.get("input")
                .and_then(Value::as_array)
                .and_then(|items| {
                    items.iter().find_map(|item| {
                        (item.get("type").and_then(Value::as_str) == Some("additional_tools"))
                            .then(|| {
                                item.get("tools")
                                    .and_then(Value::as_array)
                                    .and_then(|tools| {
                                        tools.iter().find_map(siwc_unsupported_tool_type)
                                    })
                            })
                            .flatten()
                    })
                })
        })
        .or_else(|| {
            body.get("input")
                .is_some_and(siwc_input_contains_video)
                .then(|| "input.video".to_owned())
        })
}

pub(super) fn siwc_request_requires_ordinary_codex(
    body: &Value,
    input_audio: bool,
    previous_response_expanded: bool,
) -> bool {
    input_audio
        || (!previous_response_expanded && body.get("previous_response_id").is_some())
        || siwc_unsupported_body_field(body).is_some()
}

pub(super) fn siwc_request_capability_error(
    body: &Value,
    input_audio: bool,
    previous_response_expanded: bool,
) -> Option<String> {
    if input_audio {
        return Some("input.audio".to_owned());
    }
    if !previous_response_expanded && body.get("previous_response_id").is_some() {
        return Some("previous_response_id".to_owned());
    }
    siwc_unsupported_body_field(body)
}

fn normalize_siwc_tool_transport(body: &mut Value) -> Result<(), String> {
    if !body.is_object() {
        return Err("SIWC request must be a JSON object".to_owned());
    }
    if let Some(field) = siwc_unsupported_body_field(body) {
        return Err(format!("siwc_unsupported_capability:{field}"));
    }
    let Some(body_object) = body.as_object_mut() else {
        return Err("SIWC request must be a JSON object".to_owned());
    };
    let mut additional_tools = Vec::new();
    if let Some(tools) = body_object.get_mut("tools").and_then(Value::as_array_mut) {
        tools.retain(|tool| {
            let move_to_additional = matches!(
                tool.get("type").and_then(Value::as_str),
                Some("function" | "custom")
            );
            if move_to_additional {
                additional_tools.push(tool.clone());
            }
            !move_to_additional
        });
    }
    if body_object
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(Vec::is_empty)
    {
        body_object.remove("tools");
    }
    if let Some(input) = body_object.get_mut("input").and_then(Value::as_array_mut) {
        let mut had_additional_tools = false;
        let mut stable_input =
            Vec::with_capacity(input.len() + usize::from(!additional_tools.is_empty()));
        let mut client_additional_tools = Vec::new();
        for mut item in input.drain(..) {
            if item.get("type").and_then(Value::as_str) == Some("additional_tools") {
                had_additional_tools = true;
                let Some(existing_tools) = item.get("tools").and_then(Value::as_array) else {
                    return Err("SIWC additional_tools must contain a tools array".to_owned());
                };
                client_additional_tools.extend(existing_tools.iter().cloned());
                continue;
            }
            if item.get("role").and_then(Value::as_str) == Some("system") {
                if let Some(object) = item.as_object_mut() {
                    object.insert("role".to_owned(), Value::String("developer".to_owned()));
                }
            }
            stable_input.push(item);
        }
        if had_additional_tools || !additional_tools.is_empty() {
            client_additional_tools.extend(additional_tools);
            let insert_at = stable_input
                .iter()
                .position(|item| item.get("role").and_then(Value::as_str) != Some("developer"))
                .unwrap_or(stable_input.len());
            stable_input.insert(
                insert_at,
                serde_json::json!({
                    "type": "additional_tools",
                    "tools": client_additional_tools,
                }),
            );
        }
        *input = stable_input;
    } else if !additional_tools.is_empty() {
        return Err("SIWC request input must be an array".to_owned());
    }
    Ok(())
}

// session and the selected account are never sources of client identity.
fn copy_anthropic_client_headers(src: &HeaderMap, dst: &mut HeaderMap) {
    for name in [
        "accept",
        "content-type",
        "user-agent",
        "x-app",
        "anthropic-version",
        "anthropic-beta",
        "x-stainless-lang",
        "x-stainless-package-version",
        "x-stainless-os",
        "x-stainless-arch",
        "x-stainless-runtime",
        "x-stainless-runtime-version",
        "x-stainless-retry-count",
        "x-stainless-timeout",
        "x-stainless-helper-method",
        "x-client-request-id",
        "x-claude-code-session-id",
        "x-claude-code-agent-id",
        "x-claude-code-request-class",
    ] {
        if src.get_all("connection").iter().any(|v| {
            v.to_str().map_or(true, |s| {
                s.split(',')
                    .any(|token| token.trim().eq_ignore_ascii_case(name))
            })
        }) {
            if name == "anthropic-beta" {
                dst.remove(name);
            }
            continue;
        }
        if name == "anthropic-beta" {
            continue;
        }
        let fields = src.get_all(name);
        let mut values = fields.iter();
        if let Some(value) = values.next()
            && values.next().is_none()
            && !value.is_empty()
        {
            dst.insert(name, value.clone());
        }
    }
}

fn caller_tools_match(source: &[Value], built: &[Value]) -> bool {
    source.len() == built.len()
        && source.iter().zip(built).all(|(src, dst)| {
            if src == dst {
                return true;
            }
            let (Some(a), Some(b)) = (src.as_object(), dst.as_object()) else {
                return false;
            };
            a.len() == b.len()
                && src["input_schema"]
                    .as_object()
                    .is_some_and(|s| s.len() == 1)
                && src["input_schema"]["type"] == "object"
                && dst["input_schema"]
                    .as_object()
                    .is_some_and(|s| s.len() == 2)
                && dst["input_schema"]["type"] == "object"
                && dst["input_schema"]["properties"]
                    .as_object()
                    .is_some_and(|p| p.is_empty())
                && a.iter()
                    .all(|(k, v)| k == "input_schema" || b.get(k) == Some(v))
        })
}

fn can_send_caller_json(
    body: &Value,
    draft: &AttemptDraft,
    slot: &SlotContext,
    built: &gateway_platform::api_direct::AnthropicApiDirectPayload,
) -> bool {
    let base = draft.shared_base();
    if !slot.allows_raw_fast_path(draft.facts())
        || !draft.id_map.is_empty()
        || draft.home_path_rewrote_text
        || draft.directives() != base.directives
        || draft.items() != base.items
        || draft.tools() != base.tools
        || draft.params() != &base.params
        || draft.tool_choice() != &base.tool_choice
        || body.get("_kinAccountId").is_some()
        || body["metadata"].get("_kinAccountId").is_some()
        || body.get("extension").is_some()
        || body.get("previous_response_id").is_some()
    {
        return false;
    }
    if body["model"].as_str() != Some(built.model.as_str())
        || body["max_tokens"] != built.max_tokens
        || body
            .get("stream")
            .map_or(built.stream, |s| s.as_bool() != Some(built.stream))
        || body["temperature"].as_f64() != built.temperature
        || body["top_p"].as_f64() != built.top_p
        || body["top_k"].as_u64() != built.top_k.map(u64::from)
        || body.get("thinking") != built.thinking.as_ref()
        || body.get("tool_choice") != built.tool_choice.as_ref()
        || body.get("context_management") != built.context_management.as_ref()
        || body.get("output_config") != built.output_config.as_ref()
        || body.get("cache_control") != built.cache_control.as_ref()
        || !caller_tools_match(
            body["tools"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default(),
            built.tools.as_deref().unwrap_or_default(),
        )
    {
        return false;
    }
    // actual text so a translation, signature removal or tool repair cannot be undone.
    let Some(messages) = body["messages"].as_array() else {
        return false;
    };
    if messages.len() != built.messages.len()
        || !messages.iter().zip(&built.messages).all(|(src, dst)| {
            if src["role"] != dst["role"] || src.get("cache_control").is_some() {
                return false;
            }
            if src["content"] == dst["content"] {
                return true;
            }
            let Some(text) = src["content"].as_str() else {
                return false;
            };
            dst["content"].as_array().is_some_and(|blocks| {
                matches!(blocks.as_slice(), [one] if one["type"] == "text" && one["text"] == text)
            })
        })
    {
        return false;
    }
    // Caller mode retains the caller's own billing line, which the generic builder
    fn cache(blocks: &[Value]) -> impl Iterator<Item = &Value> {
        blocks.iter().filter_map(|b| b.get("cache_control"))
    }
    cache(
        body["system"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default(),
    )
    .eq(cache(built.system.as_deref().unwrap_or_default()))
}

impl FailoverRunner {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn dispatch_api_direct_http(
        &self,
        ep: &ApiEndpointRecord,
        endpoint_path: &str,
        upstream_model: String,
        body_bytes: Bytes,
        headers: HeaderMap,
        fb_timeout: Duration,
        idle_timeout: Duration,
        selected_sub_key: Option<&SelectedSubKey>,
        submission: &mut crate::error::SubmissionState,
    ) -> Result<crate::api_direct::ApiDirectResponse, crate::error::UpstreamStreamError> {
        let fallback;
        let sub_key = if let Some(key) = selected_sub_key {
            key
        } else {
            fallback = self
                .api_direct_client()
                .select_sub_key(ep, &Default::default(), self.engine().now_ms())
                .ok_or_else(|| {
                    UpstreamStreamError::new(
                        crate::error::UpstreamTransportKind::Protocol,
                        "api endpoint has no ready sub-keys",
                    )
                })?;
            &fallback
        };
        self.api_direct_client()
            .dispatch_selected_http_tracked(
                ep,
                endpoint_path,
                upstream_model,
                body_bytes,
                headers,
                self.config().tls_mode,
                fb_timeout,
                idle_timeout,
                sub_key,
                submission,
            )
            .await
    }

    pub(super) fn resolve_pinned_cache_ttl_for_attempt(
        &self,
        ctx: &UnifiedRequestContext,
        draft: &AttemptDraft,
        inbound_val: Option<&Value>,
        routing_raw: &Value,
        fallback_session_seed: Option<&str>,
        resolved_cache_ttl: Option<ProtoCacheTtl>,
    ) -> ProtoCacheTtl {
        if let Some(ttl) = resolved_cache_ttl {
            return ttl;
        }
        let ttl_pin_key = fallback_session_seed
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                draft
                    .facts()
                    .session_key
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("");
        if let Some(raw_val) = inbound_val {
            let body_for_ttl =
                (draft.facts().inbound_proto == WireProtocol::Anthropic).then_some(raw_val);
            self.resolve_and_pin_cache_ttl(&ctx.headers, body_for_ttl, routing_raw, ttl_pin_key)
        } else {
            let hdr_ttl = ctx
                .headers
                .get("x-kin-cache-ttl")
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let wanted = match hdr_ttl {
                Some(raw) => ProtoCacheTtl::parse(raw, ProtoCacheTtl::OneHour),
                None => resolve_proto_cache_ttl(draft, routing_raw),
            };
            self.conversation_cache_ttl_pin().lock().unwrap().pin(
                ttl_pin_key,
                wanted,
                self.engine().now_ms(),
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn dispatch_built_attempt_with_sub_key(
        &self,
        hop_request_id: &mut Option<String>,
        codex_http_fallback: &mut super::codex_ws_fallback::CodexHttpFallback,
        gemini_turn_meta: &mut crate::craggemini_client::GeminiTurnDispatchMeta,
        google_submission: &mut crate::google_ai_plan::GoogleAiPlanSubmission,
        submission: &mut crate::error::SubmissionState,
        ctx: &UnifiedRequestContext,
        inbound: &ParsedInbound,
        draft: &AttemptDraft,
        slot_ctx: &SlotContext,
        vm_rec: Option<&gateway_store::VmRuntimeRecord>,
        codex_response_owner: Option<&super::CodexResponseOwner>,
        ep_rec: Option<&ApiEndpointRecord>,
        selected_sub_key: Option<&SelectedSubKey>,
        eff_cfg: &FailoverConfig,
        routing_raw: &Value,
        fallback_session_seed: Option<&str>,
        stood_in: bool,
        reset_generation: u64,
        capture_outbound: bool,
        resolved_cache_ttl: Option<ProtoCacheTtl>,
        prompt_policy: &ResolvedPromptPolicy,
        turn_binding: Option<&scheduler_proto::GeminiTurnBinding>,
        turn_sessions: &[String],
        pre_commit_deadline: Option<Instant>,
        mut inflight: Option<&mut super::UnifiedInflightGuard>,
    ) -> Result<
        (
            StatusCode,
            HeaderMap,
            UnifiedRawStream,
            AnyUpstreamDecoder,
            DispatchedAttemptMeta,
        ),
        GatewayError,
    > {
        use gateway_platform::gemini_native::GeminiPromptPayload;
        *gemini_turn_meta = crate::craggemini_client::GeminiTurnDispatchMeta::default();
        codex_http_fallback.begin_attempt();
        let mut publish_session = |session: Option<&str>| {
            if let (Some(guard), Some(id)) = (inflight.as_deref_mut(), session) {
                guard.update_phase(|meta| meta.outbound_session_id = Some(CompactString::from(id)));
            }
        };
        let gemini_prompt_audit = |payload| {
            if super::request_prep::resolve_effective_gemini_prompt_mask_enabled(
                slot_ctx,
                prompt_policy,
                vm_rec,
                routing_raw,
            ) {
                Some(
                    gateway_platform::gemini_native::build_gemini_persona_mask_audit(
                        draft, payload,
                    ),
                )
            } else {
                None
            }
        };
        let inbound_val = if slot_ctx.channel == TargetChannel::GeminiCrag {
            None
        } else {
            inbound.raw_json()
        };
        let (raw_fb_timeout_ms, raw_idle_timeout_ms) = if slot_ctx.channel
            == TargetChannel::GeminiCrag
        {
            let (fb, idle) = eff_cfg.resolve_gemini_timeouts_ms(routing_raw);
            let raw = ctx.raw_body.as_ref();
            let tokens = if !crate::gemini_timeout_scope::needs_token_estimate(raw.len()) {
                0
            } else if let Some(body) = inbound.cached_json_for(raw) {
                crate::gemini_timeout_scope::estimate_input_tokens(body)
            } else {
                crate::gemini_timeout_scope::estimate_input_tokens_from_raw(raw)
            };
            let adaptive_fb =
                crate::gemini_timeout_scope::adaptive_first_byte_timeout_ms(fb, tokens);
            (
                FailoverConfig::weight_gemini_first_byte_ms(adaptive_fb, draft_has_video(draft)),
                idle,
            )
        } else {
            (
                eff_cfg.first_byte_timeout_ms,
                eff_cfg.stream_idle_timeout_ms,
            )
        };
        let (fb_timeout_ms, idle_timeout_ms) = if let Some(d) = pre_commit_deadline {
            let rem_ms = d
                .saturating_duration_since(Instant::now())
                .as_millis()
                .min(u64::MAX as u128) as u64;
            if rem_ms == 0 {
                return Err(UpstreamStreamError::new(
                    crate::error::UpstreamTransportKind::Timeout,
                    "upstream pre-commit deadline exceeded before dispatch".to_owned(),
                )
                .into());
            }
            (raw_fb_timeout_ms.min(rem_ms.max(1)), raw_idle_timeout_ms)
        } else {
            (raw_fb_timeout_ms, raw_idle_timeout_ms)
        };
        let fb_timeout = Duration::from_millis(fb_timeout_ms);
        let idle_timeout = Duration::from_millis(idle_timeout_ms);

        match slot_ctx.channel {
            TargetChannel::CcNativeCrag | TargetChannel::CcNativeShm => {
                let http_mock = std::env::var("KIN_CRAG_MOCK_HTTP_URL")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        vm_rec
                            .filter(|v| v.dataplane.eq_ignore_ascii_case("http_mock"))
                            .and_then(|v| v.proxy_url.clone())
                    });

                let effective_preset_for_sections = slot_ctx
                    .persona_preset
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("official_full");
                let outbound_session_mode = outbound_session_mode_from_routing(routing_raw);
                let outbound_epoch = build_unified_outbound_epoch(
                    stood_in,
                    slot_ctx.slot_id.as_str(),
                    slot_ctx.account_id.as_str(),
                    reset_generation,
                );
                let slot_epoch = vm_rec
                    .map_or(0, |v| v.slot_epoch)
                    .saturating_add(reset_generation);
                let user_agent = ctx
                    .headers
                    .get(http::header::USER_AGENT)
                    .and_then(|v| v.to_str().ok());
                let client_discriminator = session_context_discriminator(
                    ctx.client_ip.as_deref(),
                    user_agent,
                    Some(ctx.api_key.id.as_str()),
                );
                let effective_requested_ttl = self.resolve_pinned_cache_ttl_for_attempt(
                    ctx,
                    draft,
                    inbound_val,
                    routing_raw,
                    fallback_session_seed,
                    resolved_cache_ttl,
                );
                let cache_breakpoints_none = slot_ctx.channel == TargetChannel::CcNativeCrag
                    && http_mock.is_none()
                    && vm_rec.is_some_and(|v| vm_supports_request_cache_ttl_none(self.engine(), v))
                    && third_party_request_has_zero_cache_signals(draft, &ctx.headers, inbound_val);
                let mut resolved_sections = if prompt_policy.source == PromptPolicySource::Pool
                    && prompt_policy.mode == SystemPromptMode::Official
                {
                    CcPromptSectionsConfig::default_for_preset(effective_preset_for_sections)
                } else {
                    CcPromptSectionsConfig::from_routing_compat(
                        routing_raw,
                        effective_preset_for_sections,
                    )
                };
                if matches!(
                    slot_ctx.channel,
                    TargetChannel::CcNativeCrag | TargetChannel::CcNativeShm
                ) && matches!(effective_preset_for_sections, "official" | "official_full")
                {
                    let env = &mut resolved_sections.environment;
                    let compat = &routing_raw["compatibility"];
                    let env_default = effective_preset_for_sections == "official_full";
                    let master = compat["persona_env_presets"][effective_preset_for_sections]
                        .as_bool()
                        .unwrap_or(env_default);
                    let tz_on = compat["persona_timezone_presets"][effective_preset_for_sections]
                        .as_bool()
                        .unwrap_or(true);
                    let loc_on = compat["persona_locale_presets"][effective_preset_for_sections]
                        .as_bool()
                        .unwrap_or(true);
                    env.timezone = master && tz_on;
                    env.locale = master && loc_on;
                    if master {
                        if let Some(vm) = vm_rec {
                            env.timezone_value = vm.slot_timezone.clone();
                            env.locale_value = vm.slot_locale.clone();
                        }
                    } else {
                        env.timezone_value = None;
                        env.locale_value = None;
                    }
                }
                let supports_ct_prompt_spec =
                    vm_rec.is_some_and(|v| vm_supports_count_tokens_prompt_spec(self.engine(), v));
                let build_opts = CcNativeBuildOptions {
                    emit_fixed_system_on_crag: http_mock.is_some()
                        || (draft.semantics().is_count_tokens && !supports_ct_prompt_spec),
                    crag_count_tokens_prompt_spec_v1: supports_ct_prompt_spec,
                    eager_tool_streaming: Some(eager_tool_streaming_enabled(routing_raw)),
                    thinking_display_passthrough: routing_raw["compatibility"]["thinking_display"]
                        .as_str()
                        .is_some_and(|s| s.trim().eq_ignore_ascii_case("passthrough")),
                    prompt_sections: Some(resolved_sections),
                    zero_billing: Some(CcZeroBillingConfig::from_routing_compat(routing_raw)),
                    outbound_session_mode: Some(outbound_session_mode.to_owned()),
                    session_id_seed: vm_rec
                        .and_then(|v| v.session_id_seed.as_ref())
                        .map(|s| s.to_string()),
                    slot_epoch,
                    outbound_epoch: Some(outbound_epoch),
                    scheduler_session_id: fallback_session_seed
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                    strict_passthrough: slot_ctx.official_passthrough
                        && !slot_ctx.fixed_official
                        && !slot_ctx.slot_switched
                        && !slot_ctx.session_purified,
                    client_discriminator: Some(client_discriminator),
                    cache_ttl: Some(proto_to_ir_cache_ttl(effective_requested_ttl)),
                    cache_breakpoints_none,
                    ..CcNativeBuildOptions::default()
                };
                let mut outbound = CcNativeBuilder::new()
                    .fill_with_options(draft, slot_ctx, &build_opts)
                    .map_err(|e| {
                        GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(
                            e.to_string(),
                        ))
                    })?;
                let sent_cache_ttl = if cache_breakpoints_none {
                    ProtoCacheTtl::None
                } else {
                    outbound
                        .transport_envelope
                        .as_ref()
                        .and_then(|env| env.get("cache_ttl"))
                        .and_then(Value::as_str)
                        .map(|s| ProtoCacheTtl::parse(s, effective_requested_ttl))
                        .unwrap_or(ProtoCacheTtl::FiveMin)
                };
                let upstream_model = outbound.payload.model.clone();
                let outbound_session_id = extract_session_id_from_metadata(
                    outbound.payload.metadata.as_ref(),
                )
                .or_else(|| {
                    outbound
                        .headers
                        .get("x-claude-code-session-id")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| session_id_for_log(Some(s)))
                });
                publish_session(outbound_session_id.as_deref());
                let reasoning_effort = resolve_anthropic_logged_reasoning_effort(
                    outbound.payload.output_config.as_ref(),
                    Some(&outbound.payload.messages),
                    outbound.payload.thinking.as_ref(),
                    None,
                    "",
                    None,
                );
                let has_tools = !draft.tools().is_empty()
                    || outbound
                        .payload
                        .tools
                        .as_ref()
                        .is_some_and(|t| !t.is_empty());
                let is_official_cc = draft.facts().client_origin.is_verified_official_cc();
                let is_official_aux = matches!(
                    draft.facts().client_origin,
                    ClientOrigin::OfficialClaudeCode {
                        tier: OfficialCcOriginTier::OfficialAuxiliary,
                        ..
                    }
                );
                let mask_enabled = resolve_effective_prompt_mask_enabled(
                    is_official_cc,
                    is_official_aux,
                    slot_ctx.official_passthrough,
                    prompt_policy,
                    vm_rec,
                    slot_ctx.persona_preset.as_deref(),
                    routing_raw,
                );
                let (attempt_persona_hide, attempt_persona_mask) = if mask_enabled {
                    let audit = build_cc_persona_mask_audit(
                        inbound_val,
                        draft,
                        slot_ctx,
                        &outbound.payload,
                        outbound.transport_envelope.as_ref(),
                        &build_opts,
                    );
                    (
                        Some(audit.persona_hide).filter(PersonaHideConfig::is_active),
                        audit.persona_mask,
                    )
                } else {
                    (None, None)
                };

                if let Some(mock_url) = http_mock {
                    let body_bytes =
                        Bytes::from(serde_json::to_vec(&outbound.payload).map_err(|e| {
                            GatewayError::Upstream(format!("serialize outbound payload: {e}"))
                        })?);
                    let outbound_capture = capture_outbound.then(|| DebugOutboundCapture {
                        body: serde_json::from_slice::<Value>(&body_bytes).ok(),
                        body_source: Some("gateway"),
                        headers: Some(flatten_headers_lowercase(&outbound.headers)),
                        cli_final_headers: None,
                    });
                    let attempt_meta = DispatchedAttemptMeta {
                        upstream_model: upstream_model.clone(),
                        outbound_session_id,
                        actual_reasoning_effort: reasoning_effort,
                        has_tools,
                        outbound_capture,
                        effective_cache_ttl: Some(sent_cache_ttl),
                        outbound_max_tokens: Some(outbound.payload.max_tokens),
                        persona_hide: attempt_persona_hide.clone(),
                        persona_mask: attempt_persona_mask.clone(),
                        codex_kernel_account: None,
                        codex_interrupt_transport: None,
                        service_tier_policy: gateway_ir::PoolServiceTierPolicy::FollowClient,
                        outbound_service_tier: None,
                        service_tier_trace: None,
                    };
                    let ep = ApiEndpointRecord {
                        id: slot_ctx.slot_id.clone(),
                        node_key: CompactString::from(format!("claude_vm:{}", slot_ctx.slot_id)),
                        base_url: mock_url,
                        api_key: String::new(),
                        protocol: "anthropic".into(),
                        proxy_url: None,
                        headers: BTreeMap::new(),
                        body_policy: None,
                        model_map: BTreeMap::new(),
                        enabled: true,
                        ..ApiEndpointRecord::default()
                    };
                    let resp = self
                        .dispatch_api_direct_http(
                            &ep,
                            outbound.endpoint_path.as_str(),
                            upstream_model,
                            body_bytes,
                            outbound.headers,
                            fb_timeout,
                            idle_timeout,
                            None,
                            submission,
                        )
                        .await?;
                    let dec =
                        ClaudeUpstreamEventDecoder::with_account_id(slot_ctx.account_id.clone());
                    return Ok((
                        resp.status,
                        resp.headers,
                        UnifiedRawStream::ApiDirect(resp.body),
                        AnyUpstreamDecoder::Anthropic(dec),
                        attempt_meta,
                    ));
                }

                let vm = vm_rec.ok_or_else(|| {
                    GatewayError::Upstream(format!(
                        "missing VmRuntimeRecord for Claude slot `{}`",
                        slot_ctx.slot_id
                    ))
                })?;
                let accepts_caller_cwd = vm_accepts_caller_cwd(self.engine(), vm);
                let clean_prompt_spec: Option<CragPromptSpec> = match outbound
                    .transport_envelope
                    .as_ref()
                    .and_then(|env| env.get("crag_prompt_spec"))
                {
                    Some(v) => match serde_json::from_value::<CragPromptSpec>(v.clone()) {
                        Ok(spec) => {
                            let mut clean = spec.sanitized();
                            if !accepts_caller_cwd {
                                clean.sections.environment.cwd = None;
                            }
                            Some(clean)
                        }
                        Err(err) => {
                            tracing::warn!(
                                slot_id = %slot_ctx.slot_id,
                                error = %err,
                                "failed to deserialize crag_prompt_spec from CcNativeBuilder transport_envelope"
                            );
                            return Err(GatewayError::Upstream(format!(
                                "invalid crag_prompt_spec generated for slot `{}`: {err}",
                                slot_ctx.slot_id
                            )));
                        }
                    },
                    None => None,
                };
                if !draft.semantics().is_count_tokens
                    && matches!(draft.params().thinking, gateway_ir::ThinkingMode::Disabled)
                {
                    outbound.payload.thinking = Some(serde_json::json!({"type":"disabled"}));
                }
                let body_bytes = crate::crag_uds::serialize_crag_body_once_with_rolling_compat(
                    &outbound.payload,
                    clean_prompt_spec.as_ref(),
                    vm_crag_body_caps(self.engine(), vm),
                )?;
                let outbound_capture = capture_outbound.then(|| DebugOutboundCapture {
                    body: serde_json::from_slice::<Value>(&body_bytes).ok(),
                    body_source: Some("gateway"),
                    headers: Some(flatten_headers_lowercase(&outbound.headers)),
                    cli_final_headers: None,
                });
                let attempt_meta = DispatchedAttemptMeta {
                    upstream_model: upstream_model.clone(),
                    outbound_session_id,
                    actual_reasoning_effort: reasoning_effort,
                    has_tools,
                    outbound_capture,
                    effective_cache_ttl: Some(sent_cache_ttl),
                    outbound_max_tokens: Some(outbound.payload.max_tokens),
                    persona_hide: attempt_persona_hide,
                    persona_mask: attempt_persona_mask,
                    codex_kernel_account: None,
                    codex_interrupt_transport: None,
                    service_tier_policy: gateway_ir::PoolServiceTierPolicy::FollowClient,
                    outbound_service_tier: None,
                    service_tier_trace: None,
                };
                let mut hdr_map = BTreeMap::new();
                for (k, v) in &outbound.headers {
                    if let Ok(s) = v.to_str() {
                        hdr_map.insert(k.as_str().to_owned(), s.to_owned());
                    }
                }
                let env_str = |key: &str| -> Option<String> {
                    outbound
                        .transport_envelope
                        .as_ref()
                        .and_then(|env| env.get(key))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                };
                let env_bool = |key: &str| -> Option<bool> {
                    outbound
                        .transport_envelope
                        .as_ref()
                        .and_then(|env| env.get(key))
                        .and_then(Value::as_bool)
                };
                let uds_cache_ttl =
                    env_str("cache_ttl").unwrap_or_else(|| sent_cache_ttl.as_str().to_owned());
                let uds_preserve_breakpoints =
                    env_bool("preserve_cache_breakpoints").unwrap_or(true);
                let uds_caller_cwd = if accepts_caller_cwd {
                    env_str("caller_cwd")
                        .or_else(|| env_str("virtual_cwd"))
                        .and_then(|s| gateway_ir::validate_caller_cwd(&s))
                } else {
                    None
                };
                let uds_virtual_cwd = if accepts_caller_cwd {
                    env_str("virtual_cwd").and_then(|s| gateway_ir::validate_caller_cwd(&s))
                } else {
                    None
                };
                let uds_first_user_prefix = env_str("first_user_prefix");
                let uds_slot_switched = env_bool("slot_switched").unwrap_or(slot_ctx.slot_switched);
                let uds_is_tool_continuation = env_bool("is_tool_continuation").unwrap_or(false);
                let uds_builtin_task_kind = env_str("builtin_task_kind");
                let uds_compaction_trigger = if uds_builtin_task_kind.as_deref() == Some("compact")
                {
                    env_str("compaction_trigger")
                        .and_then(|s| {
                            gateway_proto::wire::anthropic::normalize_compaction_trigger(&s)
                        })
                        .map(str::to_owned)
                } else {
                    None
                };
                let req = CragDispatchRequest {
                    request_id: ctx.request_id.clone(),
                    gateway_request_id: Some(ctx.request_id.clone()),
                    tenant_id: ctx.api_key.owner_id.clone(),
                    request_path: if draft.semantics().is_count_tokens {
                        crate::crag_uds::DEFAULT_CRAG_COUNT_TOKENS_PATH.to_owned()
                    } else {
                        DEFAULT_CRAG_MESSAGES_PATH.to_owned()
                    },
                    stream: outbound.payload.stream,
                    delivery_mode: eff_cfg.delivery_mode,
                    headers: hdr_map,
                    raw_body_bytes: body_bytes,
                    fallback_body_json: None,
                    queue_wait_ms: 0,
                    first_byte_timeout_ms: fb_timeout_ms,
                    stream_idle_timeout_ms: idle_timeout_ms,
                    native_handoff_v1: self.config().native_handoff_v1,
                    provider_result_v2: self.config().provider_result_v2,
                    cache_ttl: Some(uds_cache_ttl),
                    preserve_cache_breakpoints: Some(uds_preserve_breakpoints),
                    virtual_cwd: uds_virtual_cwd,
                    caller_cwd: uds_caller_cwd,
                    first_user_prefix: uds_first_user_prefix,
                    slot_switched: Some(uds_slot_switched),
                    is_tool_continuation: Some(uds_is_tool_continuation),
                    builtin_task_kind: uds_builtin_task_kind,
                    compaction_trigger: uds_compaction_trigger,
                    now_sec: Some((self.engine().now_ms() / 1000) as i64),
                };
                *hop_request_id = correlation_id(&req.request_id);
                let resp = self
                    .crag_client()
                    .dispatch_messages_tracked(
                        vm,
                        &req,
                        clean_prompt_spec.as_ref(),
                        None,
                        submission,
                    )
                    .await?;
                if let Some(flag_val) = resp
                    .headers
                    .get("x-cc-tender-quilt")
                    .and_then(|v| v.to_str().ok())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    tracing::warn!(
                        slot_id = %slot_ctx.slot_id,
                        account_id = %slot_ctx.account_id,
                        model = %attempt_meta.upstream_model,
                        x_cc_tender_quilt = %flag_val,
                        "upstream flagged request via x-cc-tender-quilt response header"
                    );
                }
                Ok((
                    resp.status,
                    resp.headers,
                    UnifiedRawStream::Crag(resp.body),
                    AnyUpstreamDecoder::Anthropic(ClaudeUpstreamEventDecoder::with_account_id(
                        slot_ctx.account_id.clone(),
                    )),
                    attempt_meta,
                ))
            }
            TargetChannel::CodexOAuth => {
                let outbound_session_mode = outbound_session_mode_from_routing(routing_raw);
                let outbound_epoch = build_unified_outbound_epoch(
                    stood_in,
                    slot_ctx.slot_id.as_str(),
                    slot_ctx.account_id.as_str(),
                    reset_generation,
                );
                let slot_epoch = vm_rec
                    .map_or(0, |v| v.slot_epoch)
                    .saturating_add(reset_generation);
                let raw_codex_caller = draft
                    .facts()
                    .session_key
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        draft
                            .passthrough()
                            .prompt_cache_key
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                    })
                    .or_else(|| {
                        fallback_session_seed
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                    })
                    .unwrap_or("");
                let key_scope = CodexKeyScope::from_routing(routing_raw, ctx.api_key.id.as_str());
                let scoped_caller = key_scope.filter(|_| !raw_codex_caller.is_empty()).map(|s| {
                    let named = Some(raw_codex_caller)
                        .filter(|id| is_valid_previous_response_id(id))
                        .and(inbound_val)
                        .and_then(|body| {
                            let (body, outer) = unwrap_ws_response_envelope(body);
                            extract_direct_caller_session("", &HeaderMap::new(), body, outer)
                                .or_else(|| {
                                    extract_direct_caller_session("", &ctx.headers, body, outer)
                                })
                        });
                    s.id(named.as_deref().unwrap_or(raw_codex_caller))
                });
                let raw_codex_caller = scoped_caller.as_deref().unwrap_or(raw_codex_caller);
                let scoped_draft = key_scope.map(|s| {
                    let mut scoped = draft.clone();
                    s.draft(&mut scoped);
                    scoped
                });
                let draft = scoped_draft.as_ref().unwrap_or(draft);
                let mut codex_headers = ctx.headers.clone();
                if let Some(s) = key_scope {
                    s.headers(&mut codex_headers);
                }
                let user_agent = ctx
                    .headers
                    .get(http::header::USER_AGENT)
                    .and_then(|v| v.to_str().ok());
                let client_discriminator = session_context_discriminator(
                    ctx.client_ip.as_deref(),
                    user_agent,
                    Some(ctx.api_key.id.as_str()),
                );
                let codex_session_id = if raw_codex_caller.is_empty() {
                    uuid_from_seed(&format!(
                        "codex-outbound:{}:{}:{}",
                        slot_ctx.account_id, slot_ctx.slot_id, ctx.request_id
                    ))
                    .to_string()
                } else {
                    resolve_outbound_session_id(&OutboundSessionInput {
                        caller_session: raw_codex_caller,
                        mode: outbound_session_mode,
                        official_client: matches!(
                            draft.facts().client_origin,
                            ClientOrigin::OfficialCodex { .. }
                        ),
                        slot_switched: slot_ctx.slot_switched,
                        session_purified: slot_ctx.session_purified,
                        account_id: slot_ctx.account_id.as_str(),
                        vm_id: slot_ctx.slot_id.as_str(),
                        session_id_seed: vm_rec.and_then(|v| v.session_id_seed.as_deref()),
                        slot_epoch,
                        epoch: Some(&outbound_epoch),
                        client_discriminator: Some(&client_discriminator),
                        ..OutboundSessionInput::default()
                    })
                    .to_string()
                };
                let mut codex_options = codex_kernel_options_from_routing(routing_raw);
                let instructions_kept =
                    gateway_platform::codex_oauth::should_keep_responses_instructions(draft);
                let codex_slot_seed = if !slot_ctx.slot_id.is_empty() {
                    slot_ctx.slot_id.as_str()
                } else {
                    slot_ctx.account_id.as_str()
                };
                let codex_install_id = ensure_uuid_v4_installation_id(
                    vm_rec.and_then(|v| v.fingerprint_machine_id.as_deref()),
                    codex_slot_seed,
                );
                let codex_ws_replay = if slot_ctx.slot_switched || slot_ctx.session_purified {
                    None
                } else {
                    draft
                        .passthrough()
                        .extra_fields
                        .get("ws_replay")
                        .cloned()
                        .or_else(|| {
                            draft
                                .passthrough()
                                .previous_response_id
                                .as_deref()
                                .filter(|s| !s.trim().is_empty())
                                .map(|id| serde_json::json!({ "previous_response_id": id }))
                        })
                };
                codex_options.installation_id = Some(codex_install_id);
                codex_options.ws_replay = codex_ws_replay;
                let mut raw_codex_inbound_body = if draft.facts().inbound_proto
                    == WireProtocol::OpenAiResponses
                    && !draft.passthrough().responses_prev_expanded
                {
                    inbound_val.cloned()
                } else {
                    None
                };
                if let (Some(s), Some(body)) = (key_scope, raw_codex_inbound_body.as_mut()) {
                    s.body(body);
                }
                let builder = CodexOAuthBuilder::new()
                    .with_instructions_kept(instructions_kept)
                    .with_unfit_cache(Arc::clone(self.unfit_cache()))
                    .with_envelope_config(CodexKernelEnvelopeConfig {
                        inbound_headers: codex_headers,
                        session_id: Some(codex_session_id.clone()),
                        request_id: Some(ctx.request_id.to_string()),
                        options: codex_options,
                        strip_workspace_metadata: gateway_proto::is_codex_workspace_privacy_enabled(
                            routing_raw,
                        ),
                        raw_inbound_body: raw_codex_inbound_body,
                        ..CodexKernelEnvelopeConfig::default()
                    });
                let mut payload = builder.fill_payload(draft, slot_ctx).map_err(|e| {
                    GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(e.to_string()))
                })?;
                let force_rebuild_pck = outbound_session_mode == "rebuild"
                    || slot_ctx.slot_switched
                    || slot_ctx.session_purified;
                if force_rebuild_pck
                    || payload
                        .prompt_cache_key
                        .as_deref()
                        .is_none_or(|s| s.trim().is_empty())
                {
                    payload.set_prompt_cache_key(Some(codex_session_id), force_rebuild_pck);
                }
                let upstream_model = payload.model.clone();
                let mut envelope = builder.build_kernel_envelope(draft, slot_ctx, payload);
                *hop_request_id = envelope.request_id.as_deref().and_then(correlation_id);
                codex_http_fallback.apply(
                    envelope.options.as_mut(),
                    super::codex_ws_fallback::is_complete_request(
                        draft.passthrough(),
                        envelope.body.raw_passthrough.as_ref(),
                    ),
                    super::codex_ws_fallback::slot_ws_cooling_at(
                        self.codex_ws_recovery(),
                        slot_ctx.slot_id.as_str(),
                        Instant::now(),
                    ),
                );
                let outbound_session_id = session_id_for_log(
                    envelope
                        .session
                        .session_id
                        .as_deref()
                        .or(envelope.body.prompt_cache_key.as_deref()),
                );
                publish_session(outbound_session_id.as_deref());
                let reasoning_effort = resolve_codex_logged_reasoning_effort(
                    envelope.body.effective_reasoning(),
                    None,
                );
                let has_tools = !draft.tools().is_empty() || envelope.body.has_any_tools();
                let outbound_service_tier = envelope.body.service_tier.clone();
                let service_tier_trace = super::billing_and_logging::build_service_tier_trace(
                    slot_ctx.service_tier_policy,
                    &draft.facts().requested_model,
                    draft.params().service_tier.as_deref(),
                    outbound_service_tier.as_deref(),
                    slot_ctx.service_tier_fallback_reason.as_deref(),
                );
                let mut attempt_meta = DispatchedAttemptMeta {
                    upstream_model,
                    outbound_session_id,
                    actual_reasoning_effort: reasoning_effort,
                    has_tools,
                    outbound_capture: None,
                    effective_cache_ttl: None,
                    outbound_max_tokens: None,
                    persona_hide: None,
                    persona_mask: None,
                    codex_kernel_account: None,
                    codex_interrupt_transport: None,
                    service_tier_policy: slot_ctx.service_tier_policy,
                    outbound_service_tier,
                    service_tier_trace,
                };

                let default_vm;
                let vm = match vm_rec {
                    Some(v) => v,
                    None => {
                        default_vm = gateway_store::VmRuntimeRecord {
                            vm_id: slot_ctx.slot_id.clone(),
                            node_key: CompactString::from(format!("codex_vm:{}", slot_ctx.slot_id)),
                            ..Default::default()
                        };
                        &default_vm
                    }
                };
                let codex_file_owner = self
                    .codex_file_registry()
                    .resolve_owner(
                        &crate::codex_uds::outbound_file_ids(&envelope.body),
                        ctx.api_key.id.as_str(),
                        false,
                    )
                    .await?;
                let direct_ws_cancel = crate::codex_ws::CancelToken::new();
                let resp = self
                    .codex_client()
                    .dispatch_responses_in_place(
                        vm,
                        &mut envelope,
                        codex_response_owner,
                        codex_file_owner.as_ref(),
                        false,
                        fb_timeout,
                        idle_timeout,
                        Some(direct_ws_cancel.clone()),
                        &mut codex_http_fallback.kernel_turn,
                    )
                    .await?;
                attempt_meta.codex_kernel_account = envelope.account;
                attempt_meta.outbound_capture = capture_outbound.then(|| DebugOutboundCapture {
                    body: serde_json::to_value(&envelope.body).ok(),
                    body_source: Some(if envelope.body.is_raw_passthrough() {
                        "passthrough"
                    } else {
                        "gateway"
                    }),
                    headers: Some(envelope.headers),
                    cli_final_headers: None,
                });
                let x_codex_transport = resp
                    .headers
                    .get("x-codex-transport")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                attempt_meta.codex_interrupt_transport = if x_codex_transport.starts_with("ws-") {
                    Some(super::stream_tasks::CodexInterruptTransport::DirectWs {
                        upstream_cancel: direct_ws_cancel,
                    })
                } else if x_codex_transport == "http-sse" {
                    None
                } else {
                    let interrupt_advertised = !resp
                        .headers
                        .get("x-tap-interrupt")
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|v| v.trim().eq_ignore_ascii_case("unavailable"));
                    Some(super::stream_tasks::CodexInterruptTransport::KernelUds {
                        client: Arc::clone(self.codex_client()),
                        vm: Arc::new(vm.clone()),
                        interrupt_advertised,
                    })
                };
                Ok((
                    resp.status,
                    resp.headers,
                    UnifiedRawStream::CodexOrGemini(resp.body),
                    AnyUpstreamDecoder::Responses(ResponsesUpstreamEventDecoder::for_codex(
                        slot_ctx.account_id.clone(),
                    )),
                    attempt_meta,
                ))
            }
            TargetChannel::Siwc => {
                if let Some(field) = siwc_unsupported_capability(inbound_val, draft) {
                    return Err(GatewayError::Proto(
                        gateway_proto::ProtoError::InvalidRequest(format!(
                            "siwc_unsupported_capability:{field}"
                        )),
                    ));
                }
                let provider = self.siwc_provider().ok_or_else(|| GatewayError::Blocked {
                    http_status: StatusCode::SERVICE_UNAVAILABLE.as_u16(),
                    code: "siwc_unavailable".into(),
                    message: "SIWC credential provider is unavailable".to_owned(),
                })?;
                let credential = match provider.credential(slot_ctx.slot_id.as_str()).await {
                    Ok(credential) => credential,
                    Err(error) => {
                        if matches!(error, crate::siwc::SiwcCredentialError::ReauthRequired) {
                            provider.report_error(
                                slot_ctx.slot_id.as_str(),
                                StatusCode::UNAUTHORIZED,
                                Some("subscription_sharing_invalid_user"),
                                None,
                            );
                        }
                        return Err(GatewayError::Blocked {
                            http_status: error.status().as_u16(),
                            code: error.code().into(),
                            message: "SIWC slot is not ready for inference".to_owned(),
                        });
                    }
                };
                let builder = CodexOAuthBuilder::new()
                    .with_instructions_kept(
                        gateway_platform::codex_oauth::should_keep_responses_instructions(draft),
                    )
                    .with_unfit_cache(Arc::clone(self.unfit_cache()));
                let payload = builder.fill_payload(draft, slot_ctx).map_err(|error| {
                    GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(
                        error.to_string(),
                    ))
                })?;
                let mut body = serde_json::to_value(&payload).map_err(|error| {
                    GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(format!(
                        "SIWC request serialization failed: {error}"
                    )))
                })?;
                normalize_siwc_tool_transport(&mut body).map_err(|message| {
                    GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(message))
                })?;
                let Some(body_object) = body.as_object_mut() else {
                    return Err(GatewayError::Proto(
                        gateway_proto::ProtoError::InvalidRequest(
                            "SIWC request must be a JSON object".to_owned(),
                        ),
                    ));
                };
                body_object.remove("previous_response_id");
                body_object.remove("conversation_id");
                body_object.remove("session_id");
                body_object.insert("store".to_owned(), Value::Bool(false));
                body_object.insert("stream".to_owned(), Value::Bool(true));
                let upstream_model = body_object
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                *hop_request_id = Some(ctx.request_id.to_string());
                let outbound_session_id = draft
                    .passthrough()
                    .prompt_cache_key
                    .as_deref()
                    .or(draft.facts().session_key.as_deref())
                    .and_then(|value| session_id_for_log(Some(value)));
                if let Some(session_id) = outbound_session_id.as_deref() {
                    publish_session(Some(session_id));
                }
                let reasoning_effort =
                    resolve_codex_logged_reasoning_effort(body.get("reasoning"), None);
                let outbound_service_tier = body
                    .get("service_tier")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let service_tier_trace = super::billing_and_logging::build_service_tier_trace(
                    slot_ctx.service_tier_policy,
                    &draft.facts().requested_model,
                    draft.params().service_tier.as_deref(),
                    outbound_service_tier.as_deref(),
                    slot_ctx.service_tier_fallback_reason.as_deref(),
                );
                let attempt_meta = DispatchedAttemptMeta {
                    upstream_model: upstream_model.clone(),
                    outbound_session_id,
                    actual_reasoning_effort: reasoning_effort,
                    has_tools: !draft.tools().is_empty(),
                    outbound_capture: capture_outbound.then(|| DebugOutboundCapture {
                        body: Some(body.clone()),
                        body_source: Some("gateway"),
                        headers: None,
                        cli_final_headers: None,
                    }),
                    effective_cache_ttl: None,
                    outbound_max_tokens: None,
                    persona_hide: None,
                    persona_mask: None,
                    codex_kernel_account: None,
                    codex_interrupt_transport: None,
                    service_tier_policy: slot_ctx.service_tier_policy,
                    outbound_service_tier,
                    service_tier_trace,
                };
                let resp = self
                    .api_direct_client()
                    .dispatch_siwc_http_tracked(
                        &credential.proxy_url,
                        &credential.access_token,
                        upstream_model,
                        Bytes::from(serde_json::to_vec(&body).map_err(|error| {
                            GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(format!(
                                "SIWC request serialization failed: {error}"
                            )))
                        })?),
                        fb_timeout,
                        idle_timeout,
                        submission,
                    )
                    .await?;
                Ok((
                    resp.status,
                    resp.headers,
                    UnifiedRawStream::ApiDirect(resp.body),
                    AnyUpstreamDecoder::Responses(ResponsesUpstreamEventDecoder::for_codex(
                        slot_ctx.account_id.clone(),
                    )),
                    attempt_meta,
                ))
            }
            TargetChannel::GeminiCrag => {
                use gateway_platform::gemini_native::KERNEL_PROMPT_MASK_HEADER;
                let default_google_search = resolve_gemini_default_google_search(routing_raw);
                let mut outbound = GeminiNativeBuilder::default()
                    .with_default_google_search(default_google_search)
                    .with_routing_acp_overrides(routing_raw)
                    .fill(draft, slot_ctx)
                    .map_err(|e| {
                        GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(
                            e.to_string(),
                        ))
                    })?;
                let gateway_audit =
                    gemini_prompt_audit(GeminiPromptPayload::Crag(&outbound.payload));
                let request_report =
                    !turn_binding.is_some_and(|binding| binding.api_key) && gateway_audit.is_some();
                let (persona_hide, persona_mask) = gateway_audit.unwrap_or_default();
                let kernel_fb_ms = fb_timeout_ms
                    .saturating_sub(crate::gemini_timeout_scope::KERNEL_FIRST_BYTE_GRACE_MS)
                    .max(crate::gemini_timeout_scope::GATEWAY_POLICY_MIN_MS);
                crate::gemini_timeout_scope::inject_gateway_policy(
                    outbound.transport_envelope.as_mut(),
                    crate::gemini_timeout_scope::build_gateway_policy(
                        routing_raw,
                        kernel_fb_ms,
                        idle_timeout_ms,
                    ),
                );
                let upstream_model = outbound
                    .payload
                    .model
                    .clone()
                    .unwrap_or_else(|| draft.effective_model().to_owned());
                let envelope_conv_id = outbound
                    .transport_envelope
                    .as_ref()
                    .and_then(|env| env.get("conversation_id"))
                    .and_then(Value::as_str)
                    .and_then(|s| session_id_for_log(Some(s)));
                publish_session(envelope_conv_id.as_deref());
                let reasoning_effort = resolve_gemini_logged_reasoning_effort(
                    outbound.payload.generation_config.as_ref(),
                    None,
                    "",
                    "",
                    None,
                );
                let has_tools = !draft.tools().is_empty()
                    || outbound
                        .payload
                        .tools
                        .as_ref()
                        .is_some_and(|t| !t.is_empty());
                let outbound_capture = capture_outbound.then(|| DebugOutboundCapture {
                    body: serde_json::to_value(&outbound.payload).ok(),
                    body_source: Some("gateway"),
                    headers: Some(flatten_headers_lowercase(&outbound.headers)),
                    cli_final_headers: None,
                });
                let defer_maintenance =
                    !super::is_panel_diagnostics_request(&ctx.api_key, &ctx.headers);
                if request_report {
                    outbound.headers.insert(
                        KERNEL_PROMPT_MASK_HEADER,
                        http::HeaderValue::from_static("1"),
                    );
                }
                let response = self
                    .gemini_client()
                    .dispatch_turn_with_maintenance(
                        vm_rec,
                        &mut outbound,
                        fb_timeout,
                        idle_timeout,
                        turn_binding,
                        turn_sessions,
                        defer_maintenance,
                        Some(gemini_turn_meta),
                    )
                    .await;
                *hop_request_id = outbound
                    .transport_envelope
                    .as_ref()
                    .and_then(|e| e.get("request_id"))
                    .and_then(Value::as_str)
                    .and_then(correlation_id);
                let mut resp = response?;
                if resp.status == StatusCode::NOT_FOUND
                    && outbound.endpoint_path.ends_with("/responses/compact")
                {
                    let prefix = outbound
                        .endpoint_path
                        .trim_end_matches("/responses/compact");
                    outbound.endpoint_path = CompactString::new(format!("{prefix}/messages"));
                    let compact_fb_timeout = if let Some(d) = pre_commit_deadline {
                        let rem_ms = d
                            .saturating_duration_since(Instant::now())
                            .as_millis()
                            .min(u64::MAX as u128) as u64;
                        if rem_ms == 0 {
                            return Err(UpstreamStreamError::new(
                                crate::error::UpstreamTransportKind::Timeout,
                                "upstream pre-commit deadline exceeded before compact fallback dispatch"
                                    .to_owned(),
                            )
                            .into());
                        }
                        fb_timeout.min(Duration::from_millis(rem_ms))
                    } else {
                        fb_timeout
                    };
                    let response = self
                        .gemini_client()
                        .dispatch_turn_with_maintenance(
                            vm_rec,
                            &mut outbound,
                            compact_fb_timeout,
                            idle_timeout,
                            turn_binding,
                            turn_sessions,
                            defer_maintenance,
                            Some(gemini_turn_meta),
                        )
                        .await;
                    *hop_request_id = outbound
                        .transport_envelope
                        .as_ref()
                        .and_then(|e| e.get("request_id"))
                        .and_then(Value::as_str)
                        .and_then(correlation_id);
                    resp = response?;
                }
                let mut dec = GeminiUpstreamEventDecoder::new(
                    Some(slot_ctx.account_id.clone()),
                    upstream_model.clone(),
                )
                .with_id_map(draft.id_map.clone());
                let acknowledged = resp.headers.remove(KERNEL_PROMPT_MASK_HEADER);
                if request_report
                    && resp.status.is_success()
                    && acknowledged.is_some_and(|v| v == "1")
                {
                    let sse = resp
                        .headers
                        .get(http::header::CONTENT_TYPE)
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|v| v.starts_with("text/event-stream"));
                    dec.expect_kernel_prompt_mask(draft, &outbound.payload, sse);
                }
                dec.observe_response_headers(&resp.headers);
                let outbound_session_id = dec
                    .provider_result_meta()
                    .conversation_id
                    .as_deref()
                    .and_then(|s| session_id_for_log(Some(s)))
                    .or(envelope_conv_id)
                    .or_else(|| {
                        resp.headers
                            .get("x-craggemini-conversation-id")
                            .and_then(|v| v.to_str().ok())
                            .and_then(|s| session_id_for_log(Some(s)))
                    });
                let attempt_meta = DispatchedAttemptMeta {
                    upstream_model,
                    outbound_session_id,
                    actual_reasoning_effort: reasoning_effort,
                    has_tools,
                    outbound_capture,
                    effective_cache_ttl: None,
                    outbound_max_tokens: None,
                    persona_hide,
                    persona_mask,
                    codex_kernel_account: None,
                    codex_interrupt_transport: None,
                    service_tier_policy: gateway_ir::PoolServiceTierPolicy::FollowClient,
                    outbound_service_tier: None,
                    service_tier_trace: None,
                };
                Ok((
                    resp.status,
                    resp.headers,
                    UnifiedRawStream::Gemini(resp.body),
                    AnyUpstreamDecoder::Gemini(Box::new(dec)),
                    attempt_meta,
                ))
            }
            TargetChannel::GoogleAiPlan => {
                let gap_client = self.google_ai_plan_client().ok_or_else(|| {
                    GatewayError::Upstream(
                        "Google AI Plan client is not initialized on FailoverRunner".to_owned(),
                    )
                })?;
                let gap_cfg = GoogleAiPlanConfig::from_routing_json(routing_raw);
                let outbound = GoogleInteractionsBuilder::new(gap_cfg.clone())
                    .fill(draft, slot_ctx)
                    .map_err(|e| {
                        GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(
                            e.to_string(),
                        ))
                    })?;
                let upstream_model = outbound.payload.model.clone();
                let reasoning_effort = outbound
                    .payload
                    .generation_config
                    .as_ref()
                    .and_then(|gc| gc.get("thinking_level"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let has_tools = !draft.tools().is_empty()
                    || outbound
                        .payload
                        .tools
                        .as_ref()
                        .is_some_and(|t| !t.is_empty());
                let outbound_capture = capture_outbound.then(|| DebugOutboundCapture {
                    body: serde_json::to_value(&outbound.payload).ok(),
                    body_source: Some("gateway"),
                    headers: Some(flatten_headers_lowercase(&outbound.headers)),
                    cli_final_headers: None,
                });
                let outbound_session_id = session_id_for_log(fallback_session_seed);
                publish_session(outbound_session_id.as_deref());
                let resp = gap_client
                    .dispatch_interactions(
                        slot_ctx.slot_id.as_str(),
                        &outbound,
                        Some(&gap_cfg),
                        None,
                        Some(
                            Duration::from_millis(gap_cfg.effective_header_timeout_ms(routing_raw))
                                .min(fb_timeout),
                        ),
                        Some(Duration::from_millis(
                            gap_cfg.effective_stream_idle_timeout_ms(routing_raw),
                        )),
                        google_submission,
                    )
                    .await?;
                let dec = GoogleInteractionsUpstreamEventDecoder::new(upstream_model.clone())
                    .with_account_id(slot_ctx.account_id.clone());
                let (persona_hide, persona_mask) =
                    gemini_prompt_audit(GeminiPromptPayload::Plan(&gap_cfg, &outbound.payload))
                        .unwrap_or_default();
                let attempt_meta = DispatchedAttemptMeta {
                    upstream_model,
                    outbound_session_id,
                    actual_reasoning_effort: reasoning_effort,
                    has_tools,
                    outbound_capture,
                    effective_cache_ttl: None,
                    outbound_max_tokens: None,
                    persona_hide,
                    persona_mask,
                    codex_kernel_account: None,
                    codex_interrupt_transport: None,
                    service_tier_policy: gateway_ir::PoolServiceTierPolicy::FollowClient,
                    outbound_service_tier: None,
                    service_tier_trace: None,
                };
                Ok((
                    resp.status,
                    resp.headers,
                    UnifiedRawStream::CodexOrGemini(resp.body),
                    AnyUpstreamDecoder::GoogleInteractions(Box::new(dec)),
                    attempt_meta,
                ))
            }
            TargetChannel::ApiDirect(proto) => {
                let ep = ep_rec.ok_or_else(|| {
                    GatewayError::Upstream(format!(
                        "missing ApiEndpointRecord for `{}`",
                        slot_ctx.slot_id
                    ))
                })?;
                match proto {
                    WireProtocol::Anthropic => {
                        let effective_requested_ttl = self.resolve_pinned_cache_ttl_for_attempt(
                            ctx,
                            draft,
                            inbound_val,
                            routing_raw,
                            fallback_session_seed,
                            resolved_cache_ttl,
                        );
                        let preserve_caller_body = uses_caller_body(ep);
                        let mut outbound = AnthropicApiDirectBuilder::default()
                            .with_cache_ttl(
                                proto_to_ir_cache_ttl(effective_requested_ttl),
                                !preserve_caller_body,
                            )
                            .fill(draft, slot_ctx)
                            .map_err(|e| {
                                GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(
                                    e.to_string(),
                                ))
                            })?;
                        let upstream_model = outbound.payload.model.clone();
                        let outbound_session_id =
                            extract_session_id_from_anthropic_body(inbound_val)
                                .or_else(|| session_id_for_log(fallback_session_seed));
                        let reasoning_effort = resolve_anthropic_logged_reasoning_effort(
                            outbound.payload.output_config.as_ref(),
                            None,
                            outbound.payload.thinking.as_ref(),
                            None,
                            "",
                            None,
                        );
                        let has_tools = !draft.tools().is_empty()
                            || outbound
                                .payload
                                .tools
                                .as_ref()
                                .is_some_and(|t| !t.is_empty());
                        let native_caller = preserve_caller_body
                            && ctx.endpoint_kind
                                == gateway_proto::convert::InboundEndpointKind::AnthropicMessages;
                        if native_caller {
                            copy_anthropic_client_headers(&ctx.headers, &mut outbound.headers);
                        }
                        let body_bytes = if native_caller
                            && prompt_policy.mode == SystemPromptMode::Passthrough
                            && inbound.cached_json_for(&ctx.raw_body).is_some_and(|body| {
                                can_send_caller_json(body, draft, slot_ctx, &outbound.payload)
                            })
                            && crate::agent_sessions::parse_json_rejecting_duplicate_keys(
                                &ctx.raw_body,
                            )
                            .is_some()
                        {
                            ctx.raw_body.clone()
                        } else {
                            Bytes::from(serde_json::to_vec(&outbound.payload).map_err(|e| {
                                GatewayError::Upstream(format!("serialize outbound payload: {e}"))
                            })?)
                        };
                        let outbound_json =
                            serde_json::from_slice::<Value>(&body_bytes).map_err(|e| {
                                GatewayError::Upstream(format!(
                                    "parse outbound payload for billing: {e}"
                                ))
                            })?;
                        let sent_cache_ttl = effective_api_direct_cache_ttl(&outbound_json);
                        let endpoint_path = outbound.endpoint_path.as_str();
                        let outbound_capture = capture_outbound.then(|| DebugOutboundCapture {
                            body: serde_json::from_slice::<Value>(&body_bytes).ok(),
                            body_source: Some("gateway"),
                            headers: Some(flatten_headers_lowercase(&outbound.headers)),
                            cli_final_headers: None,
                        });
                        let attempt_meta = DispatchedAttemptMeta {
                            upstream_model: upstream_model.clone(),
                            outbound_session_id,
                            actual_reasoning_effort: reasoning_effort,
                            has_tools,
                            outbound_capture,
                            effective_cache_ttl: Some(sent_cache_ttl),
                            outbound_max_tokens: None,
                            persona_hide: None,
                            persona_mask: None,
                            codex_kernel_account: None,
                            codex_interrupt_transport: None,
                            service_tier_policy: gateway_ir::PoolServiceTierPolicy::FollowClient,
                            outbound_service_tier: None,
                            service_tier_trace: None,
                        };
                        publish_session(attempt_meta.outbound_session_id.as_deref());
                        let mut resp = self
                            .dispatch_api_direct_http(
                                ep,
                                endpoint_path,
                                upstream_model,
                                body_bytes,
                                outbound.headers,
                                fb_timeout,
                                idle_timeout,
                                selected_sub_key,
                                submission,
                            )
                            .await?;
                        if native_caller {
                            resp.decode_caller_gzip();
                        }
                        Ok((
                            resp.status,
                            resp.headers,
                            UnifiedRawStream::ApiDirect(resp.body),
                            AnyUpstreamDecoder::Anthropic(
                                ClaudeUpstreamEventDecoder::with_account_id(
                                    slot_ctx.account_id.clone(),
                                ),
                            ),
                            attempt_meta,
                        ))
                    }
                    WireProtocol::OpenAiChat => {
                        let outbound =
                            OpenAiApiDirectBuilder::new(OpenAiDirectWireMode::ChatCompletions)
                                .fill(draft, slot_ctx)
                                .map_err(|e| {
                                    GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(
                                        e.to_string(),
                                    ))
                                })?;
                        let upstream_model = match &outbound.payload {
                            OpenAiApiDirectPayload::ChatCompletions { model, .. }
                            | OpenAiApiDirectPayload::Responses { model, .. } => model.clone(),
                            OpenAiApiDirectPayload::StandardResponses(sr) => sr.model.clone(),
                        };
                        let reasoning_effort = match &outbound.payload {
                            OpenAiApiDirectPayload::ChatCompletions {
                                reasoning_effort, ..
                            } => normalize_reasoning_effort(reasoning_effort.as_deref())
                                .map(str::to_owned),
                            OpenAiApiDirectPayload::Responses { reasoning, .. } => {
                                resolve_codex_logged_reasoning_effort(reasoning.as_ref(), None)
                            }
                            OpenAiApiDirectPayload::StandardResponses(sr) => {
                                resolve_codex_logged_reasoning_effort(sr.reasoning.as_ref(), None)
                            }
                        };
                        let body_bytes =
                            Bytes::from(serde_json::to_vec(&outbound.payload).map_err(|e| {
                                GatewayError::Upstream(format!("serialize outbound payload: {e}"))
                            })?);
                        let outbound_capture = capture_outbound.then(|| DebugOutboundCapture {
                            body: serde_json::from_slice::<Value>(&body_bytes).ok(),
                            body_source: Some("gateway"),
                            headers: Some(flatten_headers_lowercase(&outbound.headers)),
                            cli_final_headers: None,
                        });
                        let outbound_service_tier = match &outbound.payload {
                            OpenAiApiDirectPayload::ChatCompletions { service_tier, .. } => {
                                service_tier.clone()
                            }
                            OpenAiApiDirectPayload::StandardResponses(sr) => {
                                sr.service_tier.clone()
                            }
                            OpenAiApiDirectPayload::Responses { .. } => None,
                        };
                        let service_tier_trace =
                            super::billing_and_logging::build_service_tier_trace(
                                slot_ctx.service_tier_policy,
                                &draft.facts().requested_model,
                                draft.params().service_tier.as_deref(),
                                outbound_service_tier.as_deref(),
                                slot_ctx.service_tier_fallback_reason.as_deref(),
                            );
                        let attempt_meta = DispatchedAttemptMeta {
                            upstream_model: upstream_model.clone(),
                            outbound_session_id: session_id_for_log(
                                draft
                                    .passthrough()
                                    .prompt_cache_key
                                    .as_deref()
                                    .or(fallback_session_seed),
                            ),
                            actual_reasoning_effort: reasoning_effort,
                            has_tools: !draft.tools().is_empty(),
                            outbound_capture,
                            effective_cache_ttl: None,
                            outbound_max_tokens: None,
                            persona_hide: None,
                            persona_mask: None,
                            codex_kernel_account: None,
                            codex_interrupt_transport: None,
                            service_tier_policy: slot_ctx.service_tier_policy,
                            outbound_service_tier,
                            service_tier_trace,
                        };
                        publish_session(attempt_meta.outbound_session_id.as_deref());
                        let resp = self
                            .dispatch_api_direct_http(
                                ep,
                                outbound.endpoint_path.as_str(),
                                upstream_model,
                                body_bytes,
                                outbound.headers,
                                fb_timeout,
                                idle_timeout,
                                selected_sub_key,
                                submission,
                            )
                            .await?;
                        Ok((
                            resp.status,
                            resp.headers,
                            UnifiedRawStream::ApiDirect(resp.body),
                            AnyUpstreamDecoder::OpenAiChat(
                                OpenAiChatUpstreamEventDecoder::default(),
                            ),
                            attempt_meta,
                        ))
                    }
                    WireProtocol::OpenAiResponses => {
                        let instructions_kept =
                            gateway_platform::codex_oauth::should_keep_responses_instructions(
                                draft,
                            );
                        let outbound = OpenAiApiDirectBuilder::new(OpenAiDirectWireMode::Responses)
                            .with_instructions_kept(instructions_kept)
                            .fill(draft, slot_ctx)
                            .map_err(|e| {
                                GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(
                                    e.to_string(),
                                ))
                            })?;
                        let upstream_model = match &outbound.payload {
                            OpenAiApiDirectPayload::ChatCompletions { model, .. }
                            | OpenAiApiDirectPayload::Responses { model, .. } => model.clone(),
                            OpenAiApiDirectPayload::StandardResponses(sr) => sr.model.clone(),
                        };
                        let outbound_session_id = match &outbound.payload {
                            OpenAiApiDirectPayload::StandardResponses(sr) => session_id_for_log(
                                sr.prompt_cache_key
                                    .as_deref()
                                    .or(draft.passthrough().prompt_cache_key.as_deref())
                                    .or(fallback_session_seed),
                            ),
                            _ => session_id_for_log(
                                draft
                                    .passthrough()
                                    .prompt_cache_key
                                    .as_deref()
                                    .or(fallback_session_seed),
                            ),
                        };
                        let reasoning_effort = match &outbound.payload {
                            OpenAiApiDirectPayload::ChatCompletions {
                                reasoning_effort, ..
                            } => normalize_reasoning_effort(reasoning_effort.as_deref())
                                .map(str::to_owned),
                            OpenAiApiDirectPayload::Responses { reasoning, .. } => {
                                resolve_codex_logged_reasoning_effort(reasoning.as_ref(), None)
                            }
                            OpenAiApiDirectPayload::StandardResponses(sr) => {
                                resolve_codex_logged_reasoning_effort(sr.reasoning.as_ref(), None)
                            }
                        };
                        let body_bytes =
                            Bytes::from(serde_json::to_vec(&outbound.payload).map_err(|e| {
                                GatewayError::Upstream(format!("serialize outbound payload: {e}"))
                            })?);
                        let outbound_capture = capture_outbound.then(|| DebugOutboundCapture {
                            body: serde_json::from_slice::<Value>(&body_bytes).ok(),
                            body_source: Some("gateway"),
                            headers: Some(flatten_headers_lowercase(&outbound.headers)),
                            cli_final_headers: None,
                        });
                        let outbound_service_tier = match &outbound.payload {
                            OpenAiApiDirectPayload::ChatCompletions { service_tier, .. } => {
                                service_tier.clone()
                            }
                            OpenAiApiDirectPayload::StandardResponses(sr) => {
                                sr.service_tier.clone()
                            }
                            OpenAiApiDirectPayload::Responses { .. } => None,
                        };
                        let service_tier_trace =
                            super::billing_and_logging::build_service_tier_trace(
                                slot_ctx.service_tier_policy,
                                &draft.facts().requested_model,
                                draft.params().service_tier.as_deref(),
                                outbound_service_tier.as_deref(),
                                slot_ctx.service_tier_fallback_reason.as_deref(),
                            );
                        let attempt_meta = DispatchedAttemptMeta {
                            upstream_model: upstream_model.clone(),
                            outbound_session_id,
                            actual_reasoning_effort: reasoning_effort,
                            has_tools: !draft.tools().is_empty(),
                            outbound_capture,
                            effective_cache_ttl: None,
                            outbound_max_tokens: None,
                            persona_hide: None,
                            persona_mask: None,
                            codex_kernel_account: None,
                            codex_interrupt_transport: None,
                            service_tier_policy: slot_ctx.service_tier_policy,
                            outbound_service_tier,
                            service_tier_trace,
                        };
                        publish_session(attempt_meta.outbound_session_id.as_deref());
                        let resp = self
                            .dispatch_api_direct_http(
                                ep,
                                outbound.endpoint_path.as_str(),
                                upstream_model,
                                body_bytes,
                                outbound.headers,
                                fb_timeout,
                                idle_timeout,
                                selected_sub_key,
                                submission,
                            )
                            .await?;
                        Ok((
                            resp.status,
                            resp.headers,
                            UnifiedRawStream::ApiDirect(resp.body),
                            AnyUpstreamDecoder::Responses(
                                ResponsesUpstreamEventDecoder::default()
                                    .with_account_id(slot_ctx.account_id.clone()),
                            ),
                            attempt_meta,
                        ))
                    }
                    WireProtocol::Gemini => {
                        let outbound = GeminiApiDirectBuilder::with_model_map(ep.model_map.clone())
                            .fill(draft, slot_ctx)
                            .map_err(|e| {
                                GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(
                                    e.to_string(),
                                ))
                            })?;
                        let body_bytes =
                            Bytes::from(serde_json::to_vec(&outbound.payload).map_err(|e| {
                                GatewayError::Upstream(format!("serialize outbound payload: {e}"))
                            })?);
                        let (parsed_ep, _, _) =
                            parse_gemini_endpoint_path(outbound.endpoint_path.as_str());
                        let upstream_model = parsed_ep
                            .default_model
                            .unwrap_or_else(|| draft.effective_model().to_owned());
                        let reasoning_effort = resolve_gemini_logged_reasoning_effort(
                            outbound.payload.generation_config.as_ref(),
                            None,
                            "",
                            "",
                            None,
                        );
                        let has_tools = !draft.tools().is_empty()
                            || outbound
                                .payload
                                .tools
                                .as_ref()
                                .is_some_and(|t| !t.is_empty());
                        let outbound_capture = capture_outbound.then(|| DebugOutboundCapture {
                            body: serde_json::from_slice::<Value>(&body_bytes).ok(),
                            body_source: Some("gateway"),
                            headers: Some(flatten_headers_lowercase(&outbound.headers)),
                            cli_final_headers: None,
                        });
                        let attempt_meta = DispatchedAttemptMeta {
                            upstream_model: upstream_model.clone(),
                            outbound_session_id: session_id_for_log(fallback_session_seed),
                            actual_reasoning_effort: reasoning_effort,
                            has_tools,
                            outbound_capture,
                            effective_cache_ttl: None,
                            outbound_max_tokens: None,
                            persona_hide: None,
                            persona_mask: None,
                            codex_kernel_account: None,
                            codex_interrupt_transport: None,
                            service_tier_policy: gateway_ir::PoolServiceTierPolicy::FollowClient,
                            outbound_service_tier: None,
                            service_tier_trace: None,
                        };
                        publish_session(attempt_meta.outbound_session_id.as_deref());
                        let resp = self
                            .dispatch_api_direct_http(
                                ep,
                                outbound.endpoint_path.as_str(),
                                upstream_model.clone(),
                                body_bytes,
                                outbound.headers,
                                fb_timeout,
                                idle_timeout,
                                selected_sub_key,
                                submission,
                            )
                            .await?;
                        let dec = GeminiUpstreamEventDecoder::new(
                            Some(slot_ctx.account_id.clone()),
                            upstream_model,
                        )
                        .with_id_map(draft.id_map.clone());
                        Ok((
                            resp.status,
                            resp.headers,
                            UnifiedRawStream::ApiDirect(resp.body),
                            AnyUpstreamDecoder::Gemini(Box::new(dec)),
                            attempt_meta,
                        ))
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod siwc_capability_tests {
    use super::{
        normalize_siwc_tool_transport, siwc_request_requires_ordinary_codex,
        siwc_unsupported_body_field,
    };
    use serde_json::json;

    #[test]
    fn rejects_officially_unsupported_siwc_fields_and_hosted_tools() {
        for field in [
            "background",
            "conversation",
            "max_output_tokens",
            "max_tool_calls",
            "metadata",
            "moderation",
            "multi_agent",
            "prompt",
            "prompt_cache_retention",
            "safety_identifier",
            "temperature",
            "top_logprobs",
            "top_p",
            "truncation",
            "user",
            "max_tokens",
            "max_completion_tokens",
        ] {
            assert_eq!(
                siwc_unsupported_body_field(&json!({ field: true })),
                Some(field.to_owned()),
                "field {field}"
            );
        }
        assert_eq!(
            siwc_unsupported_body_field(&json!({
                "tools": [{ "type": "file_search" }]
            })),
            Some("tools.file_search".to_owned())
        );
        assert_eq!(
            siwc_unsupported_body_field(&json!({
                "tools": [{ "type": "function", "name": "ok" }]
            })),
            None
        );
        assert_eq!(
            siwc_unsupported_body_field(&json!({
                "tools": [{ "type": "custom", "name": "shell" }]
            })),
            None
        );
        assert_eq!(
            siwc_unsupported_body_field(&json!({
                "tools": [{ "type": "namespace", "name": "local", "tools": [] }]
            })),
            None
        );
        assert_eq!(
            siwc_unsupported_body_field(&json!({
                "tools": [{ "type": "web_search" }]
            })),
            None
        );
        assert_eq!(
            siwc_unsupported_body_field(&json!({
                "input": [{
                    "type": "additional_tools",
                    "tools": [{ "type": "function", "name": "ok" }]
                }]
            })),
            None
        );
    }

    #[test]
    fn requires_ordinary_codex_for_video_input_and_unexpanded_previous_response() {
        let video = json!({
            "input": [{
                "type": "message",
                "role": "user",
                "content": [{"type": "input_video", "video_url": "https://example.test/v.mp4"}]
            }]
        });
        assert!(siwc_request_requires_ordinary_codex(&video, false, false));
        assert!(siwc_request_requires_ordinary_codex(
            &json!({"previous_response_id":"resp_123"}),
            false,
            false,
        ));
        assert!(!siwc_request_requires_ordinary_codex(
            &json!({"previous_response_id":"resp_123"}),
            false,
            true,
        ));
    }

    #[test]
    fn moves_top_level_function_and_custom_tools_into_additional_tools() {
        let mut body = json!({
            "input": [
                { "type": "message", "role": "developer", "content": "stable context" },
                { "type": "additional_tools", "tools": [{ "type": "function", "name": "existing" }] },
                { "type": "message", "role": "user", "content": "turn one" },
                { "type": "message", "role": "user", "content": "turn two" }
            ],
            "tools": [
                { "type": "function", "name": "lookup", "parameters": { "type": "object" } },
                { "type": "custom", "name": "shell" },
                { "type": "web_search" }
            ],
            "tool_choice": { "type": "function", "name": "lookup" }
        });

        normalize_siwc_tool_transport(&mut body).unwrap();

        assert_eq!(body["tools"], json!([{ "type": "web_search" }]));
        assert_eq!(body["input"].as_array().unwrap().len(), 4);
        assert_eq!(body["input"][1]["type"], "additional_tools");
        assert_eq!(body["input"][1]["tools"][0]["name"], "existing");
        assert_eq!(body["input"][1]["tools"][1]["name"], "lookup");
        assert_eq!(body["input"][1]["tools"][2]["name"], "shell");
        assert_eq!(body["tool_choice"]["name"], "lookup");
    }

    #[test]
    fn converts_siwc_system_input_messages_to_developer_messages() {
        let mut body = json!({
            "input": [
                { "type": "message", "role": "system", "content": "system context" },
                { "type": "message", "role": "user", "content": "question" }
            ]
        });

        normalize_siwc_tool_transport(&mut body).unwrap();

        assert_eq!(body["input"][0]["role"], "developer");
    }

    #[test]
    fn moves_client_additional_tools_to_the_stable_developer_prefix() {
        let mut body = json!({
            "input": [
                { "type": "message", "role": "developer", "content": "stable context" },
                { "type": "message", "role": "user", "content": "old turn" },
                { "type": "additional_tools", "tools": [{ "type": "custom", "name": "client_shell" }] },
                { "type": "message", "role": "user", "content": "new turn" }
            ],
            "tools": [{ "type": "function", "name": "lookup", "parameters": { "type": "object" } }],
            "tool_choice": { "type": "function", "name": "lookup" }
        });

        normalize_siwc_tool_transport(&mut body).unwrap();

        let input = body["input"].as_array().unwrap();
        assert_eq!(input[0]["role"], "developer");
        assert_eq!(input[1]["type"], "additional_tools");
        assert_eq!(input[1]["tools"][0]["name"], "client_shell");
        assert_eq!(input[1]["tools"][1]["name"], "lookup");
        assert_eq!(input[2]["role"], "user");
        assert_eq!(input[3]["role"], "user");
        assert_eq!(
            body["tool_choice"],
            json!({ "type": "function", "name": "lookup" })
        );
    }

    #[test]
    fn rejects_only_the_documented_hosted_and_media_tool_types() {
        for tool_type in [
            "image_generation",
            "file_search",
            "code_interpreter",
            "computer_use_preview",
            "mcp",
            "tool_search",
            "programmatic_tool_calling",
        ] {
            assert_eq!(
                siwc_unsupported_body_field(&json!({
                    "tools": [{ "type": tool_type }]
                })),
                Some(format!("tools.{tool_type}")),
                "tool type {tool_type}"
            );
        }
    }
}
