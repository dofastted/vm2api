//! Per-attempt draft preparation, pool prompt policy, Gemini continuation/ACP preset resolution,
//! prefix-cached platform pre-sanitizer, fail-closed redactor, and Anthropic cache-TTL pinning.
//!
//! Extracted verbatim from `execute_unified_inner` Step 3 / Step 3b. Does not own or release
//! scheduler leases; aborts return `(reason, CanonicalStreamError)` so the caller retains exact
//! lease release and Drop scope semantics.

use super::{
    AnthropicSanitizerConfig, ApiEndpointRecord, Arc, AttemptDraft, CanonicalStreamError,
    ClientOrigin, CompactString, FailoverRunner, GatewayError, GeminiSessionAcp,
    GeminiToolContinuationEntry, GeminiWafConfig, HeaderMap, InboundEndpointKind, Instant,
    NativeRedactor, NormalizedFlatRequest, OfficialCcOriginTier, ParsedInbound,
    PlatformPreSanitizer, PoolId, ProtoCacheTtl, RemoteImageMaterializeOptions,
    ResolvedPromptPolicy, SanitizerChannel, SanitizerPrefixCommit, SlotContext, TargetChannel,
    UnifiedRequestContext, Value, VmRuntimeRecord, WireError, WireProtocol,
    apply_pool_prompt_policy_to_draft, build_unified_outbound_epoch,
    derive_scoped_gemini_conversation_id_with_reset, gemini_attempt_is_zero_mode,
    has_compact_header, is_compact_flat_request, lookup_session_last_message_id,
    materialize_remote_image_sources, populate_acp_extra_fields, resolve_slot_prompt_flags,
    resolve_stable_outbound_epoch_generation, restore_gemini_idless_continuation_call_ids,
    run_sanitizer_with_prefix_cache, trim_compact_flat_draft,
};

pub(super) struct AttemptPrepInput<'a> {
    pub(super) ctx: &'a UnifiedRequestContext,
    pub(super) parsed_inbound: &'a ParsedInbound,
    pub(super) inbound_proto: WireProtocol,
    pub(super) facts: &'a gateway_ir::RoutingFacts,
    pub(super) routing_snap: &'a gateway_store::RoutingSnapshot,
    pub(super) origin_pool_id: &'a PoolId,
    pub(super) shared_flat: &'a Arc<NormalizedFlatRequest>,
    pub(super) ep_rec: &'a Option<Arc<ApiEndpointRecord>>,
    pub(super) vm_rec: &'a Option<Arc<VmRuntimeRecord>>,
    pub(super) target_channel: TargetChannel,
    pub(super) prompt_policy: &'a ResolvedPromptPolicy,
    pub(super) is_official_aux: bool,
    pub(super) is_ephemeral_probe: bool,
    pub(super) sticky_switched: bool,
    pub(super) gemini_compact_trim_pass: u8,
    pub(super) gemini_owner_scope_str: &'a Option<String>,
    pub(super) effective_pre_session_id: &'a Option<CompactString>,
    pub(super) direct_continuation_binding: &'a Option<GeminiToolContinuationEntry>,
    pub(super) continuation_call_ids: &'a [String],
    pub(super) trailing_tool_result_count: usize,
    pub(super) has_trailing_tool_results: bool,
    pub(super) turn_binding_is_api_key: bool,
    pub(super) anthropic_sanitizer_cfg: &'a AnthropicSanitizerConfig,
    pub(super) gemini_waf_cfg: &'a GeminiWafConfig,
    pub(super) native_redactor: &'a NativeRedactor,
}

pub(super) struct PreparedAttemptDraft {
    pub(super) draft: AttemptDraft,
    pub(super) is_gemini_compact: bool,
    pub(super) attempt_continuation_binding: Option<GeminiToolContinuationEntry>,
    pub(super) session_acp: Option<GeminiSessionAcp>,
    pub(super) pending_sanitizer_commit: Option<(SanitizerChannel, SanitizerPrefixCommit)>,
    pub(super) attempt_continuation_call_ids: Vec<String>,
    pub(super) resolved_cache_ttl: Option<ProtoCacheTtl>,
}

impl FailoverRunner {
    pub(super) async fn prepare_attempt_draft(
        &self,
        input: AttemptPrepInput<'_>,
        slot_ctx: &mut SlotContext,
        pinned_anthropic_cache_ttl: &mut Option<ProtoCacheTtl>,
    ) -> Result<PreparedAttemptDraft, (&'static str, CanonicalStreamError)> {
        let AttemptPrepInput {
            ctx,
            parsed_inbound,
            inbound_proto,
            facts,
            routing_snap,
            origin_pool_id,
            shared_flat,
            ep_rec,
            vm_rec,
            target_channel,
            prompt_policy,
            is_official_aux,
            is_ephemeral_probe,
            sticky_switched,
            gemini_compact_trim_pass,
            gemini_owner_scope_str,
            effective_pre_session_id,
            direct_continuation_binding,
            continuation_call_ids,
            trailing_tool_result_count,
            has_trailing_tool_results,
            turn_binding_is_api_key,
            anthropic_sanitizer_cfg,
            gemini_waf_cfg,
            native_redactor,
        } = input;
        // Step 3: Fresh Copy-on-Write `AttemptDraft` + Pool Prompt Policy +
        // `#3106` `SanitizerPrefixCache` + Platform Pre-Sanitizer + Fail-Closed Redactor.
        let mut draft = AttemptDraft::from_shared(Arc::clone(shared_flat));
        if let Some(ep) = ep_rec {
            if !ep.model_map.is_empty() {
                draft.passthrough_mut().extra_fields.insert(
                    "model_map".to_owned(),
                    serde_json::to_value(&ep.model_map).unwrap_or(Value::Null),
                );
            }
        }
        {
            let extra = &mut draft.passthrough_mut().extra_fields;
            extra.insert(
                "request_id".to_owned(),
                Value::String(ctx.request_id.to_string()),
            );
            extra.insert(
                "pool_id".to_owned(),
                Value::String(origin_pool_id.to_string()),
            );
            if !ctx.api_key.id.is_empty() {
                extra.insert(
                    "api_key_id".to_owned(),
                    Value::String(ctx.api_key.id.to_string()),
                );
            }
            if let Some(oscope) = gemini_owner_scope_str {
                extra.insert("owner_scope".to_owned(), Value::String(oscope.clone()));
            }
            if let Some(sched_sid) = effective_pre_session_id {
                if !sched_sid.is_empty() {
                    extra.insert(
                        "scheduler_session_id".to_owned(),
                        Value::String(sched_sid.to_string()),
                    );
                }
            }
            if is_ephemeral_probe {
                extra.insert("is_ephemeral_probe".to_owned(), Value::Bool(true));
            } else {
                extra.remove("is_ephemeral_probe");
            }
            populate_acp_extra_fields(&routing_snap.raw, target_channel, None, extra);
        }

        let is_api_non_anthropic = matches!(
            target_channel,
            TargetChannel::ApiDirect(
                WireProtocol::OpenAiChat | WireProtocol::OpenAiResponses | WireProtocol::Gemini
            )
        );
        if matches!(
            target_channel,
            TargetChannel::CcNativeCrag
                | TargetChannel::CcNativeShm
                | TargetChannel::GeminiCrag
                | TargetChannel::ApiDirect(WireProtocol::Anthropic)
        ) {
            apply_pool_prompt_policy_to_draft(
                &mut draft,
                prompt_policy,
                is_official_aux,
                is_api_non_anthropic,
            );
        }

        let is_responses_compact_route =
            ctx.endpoint_kind == InboundEndpointKind::OpenAiResponsesCompact;
        let body_is_compact = if target_channel == TargetChannel::GeminiCrag {
            is_compact_flat_request(&shared_flat.directives, &shared_flat.items)
        } else {
            false
        };
        let is_gemini_compact = target_channel == TargetChannel::GeminiCrag
            && (is_responses_compact_route || has_compact_header(&ctx.headers) || body_is_compact);
        if is_gemini_compact {
            let extra = &mut draft.passthrough_mut().extra_fields;
            extra.insert("is_compact".to_owned(), Value::Bool(true));
            extra.insert(
                "is_responses_compact_route".to_owned(),
                Value::Bool(is_responses_compact_route),
            );
            extra.insert("body_is_compact".to_owned(), Value::Bool(body_is_compact));
            if gemini_compact_trim_pass > 0 {
                extra.insert(
                    "request_id".to_owned(),
                    Value::String(format!(
                        "{}-compact-gw{}",
                        ctx.request_id, gemini_compact_trim_pass
                    )),
                );
                trim_compact_flat_draft(&mut draft, gemini_compact_trim_pass);
            }
        }

        // Resolve account-scoped CRAGGemini tool-continuation binding and pin exact `conversation_id`.
        // Never bind to a prior continuation on an active account switch (`sticky_switched`).
        let attempt_continuation_binding = if target_channel == TargetChannel::GeminiCrag
            && !is_gemini_compact
            && !sticky_switched
        {
            direct_continuation_binding
                .as_ref()
                .filter(|b| b.account_id == slot_ctx.account_id)
                .cloned()
                .or_else(|| {
                    if !has_trailing_tool_results {
                        return None;
                    }
                    let seed = facts
                        .session_key
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .or_else(|| {
                            effective_pre_session_id
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                        })?;
                    let scoped_conv_id = derive_scoped_gemini_conversation_id_with_reset(
                        gemini_owner_scope_str.as_deref(),
                        Some(origin_pool_id.as_str()),
                        (!ctx.api_key.id.is_empty()).then_some(ctx.api_key.id.as_str()),
                        slot_ctx.account_id.as_str(),
                        seed,
                        slot_ctx.reset_generation,
                    );
                    self.gemini_tool_continuations()
                        .resolve_by_conv_id(&scoped_conv_id)
                        .filter(|b| b.account_id == slot_ctx.account_id)
                })
        } else {
            None
        };
        if let Some(ref binding) = attempt_continuation_binding {
            let extra = &mut draft.passthrough_mut().extra_fields;
            extra.insert(
                "gemini_continuation_conversation_id".to_owned(),
                Value::String(binding.conversation_id.clone()),
            );
            extra.remove("is_ephemeral_probe");
        } else if target_channel == TargetChannel::GeminiCrag {
            draft
                .passthrough_mut()
                .extra_fields
                .remove("gemini_continuation_conversation_id");
        }

        let prefix_session_seed = if is_gemini_compact {
            None
        } else {
            facts
                .session_key
                .as_deref()
                .filter(|s| !s.is_empty())
                .or(effective_pre_session_id.as_deref())
        };
        let freeze_session_key = (target_channel == TargetChannel::GeminiCrag
            && !is_ephemeral_probe)
            .then(|| {
                prefix_session_seed.map(|seed| {
                    format!(
                        "{}:{}:{}:{}",
                        ctx.api_key.id,
                        origin_pool_id,
                        slot_ctx.reset_generation,
                        seed.trim()
                    )
                })
            })
            .flatten();
        let freeze_conv_id = (target_channel == TargetChannel::GeminiCrag && !is_ephemeral_probe)
            .then(|| {
                attempt_continuation_binding
                    .as_ref()
                    .map(|b| b.conversation_id.clone())
            })
            .flatten();
        // ACP decision this attempt runs under, mirrored onto the upstream
        // `conversation_id` with the frozen preset.
        let mut session_acp: Option<GeminiSessionAcp> = None;
        if target_channel == TargetChannel::GeminiCrag && !is_ephemeral_probe {
            let freeze_conv_id = freeze_conv_id.as_deref();
            if freeze_session_key.is_some() || freeze_conv_id.is_some() {
                let frozen = self.gemini_session_presets().resolve_or_freeze(
                    freeze_session_key.as_deref(),
                    freeze_conv_id,
                    slot_ctx.persona_preset.as_deref(),
                );
                slot_ctx.persona_preset = Some(frozen);
            }
        }
        // Automatic ACP capability negotiation for zero-mode attempts: ask the target
        // CRAGGemini worker (`/infer-target` capabilities or TTL-cached worker
        // `/internal/health`) BEFORE the WAF classifies `custom_agent_profile` and the
        // builder emits the envelope. Explicit `routing.json` flags keep precedence.
        if target_channel == TargetChannel::GeminiCrag
            && gemini_attempt_is_zero_mode(slot_ctx, &draft, gemini_waf_cfg)
        {
            let caps_path = if slot_ctx.account_id.is_empty() {
                "/internal/v1/messages".to_owned()
            } else {
                format!("/internal/v1/accounts/{}/messages", slot_ctx.account_id)
            };
            let session_keyed = freeze_session_key.is_some() || freeze_conv_id.is_some();
            let presets = self.gemini_session_presets();
            // Per-session freeze: a session keeps the ACP decision of its first zero-mode
            // turn on this account; only unfrozen (new) sessions negotiate with the worker.
            let frozen = session_keyed
                .then(|| {
                    presets.frozen_acp(
                        freeze_session_key.as_deref(),
                        freeze_conv_id.as_deref(),
                        slot_ctx.account_id.as_str(),
                    )
                })
                .flatten();
            let worker_caps = match frozen {
                Some(caps) => caps,
                None => {
                    let live = self
                        .gemini_client()
                        .resolve_target_capabilities(
                            vm_rec.as_deref(),
                            &caps_path,
                            facts.requested_model.as_str(),
                        )
                        .await;
                    if session_keyed {
                        presets.freeze_acp(
                            freeze_session_key.as_deref(),
                            freeze_conv_id.as_deref(),
                            slot_ctx.account_id.as_str(),
                            live,
                        )
                    } else {
                        live
                    }
                }
            };
            session_acp = Some(GeminiSessionAcp {
                account_id: slot_ctx.account_id.clone(),
                caps: worker_caps,
            });
            if worker_caps.is_some() {
                populate_acp_extra_fields(
                    &routing_snap.raw,
                    target_channel,
                    worker_caps,
                    &mut draft.passthrough_mut().extra_fields,
                );
            }
        }
        if target_channel == TargetChannel::GeminiCrag
            && !turn_binding_is_api_key
            && !gemini_waf_cfg.waf_enabled
        {
            return Err((
                "gemini_waf_required",
                CanonicalStreamError {
                    code: "gemini_waf_required".into(),
                    message: "Gemini WAF is required".to_owned(),
                    status: 503,
                    retryable: false,
                    is_context_length_exceeded: false,
                },
            ));
        }
        let pending_sanitizer_commit = match run_sanitizer_with_prefix_cache(
            self.sanitizer_prefix_cache(),
            target_channel,
            &mut draft,
            slot_ctx,
            anthropic_sanitizer_cfg,
            gemini_waf_cfg,
            ctx.api_key.id.as_str(),
            prefix_session_seed,
            self.engine().now_ms(),
        ) {
            Ok(pending) => pending,
            Err(san_err) => {
                let err = CanonicalStreamError {
                    code: CompactString::const_new("sanitize_rejected"),
                    message: san_err.to_string(),
                    status: 400,
                    retryable: false,
                    is_context_length_exceeded: false,
                };
                return Err(("sanitize_rejected", err));
            }
        };

        // Universal Fail-Closed Native Redactor
        if let Err(red_err) = native_redactor.sanitize(&mut draft, slot_ctx) {
            let err = CanonicalStreamError {
                code: CompactString::const_new("redaction_failed_closed"),
                message: red_err.to_string(),
                status: 503,
                retryable: false,
                is_context_length_exceeded: false,
            };
            return Err(("redaction_failed_closed", err));
        }

        // Restore exact upstream CRAGGemini tool `call_id`s when a client (e.g. New API
        // Go / Google GenAI SDK) strips `functionCall.id` & `functionResponse.id` on
        // continuation turns, running after `gemini_waf` so restored IDs are not remapped.
        let mut attempt_continuation_call_ids = continuation_call_ids.to_vec();
        if target_channel == TargetChannel::GeminiCrag && !is_gemini_compact {
            if let Some(ref binding) = attempt_continuation_binding {
                let restored = restore_gemini_idless_continuation_call_ids(
                    &mut draft,
                    binding,
                    continuation_call_ids,
                    trailing_tool_result_count,
                );
                for id in restored {
                    if !attempt_continuation_call_ids.contains(&id) {
                        attempt_continuation_call_ids.push(id);
                    }
                }
            }
        }

        // Step 3b: Resolve & pin per-conversation Anthropic prompt cache TTL once per request
        // (`x-kin-cache-ttl` -> body explicit TTL -> `routing.compatibility.cache_ttl` -> `1h`,
        // pinned via `ConversationCacheTtlPin` on sticky/session key so conversations never thrash).
        let resolved_cache_ttl = if matches!(
            target_channel,
            TargetChannel::CcNativeCrag
                | TargetChannel::CcNativeShm
                | TargetChannel::ApiDirect(WireProtocol::Anthropic)
        ) {
            Some(*pinned_anthropic_cache_ttl.get_or_insert_with(|| {
                let ttl_pin_key = effective_pre_session_id
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .or_else(|| facts.session_key.as_deref().filter(|s| !s.is_empty()))
                    .unwrap_or("");
                let inbound_body_for_ttl = if inbound_proto == WireProtocol::Anthropic {
                    parsed_inbound.raw_json_arc()
                } else {
                    None
                };
                self.resolve_and_pin_cache_ttl(
                    &ctx.headers,
                    inbound_body_for_ttl.as_deref(),
                    &routing_snap.raw,
                    ttl_pin_key,
                )
            }))
        } else {
            None
        };
        Ok(PreparedAttemptDraft {
            draft,
            is_gemini_compact,
            attempt_continuation_binding,
            session_acp,
            pending_sanitizer_commit,
            attempt_continuation_call_ids,
            resolved_cache_ttl,
        })
    }
}

pub(super) struct SlotContextAssemblyInput<'a> {
    pub(super) ctx: &'a UnifiedRequestContext,
    pub(super) facts: &'a gateway_ir::RoutingFacts,
    pub(super) acquired: &'a scheduler_proto::AcquireResponse,
    pub(super) node: &'a scheduler_proto::SelectedNodeInfo,
    pub(super) account_id: &'a CompactString,
    pub(super) target_channel: TargetChannel,
    pub(super) attempt_idx: usize,
    pub(super) direct_continuation_binding: &'a Option<GeminiToolContinuationEntry>,
    pub(super) official_cc_passthrough_enabled: bool,
    pub(super) gemini_waf_cfg: &'a GeminiWafConfig,
    pub(super) vm_rec: &'a Option<Arc<VmRuntimeRecord>>,
    pub(super) ep_rec: &'a Option<Arc<ApiEndpointRecord>>,
    pub(super) global_persona_preset: &'a Option<String>,
    pub(super) redaction_enabled: bool,
    pub(super) codex_mapped_model: &'a Option<String>,
}

pub(super) struct AssembledAttemptSlotContext {
    pub(super) sticky_switched: bool,
    pub(super) session_purified: bool,
    pub(super) stable_epoch_generation: u64,
    pub(super) attempt_outbound_epoch: String,
    pub(super) is_official_aux: bool,
    pub(super) slot_ctx: SlotContext,
}

pub(super) enum Step2NormalizeAbort {
    ParseError(WireError),
    PreDeadline(CanonicalStreamError),
    MaterializeTimeout(CanonicalStreamError),
    MaterializeError(GatewayError),
}

impl FailoverRunner {
    pub(super) fn assemble_attempt_slot_context(
        &self,
        input: SlotContextAssemblyInput<'_>,
    ) -> AssembledAttemptSlotContext {
        let SlotContextAssemblyInput {
            ctx,
            facts,
            acquired,
            node,
            account_id,
            target_channel,
            attempt_idx,
            direct_continuation_binding,
            official_cc_passthrough_enabled,
            gemini_waf_cfg,
            vm_rec,
            ep_rec,
            global_persona_preset,
            redaction_enabled,
            codex_mapped_model,
        } = input;
        let continuation_account_changed = target_channel == TargetChannel::GeminiCrag
            && direct_continuation_binding
                .as_ref()
                .is_some_and(|b| b.account_id != *account_id);
        let sticky_switched = acquired
            .prior_node_key
            .as_ref()
            .is_some_and(|pk| pk != node.node_key)
            || acquired.stood_in
            || attempt_idx > 1
            || continuation_account_changed;
        let session_purified =
            sticky_switched || acquired.sticky_generation > 1 || acquired.reset_generation > 0;
        let stable_epoch_generation = resolve_stable_outbound_epoch_generation(
            acquired.sticky_generation,
            acquired.reset_generation,
        );
        let attempt_outbound_epoch = build_unified_outbound_epoch(
            acquired.stood_in,
            node.node_id.as_str(),
            account_id.as_str(),
            stable_epoch_generation,
        );

        let is_official_cc = facts.client_origin.is_verified_official_cc();
        let is_official_agy = facts.client_origin.is_agy_cli();
        let is_official_aux = matches!(
            facts.client_origin,
            ClientOrigin::OfficialClaudeCode {
                tier: OfficialCcOriginTier::OfficialAuxiliary,
                ..
            }
        );
        let (resolved_persona_preset, effective_official_passthrough, effective_fixed_official) =
            resolve_slot_prompt_flags(
                target_channel,
                is_official_cc,
                is_official_aux,
                is_official_agy,
                official_cc_passthrough_enabled,
                gemini_waf_cfg.official_passthrough,
                vm_rec.as_ref().and_then(|v| v.persona_preset.as_deref()),
                global_persona_preset.as_deref(),
                gemini_waf_cfg.persona_preset.as_deref(),
                &acquired.prompt_policy,
            );

        let virtual_cwd = vm_rec.as_ref().and_then(|v| v.virtual_cwd.clone());
        let slot_os_family = vm_rec.as_ref().and_then(|v| {
            v.slot_os_family
                .clone()
                .or_else(|| v.is_kvm.then_some(CompactString::const_new("linux")))
        });
        let effective_work_root = vm_rec.as_ref().and_then(|v| v.slot_work_root.clone());
        let api_model_override = if matches!(target_channel, TargetChannel::ApiDirect(_)) {
            ep_rec.as_ref().map(|ep| {
                CompactString::from(
                    self.api_direct_client()
                        .select_upstream_model(ep, facts.requested_model.as_str()),
                )
            })
        } else {
            None
        };
        let slot_ctx = SlotContext {
            channel: target_channel,
            slot_id: node.node_id.clone(),
            account_id: account_id.clone(),
            attempt: attempt_idx as u32,
            slot_switched: sticky_switched,
            session_purified,
            reset_generation: stable_epoch_generation,
            official_passthrough: if matches!(
                target_channel,
                TargetChannel::CcNativeCrag | TargetChannel::CcNativeShm
            ) {
                false
            } else {
                effective_official_passthrough
            },
            fixed_official: effective_fixed_official,
            redaction_enabled,
            slot_rewrite_required: vm_rec
                .as_ref()
                .is_some_and(|v| v.fingerprint_machine_id.is_some() || v.virtual_cwd.is_some()),
            needs_signature_strip: session_purified,
            needs_advisor_strip: false,
            sticky_rejected_betas: self.sticky_rejected_betas_for(account_id.as_str()),
            tool_id_seed: vm_rec
                .as_ref()
                .and_then(|v| v.fingerprint_machine_id.clone()),
            virtual_cwd,
            slot_os_family,
            effective_work_root,
            persona_preset: resolved_persona_preset,
            model_override: api_model_override.map(|s| s.to_string()).or_else(|| {
                (target_channel == TargetChannel::CodexOAuth)
                    .then(|| codex_mapped_model.clone())
                    .flatten()
            }),
            previous_message_id: if !is_official_aux
                && ctx.endpoint_kind != InboundEndpointKind::AnthropicCountTokens
                && !sticky_switched
            {
                facts.session_key.as_deref().and_then(|sk| {
                    lookup_session_last_message_id(
                        sk,
                        account_id.as_str(),
                        node.node_id.as_str(),
                        attempt_outbound_epoch.as_str(),
                    )
                })
            } else {
                None
            },
        };
        AssembledAttemptSlotContext {
            sticky_switched,
            session_purified,
            stable_epoch_generation,
            attempt_outbound_epoch,
            is_official_aux,
            slot_ctx,
        }
    }

    pub(super) async fn normalize_and_materialize_request(
        &self,
        parsed_inbound: &ParsedInbound,
        headers: &HeaderMap,
        materialize_images_cfg: bool,
        deadline: Instant,
        eff_deadline_ms: u64,
    ) -> Result<Arc<NormalizedFlatRequest>, Step2NormalizeAbort> {
        let mut parsed = parsed_inbound
            .parse_owned(headers)
            .map_err(Step2NormalizeAbort::ParseError)?;
        self.previous_responses().expand_and_finalize(&mut parsed);
        if parsed.facts.has_remote_images && materialize_images_cfg {
            let mat_rem = deadline.saturating_duration_since(Instant::now());
            if mat_rem.is_zero() {
                return Err(Step2NormalizeAbort::PreDeadline(CanonicalStreamError {
                    code: CompactString::const_new("upstream_timeout"),
                    message: format!(
                        "upstream pre-commit deadline ({eff_deadline_ms}ms) exceeded before remote image materialization"
                    ),
                    status: 504,
                    retryable: false,
                    is_context_length_exceeded: false,
                }));
            }
            let http_client = self
                .api_direct_client()
                .client_for_proxy_with_tls(None, self.config().tls_mode)
                .map_err(Step2NormalizeAbort::MaterializeError)?;
            let mat_opts = RemoteImageMaterializeOptions {
                fetch_timeout: crate::DEFAULT_REMOTE_IMAGE_TIMEOUT.min(mat_rem),
                ..Default::default()
            };
            match tokio::time::timeout_at(
                tokio::time::Instant::from_std(deadline),
                materialize_remote_image_sources(&mut parsed, &http_client, &mat_opts),
            )
            .await
            {
                Ok(Ok(_)) => {}
                Ok(Err(e)) => {
                    let hit_deadline = Instant::now() >= deadline || e.is_timeout();
                    if hit_deadline {
                        return Err(Step2NormalizeAbort::MaterializeTimeout(
                            CanonicalStreamError {
                                code: CompactString::const_new("upstream_timeout"),
                                message: format!(
                                    "upstream pre-commit deadline ({eff_deadline_ms}ms) exceeded during remote image materialization"
                                ),
                                status: 504,
                                retryable: false,
                                is_context_length_exceeded: false,
                            },
                        ));
                    }
                    return Err(Step2NormalizeAbort::MaterializeError(e));
                }
                Err(_) => {
                    return Err(Step2NormalizeAbort::MaterializeTimeout(
                        CanonicalStreamError {
                            code: CompactString::const_new("upstream_timeout"),
                            message: format!(
                                "upstream pre-commit deadline ({eff_deadline_ms}ms) exceeded during remote image materialization"
                            ),
                            status: 504,
                            retryable: false,
                            is_context_length_exceeded: false,
                        },
                    ));
                }
            }
        }
        Ok(Arc::new(parsed))
    }
}
