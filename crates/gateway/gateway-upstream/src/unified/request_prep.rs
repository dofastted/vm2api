//! Request preparation, scheduler identity, model/pool routing, prompt/cache policy, sanitizer prefix caching, and channel resolution.

mod agent_summary;

use super::{
    AnthropicSanitizerConfig, ApiEndpointRecord, ApiKeyAuthRecord, Arc, AttemptDraft, BTreeMap,
    BuildSegmentRecordInput, Bytes, CanonicalStreamError, ClientOrigin, ClientSystemPolicy,
    CodexKernelOptions, CodexPreSanitizer, CompactString, DirectiveOrigin, DirectivePos,
    DirectiveRole, FlatBlock, FlatItem, FlatToolDef, FlatUsage, FleetSnapshotStore,
    GatewayStreamResponse, GeminiWafConfig, GeminiWafPreSanitizer, GoogleAiPlanConfig,
    GoogleAiPlanDefaultTransport, GoogleAiPlanTransportMode, HeaderMap, HealthProbeProtocol,
    InboundEndpointKind, ModelFamily, Mutex, NO_ELIGIBLE_NODE_SENTINEL, NativeRedactor, NodeKey,
    NodeType, OfficialCcOriginTier, PersonaHideConfig, PlatformPreSanitizer, PoolId,
    PreparePrefixRequest, PreparedSanitizerPrefix, PromptMaskMode, PromptPolicySource,
    ProtoCacheTtl, RedactorConfig, ReminderWrapper, RenderedClientResponse, ResolvedPromptPolicy,
    SanitizerChannel, SanitizerPrefixCommit, SchedulerEngine, SessionIdentityInput, SlotContext,
    SystemDirective, SystemPromptMode, TargetChannel, Value, WireProtocol, compute_policy_digest,
    compute_segment_digest, is_google_ai_plan_model, is_official_auxiliary_request,
    is_session_side_call, materialize_cached_segment, normalize_frozen_gemini_preset,
    parse_gemini_endpoint_path, proto_is_count_tokens_enabled,
    resolve_scheduler_session_identity_with_model, resolve_upstream_pool,
};

#[derive(Clone, Debug)]
pub(super) struct UnifiedSchedulerIdentityResolution {
    pub(super) effective_pre_session_id: Option<CompactString>,
    pub(super) legacy_session_id: Option<CompactString>,
    pub(super) audit_session_id: Option<CompactString>,
    pub(super) session_id_source: Option<CompactString>,
    pub(super) parent_session_id: Option<CompactString>,
    pub(super) is_ephemeral_probe: bool,
    pub(super) has_stable_session: bool,
    pub(super) is_auxiliary_or_side_call: bool,
}

/// Background prompt a verified Claude Code sends by itself; its refusal must not be written back.
pub(super) fn is_verified_client_background(body: &Value, verified: bool) -> bool {
    verified
        && (agent_summary::is_action_summary(body)
            || gateway_risk::vm2_engine::client_background_template_of_json(body).is_some())
}

pub(super) fn resolve_unified_scheduler_identity(
    ctx: &UnifiedRequestContext,
    facts: &gateway_ir::RoutingFacts,
    origin_pool_id: &PoolId,
    machine_id: Option<&CompactString>,
    inbound_body_json: &Value,
    inbound_parent_session_id: Option<&CompactString>,
    is_anthropic_count_tokens: bool,
) -> UnifiedSchedulerIdentityResolution {
    // Responses facts may contain the previous response ID. Let the identity resolver
    // prefer the caller's session so an uncached ID still follows its slot binding.
    let mut metadata_session = facts.session_key.as_deref().unwrap_or("");
    if ctx.endpoint_kind.wire_protocol() == WireProtocol::OpenAiResponses {
        let (body, outer) =
            gateway_proto::session_identity::unwrap_ws_response_envelope(inbound_body_json);
        if body
            .get("previous_response_id")
            .or_else(|| outer.and_then(|o| o.get("previous_response_id")))
            .and_then(Value::as_str)
            .is_some_and(|id| id.trim() == metadata_session)
            && super::attempt_prep::request_contains_input_audio(
                body,
                WireProtocol::OpenAiResponses,
            )
        {
            metadata_session = "";
        }
    }
    let mut resolved = resolve_scheduler_session_identity_with_model(
        &SessionIdentityInput {
            request_id: ctx.request_id.as_str(),
            pool_id: origin_pool_id.as_str(),
            api_key_id: ctx.api_key.id.as_str(),
            machine_id: machine_id.map(CompactString::as_str),
            explicit_metadata_session_id: metadata_session,
            explicit_parent_session_id: inbound_parent_session_id.map(CompactString::as_str),
            headers: &ctx.headers,
            body_json: inbound_body_json,
        },
        (!facts.requested_model.trim().is_empty()).then_some(facts.requested_model.as_str()),
    );
    // Codex child threads (`spawn_agent`, guardian, review) share the root's `session-id`, so
    // give each thread its own key under the root. Responses only: Claude agents are resolved
    // separately, and other protocols never carry Codex thread fields.
    let mut is_codex_child = false;
    if ctx.endpoint_kind.wire_protocol() == WireProtocol::OpenAiResponses
        && resolved.session_id_source.as_deref() == Some("explicit")
    {
        use gateway_proto::session_identity::{
            derive_agent_session_id, resolve_codex_subthread_id, unwrap_ws_response_envelope,
        };
        let (body, outer) = unwrap_ws_response_envelope(inbound_body_json);
        if let Some((root, thread)) =
            resolve_codex_subthread_id(&ctx.headers, body, outer, &resolved.session_id)
        {
            resolved.session_id = derive_agent_session_id(&root, &thread);
            resolved.parent_session_id = Some(root);
            resolved.session_id_source = Some(CompactString::const_new("subagent"));
            is_codex_child = true;
        }
    }
    // Exempt Claude Code `OfficialAuxiliary` / `summary_fork` / mid-turn side-calls from
    // `SessionGate` FIFO serialization (matching Node `handle-protocol.mjs` / `sticky-router.mjs`)
    // so concurrent title/compaction/WebFetch/summary calls never time out behind a long main turn.
    let is_explicit_cache = resolved.session_id_source.as_deref() == Some("explicit_cache");
    if ctx.endpoint_kind == InboundEndpointKind::AnthropicMessages
        && !is_explicit_cache
        && agent_summary::is_progress_label(
            &ctx.headers,
            inbound_body_json,
            facts.client_origin.is_verified_official_cc(),
        )
    {
        // A fresh ephemeral ID keeps the label out of the parent's FIFO and
        // off its seat. Keep the verified parent ID to follow its account.
        resolved.session_id_source = Some(CompactString::const_new("summary_fork"));
    }
    let has_auxiliary_class_header = facts.client_origin.is_verified_official_cc()
        && ctx
            .headers
            .get("x-claude-code-request-class")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("auxiliary"));
    let is_builtin_auxiliary_task = matches!(
        gateway_proto::wire::anthropic::classify_anthropic_builtin_task_kind(
            inbound_body_json,
            facts.client_origin.is_verified_official_cc(),
        ),
        Some("title" | "auto_mode_classifier")
    );
    let is_auxiliary_or_side_call = !is_explicit_cache
        && ctx.endpoint_kind != InboundEndpointKind::OpenAiResponsesWs
        && (matches!(
            facts.client_origin,
            ClientOrigin::OfficialClaudeCode {
                tier: OfficialCcOriginTier::OfficialAuxiliary,
                ..
            }
        ) || has_auxiliary_class_header
            || is_builtin_auxiliary_task
            || resolved.session_id_source.as_deref() == Some("summary_fork")
            || is_official_auxiliary_request(inbound_body_json, None)
            || is_session_side_call(inbound_body_json));
    let is_ephemeral_probe = is_anthropic_count_tokens
        || is_auxiliary_or_side_call
        || (ctx.endpoint_kind != InboundEndpointKind::OpenAiResponsesWs
            && resolved.is_ephemeral_probe);
    let has_stable_session = matches!(
        resolved.session_id_source.as_deref(),
        Some(
            "explicit_cache"
                | "explicit"
                | "subagent"
                | "derived_multi_turn"
                | "derived_first_turn"
        )
    );
    let effective_pre_session_id = if has_stable_session {
        Some(resolved.session_id)
    } else {
        Some(CompactString::from(uuid::Uuid::new_v4().to_string()))
    };
    let legacy_session_id = if has_stable_session {
        resolved.legacy_session_id
    } else {
        None
    };
    let session_id_source = resolved
        .session_id_source
        .or_else(|| Some(CompactString::const_new("generated_random")));
    let parent_session_id = match ctx.endpoint_kind.wire_protocol() {
        WireProtocol::Anthropic if facts.client_origin.is_verified_official_cc() => {
            resolved.parent_session_id
        }
        // A structural Codex child thread (own thread ID plus a parent thread ID under the
        // root `session-id`) names its root directly. App-server hosts (T3 Code) replace the
        // UA and originator, so the version fingerprint cannot gate this case.
        WireProtocol::OpenAiResponses if is_codex_child && inbound_parent_session_id.is_some() => {
            resolved.parent_session_id
        }
        // Require the CLI version fingerprint. Originator or installation ID alone
        // also classify as OfficialCodex, but do not identify a CLI request.
        WireProtocol::OpenAiResponses
            if matches!(
                facts.client_origin,
                ClientOrigin::OfficialCodex { version: Some(_) }
            ) =>
        {
            resolved
                .parent_session_id
                .filter(|id| Some(id) == inbound_parent_session_id)
        }
        _ => None,
    };
    UnifiedSchedulerIdentityResolution {
        effective_pre_session_id,
        legacy_session_id,
        audit_session_id: resolved.audit_session_id,
        session_id_source,
        parent_session_id,
        is_ephemeral_probe,
        has_stable_session,
        is_auxiliary_or_side_call,
    }
}

pub(super) fn inbound_body_has_tools(val: &Value) -> bool {
    gateway_proto::session_identity::body_has_tools(val)
}

/// `true` when the attempt carries `video/*` media (top-level or inside a tool result); used to
/// weight the Gemini first-byte budget for slow video sampling.
pub(super) fn draft_has_video(draft: &AttemptDraft) -> bool {
    draft.items().iter().any(|it| match &it.block {
        FlatBlock::Media(m) => m.kind == gateway_ir::MediaKind::Video,
        FlatBlock::ToolResult { attachments, .. } => attachments
            .iter()
            .any(|m| m.kind == gateway_ir::MediaKind::Video),
        _ => false,
    })
}

/// Explicit request-level override for Gemini transport selection (standalone access point
/// `/v1/google-ai-plan/*` or optional `x-vm2api-gemini-transport` header).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GeminiTransportOverride {
    GoogleAiPlanOnly,
    CragGeminiOnly,
}

/// Resolves an explicit Gemini transport override from the request path (`/v1/google-ai-plan/*`)
/// or `x-vm2api-gemini-transport` header.
pub fn resolve_gemini_transport_override(
    path: &str,
    headers: &HeaderMap,
) -> Option<GeminiTransportOverride> {
    let lower_path = path.trim().to_ascii_lowercase();
    if lower_path == "/v1/google-ai-plan"
        || lower_path.starts_with("/v1/google-ai-plan/")
        || lower_path == "/google-ai-plan"
        || lower_path.starts_with("/google-ai-plan/")
    {
        return Some(GeminiTransportOverride::GoogleAiPlanOnly);
    }
    let raw_hdr = headers
        .get("x-vm2api-gemini-transport")
        .and_then(|v| v.to_str().ok())?
        .trim()
        .to_ascii_lowercase();
    match raw_hdr.as_str() {
        "google_ai_plan" | "google-ai-plan" | "official" | "official_forward" => {
            Some(GeminiTransportOverride::GoogleAiPlanOnly)
        }
        "craggemini" | "crag" | "native" => Some(GeminiTransportOverride::CragGeminiOnly),
        _ => None,
    }
}

/// Unified inbound context for `FailoverRunner::execute_unified`.
#[derive(Clone, Debug)]
pub struct UnifiedRequestContext {
    pub request_id: CompactString,
    pub endpoint_kind: InboundEndpointKind,
    pub method: String,
    pub path: String,
    pub headers: HeaderMap,
    pub raw_body: Bytes,
    pub api_key: ApiKeyAuthRecord,
    pub client_ip: Option<CompactString>,
    pub device_id: Option<CompactString>,
}

impl UnifiedRequestContext {
    /// After commit, cancellation, refusals and billing read the shared JSON
    /// document. Only the retry path needs the original wire bytes.
    pub(super) fn committed_stream_context(&self) -> Self {
        Self {
            raw_body: Bytes::new(),
            ..self.clone()
        }
    }
}

/// Outcome of `FailoverRunner::execute_unified`.
#[derive(Debug)]
pub enum UnifiedExecutionOutcome {
    /// An extension handed this request to another node (`KeyScopeOverlay::delegate_to_node`).
    FallbackToNode,
    /// Immediate HTTP JSON response (e.g. non-streaming completion, count_tokens, or localized error).
    Immediate(RenderedClientResponse),
    /// Committed streaming HTTP response (SSE or Gemini JSON Array stream).
    Stream(GatewayStreamResponse),
}

// ============================================================================
// Bounded In-Memory `previous_response_id` Conversation Store
// ============================================================================

pub fn classify_model_family_and_virtual_pool(
    endpoint_kind: &InboundEndpointKind,
    model: &str,
) -> Option<(ModelFamily, &'static str)> {
    let bare = model
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or(model.trim())
        .to_ascii_lowercase();
    let bare = bare.strip_suffix("[1m]").unwrap_or(&bare);
    if bare.is_empty() {
        if matches!(endpoint_kind, InboundEndpointKind::Gemini { .. }) {
            return Some((ModelFamily::Gemini, "__virtual_gemini__"));
        }
        return None;
    }
    if bare.starts_with("ag-claude-") || bare.starts_with("antigravity-claude-") {
        return None;
    }
    if bare.starts_with("gemini-")
        || bare.starts_with("anti-claude-")
        || bare.starts_with("ag-")
        || bare.starts_with("antigravity-")
        || bare == "nano-banana-2"
        || bare.starts_with("nano-banana-")
    {
        return Some((ModelFamily::Gemini, "__virtual_gemini__"));
    }
    if bare.starts_with("claude-")
        || bare.starts_with("anthropic.claude-")
        || bare == "auto"
        || bare == "sonnet"
        || bare == "opus"
        || bare == "haiku"
        || bare == "fable"
        || bare.starts_with("sonnet-")
        || bare.starts_with("opus-")
        || bare.starts_with("haiku-")
        || bare.starts_with("fable-")
        || bare.starts_with("mythos-")
    {
        return Some((ModelFamily::Claude, "__virtual_claude__"));
    }
    if bare.starts_with("gpt-")
        || bare.starts_with("chatgpt-")
        || bare.starts_with("codex")
        || bare.starts_with("o1")
        || bare.starts_with("o3")
        || bare.starts_with("o4")
    {
        return Some((ModelFamily::Openai, "__virtual_codex__"));
    }
    None
}

pub(super) fn push_unique_node_key(keys: &mut Vec<NodeKey>, nk: NodeKey) {
    if !keys.contains(&nk) {
        keys.push(nk);
    }
}

pub(super) fn format_endpoint_node_key(
    ep_id: &str,
    fleet_store: &dyn FleetSnapshotStore,
) -> NodeKey {
    if ep_id.contains(':') {
        return CompactString::from(ep_id);
    }
    if let Some(ep) = fleet_store.get_api_endpoint(ep_id) {
        if !ep.node_key.is_empty() {
            return ep.node_key.clone();
        }
    }
    CompactString::from(format!("api_endpoint:{ep_id}"))
}

pub(super) fn api_endpoint_protocol_family(raw_protocol: &str) -> Option<ModelFamily> {
    let p = raw_protocol.trim().to_ascii_lowercase();
    if matches!(
        p.as_str(),
        "anthropic" | "claude" | "anthropic_messages" | "messages"
    ) || p.contains("anthropic")
        || p.contains("claude")
    {
        return Some(ModelFamily::Claude);
    }
    if matches!(
        p.as_str(),
        "openai"
            | "openai_auto"
            | "openai_chat"
            | "openai-chat"
            | "openai_responses"
            | "openai-responses"
            | "responses"
            | "chat"
            | "codex"
    ) || p.contains("openai")
        || p.contains("codex")
    {
        return Some(ModelFamily::Openai);
    }
    if matches!(p.as_str(), "google" | "gemini") || p.contains("google") || p.contains("gemini") {
        return Some(ModelFamily::Gemini);
    }
    None
}

pub(super) fn effective_target_model_family(
    model_family: ModelFamily,
    inbound_proto: Option<WireProtocol>,
) -> Option<ModelFamily> {
    if model_family != ModelFamily::Other {
        return Some(model_family);
    }
    inbound_proto.map(|proto| match proto {
        WireProtocol::Anthropic => ModelFamily::Claude,
        WireProtocol::OpenAiChat | WireProtocol::OpenAiResponses => ModelFamily::Openai,
        WireProtocol::Gemini => ModelFamily::Gemini,
    })
}

fn member_supports_model_family(
    snap: &scheduler_core::snapshot::IndexedSnapshot,
    member: &scheduler_proto::PoolMemberConfig,
    want_family: ModelFamily,
    fleet_store: &dyn FleetSnapshotStore,
) -> bool {
    if !member.enabled {
        return false;
    }
    match member.node_type {
        NodeType::ClaudeVm => want_family == ModelFamily::Claude,
        NodeType::CodexVm => want_family == ModelFamily::Openai,
        NodeType::GeminiEnv => want_family == ModelFamily::Gemini,
        NodeType::ApiEndpoint => {
            if let Some(node) = snap.get_node(member.node_key.as_str()) {
                if let Some(proto) = node.protocol.as_deref() {
                    if let Some(fam) = api_endpoint_protocol_family(proto) {
                        return fam == want_family;
                    }
                }
                return match node.provider {
                    scheduler_proto::Provider::Anthropic => want_family == ModelFamily::Claude,
                    scheduler_proto::Provider::Openai => want_family == ModelFamily::Openai,
                    scheduler_proto::Provider::Google => want_family == ModelFamily::Gemini,
                    scheduler_proto::Provider::ApiCustom => true,
                };
            }
            fleet_store
                .get_api_endpoint(member.node_id.as_str())
                .is_some_and(|ep| {
                    api_endpoint_protocol_family(ep.protocol.as_str()) == Some(want_family)
                })
        }
    }
}

/// Returns `true` when `start_pool` or any authorized fallback pool in its chain (max depth 3,
/// matching `SchedulerEngine::plan_and_reserve_holding_gate`) contains at least one enabled member
/// capable of serving `want_family`.
pub(super) fn pool_chain_supports_model_family(
    snap: &scheduler_core::snapshot::IndexedSnapshot,
    start_pool: &scheduler_proto::PoolConfig,
    scope: &scheduler_proto::ApiKeyScope,
    want_family: ModelFamily,
    fleet_store: &dyn FleetSnapshotStore,
) -> bool {
    if want_family == ModelFamily::Other {
        return true;
    }
    let mut visited: Vec<&str> = Vec::with_capacity(3);
    let mut cur = start_pool;
    loop {
        visited.push(cur.id.as_str());
        if cur
            .members
            .iter()
            .any(|m| member_supports_model_family(snap, m, want_family, fleet_store))
        {
            return true;
        }
        let Some(next_id) = cur.fallback_pool_id.as_deref() else {
            return false;
        };
        if visited.len() >= 3 || visited.contains(&next_id) {
            return false;
        }
        let Ok(next_pool) = snap.resolve_authorized_pool(next_id, scope) else {
            return false;
        };
        if !snap.fallback_prompt_allowed(cur, next_pool) {
            return false;
        }
        cur = next_pool;
    }
}

/// Which kinds of node the origin pool and its fallbacks hold for a Gemini request:
/// `(Google accounts, anything else)`. `allowed` empty = no restriction.
pub(super) fn pool_chain_gemini_backends(
    snap: &scheduler_core::snapshot::IndexedSnapshot,
    origin_pool_id: &str,
    scope: &scheduler_proto::ApiKeyScope,
    allowed: &[NodeKey],
    serves: &dyn Fn(&NodeKey) -> bool,
) -> (bool, bool) {
    let (mut accounts, mut others) = (false, false);
    let mut visited: Vec<&str> = Vec::with_capacity(3);
    let mut next = snap.resolve_authorized_pool(origin_pool_id, scope).ok();
    while let Some(pool) = next {
        visited.push(pool.id.as_str());
        for m in pool.members.iter().filter(|m| m.enabled) {
            if !allowed.is_empty() && !allowed.contains(&m.node_key) {
                continue;
            }
            if m.node_type == NodeType::GeminiEnv {
                accounts = true;
            } else {
                others = others || serves(&m.node_key);
            }
        }
        next = pool
            .fallback_pool_id
            .as_deref()
            .filter(|id| visited.len() < 3 && !visited.contains(id))
            .and_then(|id| snap.resolve_authorized_pool(id, scope).ok())
            .filter(|to| snap.fallback_prompt_allowed(pool, to));
    }
    (accounts, others)
}

pub(super) fn api_endpoint_matches_request(
    ep: &ApiEndpointRecord,
    model_family: ModelFamily,
    inbound_proto: Option<WireProtocol>,
    requested_model: Option<&str>,
) -> bool {
    if !ep.enabled {
        return false;
    }
    if let Some(want_family) = effective_target_model_family(model_family, inbound_proto) {
        if api_endpoint_protocol_family(ep.protocol.as_str()) != Some(want_family) {
            return false;
        }
    }
    if let Some(model) = requested_model.map(str::trim).filter(|m| !m.is_empty()) {
        if (!ep.model_aliases.is_empty() || !ep.model_map.is_empty())
            && resolve_upstream_pool(ep, model).is_empty()
        {
            return false;
        }
    }
    true
}

pub(super) fn push_matching_endpoint_node_keys(
    keys: &mut Vec<NodeKey>,
    api_key: &ApiKeyAuthRecord,
    model_family: ModelFamily,
    inbound_proto: Option<WireProtocol>,
    requested_model: Option<&str>,
    fleet_store: &dyn FleetSnapshotStore,
) {
    match api_key.constrained_endpoint_pins() {
        Some(ep_ids) => {
            for ep_id in ep_ids {
                let lookup_id = ep_id
                    .strip_prefix("api_endpoint:")
                    .unwrap_or(ep_id.as_str());
                if let Some(ep) = fleet_store.get_api_endpoint(lookup_id) {
                    if !api_endpoint_matches_request(
                        &ep,
                        model_family,
                        inbound_proto,
                        requested_model,
                    ) {
                        continue;
                    }
                }
                push_unique_node_key(keys, format_endpoint_node_key(ep_id.as_str(), fleet_store));
            }
        }
        None => {
            for ep in fleet_store.list_api_endpoints() {
                if !api_endpoint_matches_request(&ep, model_family, inbound_proto, requested_model)
                {
                    continue;
                }
                let nk = if !ep.node_key.is_empty() {
                    ep.node_key.clone()
                } else {
                    CompactString::from(format!("api_endpoint:{}", ep.id))
                };
                push_unique_node_key(keys, nk);
            }
        }
    }
}

/// Request-aware `resolve_legacy_allowed_node_keys` filtering `api_endpoints` by upstream
/// protocol (`model_family` / `inbound_proto`) and `model_aliases`/`model_map`/`prefix`.
pub(crate) fn resolve_legacy_allowed_node_keys_for_request(
    api_key: &ApiKeyAuthRecord,
    model_family: ModelFamily,
    inbound_proto: Option<WireProtocol>,
    requested_model: Option<&str>,
    fleet_store: &dyn FleetSnapshotStore,
) -> Vec<NodeKey> {
    let cat = api_key.effective_category();
    if cat == "api" {
        let mut keys = Vec::new();
        push_matching_endpoint_node_keys(
            &mut keys,
            api_key,
            model_family,
            inbound_proto,
            requested_model,
            fleet_store,
        );
        if keys.is_empty() {
            keys.push(CompactString::const_new(NO_ELIGIBLE_NODE_SENTINEL));
        }
        return keys;
    }

    if model_family == ModelFamily::Gemini {
        let Some(gem_envs) = api_key.constrained_gemini_env_pins() else {
            return Vec::new();
        };
        let mut keys: Vec<NodeKey> = gem_envs
            .into_iter()
            .map(|env_id| {
                if env_id.contains(':') {
                    env_id
                } else {
                    CompactString::from(format!("gemini_env:{env_id}"))
                }
            })
            .collect();
        if cat == "all" {
            push_matching_endpoint_node_keys(
                &mut keys,
                api_key,
                model_family,
                inbound_proto,
                requested_model,
                fleet_store,
            );
        }
        if keys.is_empty() {
            keys.push(CompactString::const_new(NO_ELIGIBLE_NODE_SENTINEL));
        }
        return keys;
    }

    let Some(vm_ids) = api_key.constrained_vm_pins() else {
        return Vec::new();
    };
    let mut keys: Vec<NodeKey> = vm_ids
        .into_iter()
        .filter_map(|vm| {
            if vm.contains(':') {
                if let Some(ep_id) = vm.strip_prefix("api_endpoint:") {
                    if let Some(ep) = fleet_store.get_api_endpoint(ep_id) {
                        if !api_endpoint_matches_request(
                            &ep,
                            model_family,
                            inbound_proto,
                            requested_model,
                        ) {
                            return None;
                        }
                    }
                }
                return Some(vm);
            }
            if let Some(rec) = fleet_store.get_vm(vm.as_str()) {
                if !rec.node_key.is_empty() {
                    return Some(rec.node_key.clone());
                }
            }
            if let Some(ep) = fleet_store.get_api_endpoint(vm.as_str()) {
                if !api_endpoint_matches_request(&ep, model_family, inbound_proto, requested_model)
                {
                    return None;
                }
                return Some(if !ep.node_key.is_empty() {
                    ep.node_key.clone()
                } else {
                    CompactString::from(format!("api_endpoint:{}", ep.id))
                });
            }
            let prefix = match model_family {
                ModelFamily::Openai => "codex_vm",
                ModelFamily::Gemini => "gemini_env",
                ModelFamily::Claude | ModelFamily::Other => "claude_vm",
            };
            Some(CompactString::from(format!("{prefix}:{vm}")))
        })
        .collect();
    if cat == "all" {
        push_matching_endpoint_node_keys(
            &mut keys,
            api_key,
            model_family,
            inbound_proto,
            requested_model,
            fleet_store,
        );
    }
    if keys.is_empty() {
        keys.push(CompactString::const_new(NO_ELIGIBLE_NODE_SENTINEL));
    }
    keys
}

#[inline]
pub(super) fn is_fable_51_model_id(s: &str) -> bool {
    s.starts_with("claude-fable-5-1") || s.starts_with("claude-fable-5.1")
}

#[inline]
pub(super) fn is_opus_55_model_id(s: &str) -> bool {
    s.starts_with("claude-opus-5-5") || s.starts_with("claude-opus-5.5")
}

/// Match `model` against a slot's `allowed_models` allowlist
/// (parity with `src/lib/pool/slot-model-gate.mjs:modelMatchesAllowlist`).
pub(crate) fn model_matches_allowlist_entry(model: &str, allowed: &[CompactString]) -> bool {
    use gateway_proto::is_claude_56_model_id;

    if allowed.is_empty() {
        return true;
    }
    let a = gateway_proto::normalize_claude_dotted_model_alias(model.trim())
        .as_ref()
        .to_ascii_lowercase();
    if a.is_empty() {
        return false;
    }
    for entry in allowed {
        let b = gateway_proto::normalize_claude_dotted_model_alias(entry.trim())
            .as_ref()
            .to_ascii_lowercase();
        if b.is_empty() {
            continue;
        }
        if a == b {
            return true;
        }
        if is_fable_51_model_id(&a) != is_fable_51_model_id(&b) {
            continue;
        }
        if is_opus_55_model_id(&a) != is_opus_55_model_id(&b) {
            continue;
        }
        if is_claude_56_model_id(&a) != is_claude_56_model_id(&b) {
            continue;
        }
        if a.strip_prefix(b.as_str())
            .is_some_and(|rest| rest.starts_with('-'))
            || b.strip_prefix(a.as_str())
                .is_some_and(|rest| rest.starts_with('-'))
        {
            return true;
        }
    }
    false
}

/// Collect `NodeKey`s currently denied/cooled for `model` on `VmRuntimeRecord`
/// (`model_denied_until`, `model_states`, `allowed_models`) so `keep_pin_on_model_gate`
/// borrows cleanly without breaking session sticky affinity.
pub(crate) fn collect_model_gated_nodes_for_request(
    fleet: &dyn FleetSnapshotStore,
    model: &str,
    explicit_pin_node_key: Option<&NodeKey>,
    model_family: ModelFamily,
    now_ms: u64,
) -> Vec<NodeKey> {
    let mut out = Vec::new();
    let normalized_model = if model_family == ModelFamily::Claude {
        gateway_proto::normalize_claude_dotted_model_alias(model)
    } else {
        std::borrow::Cow::Borrowed(model)
    };
    let effective_model = normalized_model.as_ref();
    for vm in fleet.list_vms() {
        if explicit_pin_node_key == Some(&vm.node_key) {
            continue;
        }
        let matches_family = match model_family {
            ModelFamily::Claude => {
                !vm.node_key.starts_with("codex_vm:") && !vm.node_key.starts_with("gemini_env:")
            }
            ModelFamily::Openai => vm.node_key.starts_with("codex_vm:"),
            ModelFamily::Gemini => vm.node_key.starts_with("gemini_env:"),
            ModelFamily::Other => true,
        };
        if !matches_family {
            continue;
        }
        let gated = vm.is_model_denied_or_cooling(model, now_ms)
            || (effective_model != model && vm.is_model_denied_or_cooling(effective_model, now_ms))
            || (!vm.allowed_models.is_empty()
                && !model_matches_allowlist_entry(effective_model, &vm.allowed_models));
        if gated && !out.contains(&vm.node_key) {
            out.push(vm.node_key.clone());
        }
    }
    out
}

pub(crate) fn keep_pin_on_model_gate_enabled(routing_raw: &Value) -> bool {
    routing_raw
        .get("pool")
        .and_then(|p| p.get("keep_pin_on_model_gate"))
        .and_then(Value::as_bool)
        == Some(true)
}

pub(crate) fn session_affinity_first_enabled(routing_raw: &Value) -> bool {
    routing_raw
        .get("pool")
        .and_then(|p| p.get("session_affinity_first"))
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

pub(super) fn eager_tool_streaming_enabled(routing_raw: &Value) -> bool {
    routing_raw
        .get("failover")
        .and_then(|f| f.get("eager_tool_streaming"))
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

pub(crate) fn is_upstream_model_gate_error(status: u16, reason: &str, err_text: &str) -> bool {
    let r = reason.to_ascii_lowercase();
    if matches!(
        r.as_str(),
        "model_not_found"
            | "model_not_allowed"
            | "model_cooldown"
            | "model_denied"
            | "fable_requires_max"
            | "unsupported_model"
    ) {
        return true;
    }
    if matches!(status, 400 | 403 | 404) {
        let lower = err_text.to_ascii_lowercase();
        return lower.contains("model")
            && (lower.contains("not_found")
                || lower.contains("not found")
                || lower.contains("unsupported")
                || lower.contains("not allowed")
                || lower.contains("does not exist")
                || lower.contains("denied"));
    }
    false
}

#[inline]
pub(super) fn strip_gemini_or_anti_prefix(s: &str) -> &str {
    if let Some(rest) = s
        .get(..5)
        .filter(|p| p.eq_ignore_ascii_case("anti-"))
        .and_then(|_| s.get(5..))
    {
        if rest
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("claude-"))
        {
            return rest;
        }
    } else if let Some(rest) = s
        .get(..3)
        .filter(|p| p.eq_ignore_ascii_case("ag-"))
        .and_then(|_| s.get(3..))
    {
        if !rest
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("claude-"))
        {
            return rest;
        }
    }
    s
}

/// Resolve Gemini quota bucket (`"3p"`, `"gemini-argon-wtu"`, or `"gemini"`)
/// matching `src/lib/gemini/model-catalog.mjs:quotaGroupForModel`.
pub(crate) fn quota_group_for_model(model: &str) -> Option<CompactString> {
    let mut s = model.trim();
    if s.is_empty() {
        return None;
    }
    if s.len() >= 7 && s.as_bytes()[..7].eq_ignore_ascii_case(b"models/") {
        s = &s[7..];
    }
    s = strip_gemini_or_anti_prefix(s);
    let lower = s.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    if lower.starts_with("claude-")
        || lower.starts_with("gpt-")
        || lower.starts_with("chatgpt-")
        || lower.starts_with("codex")
        || matches!(lower.as_str(), "o1" | "o3" | "o4")
        || lower.starts_with("o1-")
        || lower.starts_with("o3-")
        || lower.starts_with("o4-")
    {
        Some(CompactString::const_new("3p"))
    } else if lower.contains("argon") {
        Some(CompactString::const_new("gemini-argon-wtu"))
    } else {
        Some(CompactString::const_new("gemini"))
    }
}

/// Resolve Gemini per-model / effort `model_group` key with `quotaGroupForModel` fallback.
pub(crate) fn resolve_gemini_model_group(
    fleet: &dyn FleetSnapshotStore,
    model: &str,
    requested_effort: Option<&str>,
) -> Option<CompactString> {
    let mut s = model.trim();
    if s.len() >= 7 && s.as_bytes()[..7].eq_ignore_ascii_case(b"models/") {
        s = &s[7..];
    }
    s = strip_gemini_or_anti_prefix(s);
    let cleaned = s.trim().to_ascii_lowercase();
    let cleaned = cleaned
        .strip_prefix("gemini-4-helium")
        .filter(|rest| rest.is_empty() || rest.starts_with('-'))
        .map(|rest| format!("gemini-helium{rest}"))
        .unwrap_or(cleaned);
    if cleaned.is_empty() {
        return None;
    }
    let effort_key = requested_effort
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .map(|e| {
            let e_lower = e.to_ascii_lowercase();
            if cleaned.ends_with(&format!("-{e_lower}")) {
                cleaned.clone()
            } else {
                format!("{cleaned}-{e_lower}")
            }
        });

    for env in fleet.list_gemini_envs() {
        if let Some(mg) = env
            .model_group
            .as_deref()
            .map(str::trim)
            .filter(|g| !g.is_empty())
        {
            let mg_lower = mg.to_ascii_lowercase();
            if mg_lower == cleaned || effort_key.as_deref() == Some(mg_lower.as_str()) {
                return Some(CompactString::from(mg_lower));
            }
        }
    }
    if let Some(ek) = effort_key {
        return Some(CompactString::from(ek));
    }
    quota_group_for_model(model)
}

pub(super) fn estimate_str_tokens_cjk_aware(s: &str) -> u64 {
    if s.is_ascii() {
        return (s.len() as u64).div_ceil(3);
    }
    let mut cjk = 0u64;
    let mut non_cjk_bytes = 0u64;
    for ch in s.chars() {
        let cp = ch as u32;
        if (0x4E00..=0x9FFF).contains(&cp)
            || (0x3400..=0x4DBF).contains(&cp)
            || (0x3040..=0x30FF).contains(&cp)
            || (0xAC00..=0xD7AF).contains(&cp)
        {
            cjk += 1;
        } else {
            non_cjk_bytes += ch.len_utf8() as u64;
        }
    }
    cjk + non_cjk_bytes.div_ceil(3)
}

#[test]
fn large_prompt_estimate_preserves_rounding_and_mixed_text() {
    for n in [0, 1, 2, 3, 399_999, 400_000, 400_001] {
        let mut text = "a".repeat(n);
        assert_eq!(estimate_str_tokens_cjk_aware(&text), (n as u64).div_ceil(3));
        text.push_str("中あ한🦀");
        assert_eq!(
            estimate_str_tokens_cjk_aware(&text),
            3 + (n as u64 + 4).div_ceil(3)
        );
    }
}

pub(super) fn estimate_value_tokens(v: &Value) -> u64 {
    match v {
        Value::String(s) => estimate_str_tokens_cjk_aware(s),
        Value::Array(arr) => arr.iter().map(estimate_value_tokens).sum(),
        Value::Object(map) => {
            if map.get("type").and_then(Value::as_str) == Some("image") {
                return 1_600;
            }
            map.values().map(estimate_value_tokens).sum()
        }
        _ => 0,
    }
}

#[derive(Clone, Copy)]
pub(super) struct AnthropicPromptRisk {
    pub(super) full: u64,
    pub(super) initial: u64,
    pub(super) threshold: u64,
}

impl AnthropicPromptRisk {
    pub(super) fn for_attempt(self, attempt_no: u32) -> (bool, Option<u64>) {
        // A switch may land on a different account. Do not carry over a cache discount.
        let tokens = if attempt_no > 1 {
            self.full
        } else {
            self.initial
        };
        (self.threshold > 0 && tokens >= self.threshold, Some(tokens))
    }
}

pub(super) fn estimate_anthropic_large_cold(
    raw_len: usize,
    body_json: Option<&Value>,
    routing_raw: &Value,
) -> AnthropicPromptRisk {
    let threshold = routing_raw
        .get("quota")
        .and_then(|q| q.get("large_cold_uncached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(100_000);
    let fallback = AnthropicPromptRisk {
        full: raw_len as u64 / 4,
        initial: raw_len as u64 / 4,
        threshold,
    };
    if raw_len < 32_000 {
        return AnthropicPromptRisk {
            threshold: 0,
            ..fallback
        };
    }
    let Some(val) = body_json else {
        return fallback;
    };
    // Only an explicit block breakpoint in the historical prefix is a hint.
    // A tool schema/property named cache_control is data, not a cache hit.
    let messages = val.get("messages").and_then(Value::as_array);
    let last_assistant = messages.and_then(|msgs| {
        msgs.iter()
            .rposition(|msg| msg.get("role").and_then(Value::as_str) == Some("assistant"))
    });
    let mut full = 0;
    let mut prefix = 0;
    let mut push_segment = |item: &Value, historical: bool| {
        full += estimate_value_tokens(item);
        if historical
            && item
                .get("cache_control")
                .and_then(|cc| cc.get("type"))
                .and_then(Value::as_str)
                == Some("ephemeral")
        {
            prefix = full;
        }
    };
    if let Some(sys) = val.get("system") {
        if let Some(arr) = sys.as_array() {
            for item in arr {
                push_segment(item, last_assistant.is_some());
            }
        } else {
            push_segment(sys, last_assistant.is_some());
        }
    }
    if let Some(tools) = val.get("tools").and_then(Value::as_array) {
        for tool in tools {
            push_segment(tool, last_assistant.is_some());
        }
    }
    if let Some(msgs) = messages {
        for (i, msg) in msgs.iter().enumerate() {
            let historical = last_assistant.is_some_and(|last| i <= last);
            if let Some(arr) = msg.get("content").and_then(Value::as_array) {
                for block in arr {
                    push_segment(block, historical);
                }
            } else {
                push_segment(msg, historical);
            }
        }
    }
    if full == 0 {
        return fallback;
    }
    AnthropicPromptRisk {
        full,
        initial: full - prefix,
        threshold,
    }
}

/// Request-scoped model family classifier:
/// Model names strictly govern family selection regardless of inbound wire protocol or API key
/// `group_type`. Explicit Antigravity 3P models (`anti-claude-*`, `ag-gpt-*`, `ag-*`,
/// `nano-banana-*`) already classify as `(ModelFamily::Gemini, "__virtual_gemini__")` inside
/// `classify_model_family_and_virtual_pool`, whereas bare `claude-*` and `gpt-*` / `codex*` /
/// `o1`/`o3`/`o4` MUST NEVER silently redirect into `__virtual_gemini__` on `group_type == "gemini"`
/// keys (they must keep their true family so `group_type` / pool checks reject mismatches with 403
/// and `strict_pool` OpenAI pools with stale `group_type == "gemini"` still match `codex_vm` nodes).
pub fn classify_model_family_for_request(
    endpoint_kind: &InboundEndpointKind,
    model: &str,
    _api_key: &ApiKeyAuthRecord,
    _explicit_pool_id: Option<&str>,
    _routing_raw: &Value,
) -> Option<(ModelFamily, &'static str)> {
    classify_model_family_and_virtual_pool(endpoint_kind, model)
}

pub fn request_vendor(
    endpoint: &InboundEndpointKind,
    model: &str,
    key: &ApiKeyAuthRecord,
    fleet: &dyn FleetSnapshotStore,
) -> &'static str {
    let bound = bound_api_family(key, fleet);
    let family = bound
        .or_else(|| classify_model_family_and_virtual_pool(endpoint, model).map(|p| p.0))
        .unwrap_or(ModelFamily::Other);
    vendor_for_family(family, endpoint.wire_protocol())
}

pub(super) fn bound_api_family(
    key: &ApiKeyAuthRecord,
    fleet: &dyn FleetSnapshotStore,
) -> Option<ModelFamily> {
    if key.effective_category() != "api" {
        return None;
    }
    let ids = key.constrained_endpoint_pins()?;
    let [id] = ids.as_slice() else { return None };
    let ep = fleet.get_api_endpoint(id.strip_prefix("api_endpoint:").unwrap_or(id))?;
    api_endpoint_protocol_family(&ep.protocol)
}

pub(super) fn vendor_for_family(family: ModelFamily, protocol: WireProtocol) -> &'static str {
    match effective_target_model_family(family, Some(protocol)) {
        Some(ModelFamily::Gemini) => "google",
        Some(ModelFamily::Openai) => "openai",
        _ => "anthropic",
    }
}

pub fn build_redactor_from_routing(routing: &Value) -> (bool, NativeRedactor) {
    let Some(red_obj) = routing.get("redaction").and_then(Value::as_object) else {
        return (false, NativeRedactor::default_configured());
    };
    let enabled = red_obj
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !enabled {
        return (false, NativeRedactor::default_configured());
    }
    // Allow explicit fail-closed negative testing via `routing.redaction.unconfigured = true`.
    if red_obj
        .get("unconfigured")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return (true, NativeRedactor::unconfigured());
    }
    match serde_json::from_value::<RedactorConfig>(Value::Object(red_obj.clone())) {
        Ok(cfg) => (true, NativeRedactor::new(cfg)),
        Err(_) => (true, NativeRedactor::unconfigured()),
    }
}

pub fn build_gemini_waf_config_from_routing(routing: &Value) -> GeminiWafConfig {
    GeminiWafConfig::from_routing_json(routing)
}

pub(super) const DEFAULT_CODEX_MODEL_MAPPING_ALIAS: &str = "codex-auto-review";

pub(super) const DEFAULT_CODEX_MODEL_MAPPING_TARGET: &str = "gpt-6-luna";

pub(super) const DEFAULT_CODEX_MODEL_MAPPING_FALLBACK: &str = "gpt-6.1-sol";

pub(super) fn is_known_gpt_catalog_model(bare_lower: &str) -> bool {
    matches!(
        bare_lower,
        "gpt-6.2-astra"
            | "gpt-6.2-sol"
            | "gpt-6.1-sol"
            | "gpt-6-astra"
            | "gpt-6-sol"
            | "gpt-6-luna"
            | "gpt-5.4"
            | "gpt-5.4-mini"
            | "gpt-5.3-codex"
            | "gpt-5.3-codex-spark"
            | "gpt-5.2"
            | "gpt-5.2-codex"
            | "gpt-5.1"
            | "gpt-5.1-codex"
            | "gpt-5.1-codex-max"
            | "gpt-5.1-codex-mini"
            | "gpt-5"
            | "gpt-5-codex"
            | "gpt-5-codex-mini"
            | "gpt-5-mini"
            | "gpt-5-nano"
    )
}

pub(super) fn is_valid_codex_mapping_target(target: &str) -> bool {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return false;
    }
    let bare = trimmed.rsplit('/').next().unwrap_or(trimmed);
    let lower = bare.to_ascii_lowercase();
    let base = lower.strip_suffix("-fast").unwrap_or(&lower);
    !base.is_empty()
        && (base.starts_with("gpt-")
            || base.starts_with("chatgpt-")
            || base.starts_with("codex")
            || base.starts_with("o1")
            || base.starts_with("o3")
            || base.starts_with("o4"))
}

pub(super) fn rewrite_model_preserving_prefix(original: &str, target: &str) -> String {
    let trimmed = original.trim();
    let mut parts: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() <= 1 || target.contains('/') {
        return target.to_owned();
    }
    if let Some(last) = parts.last_mut() {
        *last = target;
    }
    parts.join("/")
}

/// Resolves inbound `routing.codex.model_mappings` (aligned with `codex-model-mapping.mjs:13-175`).
///
/// Returns:
/// - `Ok(Some(upstream_model))` when `requested_model` matches a configured/default alias
///   (preserving any leading provider prefix while keeping `facts.requested_model` untouched for
///   client echo semantics).
/// - `Ok(None)` when no alias applies (or when the bare id is an actual GPT catalog model).
/// - `Err(CanonicalStreamError)` with HTTP 400 `codex_model_mapping_invalid` when a matched
///   override points to a non-GPT target.
pub(crate) fn resolve_codex_inbound_model_mapping(
    requested_model: &str,
    routing_raw: &Value,
) -> Result<Option<String>, CanonicalStreamError> {
    let trimmed = requested_model.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let bare = trimmed
        .split('/')
        .rfind(|s| !s.is_empty())
        .unwrap_or(trimmed);
    let bare_lower = bare.to_ascii_lowercase();
    if is_known_gpt_catalog_model(&bare_lower) {
        return Ok(None);
    }

    let root = routing_raw
        .get("routing")
        .filter(|v| v.is_object())
        .unwrap_or(routing_raw);
    let mut normalized: BTreeMap<String, String> = BTreeMap::new();
    normalized.insert(
        DEFAULT_CODEX_MODEL_MAPPING_ALIAS.to_owned(),
        DEFAULT_CODEX_MODEL_MAPPING_TARGET.to_owned(),
    );
    if let Some(raw_map) = root
        .get("codex")
        .and_then(|c| c.get("model_mappings"))
        .and_then(Value::as_object)
    {
        for (raw_key, raw_val) in raw_map {
            let alias = raw_key.trim();
            if alias.is_empty() {
                continue;
            }
            let alias_lower = alias.to_ascii_lowercase();
            let cleared =
                raw_val.is_null() || raw_val.as_str().is_some_and(|s| s.trim().is_empty());
            if cleared {
                if alias_lower == DEFAULT_CODEX_MODEL_MAPPING_ALIAS {
                    normalized.insert(alias_lower, DEFAULT_CODEX_MODEL_MAPPING_FALLBACK.to_owned());
                } else {
                    normalized.remove(&alias_lower);
                }
            } else if let Some(target) = raw_val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                normalized.insert(alias_lower, target.to_owned());
            }
        }
    }

    let Some(target) = normalized.get(&bare_lower) else {
        return Ok(None);
    };
    if !is_valid_codex_mapping_target(target) {
        return Err(CanonicalStreamError {
            code: CompactString::const_new("codex_model_mapping_invalid"),
            message: format!(
                "model mapping target '{target}' must be an enabled GPT chat model id"
            ),
            status: 400,
            retryable: false,
            is_context_length_exceeded: false,
        });
    }
    Ok(Some(rewrite_model_preserving_prefix(trimmed, target)))
}

/// Computes per-hop [`CodexKernelOptions`] policy fields from live `routing` config, aligned with
/// `codexKernelRequestOptions` (`codex-kernel-supervisor.mjs:339-360`, `handle-codex.mjs:1532-1536`).
pub(crate) fn codex_kernel_options_from_routing(routing_raw: &Value) -> CodexKernelOptions {
    let root = routing_raw
        .get("routing")
        .filter(|v| v.is_object())
        .unwrap_or(routing_raw);
    let codex = root.get("codex");
    let upstream_transport =
        gateway_proto::resolve_codex_upstream_transport(routing_raw).to_owned();
    let user_agent = codex
        .and_then(|c| c.get("user_agent"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("auto")
        .to_owned();
    let client_features = codex
        .and_then(|c| c.get("client_features"))
        .and_then(|f| f.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let analytics = codex
        .and_then(|c| c.get("analytics"))
        .and_then(|a| a.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    CodexKernelOptions {
        upstream_transport: Some(upstream_transport),
        user_agent: Some(user_agent),
        client_features: Some(client_features),
        analytics: Some(analytics),
        ..Default::default()
    }
}

/// Matches `countTokensEnabled(routing)` in `src/lib/protocol/user-count-tokens.mjs`.
/// Default is `true` (open) unless `routing.compatibility.count_tokens === false`.
pub fn is_count_tokens_enabled(routing_raw: &Value) -> bool {
    proto_is_count_tokens_enabled(routing_raw)
}

pub fn extract_pinned_vm_id(headers: &HeaderMap) -> Option<String> {
    ["x-kin-pin-vm", "x-kin-vm-id", "x-kin-vm", "x-vm2api-pin-vm"]
        .iter()
        .find_map(|hdr| {
            headers
                .get(*hdr)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        })
}

pub(super) fn resolve_pinned_node_key(
    headers: &HeaderMap,
    model_family: ModelFamily,
    fleet_store: &dyn gateway_store::FleetSnapshotStore,
) -> Option<NodeKey> {
    let raw = extract_pinned_vm_id(headers)?;
    if let Some(rest) = raw.strip_prefix("gemini:") {
        let trimmed = rest.trim();
        if !trimmed.is_empty() {
            return Some(CompactString::from(format!("gemini_env:{trimmed}")));
        }
    }
    if raw.contains(':') {
        return Some(CompactString::from(raw));
    }
    if let Some(rec) = fleet_store.get_vm(&raw) {
        if !rec.node_key.is_empty() {
            return Some(rec.node_key.clone());
        }
    }
    if let Some(ep) = fleet_store.get_api_endpoint(&raw) {
        if !ep.node_key.is_empty() {
            return Some(ep.node_key.clone());
        }
    }
    let prefix = match model_family {
        ModelFamily::Openai => "codex_vm",
        ModelFamily::Gemini => "gemini_env",
        ModelFamily::Claude | ModelFamily::Other => "claude_vm",
    };
    Some(CompactString::from(format!("{prefix}:{raw}")))
}

pub(super) fn resolve_risk_session_id(
    headers: &HeaderMap,
    pre_session: Option<&CompactString>,
    facts_session: Option<&str>,
) -> Option<CompactString> {
    if let Some(s) = pre_session.filter(|s| !s.trim().is_empty()) {
        return Some(s.clone());
    }
    if let Some(s) = facts_session.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(CompactString::from(s));
    }
    gateway_proto::session_identity::CALLER_SESSION_HEADER_KEYS
        .iter()
        .find_map(|hdr| {
            headers
                .get(*hdr)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(CompactString::from)
        })
}

pub fn is_panel_diagnostics_request(api_key: &ApiKeyAuthRecord, headers: &HeaderMap) -> bool {
    let is_master = api_key.role.eq_ignore_ascii_case("master") || api_key.id == "__master__";
    if !is_master {
        return false;
    }
    extract_pinned_vm_id(headers).is_some()
}

/// Only protocol-specific parent fields can affect admission. Validate each candidate
/// before applying precedence so malformed and self-referential values cannot shadow it.
pub(super) fn extract_inbound_parent_session_id(
    headers: &HeaderMap,
    body: &Value,
    protocol: WireProtocol,
    metadata_session: &str,
) -> Option<CompactString> {
    use gateway_proto::session_identity::{
        extract_direct_caller_session, sanitize_explicit_session_id, unwrap_ws_response_envelope,
    };
    let (inner, outer) = unwrap_ws_response_envelope(body);
    let own = extract_direct_caller_session(metadata_session, headers, inner, outer);
    // A Codex child thread shares its root's `session-id`, so its parent equals `own`.
    let codex_child = protocol == WireProtocol::OpenAiResponses
        && own.as_deref().is_some_and(|root| {
            gateway_proto::session_identity::resolve_codex_subthread_id(headers, inner, outer, root)
                .is_some()
        });
    let valid = |raw: &str| {
        let id = sanitize_explicit_session_id(raw)?;
        if (own.as_deref() == Some(id) && !codex_child)
            || (protocol == WireProtocol::Anthropic
                && !gateway_proto::inbound::is_non_zero_uuid(id))
        {
            return None;
        }
        Some(CompactString::from(id))
    };
    let (header_names, fields): (&[&str], &[&str]) = match protocol {
        WireProtocol::Anthropic => (
            &[
                "x-claude-code-root-session-id",
                "x-claude-code-parent-session-id",
            ],
            &["root_session_id", "parent_session_id"],
        ),
        WireProtocol::OpenAiResponses => (
            &["x-codex-parent-thread-id"],
            &["parent_thread_id", "x-codex-parent-thread-id"],
        ),
        _ => return None,
    };
    if let Some(id) = header_names
        .iter()
        .find_map(|name| headers.get(*name)?.to_str().ok().and_then(valid))
    {
        return Some(id);
    }
    for source in [Some(inner), outer].into_iter().flatten() {
        let meta = &source["metadata"];
        let uid = &meta["user_id"];
        let parsed = uid
            .as_str()
            .filter(|s| s.trim_start().starts_with('{'))
            .and_then(|s| serde_json::from_str::<Value>(s).ok());
        let sources = match protocol {
            WireProtocol::Anthropic => [parsed.as_ref().unwrap_or(uid), meta],
            _ => [source, &source["client_metadata"]],
        };
        for field in fields {
            if let Some(id) = sources
                .iter()
                .find_map(|obj| obj.get(*field)?.as_str().and_then(valid))
            {
                return Some(id);
            }
        }
    }
    None
}

pub(super) fn normalize_cc_slot_preset(raw: Option<&str>) -> Option<&'static str> {
    match raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("official") => Some("official"),
        Some("official_full" | "official_303") => Some("official_full"),
        Some("zero" | "0" | "replace" | "zero-inject" | "zero_inject") => Some("zero"),
        Some("custom") => Some("custom"),
        _ => None,
    }
}

/// Resolve whether response masking + injected-token billing deduction is enabled.
///
/// Precedence:
/// 1. Official Claude Code / passthrough exemption (`false`, preserves 1h KV cache)
/// 2. Member override (`scheduler_pool_members.prompt_mask_override`) > pool (`scheduler_pools.prompt_mask_mode`)
///    resolved onto `prompt_policy.prompt_mask_mode`
/// 3. VM slot override (`vms.prompt_mask_override`)
/// 4. Global `/system` `routing.compatibility.usage_passthrough_presets[preset]` (with `"official_303"` fallback for `"official_full"`)
pub(super) fn resolve_effective_prompt_mask_enabled(
    is_official_cc: bool,
    is_official_aux: bool,
    effective_official_passthrough: bool,
    prompt_policy: &ResolvedPromptPolicy,
    vm_rec: Option<&gateway_store::VmRuntimeRecord>,
    resolved_persona_preset: Option<&str>,
    routing_raw: &Value,
) -> bool {
    if is_official_cc || is_official_aux || effective_official_passthrough {
        return false;
    }
    if let Some(enabled) = prompt_mask_override(prompt_policy, vm_rec) {
        return enabled;
    }
    let preset_key = normalize_cc_slot_preset(resolved_persona_preset)
        .or_else(|| {
            resolved_persona_preset
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("official_full");
    let Some(presets) = routing_raw
        .get("compatibility")
        .and_then(|c| c.get("usage_passthrough_presets"))
        .and_then(Value::as_object)
    else {
        return false;
    };
    presets
        .get(preset_key)
        .and_then(Value::as_bool)
        .or_else(|| {
            (preset_key == "official_full")
                .then(|| presets.get("official_303").and_then(Value::as_bool))
                .flatten()
        })
        .unwrap_or(false)
}

fn prompt_mask_override(
    policy: &ResolvedPromptPolicy,
    vm: Option<&gateway_store::VmRuntimeRecord>,
) -> Option<bool> {
    match policy.prompt_mask_mode {
        PromptMaskMode::On => Some(true),
        PromptMaskMode::Off => Some(false),
        PromptMaskMode::Inherit => match vm?.prompt_mask_override.as_deref()?.trim() {
            value if value.eq_ignore_ascii_case("on") => Some(true),
            value if value.eq_ignore_ascii_case("off") => Some(false),
            _ => None,
        },
    }
}

pub(super) fn resolve_effective_gemini_prompt_mask_enabled(
    slot: &SlotContext,
    policy: &ResolvedPromptPolicy,
    vm: Option<&gateway_store::VmRuntimeRecord>,
    routing: &Value,
) -> bool {
    if !matches!(
        slot.channel,
        TargetChannel::GeminiCrag | TargetChannel::GoogleAiPlan
    ) {
        return false;
    }
    if let Some(enabled) = prompt_mask_override(policy, vm) {
        return enabled;
    }
    gemini_prompt_mask_for_preset(slot.persona_preset.as_deref(), routing)
}

pub fn native_interactions_mask_enabled(
    policy: &ResolvedPromptPolicy,
    vm: Option<&gateway_store::VmRuntimeRecord>,
    routing: &Value,
) -> bool {
    if let Some(enabled) = prompt_mask_override(policy, vm) {
        return enabled;
    }
    let waf = build_gemini_waf_config_from_routing(routing);
    let (preset, _, _) = resolve_slot_prompt_flags(
        TargetChannel::GoogleAiPlan,
        false,
        false,
        false,
        false,
        false,
        None,
        None,
        waf.persona_preset.as_deref(),
        policy,
    );
    gemini_prompt_mask_for_preset(preset.as_deref(), routing)
}

fn gemini_prompt_mask_for_preset(preset: Option<&str>, routing: &Value) -> bool {
    let compat = &routing["compatibility"];
    // Existing conversations may have a frozen preset; the switches themselves are live.
    let preset = normalize_frozen_gemini_preset(
        preset
            .or_else(|| compat["craggemini_persona_preset"].as_str())
            .or_else(|| compat["persona_preset"].as_str())
            .or_else(|| compat["preset"].as_str()),
    );
    compat["craggemini_usage_passthrough_presets"][preset.as_str()].as_bool() == Some(true)
}

/// Apply `PersonaHideConfig` deductions in-place on `FlatUsage` for unified logging & billing.
pub fn apply_persona_hide_to_flat_usage(usage: &mut FlatUsage, cfg: &PersonaHideConfig) -> bool {
    if !cfg.is_active() {
        return false;
    }
    let mut changed = false;
    if cfg.wipe_cache {
        for v in [
            &mut usage.cache_read_input_tokens,
            &mut usage.cache_creation_input_tokens,
            &mut usage.cache_creation_5m_tokens,
            &mut usage.cache_creation_1h_tokens,
        ]
        .into_iter()
        .flatten()
        {
            if *v > 0 {
                *v = 0;
                changed = true;
            }
        }
    }
    let mut total_input_hide = cfg.input_hide;
    if cfg.cache_hide > 0 && !cfg.wipe_cache {
        if let Some(mut rem) = cfg.cached_deduction(
            usage.cache_read_input_tokens.unwrap_or(0),
            usage.cache_creation_input_tokens.unwrap_or(0),
        ) {
            if let Some(ref mut r) = usage.cache_read_input_tokens {
                if rem > 0 && *r > 0 {
                    let take = (*r).min(rem);
                    *r -= take;
                    rem -= take;
                    changed = true;
                }
            }
            if rem > 0 {
                if let Some(ref mut c) = usage.cache_creation_input_tokens {
                    if *c > 0 {
                        let take = (*c).min(rem);
                        *c -= take;
                        let mut split_rem = take;
                        let first_1h = cfg.cache_ttl != "5m";
                        let order: [&mut Option<u64>; 2] = if first_1h {
                            [
                                &mut usage.cache_creation_1h_tokens,
                                &mut usage.cache_creation_5m_tokens,
                            ]
                        } else {
                            [
                                &mut usage.cache_creation_5m_tokens,
                                &mut usage.cache_creation_1h_tokens,
                            ]
                        };
                        for sub in order {
                            if split_rem == 0 {
                                break;
                            }
                            if let Some(s) = sub {
                                let t = (*s).min(split_rem);
                                *s -= t;
                                split_rem -= t;
                            }
                        }
                        changed = true;
                    }
                }
            }
        } else {
            total_input_hide = total_input_hide.saturating_add(cfg.cache_hide);
        }
    }
    if total_input_hide > 0 {
        if let Some(ref mut inp) = usage.input_tokens {
            let floor = if cfg.min_input_tokens > 0 {
                (*inp).min(cfg.min_input_tokens)
            } else {
                0
            };
            let take = inp.saturating_sub(floor).min(total_input_hide);
            if take > 0 {
                *inp -= take;
                changed = true;
            }
        }
    }
    changed
}

/// Resolve `(persona_preset, official_passthrough, fixed_official)` for `SlotContext`.
///
/// Strict SSOT precedence & Config 1 / Config 2 locking invariants:
/// 1. `OfficialAuxiliary` 0-tool calls are ALWAYS passthrough-exempt (`official_passthrough=true, fixed_official=false`),
///    with a valid non-`"passthrough"` `persona_preset` (`"official_full"`).
/// 2. Explicit Anthropic pool policy (`source == PromptPolicySource::Pool`, `mode != InheritGlobal`):
///    - `Passthrough` -> `(Some("official_full"), true, false)` (NEVER emits invalid `"passthrough"` mode!)
///    - `ZeroInject` / `Override` -> `(Some("zero"), false, false)`
///    - `Custom` -> `(Some("custom"), false, false)`
///    - `Official` / `Append` -> Config 1 (`"official"`) or Config 2 (`"official_full"`):
///      ALWAYS locks (`official_passthrough = false`, `fixed_official = is_cc_native`), regardless
///      of inbound client / CC version / `official_cc_passthrough`.
/// 3. Inherited / global policy:
///    Precedence: per-VM `vm_persona_preset` > `prompt_policy.preset` > `global_persona_preset` > `"official_full"`.
///    - Config 1 (`"official"`) or Config 2 (`"official_full"`): ALWAYS locks (`official_passthrough = false`,
///      `fixed_official = is_cc_native`), zero passthrough bypass for verified Official CC!
///    - `"zero"`: `(Some("zero"), false, false)`
///    - `"custom"`: `(Some("custom"), is_official_cc && official_cc_passthrough_enabled, false)`.
#[allow(clippy::too_many_arguments)]
pub(super) fn resolve_slot_prompt_flags(
    target_channel: TargetChannel,
    is_official_cc: bool,
    is_official_aux: bool,
    is_official_agy: bool,
    official_cc_passthrough_enabled: bool,
    gemini_official_passthrough_enabled: bool,
    vm_persona_preset: Option<&str>,
    global_persona_preset: Option<&str>,
    gemini_persona_preset: Option<&str>,
    prompt_policy: &ResolvedPromptPolicy,
) -> (Option<CompactString>, bool, bool) {
    let pool_mode = prompt_policy.mode;

    if matches!(
        target_channel,
        TargetChannel::GeminiCrag | TargetChannel::GoogleAiPlan
    ) {
        let preset = match pool_mode {
            SystemPromptMode::ZeroInject | SystemPromptMode::Override => {
                Some(CompactString::const_new("zero"))
            }
            _ if prompt_policy.source != PromptPolicySource::ProviderExempt => {
                prompt_policy.preset.clone().or_else(|| {
                    gemini_persona_preset
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(CompactString::from)
                })
            }
            _ => gemini_persona_preset
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(CompactString::from)
                .or_else(|| prompt_policy.preset.clone()),
        };
        // ProviderExempt's passthrough refers to pool template selection only.
        let gemini_passthrough = is_official_agy
            && gemini_official_passthrough_enabled
            && !matches!(
                pool_mode,
                SystemPromptMode::ZeroInject | SystemPromptMode::Override
            );
        return (preset, gemini_passthrough, false);
    }

    let is_cc_native = matches!(
        target_channel,
        TargetChannel::CcNativeCrag | TargetChannel::CcNativeShm
    );

    if is_official_aux {
        return (
            Some(CompactString::const_new("official_full")),
            !is_cc_native,
            is_cc_native,
        );
    }

    if prompt_policy.source == PromptPolicySource::Pool
        && pool_mode != SystemPromptMode::InheritGlobal
    {
        return match pool_mode {
            SystemPromptMode::Passthrough => (
                Some(CompactString::const_new("official_full")),
                !is_cc_native,
                is_cc_native,
            ),
            SystemPromptMode::ZeroInject | SystemPromptMode::Override => {
                (Some(CompactString::const_new("zero")), false, false)
            }
            SystemPromptMode::Custom => {
                let p =
                    normalize_cc_slot_preset(prompt_policy.preset.as_deref()).unwrap_or("custom");
                (Some(CompactString::const_new(p)), false, false)
            }
            SystemPromptMode::Official | SystemPromptMode::Append => {
                let p = normalize_cc_slot_preset(prompt_policy.preset.as_deref())
                    .or_else(|| normalize_cc_slot_preset(vm_persona_preset))
                    .or_else(|| normalize_cc_slot_preset(global_persona_preset))
                    .unwrap_or("official_full");
                let fixed = is_cc_native && matches!(p, "official" | "official_full");
                (Some(CompactString::const_new(p)), false, fixed)
            }
            SystemPromptMode::InheritGlobal => unreachable!(),
        };
    }

    // Per-VM override takes precedence over global policy (`pool > per-VM > global`).
    let vm_override = normalize_cc_slot_preset(vm_persona_preset);
    if vm_override.is_none() && prompt_policy.source == PromptPolicySource::Global {
        match pool_mode {
            SystemPromptMode::Passthrough => {
                return (
                    Some(CompactString::const_new("official_full")),
                    !is_cc_native,
                    is_cc_native,
                );
            }
            SystemPromptMode::ZeroInject | SystemPromptMode::Override => {
                return (Some(CompactString::const_new("zero")), false, false);
            }
            SystemPromptMode::Custom => {
                let p =
                    normalize_cc_slot_preset(prompt_policy.preset.as_deref()).unwrap_or("custom");
                let fixed = is_cc_native && matches!(p, "official" | "official_full");
                let passthrough = !is_cc_native
                    && p == "custom"
                    && is_official_cc
                    && official_cc_passthrough_enabled;
                return (Some(CompactString::const_new(p)), passthrough, fixed);
            }
            SystemPromptMode::Official
            | SystemPromptMode::Append
            | SystemPromptMode::InheritGlobal => {}
        }
    }

    // Inherit global / default: per-VM override > prompt_policy.preset > global preset > official_full.
    let effective_preset = vm_override
        .or_else(|| normalize_cc_slot_preset(prompt_policy.preset.as_deref()))
        .or_else(|| normalize_cc_slot_preset(global_persona_preset))
        .unwrap_or("official_full");

    match effective_preset {
        // Config 1 (`official`) & Config 2 (`official_full`): ALWAYS lock, ZERO passthrough bypass!
        "official" | "official_full" => (
            Some(CompactString::const_new(effective_preset)),
            false,
            is_cc_native,
        ),
        "zero" => (Some(CompactString::const_new("zero")), false, false),
        "custom" => (
            Some(CompactString::const_new("custom")),
            !is_cc_native && is_official_cc && official_cc_passthrough_enabled,
            false,
        ),
        _ => (
            Some(CompactString::const_new("official_full")),
            false,
            is_cc_native,
        ),
    }
}

pub(super) fn pool_prompt_mode_str(mode: SystemPromptMode) -> &'static str {
    match mode {
        SystemPromptMode::Official => "official",
        SystemPromptMode::ZeroInject => "zero_inject",
        SystemPromptMode::Override => "override",
        SystemPromptMode::Append => "append",
        SystemPromptMode::Passthrough => "passthrough",
        SystemPromptMode::InheritGlobal => "inherit_global",
        SystemPromptMode::Custom => "custom",
    }
}

pub(super) fn make_pool_custom_directive(text: &str) -> SystemDirective {
    SystemDirective {
        origin: DirectiveOrigin::CustomSystem,
        role_hint: DirectiveRole::System,
        position: DirectivePos::Leading,
        wrapper: ReminderWrapper::Plain,
        text: text.to_owned(),
        cache_control: None,
        turn_controls: None,
    }
}

/// Propagate `acp_policy` and `acp_admission_v1` / `acp_custom_agent_v1` / `native_pdf_v1` /
/// `native_pdf_runtime_ready` / `target_protocol_capabilities` into
/// `AttemptDraft.passthrough().extra_fields` for
/// `GeminiCrag` / WAF.
///
/// Precedence per flag: explicit `routing.json` value (including an explicit `false`) wins,
/// otherwise the capability auto-negotiated from the target worker (`/infer-target` or worker
/// `/internal/health`) applies, otherwise nothing is inserted (so `custom_agent_profile` is
/// never emitted for workers that did not declare `acp_custom_agent_v1`).
pub(super) fn populate_acp_extra_fields(
    routing_raw: &Value,
    target_channel: TargetChannel,
    worker_caps: Option<crate::craggemini_client::WorkerAcpCapabilities>,
    extra: &mut BTreeMap<String, Value>,
) {
    let gemini_obj = routing_raw.get("gemini");
    if let Some(acp_cfg) = routing_raw
        .get("acp_policy")
        .or_else(|| gemini_obj.and_then(|g| g.get("acp_policy").or_else(|| g.get("acp_spec"))))
        .filter(|v| v.is_object())
    {
        extra.insert("acp_policy".to_owned(), acp_cfg.clone());
    }

    if target_channel != TargetChannel::GeminiCrag {
        return;
    }

    let caps_obj = routing_raw
        .get("target_protocol_capabilities")
        .or_else(|| {
            gemini_obj.and_then(|g| {
                g.get("target_protocol_capabilities")
                    .or_else(|| g.get("protocol_capabilities"))
            })
        })
        .or_else(|| routing_raw.get("protocol_capabilities"))
        .and_then(Value::as_object)
        .cloned();

    let cap_list_has_acp = routing_raw
        .get("capabilities")
        .or_else(|| gemini_obj.and_then(|g| g.get("capabilities")))
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .any(|s| s.trim() == "acp_admission_v1")
        });

    let acp_admission = caps_obj
        .as_ref()
        .and_then(|c| c.get("acp_admission_v1"))
        .and_then(Value::as_bool)
        .or_else(|| routing_raw.get("acp_admission_v1").and_then(Value::as_bool))
        .or_else(|| {
            routing_raw
                .get("acp_policy")
                .and_then(|p| p.get("acp_admission_v1"))
                .and_then(Value::as_bool)
        })
        .or_else(|| {
            gemini_obj.and_then(|g| {
                g.get("acp_admission_v1")
                    .or_else(|| g.get("acp_policy").and_then(|p| p.get("acp_admission_v1")))
                    .or_else(|| g.get("acp_spec").and_then(|p| p.get("acp_admission_v1")))
                    .or_else(|| {
                        g.get("acp_overrides")
                            .and_then(|p| p.get("acp_admission_v1"))
                    })
                    .and_then(Value::as_bool)
            })
        })
        .or_else(|| {
            routing_raw
                .get("compatibility")
                .and_then(|c| {
                    c.get("craggemini_acp_admission_v1")
                        .or_else(|| c.get("acp_admission_v1"))
                })
                .and_then(Value::as_bool)
        })
        .or_else(|| cap_list_has_acp.then_some(true))
        .or_else(|| worker_caps.and_then(|c| c.acp_admission_v1));

    let cap_list_has_custom_agent = routing_raw
        .get("capabilities")
        .or_else(|| gemini_obj.and_then(|g| g.get("capabilities")))
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .any(|s| s.trim() == "acp_custom_agent_v1")
        });

    let acp_custom_agent = caps_obj
        .as_ref()
        .and_then(|c| c.get("acp_custom_agent_v1"))
        .and_then(Value::as_bool)
        .or_else(|| {
            routing_raw
                .get("acp_custom_agent_v1")
                .and_then(Value::as_bool)
        })
        .or_else(|| {
            routing_raw
                .get("acp_policy")
                .and_then(|p| p.get("acp_custom_agent_v1"))
                .and_then(Value::as_bool)
        })
        .or_else(|| {
            gemini_obj.and_then(|g| {
                g.get("acp_custom_agent_v1")
                    .or_else(|| {
                        g.get("acp_policy")
                            .and_then(|p| p.get("acp_custom_agent_v1"))
                    })
                    .and_then(Value::as_bool)
            })
        })
        .or_else(|| {
            routing_raw
                .get("compatibility")
                .and_then(|c| {
                    c.get("craggemini_acp_custom_agent_v1")
                        .or_else(|| c.get("acp_custom_agent_v1"))
                })
                .and_then(Value::as_bool)
        })
        .or_else(|| cap_list_has_custom_agent.then_some(true))
        .or_else(|| worker_caps.and_then(|c| c.acp_custom_agent_v1));

    let cap_list_has_native_pdf = routing_raw
        .get("capabilities")
        .or_else(|| gemini_obj.and_then(|g| g.get("capabilities")))
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .any(|s| s.trim() == "native_pdf_v1")
        });
    let native_pdf = caps_obj
        .as_ref()
        .and_then(|c| c.get("native_pdf_v1"))
        .and_then(Value::as_bool)
        .or_else(|| routing_raw.get("native_pdf_v1").and_then(Value::as_bool))
        .or_else(|| cap_list_has_native_pdf.then_some(true))
        .or_else(|| worker_caps.and_then(|c| c.native_pdf_v1));

    let cap_list_has_native_pdf_runtime_ready = routing_raw
        .get("capabilities")
        .or_else(|| gemini_obj.and_then(|g| g.get("capabilities")))
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .any(|s| s.trim() == "native_pdf_runtime_ready")
        });
    let native_pdf_runtime_ready = caps_obj
        .as_ref()
        .and_then(|c| c.get("native_pdf_runtime_ready"))
        .and_then(Value::as_bool)
        .or_else(|| {
            routing_raw
                .get("native_pdf_runtime_ready")
                .and_then(Value::as_bool)
        })
        .or_else(|| cap_list_has_native_pdf_runtime_ready.then_some(true))
        .or_else(|| worker_caps.and_then(|c| c.native_pdf_runtime_ready));

    let cap_list_has_native_office_documents = routing_raw
        .get("capabilities")
        .or_else(|| gemini_obj.and_then(|g| g.get("capabilities")))
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter().filter_map(Value::as_str).any(|s| {
                matches!(
                    s.trim(),
                    "native_office_documents_v1" | "supports_office_documents"
                )
            })
        });
    let native_office_documents = caps_obj
        .as_ref()
        .and_then(|c| {
            c.get("native_office_documents_v1")
                .or_else(|| c.get("supports_office_documents"))
        })
        .and_then(Value::as_bool)
        .or_else(|| {
            routing_raw
                .get("native_office_documents_v1")
                .or_else(|| routing_raw.get("supports_office_documents"))
                .and_then(Value::as_bool)
        })
        .or_else(|| cap_list_has_native_office_documents.then_some(true))
        .or_else(|| worker_caps.and_then(|c| c.native_office_documents_v1));

    let cap_list_has_native_office_runtime_ready = routing_raw
        .get("capabilities")
        .or_else(|| gemini_obj.and_then(|g| g.get("capabilities")))
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .any(|s| s.trim() == "native_office_documents_runtime_ready")
        });
    let native_office_documents_runtime_ready = caps_obj
        .as_ref()
        .and_then(|c| c.get("native_office_documents_runtime_ready"))
        .and_then(Value::as_bool)
        .or_else(|| {
            routing_raw
                .get("native_office_documents_runtime_ready")
                .and_then(Value::as_bool)
        })
        .or_else(|| cap_list_has_native_office_runtime_ready.then_some(true))
        .or_else(|| worker_caps.and_then(|c| c.native_office_documents_runtime_ready));

    let cap_list_has_native_media_options = routing_raw
        .get("capabilities")
        .or_else(|| gemini_obj.and_then(|g| g.get("capabilities")))
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter().filter_map(Value::as_str).any(|s| {
                matches!(
                    s.trim(),
                    "native_media_options_v1" | "supports_media_options"
                )
            })
        });
    let native_media_options = caps_obj
        .as_ref()
        .and_then(|c| {
            c.get("native_media_options_v1")
                .or_else(|| c.get("supports_media_options"))
        })
        .and_then(Value::as_bool)
        .or_else(|| {
            routing_raw
                .get("native_media_options_v1")
                .or_else(|| routing_raw.get("supports_media_options"))
                .and_then(Value::as_bool)
        })
        .or_else(|| cap_list_has_native_media_options.then_some(true))
        .or_else(|| worker_caps.and_then(|c| c.native_media_options_v1));

    let cap_list_has_native_media_options_runtime_ready = routing_raw
        .get("capabilities")
        .or_else(|| gemini_obj.and_then(|g| g.get("capabilities")))
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .any(|s| s.trim() == "native_media_options_runtime_ready")
        });
    let native_media_options_runtime_ready = caps_obj
        .as_ref()
        .and_then(|c| c.get("native_media_options_runtime_ready"))
        .and_then(Value::as_bool)
        .or_else(|| {
            routing_raw
                .get("native_media_options_runtime_ready")
                .and_then(Value::as_bool)
        })
        .or_else(|| cap_list_has_native_media_options_runtime_ready.then_some(true))
        .or_else(|| worker_caps.and_then(|c| c.native_media_options_runtime_ready));

    let cap_list_has_native_heic_images = routing_raw
        .get("capabilities")
        .or_else(|| gemini_obj.and_then(|g| g.get("capabilities")))
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .any(|s| matches!(s.trim(), "native_heic_images_v1" | "supports_heic_images"))
        });
    let native_heic_images = caps_obj
        .as_ref()
        .and_then(|c| {
            c.get("native_heic_images_v1")
                .or_else(|| c.get("supports_heic_images"))
        })
        .and_then(Value::as_bool)
        .or_else(|| {
            routing_raw
                .get("native_heic_images_v1")
                .or_else(|| routing_raw.get("supports_heic_images"))
                .and_then(Value::as_bool)
        })
        .or_else(|| cap_list_has_native_heic_images.then_some(true))
        .or_else(|| worker_caps.and_then(|c| c.native_heic_images_v1));

    let cap_list_has_native_heic_runtime_ready = routing_raw
        .get("capabilities")
        .or_else(|| gemini_obj.and_then(|g| g.get("capabilities")))
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .any(|s| s.trim() == "native_heic_images_runtime_ready")
        });
    let native_heic_images_runtime_ready = caps_obj
        .as_ref()
        .and_then(|c| c.get("native_heic_images_runtime_ready"))
        .and_then(Value::as_bool)
        .or_else(|| {
            routing_raw
                .get("native_heic_images_runtime_ready")
                .and_then(Value::as_bool)
        })
        .or_else(|| cap_list_has_native_heic_runtime_ready.then_some(true))
        .or_else(|| worker_caps.and_then(|c| c.native_heic_images_runtime_ready));

    let mut merged_caps = caps_obj;
    if let Some(supported) = acp_admission {
        extra.insert("acp_admission_v1".to_owned(), Value::Bool(supported));
        let map = merged_caps.get_or_insert_with(Default::default);
        map.insert("acp_admission_v1".to_owned(), Value::Bool(supported));
    }
    if let Some(supported) = acp_custom_agent {
        extra.insert("acp_custom_agent_v1".to_owned(), Value::Bool(supported));
        let map = merged_caps.get_or_insert_with(Default::default);
        map.insert("acp_custom_agent_v1".to_owned(), Value::Bool(supported));
    }
    if let Some(supported) = native_pdf {
        extra.insert("native_pdf_v1".to_owned(), Value::Bool(supported));
        let map = merged_caps.get_or_insert_with(Default::default);
        map.insert("native_pdf_v1".to_owned(), Value::Bool(supported));
    }
    if let Some(ready) = native_pdf_runtime_ready {
        extra.insert("native_pdf_runtime_ready".to_owned(), Value::Bool(ready));
        let map = merged_caps.get_or_insert_with(Default::default);
        map.insert("native_pdf_runtime_ready".to_owned(), Value::Bool(ready));
    }
    if let Some(supported) = native_office_documents {
        extra.insert(
            "native_office_documents_v1".to_owned(),
            Value::Bool(supported),
        );
        extra.insert(
            "supports_office_documents".to_owned(),
            Value::Bool(supported),
        );
        let map = merged_caps.get_or_insert_with(Default::default);
        map.insert(
            "native_office_documents_v1".to_owned(),
            Value::Bool(supported),
        );
        map.insert(
            "supports_office_documents".to_owned(),
            Value::Bool(supported),
        );
    }
    if let Some(ready) = native_office_documents_runtime_ready {
        extra.insert(
            "native_office_documents_runtime_ready".to_owned(),
            Value::Bool(ready),
        );
        let map = merged_caps.get_or_insert_with(Default::default);
        map.insert(
            "native_office_documents_runtime_ready".to_owned(),
            Value::Bool(ready),
        );
    }
    if let Some(supported) = native_media_options {
        extra.insert("native_media_options_v1".to_owned(), Value::Bool(supported));
        extra.insert("supports_media_options".to_owned(), Value::Bool(supported));
        let map = merged_caps.get_or_insert_with(Default::default);
        map.insert("native_media_options_v1".to_owned(), Value::Bool(supported));
        map.insert("supports_media_options".to_owned(), Value::Bool(supported));
    }
    if let Some(ready) = native_media_options_runtime_ready {
        extra.insert(
            "native_media_options_runtime_ready".to_owned(),
            Value::Bool(ready),
        );
        let map = merged_caps.get_or_insert_with(Default::default);
        map.insert(
            "native_media_options_runtime_ready".to_owned(),
            Value::Bool(ready),
        );
    }
    if let Some(supported) = native_heic_images {
        extra.insert("native_heic_images_v1".to_owned(), Value::Bool(supported));
        extra.insert("supports_heic_images".to_owned(), Value::Bool(supported));
        let map = merged_caps.get_or_insert_with(Default::default);
        map.insert("native_heic_images_v1".to_owned(), Value::Bool(supported));
        map.insert("supports_heic_images".to_owned(), Value::Bool(supported));
    }
    if let Some(ready) = native_heic_images_runtime_ready {
        extra.insert(
            "native_heic_images_runtime_ready".to_owned(),
            Value::Bool(ready),
        );
        let map = merged_caps.get_or_insert_with(Default::default);
        map.insert(
            "native_heic_images_runtime_ready".to_owned(),
            Value::Bool(ready),
        );
    }
    if let Some(caps) = merged_caps {
        extra.insert(
            "target_protocol_capabilities".to_owned(),
            Value::Object(caps),
        );
    }
}

/// Whether this `GeminiCrag` attempt resolves to `system_prompt_mode=zero`, using the same
/// precedence as `GeminiNativeBuilder` / WAF (slot preset, pool override, routing preset).
pub(super) fn gemini_attempt_is_zero_mode(
    slot_ctx: &SlotContext,
    draft: &AttemptDraft,
    gemini_cfg: &GeminiWafConfig,
) -> bool {
    let is_zero = |p: &str| normalize_frozen_gemini_preset(Some(p)) == "zero";
    if let Some(preset) = slot_ctx
        .persona_preset
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return is_zero(preset);
    }
    let extra = &draft.passthrough().extra_fields;
    if let Some(pool_mode) = extra.get("pool_prompt_mode").and_then(Value::as_str) {
        let lower = pool_mode.trim().to_ascii_lowercase();
        if is_zero(&lower) {
            return true;
        }
        if matches!(lower.as_str(), "official" | "official_full") {
            return false;
        }
    }
    gemini_cfg.persona_preset.as_deref().is_some_and(is_zero)
}

pub(super) fn apply_pool_prompt_policy_to_draft(
    draft: &mut AttemptDraft,
    policy: &ResolvedPromptPolicy,
    is_official_auxiliary: bool,
    is_api_non_anthropic: bool,
) {
    if is_official_auxiliary || is_api_non_anthropic {
        return;
    }
    if policy.mode != SystemPromptMode::InheritGlobal
        && (policy.source != PromptPolicySource::ProviderExempt
            || matches!(
                policy.mode,
                SystemPromptMode::ZeroInject
                    | SystemPromptMode::Override
                    | SystemPromptMode::Append
            ))
    {
        draft.passthrough_mut().extra_fields.insert(
            "pool_prompt_mode".to_owned(),
            Value::String(pool_prompt_mode_str(policy.mode).to_owned()),
        );
    }
    let merge = match policy.mode {
        SystemPromptMode::Override => policy
            .client_system_policy
            .unwrap_or(ClientSystemPolicy::PrependPool),
        SystemPromptMode::Append => ClientSystemPolicy::AppendPool,
        _ => return,
    };
    if merge == ClientSystemPolicy::ReplaceClient {
        draft.retain_directives_mut(|d| {
            !(d.position == DirectivePos::Leading
                && matches!(d.origin, DirectiveOrigin::CustomSystem))
        });
    }
    let Some(text) = policy
        .text
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return;
    };
    let index = if merge == ClientSystemPolicy::AppendPool {
        draft
            .directives()
            .iter()
            .rposition(|d| d.position == DirectivePos::Leading)
            .map_or(0, |pos| pos + 1)
    } else {
        0
    };
    draft.passthrough_mut().extra_fields.insert(
        "pool_prompt_text".to_owned(),
        Value::String(text.to_owned()),
    );
    draft
        .directives_mut()
        .insert(index, make_pool_custom_directive(text));
    // The pool policy runs once per fresh attempt. Text alone cannot identify its origin
    // after harness stripping, or distinguish an identical caller directive on cache hits.
    draft.gateway_injected_system_indices.push(index);
}

pub(super) fn proto_to_ir_cache_ttl(ttl: ProtoCacheTtl) -> gateway_ir::CacheTtl {
    match ttl {
        ProtoCacheTtl::FiveMin => gateway_ir::CacheTtl::FiveMin,
        // `None` is never pinned/resolved as a requested TTL (`ProtoCacheTtl::parse` cannot
        // yield it); breakpoint suppression travels via `CcNativeBuildOptions::cache_breakpoints_none`.
        ProtoCacheTtl::OneHour | ProtoCacheTtl::None => gateway_ir::CacheTtl::OneHour,
    }
}

/// dofastted/vm2api#4129: true when a request carries zero prompt-cache signals and is not
/// official Claude Code traffic, i.e. a third-party Anthropic `/v1/messages` call with no
/// `x-kin-cache-ttl` header and no caller `cache_control` marker anywhere (tools, system,
/// messages, content blocks or top-level automatic caching). `compatibility.cache_ttl` is
/// TTL-only and does not count as a signal. Such requests may be sent to CRAG with
/// `cache_ttl: "none"` when the slot advertises `request_cache_ttl_none`.
pub(super) fn third_party_request_has_zero_cache_signals(
    draft: &AttemptDraft,
    headers: &HeaderMap,
    inbound_body: Option<&Value>,
) -> bool {
    let facts = draft.facts();
    if facts.inbound_proto != WireProtocol::Anthropic
        || draft.semantics().is_count_tokens
        || facts.client_origin.is_verified_official_cc()
    {
        return false;
    }
    let has_ttl_header = headers
        .get("x-kin-cache-ttl")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| !s.trim().is_empty());
    !has_ttl_header
        && !draft.semantics().has_client_cache_marks
        && !inbound_body.is_some_and(gateway_proto::body_has_cache_control)
}

pub(super) fn resolve_proto_cache_ttl(draft: &AttemptDraft, routing_raw: &Value) -> ProtoCacheTtl {
    for t in draft.tools() {
        match t.cache_ttl {
            Some(gateway_ir::CacheTtl::FiveMin) => return ProtoCacheTtl::FiveMin,
            Some(gateway_ir::CacheTtl::OneHour) => return ProtoCacheTtl::OneHour,
            Some(gateway_ir::CacheTtl::Omitted) | None => {}
        }
    }
    for d in draft.directives() {
        match d.cache_ttl() {
            Some(gateway_ir::CacheTtl::FiveMin) => return ProtoCacheTtl::FiveMin,
            Some(gateway_ir::CacheTtl::OneHour) => return ProtoCacheTtl::OneHour,
            Some(gateway_ir::CacheTtl::Omitted) | None => {}
        }
    }
    for it in draft.items() {
        match it.cache_ttl {
            Some(gateway_ir::CacheTtl::FiveMin) => return ProtoCacheTtl::FiveMin,
            Some(gateway_ir::CacheTtl::OneHour) => return ProtoCacheTtl::OneHour,
            Some(gateway_ir::CacheTtl::Omitted) | None => {}
        }
    }
    if let Some(ttl) = draft
        .passthrough()
        .extra_fields
        .get("cache_control")
        .and_then(|cc| cc.get("ttl"))
        .and_then(Value::as_str)
    {
        match ttl.trim() {
            "5m" => return ProtoCacheTtl::FiveMin,
            "1h" => return ProtoCacheTtl::OneHour,
            _ => {}
        }
    }
    match routing_raw
        .get("compatibility")
        .and_then(|c| c.get("cache_ttl"))
        .and_then(Value::as_str)
    {
        Some(raw) => ProtoCacheTtl::parse(raw, ProtoCacheTtl::OneHour),
        None => ProtoCacheTtl::OneHour,
    }
}

pub(super) fn effective_api_direct_cache_ttl(payload: &Value) -> ProtoCacheTtl {
    let mut saw_1h = false;
    let mut saw_5m = false;
    let mut inspect = |cc: Option<&Value>| {
        let Some(obj) = cc.and_then(Value::as_object) else {
            return;
        };
        match obj.get("ttl").and_then(Value::as_str).map(str::trim) {
            Some("1h") => saw_1h = true,
            _ => saw_5m = true,
        }
    };
    if let Some(tools) = payload.get("tools").and_then(Value::as_array) {
        for t in tools {
            inspect(t.get("cache_control"));
        }
    }
    if let Some(system) = payload.get("system").and_then(Value::as_array) {
        for s in system {
            inspect(s.get("cache_control"));
        }
    }
    if let Some(messages) = payload.get("messages").and_then(Value::as_array) {
        for msg in messages {
            inspect(msg.get("cache_control"));
            if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
                for b in blocks {
                    inspect(b.get("cache_control"));
                }
            }
        }
    }
    inspect(payload.get("cache_control"));
    if saw_1h && !saw_5m {
        ProtoCacheTtl::OneHour
    } else {
        // A missing or mixed TTL cannot be charged as 1h when upstream only returns
        // aggregate cache-creation tokens. Anthropic's documented default is 5m.
        ProtoCacheTtl::FiveMin
    }
}

pub(super) fn group_draft_items_by_turn(
    items: &[FlatItem],
) -> Vec<(u32, Value, Vec<Option<gateway_ir::CacheTtl>>)> {
    let mut turns: Vec<(u32, Vec<&FlatItem>)> = Vec::new();
    for item in items {
        if let Some((last_idx, bucket)) = turns.last_mut() {
            if *last_idx == item.turn_index {
                bucket.push(item);
                continue;
            }
        }
        turns.push((item.turn_index, vec![item]));
    }
    turns
        .into_iter()
        .map(|(t_idx, bucket)| {
            let ttls: Vec<Option<gateway_ir::CacheTtl>> =
                bucket.iter().map(|it| it.cache_ttl).collect();
            let stripped: Vec<FlatItem> = bucket
                .into_iter()
                .map(|it| {
                    let mut c = it.clone();
                    c.cache_ttl = None;
                    c
                })
                .collect();
            (
                t_idx,
                serde_json::to_value(&stripped).unwrap_or_else(|_| Value::Array(Vec::new())),
                ttls,
            )
        })
        .collect()
}

fn cached_segment_aligned(hit: &gateway_proto::SegmentRecord, raw_len: usize) -> bool {
    hit.sanitized
        .as_ref()
        .and_then(Value::as_array)
        .is_none_or(|items| items.len() == raw_len)
}

fn reusable_turn_count(
    channel: SanitizerChannel,
    matched: &gateway_proto::TurnPrefixMatch,
    raw: &[(u32, Value, Vec<Option<gateway_ir::CacheTtl>>)],
) -> usize {
    let count = matched.matched_turn_count.min(raw.len());
    if channel != SanitizerChannel::ManagedThirdParty {
        return count;
    }
    matched
        .matched_turns
        .iter()
        .zip(raw)
        .take(count)
        .take_while(|(hit, (_, _, ttls))| {
            cached_segment_aligned(hit, ttls.len()) || ttls.iter().all(Option::is_none)
        })
        .count()
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
pub(super) fn run_sanitizer_with_prefix_cache(
    cache_mutex: &Mutex<gateway_proto::SanitizerPrefixCache>,
    target_channel: TargetChannel,
    draft: &mut AttemptDraft,
    slot_ctx: &SlotContext,
    anthropic_cfg: &AnthropicSanitizerConfig,
    gemini_cfg: &GeminiWafConfig,
    api_key_id: &str,
    session_seed: Option<&str>,
    now_ms: u64,
) -> Result<Option<(SanitizerChannel, SanitizerPrefixCommit)>, gateway_sanitize::SanitizeError> {
    let prefix_meta: Option<(SanitizerChannel, &'static str, String, String)> = match target_channel
    {
        TargetChannel::CcNativeCrag
        | TargetChannel::CcNativeShm
        | TargetChannel::ApiDirect(WireProtocol::Anthropic) => {
            let is_direct = matches!(
                target_channel,
                TargetChannel::ApiDirect(WireProtocol::Anthropic)
            );
            let ch = SanitizerChannel::from_anthropic_ingress(
                is_direct,
                slot_ctx.is_exempt_official_cc_passthrough(),
                slot_ctx.official_passthrough && !slot_ctx.fixed_official,
                false,
            );
            // Advisor history strips (forced retry, invalid / foreign `encrypted_content`) bypass
            // the prefix cache: a cached pre-strip turn would otherwise restore the dropped blob.
            let advisor_strip = slot_ctx.needs_advisor_strip
                || gateway_sanitize::anthropic::advisor_history_needs_strip(draft, slot_ctx);
            let scoped_key = session_seed
                .filter(|s| !s.is_empty() && !slot_ctx.slot_switched && !advisor_strip)
                .map(|seed| {
                    let key_scope = if api_key_id.is_empty() {
                        "anon"
                    } else {
                        api_key_id
                    };
                    let pur_tag = if slot_ctx.session_purified { ":p" } else { "" };
                    let rg_tag = if slot_ctx.reset_generation > 0 {
                        format!(":rg{}", slot_ctx.reset_generation)
                    } else {
                        String::new()
                    };
                    let signature_tag = match anthropic_cfg.thinking_signature_policy(slot_ctx) {
                        gateway_sanitize::anthropic::ThinkingSignaturePolicy::PreserveAll => {
                            ":keep-sig"
                        }
                        gateway_sanitize::anthropic::ThinkingSignaturePolicy::PreserveTargetAccountOnly => {
                            ":own-sig"
                        }
                        gateway_sanitize::anthropic::ThinkingSignaturePolicy::StripAll => {
                            ":strip-sig"
                        }
                    };
                    let replace_tag = if anthropic_cfg.should_replace_thinking_signatures(slot_ctx)
                    {
                        ":replace-sig"
                    } else {
                        ""
                    };
                    format!(
                        "{key_scope}:{}:{}:{seed}{pur_tag}{rg_tag}{signature_tag}{replace_tag}",
                        slot_ctx.slot_id, slot_ctx.account_id
                    )
                })
                .unwrap_or_default();
            let mut pol_val = anthropic_cfg.prefix_cache_policy_value();
            if let Some(obj) = pol_val.as_object_mut() {
                let brand_scrub_eligible =
                    gateway_sanitize::anthropic::is_anthropic_managed_slot(slot_ctx)
                        && gateway_sanitize::anthropic::draft_targets_anthropic_model(draft)
                        && !slot_ctx.is_exempt_official_cc_passthrough();
                obj.insert(
                    "anthropic_brand_scrub_eligible".to_owned(),
                    Value::Bool(brand_scrub_eligible),
                );
                obj.insert(
                    "home_path_unify".to_owned(),
                    Value::Bool(slot_ctx.home_path_unify),
                );
                if slot_ctx.home_path_unify {
                    let target =
                        gateway_sanitize::home_path_unify::SlotHomeTarget::resolve(slot_ctx);
                    obj.insert(
                        "home_path_slot_target".to_owned(),
                        Value::String(target.native),
                    );
                }
            }
            let pol_digest = compute_policy_digest(&pol_val);
            Some((ch, "anthropic", scoped_key, pol_digest))
        }
        TargetChannel::GeminiCrag | TargetChannel::ApiDirect(WireProtocol::Gemini) => {
            let is_direct = matches!(
                target_channel,
                TargetChannel::ApiDirect(WireProtocol::Gemini)
            );
            let is_official_agy =
                draft.facts().client_origin.is_agy_cli() && slot_ctx.official_passthrough;
            let ch = SanitizerChannel::from_gemini_ingress(is_direct, is_official_agy);
            let signature_tag = if is_direct {
                ""
            } else if gemini_cfg.preserve_thought_signatures {
                ":keep-sig"
            } else {
                ":strip-sig"
            };
            let scoped_key = session_seed
                .filter(|s| !s.is_empty() && !slot_ctx.slot_switched)
                .map(|seed| {
                    let key_scope = if api_key_id.is_empty() {
                        "anon"
                    } else {
                        api_key_id
                    };
                    let pur_tag = if slot_ctx.session_purified { ":p" } else { "" };
                    let rg_tag = if slot_ctx.reset_generation > 0 {
                        format!(":rg{}", slot_ctx.reset_generation)
                    } else {
                        String::new()
                    };
                    format!(
                        "{key_scope}:{}:{seed}{pur_tag}{rg_tag}{signature_tag}",
                        slot_ctx.account_id
                    )
                })
                .unwrap_or_default();
            // Auto-negotiated worker capabilities live on the draft (not `gemini_cfg`) and change
            // WAF output (host-tag deconfliction / custom agent), so they must key the policy digest.
            let pol_digest = serde_json::to_value(gemini_cfg)
                .map(|mut v| {
                    if let Some(obj) = v.as_object_mut() {
                        if let Some(caps) = draft
                            .passthrough()
                            .extra_fields
                            .get("target_protocol_capabilities")
                        {
                            obj.insert("__target_protocol_capabilities".to_owned(), caps.clone());
                        }
                        obj.insert(
                            "__home_path_unify".to_owned(),
                            Value::Bool(slot_ctx.home_path_unify),
                        );
                        if slot_ctx.home_path_unify {
                            let target = gateway_sanitize::home_path_unify::SlotHomeTarget::resolve(
                                slot_ctx,
                            );
                            obj.insert(
                                "__home_path_slot_target".to_owned(),
                                Value::String(target.native),
                            );
                        }
                    }
                    compute_policy_digest(&v)
                })
                .unwrap_or_default();
            // Session hits deliberately ignore policy reloads. Scope both the session
            // (including turn one) and shared segments by the post-freeze WAF preset.
            let namespace = if gemini_attempt_is_zero_mode(slot_ctx, draft, gemini_cfg) {
                "gemini:zero"
            } else {
                "gemini:official_full"
            };
            Some((ch, namespace, scoped_key, pol_digest))
        }
        TargetChannel::CodexOAuth
        | TargetChannel::Siwc
        | TargetChannel::GoogleAiPlan
        | TargetChannel::ApiDirect(WireProtocol::OpenAiChat)
        | TargetChannel::ApiDirect(WireProtocol::OpenAiResponses) => None,
    };

    // Snapshot raw segments before sanitization when eligible for `#3106` prefix caching.
    let mut raw_snapshot: Option<(
        SanitizerChannel,
        Option<Value>,
        Option<String>,
        Option<Value>,
        Option<String>,
        Vec<(u32, Value, Vec<Option<gateway_ir::CacheTtl>>)>,
        Vec<String>,
        PreparedSanitizerPrefix,
    )> = prefix_meta.as_ref().and_then(|(ch, ns, skey, pdigest)| {
        // Snapshots carry text, not the live attempt's reverse mappings.
        if slot_ctx.redaction_enabled || ch.is_exempt() || skey.is_empty() {
            return None;
        }
        // Session hits deliberately freeze prompt/placement across reloads, unlike
        // shared hits which already check pdigest. Never freeze a privacy setting.
        // Dynamic per-attempt WAF overrides are merged inside the sanitizer.
        let privacy_digest = if target_channel == TargetChannel::GeminiCrag {
            let extra = &draft.passthrough().extra_fields;
            if extra.contains_key("gemini_inbound_policy")
                || extra.contains_key("gemini_routing_config")
            {
                return None;
            }
            let home_path_target = slot_ctx.home_path_unify.then(|| {
                gateway_sanitize::home_path_unify::SlotHomeTarget::resolve(slot_ctx).native
            });
            compute_policy_digest(&serde_json::json!([
                gemini_cfg.waf_enabled,
                gemini_cfg.prompt_normalization,
                gemini_cfg.strip_billing_headers,
                gemini_cfg.strip_sdk_intro,
                gemini_cfg.strip_ctf_policy,
                gemini_cfg.rewrite_agent_guidelines,
                gemini_cfg.rewrite_codemode,
                gemini_cfg.sanitize_tools_description,
                gemini_cfg.data_url_mode,
                gemini_cfg.min_data_url_bytes,
                gemini_cfg.waf_custom_rules,
                slot_ctx.home_path_unify,
                home_path_target,
            ]))
        } else {
            pdigest.clone()
        };
        let scoped_session = format!("{skey}:privacy:{privacy_digest}");
        let raw_sys = (!draft.directives().is_empty())
            .then(|| serde_json::to_value(draft.directives()).ok())
            .flatten();
        let raw_tools = (!draft.tools().is_empty())
            .then(|| serde_json::to_value(draft.tools()).ok())
            .flatten();
        let raw_turns = group_draft_items_by_turn(draft.items());
        let sys_digest = raw_sys.as_ref().map(|system| {
            let digest = compute_segment_digest(system);
            if target_channel == TargetChannel::GeminiCrag
                && !draft.gateway_injected_system_indices.is_empty()
            {
                compute_segment_digest(&serde_json::json!([
                    digest,
                    draft.gateway_injected_system_indices
                ]))
            } else {
                digest
            }
        });
        let tools_digest = raw_tools.as_ref().map(compute_segment_digest);
        let mut turn_digests: Vec<String> = raw_turns
            .iter()
            .map(|(_, v, _)| compute_segment_digest(v))
            .collect();
        // Gemini may attach caller directives to turn one. Its frozen prefix must
        // follow the same source boundary as the system segment.
        if target_channel == TargetChannel::GeminiCrag
            && let (Some(system), Some(first)) = (&sys_digest, turn_digests.first_mut())
        {
            *first = compute_segment_digest(&serde_json::json!([system, first]));
        }
        let mut prepared = cache_mutex.lock().unwrap().prepare_for_channel(
            *ch,
            ns,
            &scoped_session,
            PreparePrefixRequest {
                system_digest: sys_digest.as_deref(),
                tools_digest: tools_digest.as_deref(),
                turn_digests: &turn_digests,
                policy_digest: pdigest,
                initial_state: None,
                now_ms,
                limits: None,
            },
        )?;
        if *ch == SanitizerChannel::ManagedThirdParty
            && let Some(hit) = &prepared.system_hit
            && !cached_segment_aligned(hit, draft.directives().len())
        {
            prepared.system_hit = None;
        }
        Some((
            *ch,
            raw_sys,
            sys_digest,
            raw_tools,
            tools_digest,
            raw_turns,
            turn_digests,
            prepared,
        ))
    });

    // Defer ephemeral thinking-signature pool replacement until after prefix-cache staging &
    // materialization so cached assistant turns stay diff-only `Passthrough` records (never
    // storing random pool picks or blowing past the 512 KiB override cap) and replacement runs
    // once per inbound request against the live pool.
    let defer_anthropic_sig_replace = raw_snapshot.is_some()
        && matches!(
            target_channel,
            TargetChannel::CcNativeCrag
                | TargetChannel::CcNativeShm
                | TargetChannel::ApiDirect(WireProtocol::Anthropic)
        )
        && anthropic_cfg.should_replace_thinking_signatures(slot_ctx);

    let brand_reversible_active = matches!(
        target_channel,
        TargetChannel::CcNativeCrag | TargetChannel::CcNativeShm
    ) && (anthropic_cfg.enabled
        || anthropic_cfg.scrub_third_party_agent_headers)
        && anthropic_cfg.replacement_mode
            == gateway_sanitize::anthropic::BrandReplacementMode::Claude
        && !slot_ctx.is_exempt_official_cc_passthrough();
    let shareable_prefix = !slot_ctx.home_path_unify && !brand_reversible_active;

    // Fast incremental prefix-cache path for Anthropic managed slots (`O(delta)` per turn):
    // When `SanitizerPrefixCache` already holds confirmed `system` / `tools` / `0..reused` turns
    // AND the session stores (`home_path_seed` / `brand_seed`) are present to mount reverse
    // mappings into `draft.id_map`, materialize the cached prefix upfront and run the sanitizer
    // ONLY on the newly appended tail turn(s) instead of re-scanning the entire conversation.
    if let Some((
        ch,
        raw_sys,
        sys_digest,
        raw_tools,
        tools_digest,
        raw_turns,
        turn_digests,
        mut prepared,
    )) = raw_snapshot.take()
    {
        let fast_skip_eligible = matches!(
            target_channel,
            TargetChannel::CcNativeCrag | TargetChannel::CcNativeShm
        ) && slot_ctx.home_path_unify
            && draft.home_path_seed.is_some()
            && !slot_ctx.slot_switched
            && !slot_ctx.session_purified
            && !slot_ctx.slot_rewrite_required
            && slot_ctx.tool_id_seed.is_none()
            && (!brand_reversible_active || draft.brand_seed.is_some())
            && draft
                .directives()
                .iter()
                .all(|d| matches!(d.position, DirectivePos::Leading));

        let fast_skip_plan =
            if fast_skip_eligible {
                let pre_turn_match = prepared.resolve_turn_prefix(None, &turn_digests);
                let pre_reused = reusable_turn_count(ch, &pre_turn_match, &raw_turns);
                let pre_frozen_sys: Option<(Vec<SystemDirective>, Vec<usize>)> =
                    if let (Some(raw_s), Some(hit)) =
                        (raw_sys.as_ref(), prepared.system_hit.as_ref())
                    {
                        let mat = materialize_cached_segment(Some(hit), raw_s);
                        serde_json::from_value::<Vec<SystemDirective>>(mat)
                            .ok()
                            .map(|dirs| (dirs, hit.gateway_injected_system_indices.to_vec()))
                    } else {
                        None
                    };
                let pre_frozen_tools: Option<Vec<FlatToolDef>> = if let (Some(raw_t), Some(hit)) =
                    (raw_tools.as_ref(), prepared.tools_hit.as_ref())
                {
                    let mat = materialize_cached_segment(Some(hit), raw_t);
                    serde_json::from_value::<Vec<FlatToolDef>>(mat).ok()
                } else {
                    None
                };
                let mut pre_frozen_prefix_items: Vec<FlatItem> = Vec::new();
                let mut prefix_items_ok = true;
                let mut prefix_raw_item_count = 0usize;
                for (hit, raw_turn) in pre_turn_match
                    .matched_turns
                    .iter()
                    .zip(raw_turns.iter())
                    .take(pre_reused)
                {
                    let mat = materialize_cached_segment(Some(hit), &raw_turn.1);
                    match serde_json::from_value::<Vec<FlatItem>>(mat) {
                        Ok(mut frozen_turn) => {
                            for (it, ttl) in frozen_turn.iter_mut().zip(raw_turn.2.iter()) {
                                it.cache_ttl = *ttl;
                            }
                            prefix_raw_item_count += raw_turn.2.len();
                            pre_frozen_prefix_items.append(&mut frozen_turn);
                        }
                        Err(_) => {
                            prefix_items_ok = false;
                            break;
                        }
                    }
                }
                if prefix_items_ok
                    && prefix_raw_item_count <= draft.items().len()
                    && (pre_frozen_sys.is_some() || pre_frozen_tools.is_some() || pre_reused > 0)
                {
                    Some((
                        pre_turn_match,
                        pre_reused,
                        pre_frozen_sys,
                        pre_frozen_tools,
                        pre_frozen_prefix_items,
                        prefix_raw_item_count,
                    ))
                } else {
                    None
                }
            } else {
                None
            };

        if let Some((
            pre_turn_match,
            pre_reused,
            pre_frozen_sys,
            pre_frozen_tools,
            mut pre_frozen_prefix_items,
            prefix_raw_item_count,
        )) = fast_skip_plan
        {
            // Capture caller CWD and `# Memory` dir from the full draft BEFORE temporarily parking cached system/turns.
            if draft.detected_caller_cwd.is_none() {
                draft.detected_caller_cwd = gateway_ir::extract_caller_cwd_from_draft(draft);
            }
            if draft.detected_client_memory_dir.is_none() {
                draft.detected_client_memory_dir =
                    gateway_sanitize::anthropic::detect_client_memory_dir(draft);
            }
            let tool_name_pairs: Vec<(String, String)> = pre_frozen_tools
                .as_ref()
                .map(|frozen| {
                    draft
                        .tools()
                        .iter()
                        .zip(frozen.iter())
                        .filter(|(orig, cached)| orig.name != cached.name)
                        .map(|(orig, cached)| (orig.name.clone(), cached.name.clone()))
                        .collect()
                })
                .unwrap_or_default();

            if pre_frozen_sys.is_some() {
                draft.directives_mut().clear();
            }
            if pre_frozen_tools.is_some() && tool_name_pairs.is_empty() {
                draft.tools_mut().clear();
            }
            if pre_reused > 0 {
                draft.items_mut().drain(0..prefix_raw_item_count);
            }

            if defer_anthropic_sig_replace {
                gateway_sanitize::anthropic::AnthropicPreSanitizer
                    .sanitize_with_config_deferring_signature_replacement(
                        draft,
                        slot_ctx,
                        anthropic_cfg,
                    )?;
            } else {
                gateway_sanitize::anthropic::AnthropicPreSanitizer.sanitize_with_config(
                    draft,
                    slot_ctx,
                    anthropic_cfg,
                )?;
            }
            gateway_sanitize::anthropic::strip_translation_marks_outbound(draft);

            // Reattach cached prefix segments and mount tool-name reverse mappings.
            let mut cache = cache_mutex.lock().unwrap();
            if let Some((frozen_dirs, origins)) = pre_frozen_sys {
                *draft.directives_mut() = frozen_dirs;
                draft.gateway_injected_system_indices = origins;
            } else if let (Some(raw_s), Some(s_dig)) = (raw_sys.as_ref(), sys_digest.as_deref())
                && let Ok(san_sys) = serde_json::to_value(draft.directives())
            {
                let mut input = BuildSegmentRecordInput::new(s_dig, &san_sys);
                input.raw_value = Some(raw_s);
                input.max_entry_bytes = prepared.commit_builder.max_entry_bytes();
                let rec = cache.build_segment_record_with_origins(
                    input,
                    &draft.gateway_injected_system_indices,
                );
                prepared.commit_builder.set_system(rec, shareable_prefix);
            }

            if let Some(frozen_tools) = pre_frozen_tools {
                *draft.tools_mut() = frozen_tools;
                for (orig_name, cached_name) in tool_name_pairs {
                    draft.id_map.record_tool_name(orig_name, cached_name);
                }
            } else if let (Some(raw_t), Some(t_dig)) = (raw_tools.as_ref(), tools_digest.as_deref())
                && let Ok(san_tools) = serde_json::to_value(draft.tools())
            {
                let mut input = BuildSegmentRecordInput::new(t_dig, &san_tools);
                input.raw_value = Some(raw_t);
                input.max_entry_bytes = prepared.commit_builder.max_entry_bytes();
                let rec = cache.build_segment_record(input);
                prepared.commit_builder.set_tools(rec, shareable_prefix);
            }

            let san_tail_turns = group_draft_items_by_turn(draft.items());
            let expected_tail_count = raw_turns.len().saturating_sub(pre_reused);
            if san_tail_turns.len() == expected_tail_count {
                for i in 0..pre_reused {
                    prepared
                        .commit_builder
                        .add_turn(Some(Arc::clone(&pre_turn_match.matched_turns[i])));
                }
                for (offset, (_, san_val, _)) in san_tail_turns.iter().enumerate() {
                    let turn_idx = pre_reused + offset;
                    let mut input = BuildSegmentRecordInput::new(&turn_digests[turn_idx], san_val);
                    input.raw_value = Some(&raw_turns[turn_idx].1);
                    input.max_entry_bytes = prepared.commit_builder.max_entry_bytes();
                    let rec = cache.build_segment_record(input);
                    prepared.commit_builder.add_turn(rec);
                }
                prepared.commit_builder.record_turn_metrics(
                    &mut cache,
                    pre_reused,
                    expected_tail_count,
                );
            } else {
                prepared.commit_builder.stop_turns();
            }

            if pre_reused > 0 {
                let mut combined =
                    Vec::with_capacity(pre_frozen_prefix_items.len() + draft.items().len());
                combined.append(&mut pre_frozen_prefix_items);
                combined.append(draft.items_mut());
                *draft.items_mut() = combined;
            }

            let commit = prepared.commit_builder.build();
            drop(cache);
            if defer_anthropic_sig_replace {
                gateway_sanitize::anthropic::AnthropicPreSanitizer::replace_thinking_signatures_in_draft(
                    draft,
                    slot_ctx,
                    &anthropic_cfg.thinking_signature_pool,
                );
            }
            if pre_reused > 0 {
                draft.preserve_thinking_signatures = anthropic_cfg
                    .thinking_signature_policy(slot_ctx)
                    .preserves_signatures(draft, defer_anthropic_sig_replace);
            }
            return Ok(Some((ch, commit)));
        }

        // Not eligible for fast skip: restore `raw_snapshot` for the full sanitize path below.
        raw_snapshot = Some((
            ch,
            raw_sys,
            sys_digest,
            raw_tools,
            tools_digest,
            raw_turns,
            turn_digests,
            prepared,
        ));
    }

    // Run live platform pre-sanitizer (populating `draft.id_map` and sanitizing tail turns).
    match target_channel {
        TargetChannel::CcNativeCrag
        | TargetChannel::CcNativeShm
        | TargetChannel::ApiDirect(WireProtocol::Anthropic) => {
            if defer_anthropic_sig_replace {
                gateway_sanitize::anthropic::AnthropicPreSanitizer
                    .sanitize_with_config_deferring_signature_replacement(
                        draft,
                        slot_ctx,
                        anthropic_cfg,
                    )?;
            } else {
                gateway_sanitize::anthropic::AnthropicPreSanitizer.sanitize_with_config(
                    draft,
                    slot_ctx,
                    anthropic_cfg,
                )?;
            }
            // 出站兜底：剥离残留的双语转录注记段（project 剥段失败的回放形态，
            // 如 OpenAI chat 端点单字符串合并回放），置于 prefix-cache staging 之前。
            gateway_sanitize::anthropic::strip_translation_marks_outbound(draft);
        }
        TargetChannel::CodexOAuth
        | TargetChannel::Siwc
        | TargetChannel::ApiDirect(WireProtocol::OpenAiChat)
        | TargetChannel::ApiDirect(WireProtocol::OpenAiResponses) => {
            CodexPreSanitizer::default().sanitize(draft, slot_ctx)?;
        }
        TargetChannel::GeminiCrag
        | TargetChannel::GoogleAiPlan
        | TargetChannel::ApiDirect(WireProtocol::Gemini) => {
            // `GeminiCrag` runs full CRAGGemini WAF + 46B tool bridge; `GoogleAiPlan` runs
            // `GeminiWafPreSanitizer` with Interactions-safe settings (system_instruction kept
            // in-place, `thought.signature` preserved, 64B tool bridge); `ApiDirect(Gemini)`
            // stays 100% hard-exempt inside `GeminiWafPreSanitizer::sanitize`.
            GeminiWafPreSanitizer::new(gemini_cfg.clone()).sanitize(draft, slot_ctx)?;
        }
    }

    let Some((
        ch,
        raw_sys,
        sys_digest,
        raw_tools,
        tools_digest,
        raw_turns,
        turn_digests,
        mut prepared,
    )) = raw_snapshot
    else {
        return Ok(None);
    };

    let mut cache = cache_mutex.lock().unwrap();

    // 1. System segment: lock confirmed prefix (`system_hit`) or stage newly sanitized directives.
    if let (Some(raw_s), Some(s_dig)) = (raw_sys.as_ref(), sys_digest.as_deref()) {
        if let Some(ref hit) = prepared.system_hit {
            let mat = materialize_cached_segment(Some(hit), raw_s);
            if let Ok(frozen_dirs) = serde_json::from_value::<Vec<SystemDirective>>(mat) {
                *draft.directives_mut() = frozen_dirs;
                draft.gateway_injected_system_indices =
                    hit.gateway_injected_system_indices.to_vec();
            }
        } else if let Ok(san_sys) = serde_json::to_value(draft.directives()) {
            let mut input = BuildSegmentRecordInput::new(s_dig, &san_sys);
            input.raw_value = Some(raw_s);
            input.max_entry_bytes = prepared.commit_builder.max_entry_bytes();
            let rec = cache
                .build_segment_record_with_origins(input, &draft.gateway_injected_system_indices);
            prepared.commit_builder.set_system(rec, shareable_prefix);
        }
    }

    // 2. Tools segment: lock confirmed tool definitions (`tools_hit`) or stage newly sanitized tools.
    if let (Some(raw_t), Some(t_dig)) = (raw_tools.as_ref(), tools_digest.as_deref()) {
        if let Some(ref hit) = prepared.tools_hit {
            let mat = materialize_cached_segment(Some(hit), raw_t);
            if let Ok(frozen_tools) = serde_json::from_value::<Vec<FlatToolDef>>(mat) {
                *draft.tools_mut() = frozen_tools;
            }
        } else if let Ok(san_tools) = serde_json::to_value(draft.tools()) {
            let mut input = BuildSegmentRecordInput::new(t_dig, &san_tools);
            input.raw_value = Some(raw_t);
            input.max_entry_bytes = prepared.commit_builder.max_entry_bytes();
            let rec = cache.build_segment_record(input);
            prepared.commit_builder.set_tools(rec, shareable_prefix);
        }
    }

    // 3. Conversation turn segments: lock confirmed prefix `0..matched_turn_count` (preserving
    //    volatile `cache_control` movements via `reattach_cache_control`) and stage tail turns.
    let san_turns = group_draft_items_by_turn(draft.items());
    let turn_match = prepared.resolve_turn_prefix(None, &turn_digests);
    let can_lock_turns = san_turns.len() == raw_turns.len();
    let reused = if can_lock_turns {
        reusable_turn_count(ch, &turn_match, &raw_turns)
    } else {
        0
    };

    if can_lock_turns {
        let mut rebuilt_items: Vec<FlatItem> = Vec::with_capacity(draft.items().len());
        let mut rebuild_ok = reused > 0;
        for i in 0..raw_turns.len() {
            if i < reused {
                let hit = &turn_match.matched_turns[i];
                prepared.commit_builder.add_turn(Some(Arc::clone(hit)));
                if rebuild_ok {
                    let mat = materialize_cached_segment(Some(hit), &raw_turns[i].1);
                    match serde_json::from_value::<Vec<FlatItem>>(mat) {
                        Ok(mut frozen_turn) => {
                            for (it, ttl) in frozen_turn.iter_mut().zip(raw_turns[i].2.iter()) {
                                it.cache_ttl = *ttl;
                            }
                            rebuilt_items.append(&mut frozen_turn);
                        }
                        Err(_) => rebuild_ok = false,
                    }
                }
            } else {
                let san_val = &san_turns[i].1;
                let mut input = BuildSegmentRecordInput::new(&turn_digests[i], san_val);
                input.raw_value = Some(&raw_turns[i].1);
                input.max_entry_bytes = prepared.commit_builder.max_entry_bytes();
                let rec = cache.build_segment_record(input);
                prepared.commit_builder.add_turn(rec);
                if rebuild_ok {
                    match serde_json::from_value::<Vec<FlatItem>>(san_val.clone()) {
                        Ok(mut tail_turn) => {
                            for (it, ttl) in tail_turn.iter_mut().zip(san_turns[i].2.iter()) {
                                it.cache_ttl = *ttl;
                            }
                            rebuilt_items.append(&mut tail_turn);
                        }
                        Err(_) => rebuild_ok = false,
                    }
                }
            }
        }
        if rebuild_ok {
            *draft.items_mut() = rebuilt_items;
        }
        prepared.commit_builder.record_turn_metrics(
            &mut cache,
            reused,
            raw_turns.len().saturating_sub(reused),
        );
    } else {
        prepared.commit_builder.stop_turns();
    }

    let commit = prepared.commit_builder.build();
    drop(cache);
    if defer_anthropic_sig_replace {
        gateway_sanitize::anthropic::AnthropicPreSanitizer::replace_thinking_signatures_in_draft(
            draft,
            slot_ctx,
            &anthropic_cfg.thinking_signature_pool,
        );
    }

    Ok(Some((ch, commit)))
}

// ============================================================================
// `FailoverRunner::execute_unified` Implementation
// ============================================================================

pub(super) fn build_health_probe_target(
    endpoint_kind: &InboundEndpointKind,
    path: &str,
    stream: bool,
) -> Option<(HealthProbeProtocol, Option<String>, bool, bool, bool)> {
    match endpoint_kind {
        InboundEndpointKind::AnthropicMessages => Some((
            HealthProbeProtocol::AnthropicMessages,
            None,
            stream,
            false,
            false,
        )),
        InboundEndpointKind::OpenAiChatCompletions => {
            let is_legacy_completions = path == "/v1/completions" || path == "/completions";
            Some((
                if is_legacy_completions {
                    HealthProbeProtocol::OpenAiCompletions
                } else {
                    HealthProbeProtocol::OpenAiChat
                },
                None,
                stream,
                false,
                false,
            ))
        }
        InboundEndpointKind::OpenAiResponsesHttp => Some((
            HealthProbeProtocol::OpenAiResponses,
            None,
            stream,
            false,
            false,
        )),
        InboundEndpointKind::OpenAiResponsesWs => Some((
            HealthProbeProtocol::OpenAiResponses,
            None,
            true,
            false,
            true,
        )),
        InboundEndpointKind::Gemini { path_and_query } => {
            let (gem_parser, alt_sse, is_count_tokens) = parse_gemini_endpoint_path(path_and_query);
            (!is_count_tokens).then_some((
                HealthProbeProtocol::GoogleGemini,
                gem_parser.default_model,
                gem_parser.default_stream || stream,
                alt_sse,
                false,
            ))
        }
        InboundEndpointKind::AnthropicCountTokens
        | InboundEndpointKind::OpenAiResponsesCompact
        | InboundEndpointKind::OpenAiResponsesInputTokens => None,
    }
}

/// Rolling-compat `body.crag_*` capabilities for a Claude slot: the record's own capability
/// lists plus the scheduler's live `runtime_capabilities` (kernel `/health` cache and installed
/// CRAG manifest pushed by control-plane telemetry). Unknown stays fail-safe (no `crag_*`).
pub(crate) fn vm_crag_body_caps(
    engine: &SchedulerEngine,
    vm: &gateway_store::VmRuntimeRecord,
) -> gateway_store::CragBodyCaps {
    if !vm.dataplane.eq_ignore_ascii_case("crag") {
        return gateway_store::CragBodyCaps::default();
    }
    let snap = engine.config_snapshot();
    match snap.get_node_rt(vm.node_key.as_str()) {
        Some(rt) => vm.crag_body_caps_with_runtime(&rt.inner.lock().runtime_capabilities),
        None => vm.crag_body_caps(),
    }
}

/// True when this slot is a CRAG kernel advertising `caller_cwd` or
/// `caller_cwd_env_passthrough_v1` in record or live scheduler runtime capabilities.
pub(crate) fn vm_accepts_caller_cwd(
    engine: &SchedulerEngine,
    vm: &gateway_store::VmRuntimeRecord,
) -> bool {
    if !vm.dataplane.eq_ignore_ascii_case("crag") {
        return false;
    }
    let snap = engine.config_snapshot();
    match snap.get_node_rt(vm.node_key.as_str()) {
        Some(rt) => vm.accepts_caller_cwd_with_runtime(&rt.inner.lock().runtime_capabilities),
        None => vm.accepts_caller_cwd(),
    }
}

/// Gate `cache_ttl: "none"` on the running worker, falling back to the record before telemetry.
pub(crate) fn vm_supports_request_cache_ttl_none(
    engine: &SchedulerEngine,
    vm: &gateway_store::VmRuntimeRecord,
) -> bool {
    if !vm.dataplane.eq_ignore_ascii_case("crag") {
        return false;
    }
    let snap = engine.config_snapshot();
    match snap.get_node_rt(vm.node_key.as_str()) {
        Some(rt) => {
            vm.supports_request_cache_ttl_none_with_runtime(&rt.inner.lock().runtime_capabilities)
        }
        None => vm.supports_request_cache_ttl_none_with_runtime(&BTreeMap::new()),
    }
}

/// True when this slot is a CRAG kernel advertising `crag_count_tokens_prompt_spec_v1` in
/// record or live scheduler runtime capabilities (safe to omit hardcoded `system` on
/// `/internal/v1/messages/count_tokens` and delegate system assembly to CRAG).
pub(crate) fn vm_supports_count_tokens_prompt_spec(
    engine: &SchedulerEngine,
    vm: &gateway_store::VmRuntimeRecord,
) -> bool {
    if !vm.dataplane.eq_ignore_ascii_case("crag") {
        return false;
    }
    let snap = engine.config_snapshot();
    match snap.get_node_rt(vm.node_key.as_str()) {
        Some(rt) => {
            vm.supports_count_tokens_prompt_spec_with_runtime(&rt.inner.lock().runtime_capabilities)
        }
        None => vm.supports_count_tokens_prompt_spec(),
    }
}

/// Skip legacy memory aliases only when the running worker supports caller CWD alignment.
pub(crate) fn vm_supports_caller_cwd_memory_align(
    engine: &SchedulerEngine,
    vm: &gateway_store::VmRuntimeRecord,
) -> bool {
    if !vm.dataplane.eq_ignore_ascii_case("crag") {
        return false;
    }
    let snap = engine.config_snapshot();
    match snap.get_node_rt(vm.node_key.as_str()) {
        Some(rt) => {
            vm.supports_caller_cwd_memory_align_with_runtime(&rt.inner.lock().runtime_capabilities)
        }
        None => vm.supports_caller_cwd_memory_align_with_runtime(&BTreeMap::new()),
    }
}

/// vm2api#4806: only the running worker's own fresh health answer counts (no topology input).
pub(crate) fn vm_supports_caller_paths_verbatim(
    engine: &SchedulerEngine,
    vm: &gateway_store::VmRuntimeRecord,
) -> bool {
    let snap = engine.config_snapshot();
    snap.get_node_rt(vm.node_key.as_str()).is_some_and(|rt| {
        rt.inner
            .lock()
            .fresh_worker_capabilities(scheduler_core::now_ms())
            .is_some_and(|live| vm.supports_caller_paths_verbatim_with_runtime(live))
    })
}

pub(super) fn resolve_target_channel(
    node_type: NodeType,
    inbound_proto: WireProtocol,
    vm: Option<&gateway_store::VmRuntimeRecord>,
    ep: Option<&ApiEndpointRecord>,
    requires_ordinary_codex: bool,
) -> TargetChannel {
    match node_type {
        NodeType::ClaudeVm => {
            if vm.is_some_and(|v| v.dataplane.eq_ignore_ascii_case("shm")) {
                TargetChannel::CcNativeShm
            } else {
                TargetChannel::CcNativeCrag
            }
        }
        NodeType::CodexVm => {
            if vm.is_some_and(|v| {
                v.siwc_present
                    && v.siwc_enabled
                    && v.siwc_global_enabled.unwrap_or(true)
                    && v.siwc_available.unwrap_or(true)
                    && !(requires_ordinary_codex && v.codex_credential_present)
            }) {
                TargetChannel::Siwc
            } else {
                TargetChannel::CodexOAuth
            }
        }
        NodeType::GeminiEnv => TargetChannel::GeminiCrag,
        NodeType::ApiEndpoint => {
            let p = ep
                .map(|e| e.protocol.to_ascii_lowercase())
                .unwrap_or_default();
            if p.contains("gemini") || p.contains("google") {
                TargetChannel::ApiDirect(WireProtocol::Gemini)
            } else if p.contains("responses") {
                TargetChannel::ApiDirect(WireProtocol::OpenAiResponses)
            } else if p.contains("openai") || p.contains("chat") {
                if inbound_proto == WireProtocol::OpenAiResponses && p == "openai_auto" {
                    TargetChannel::ApiDirect(WireProtocol::OpenAiResponses)
                } else {
                    TargetChannel::ApiDirect(WireProtocol::OpenAiChat)
                }
            } else {
                TargetChannel::ApiDirect(WireProtocol::Anthropic)
            }
        }
    }
}

#[cfg(test)]
mod siwc_target_channel_tests {
    use super::*;

    #[test]
    fn explicitly_enabled_siwc_vm_uses_the_siwc_channel() {
        let vm = gateway_store::VmRuntimeRecord {
            siwc_present: true,
            siwc_enabled: true,
            ..Default::default()
        };
        assert_eq!(
            resolve_target_channel(
                NodeType::CodexVm,
                WireProtocol::OpenAiResponses,
                Some(&vm),
                None,
                false,
            ),
            TargetChannel::Siwc
        );
    }

    #[test]
    fn ordinary_codex_vm_keeps_the_codex_channel() {
        assert_eq!(
            resolve_target_channel(
                NodeType::CodexVm,
                WireProtocol::OpenAiResponses,
                Some(&Default::default()),
                None,
                false,
            ),
            TargetChannel::CodexOAuth
        );
    }

    #[test]
    fn global_siwc_switch_off_keeps_a_siwc_metadata_slot_on_codex_oauth() {
        let vm = gateway_store::VmRuntimeRecord {
            siwc_present: true,
            siwc_enabled: true,
            siwc_global_enabled: Some(false),
            ..Default::default()
        };
        assert_eq!(
            resolve_target_channel(
                NodeType::CodexVm,
                WireProtocol::OpenAiResponses,
                Some(&vm),
                None,
                false,
            ),
            TargetChannel::CodexOAuth
        );
    }

    #[test]
    fn revoked_siwc_keeps_an_enabled_dual_slot_on_codex_oauth() {
        let vm = gateway_store::VmRuntimeRecord {
            siwc_present: true,
            siwc_enabled: true,
            siwc_available: Some(false),
            codex_credential_present: true,
            ..Default::default()
        };
        assert_eq!(
            resolve_target_channel(
                NodeType::CodexVm,
                WireProtocol::OpenAiResponses,
                Some(&vm),
                None,
                false,
            ),
            TargetChannel::CodexOAuth
        );
    }

    #[test]
    fn unsupported_request_uses_the_ordinary_credential_on_a_dual_slot() {
        let vm = gateway_store::VmRuntimeRecord {
            siwc_present: true,
            siwc_enabled: true,
            codex_credential_present: true,
            ..Default::default()
        };
        assert_eq!(
            resolve_target_channel(
                NodeType::CodexVm,
                WireProtocol::OpenAiResponses,
                Some(&vm),
                None,
                true,
            ),
            TargetChannel::CodexOAuth
        );
    }
}

pub(super) fn resolve_gemini_target_channel_plan(
    env_id: &str,
    requested_model: &str,
    override_mode: Option<GeminiTransportOverride>,
    gap_client: Option<&crate::google_ai_plan::GoogleAiPlanClient>,
    gap_config: &GoogleAiPlanConfig,
) -> (TargetChannel, bool) {
    match override_mode {
        Some(GeminiTransportOverride::GoogleAiPlanOnly) => {
            return (TargetChannel::GoogleAiPlan, false);
        }
        Some(GeminiTransportOverride::CragGeminiOnly) => {
            return (TargetChannel::GeminiCrag, false);
        }
        None => {}
    }

    let Some(client) = gap_client else {
        return (TargetChannel::GeminiCrag, false);
    };
    let store = client.store();
    if store.is_standalone_env(env_id) {
        return (TargetChannel::GoogleAiPlan, false);
    }

    let model_supported = is_google_ai_plan_model(requested_model);
    let cred_ready = store.is_account_ready(env_id);
    match store.get_transport_mode(env_id) {
        GoogleAiPlanTransportMode::CragGemini => (TargetChannel::GeminiCrag, false),
        GoogleAiPlanTransportMode::GoogleAiPlan => (TargetChannel::GoogleAiPlan, false),
        GoogleAiPlanTransportMode::AutoFallback => {
            if model_supported && cred_ready {
                (TargetChannel::GoogleAiPlan, true)
            } else {
                (TargetChannel::GeminiCrag, false)
            }
        }
        GoogleAiPlanTransportMode::Inherit => {
            if !gap_config.enabled {
                return (TargetChannel::GeminiCrag, false);
            }
            match gap_config.default_transport {
                GoogleAiPlanDefaultTransport::CragGemini => (TargetChannel::GeminiCrag, false),
                GoogleAiPlanDefaultTransport::GoogleAiPlan => {
                    if model_supported && cred_ready {
                        (TargetChannel::GoogleAiPlan, false)
                    } else {
                        (TargetChannel::GeminiCrag, false)
                    }
                }
                GoogleAiPlanDefaultTransport::AutoFallback => {
                    if model_supported && cred_ready {
                        (TargetChannel::GoogleAiPlan, true)
                    } else {
                        (TargetChannel::GeminiCrag, false)
                    }
                }
            }
        }
    }
}

pub(super) fn resolve_continuing_node_keys_for_family(
    engine: &SchedulerEngine,
    has_stable_scheduler_session: bool,
    req: &scheduler_proto::AcquireRequest,
) -> Vec<NodeKey> {
    let model_family = req.model_family;
    let session_id = req.session_id.as_str();
    if !has_stable_scheduler_session
        || session_id.is_empty()
        || !matches!(
            model_family,
            ModelFamily::Claude | ModelFamily::Gemini | ModelFamily::Openai
        )
    {
        return Vec::new();
    }
    let platform = match model_family {
        ModelFamily::Claude => Some("anthropic"),
        ModelFamily::Gemini => Some("gemini"),
        ModelFamily::Openai => Some("openai"),
        _ => None,
    };
    // Same key the scheduler uses, so a child thread finds its root's daily entry, or its
    // own entry when it was counted alone.
    let lookup = |sid: &str| engine.continuing_node_keys_for_session(sid, platform);
    if model_family == ModelFamily::Openai {
        lookup(
            &scheduler_core::daily_gate::DailySessionLedger::request_session_key(
                NodeType::CodexVm,
                req,
                |k| !lookup(k).is_empty(),
            ),
        )
    } else {
        lookup(session_id)
    }
}

#[cfg(test)]
mod effective_api_direct_cache_ttl_tests {
    use super::{ProtoCacheTtl, Value, effective_api_direct_cache_ttl};

    fn payload(cache_control: Value) -> Value {
        serde_json::json!({
            "model": "claude-sonnet-4-5",
            "messages": [{"role": "user", "content": "hello"}],
            "max_tokens": 128,
            "stream": false,
            "cache_control": cache_control,
        })
    }

    #[test]
    fn final_payload_ttl_overrides_routing_fallback_and_missing_ttl_uses_five_minutes() {
        assert_eq!(
            effective_api_direct_cache_ttl(&payload(serde_json::json!({"type": "ephemeral"}))),
            ProtoCacheTtl::FiveMin,
            "an outbound breakpoint without ttl uses Anthropic's 5-minute default"
        );
        assert_eq!(
            effective_api_direct_cache_ttl(&payload(
                serde_json::json!({"type": "ephemeral", "ttl": "1h"})
            )),
            ProtoCacheTtl::OneHour,
        );
        assert_eq!(
            effective_api_direct_cache_ttl(&payload(
                serde_json::json!({"type": "ephemeral", "ttl": "5m"})
            )),
            ProtoCacheTtl::FiveMin,
        );
    }

    #[test]
    fn mixed_outbound_breakpoint_ttls_use_the_conservative_five_minute_bucket() {
        let payload = serde_json::json!({
            "model": "claude-sonnet-4-5",
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "five", "cache_control": {"type": "ephemeral", "ttl": "5m"}},
                {"type": "text", "text": "one", "cache_control": {"type": "ephemeral", "ttl": "1h"}}
            ]}],
            "max_tokens": 128,
            "stream": false,
        });

        assert_eq!(
            effective_api_direct_cache_ttl(&payload),
            ProtoCacheTtl::FiveMin,
            "aggregate-only upstream usage cannot attribute mixed TTLs, so it must not overcharge"
        );
    }
}
