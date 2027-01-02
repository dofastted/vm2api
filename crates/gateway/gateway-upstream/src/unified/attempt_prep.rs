//! Per-attempt draft preparation, pool prompt policy, Gemini continuation/ACP preset resolution,
//! prefix-cached platform pre-sanitizer, fail-closed redactor, and Anthropic cache-TTL pinning.
//!
//! Extracted verbatim from `execute_unified_inner` Step 3 / Step 3b. Does not own or release
//! scheduler leases; aborts return `(reason, CanonicalStreamError)` so the caller retains exact
//! lease release and Drop scope semantics.

use super::{
    AcquireRequest, AnthropicSanitizerConfig, ApiEndpointRecord, ApiKeyScope, Arc, AttemptDraft,
    CanonicalStreamError, ClientOrigin, CompactString, DraftToolHistoryValidation, FailoverRunner,
    GatewayError, GeminiLineageInflightGuard, GeminiSessionAcp, GeminiToolContinuationEntry,
    GeminiTransportOverride, GeminiWafConfig, GoogleAiPlanConfig, GoogleAiPlanTransportMode,
    HeaderMap, InboundEndpointKind, Instant, ModelFamily, NativeRedactor, NodeKey, NodeType,
    NormalizedFlatRequest, OfficialCcOriginTier, ParsedInbound, PlatformPreSanitizer,
    PoolBindingMode, PoolId, ProtoCacheTtl, RemoteImageMaterializeOptions, ResolvedPromptPolicy,
    SanitizerChannel, SanitizerPrefixCommit, SlotContext, TargetChannel, UnifiedRequestContext,
    Value, VmRuntimeRecord, WireError, WireProtocol, apply_pool_prompt_policy_to_draft,
    build_unified_outbound_epoch, collect_model_gated_nodes_for_request,
    continuation_binding_matches_inbound, derive_scoped_gemini_conversation_id_with_reset,
    dispatch::siwc_request_requires_ordinary_codex, gemini_attempt_is_zero_mode,
    has_compact_header, is_codex_compaction_request, is_compact_flat_request,
    is_google_ai_plan_model, isolate_trailing_branch_tool_call_ids, lookup_session_last_message_id,
    materialize_remote_image_sources, populate_acp_extra_fields, quota_reads,
    request_prep::AnthropicPromptRisk, resolve_continuing_node_keys_for_family,
    resolve_gemini_target_channel_plan, resolve_legacy_allowed_node_keys_for_request,
    resolve_slot_prompt_flags, resolve_stable_outbound_epoch_generation,
    restore_gemini_idless_continuation_call_ids, run_sanitizer_with_prefix_cache,
    trim_compact_flat_draft, validate_gemini_tool_history_strictly_paired,
};
use ring::hmac;
use scheduler_core::engine::CodexTurn;

pub(super) fn is_model_only_from_overlay(
    snap: &scheduler_core::snapshot::IndexedSnapshot,
    node_key: &str,
    requested_model: &str,
    gap_canonical_model: Option<&str>,
) -> bool {
    snap.is_model_only_from_overlay(node_key, requested_model)
        || gap_canonical_model.is_some_and(|canon| snap.is_model_only_from_overlay(node_key, canon))
}

pub(super) fn gemini_model_supports_native_pdf(model: &str) -> bool {
    let bare = model
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or(model.trim())
        .to_ascii_lowercase();
    bare.starts_with("gemini-") && !bare.contains("image") && !bare.contains("nano-banana")
}

pub(super) fn gemini_model_supports_native_office_documents(model: &str) -> bool {
    gemini_model_supports_native_pdf(model)
}

// Only inline text history can move without resolving response, tool or file ownership.
fn self_contained_responses_history(body: &Value) -> bool {
    body.get("store") == Some(&Value::Bool(false))
        && body["input"].is_array()
        && inline_text_history(body)
}

fn inline_text_history(body: &Value) -> bool {
    if body.get("store").is_some_and(|v| v != false)
        || body.get("generate").is_some_and(|v| v != true)
        || body.get("background").is_some_and(|v| v != false)
        || body.get("tools").is_some_and(|tools| {
            !tools
                .as_array()
                .is_some_and(|items| items.iter().all(|tool| tool["type"] == "function"))
        })
        || [
            "previous_response_id",
            "conversation",
            "prompt",
            "response_id",
            "encrypted_content",
            "turn_state",
            "response",
        ]
        .iter()
        .any(|key| body.get(key).is_some())
        || body
            .pointer("/client_metadata/x-codex-turn-state")
            .is_some()
    {
        return false;
    }
    let Some(items) = body.get("input").and_then(Value::as_array) else {
        return body["input"]
            .as_str()
            .is_some_and(|text| !text.trim().is_empty());
    };
    let mut saw_user = false;
    for item in items {
        if item.get("type").is_some_and(|kind| kind != "message")
            || item.get("id").is_some()
            || item.get("encrypted_content").is_some()
            || item.get("call_id").is_some()
            || item.get("tool_calls").is_some()
        {
            return false;
        }
        match item.get("role").and_then(Value::as_str) {
            Some("system" | "developer") => (),
            Some("user") => saw_user = true,
            Some("assistant") if saw_user => (),
            _ => return false,
        }
        match item.get("content") {
            Some(Value::String(text)) if !text.is_empty() => (),
            Some(Value::Array(parts))
                if !parts.is_empty()
                    && parts.iter().all(|part| {
                        matches!(
                            part.get("type").and_then(Value::as_str),
                            Some("input_text" | "output_text")
                        ) && part
                            .get("text")
                            .and_then(Value::as_str)
                            .is_some_and(|text| !text.is_empty())
                    }) => {}
            _ => return false,
        }
    }
    items.last().is_some_and(|item| item["role"] == "user")
}

// Only declarations. A tool invocation, result, file or hosted resource is
// never evidence that a second independent turn can run on this account.
fn cli_declaration(tool: &Value) -> bool {
    let function = |t: &Value| {
        t["type"] == "function"
            && t["name"].is_string()
            && only_keys(
                t,
                &[
                    "type",
                    "name",
                    "description",
                    "parameters",
                    "strict",
                    "defer_loading",
                ],
            )
    };
    match tool["type"].as_str() {
        Some("namespace") => {
            only_keys(tool, &["type", "name", "description", "tools"])
                && tool["name"].is_string()
                && tool["tools"]
                    .as_array()
                    .is_some_and(|tools| tools.iter().all(function))
        }
        Some("web_search") => {
            only_keys(tool, &["type", "external_web_access"])
                && tool
                    .get("external_web_access")
                    .is_none_or(Value::is_boolean)
        }
        _ => function(tool),
    }
}

fn only_keys(value: &Value, keys: &[&str]) -> bool {
    value
        .as_object()
        .is_some_and(|obj| obj.keys().all(|k| keys.contains(&k.as_str())))
}

fn cli_message(item: &Value) -> bool {
    let assistant = item["role"] == "assistant";
    item["type"] == "message"
        && only_keys(item, &["type", "id", "role", "status", "content"])
        && matches!(
            item["role"].as_str(),
            Some("developer" | "system" | "user" | "assistant")
        )
        && item["id"]
            .as_str()
            .is_some_and(|id| id.starts_with("msg_") && id.len() > 4)
        && item.get("status").is_none_or(|s| s == "completed")
        && item["content"].as_array().is_some_and(|parts| {
            !parts.is_empty()
                && parts.iter().all(|p| {
                    only_keys(p, &["type", "text", "annotations"])
                        && p["type"]
                            == if assistant {
                                "output_text"
                            } else {
                                "input_text"
                            }
                        && p["text"].as_str().is_some_and(|t| !t.is_empty())
                        && p.get("annotations")
                            .is_none_or(|a| a.as_array().is_some_and(Vec::is_empty))
                })
        })
}

// Hash the unmodified, complete history, including message IDs. A marker
// only identifies a prefix boundary. The scheduler must own a matching
// one-shot cancellation for this authenticated key, pool, session and grant.
fn cli_turn(
    body: &Value,
    owner: &str,
    machine: Option<&CompactString>,
    model: &str,
) -> Option<CodexTurn> {
    use sha2::{Digest, Sha256};
    let items = body["input"].as_array()?;
    let meta = &body["client_metadata"];
    if owner.is_empty()
        || body["store"] != false
        || items.last()?["role"] != "user"
        || !only_keys(
            body,
            &[
                "model",
                "stream",
                "store",
                "input",
                "instructions",
                "tools",
                "tool_choice",
                "parallel_tool_calls",
                "reasoning",
                "include",
                "prompt_cache_key",
                "client_metadata",
                "service_tier",
                "type",
            ],
        )
        || body.get("type").is_some_and(|t| t != "response.create")
        || body.get("tool_choice").is_some_and(|t| t != "auto")
        || body.get("instructions").is_some_and(|i| !i.is_string())
        || !only_keys(
            meta,
            &[
                "session_id",
                "thread_id",
                "x-codex-window-id",
                "x-codex-installation-id",
                "x-codex-turn-metadata",
                "turn_id",
                "root_turn_id",
                "originator",
            ],
        )
        || !body["tools"].as_array()?.iter().all(cli_declaration)
        || !items.iter().all(cli_message)
    {
        return None;
    }
    let mut hash = Sha256::new();
    serde_json::to_writer(
        &mut hash,
        &(
            "codex-cli",
            owner,
            machine,
            model,
            meta["session_id"].as_str()?,
            meta["thread_id"].as_str()?,
            meta["x-codex-window-id"].as_str()?,
            meta["x-codex-installation-id"].as_str()?,
            &body["prompt_cache_key"],
            &body["instructions"],
            &body["tools"],
        ),
    )
    .ok()?;
    let mut prefix = None;
    let mut interrupted = false;
    for (i, item) in items.iter().enumerate() {
        if i + 2 == items.len() && i > 0 && items[i - 1]["role"] == "user" {
            interrupted = item["role"] == "user"
                && item["content"].as_array()?.len() == 1
                && item["content"][0]["text"].as_str().is_some_and(|text| {
                    text.starts_with("<turn_aborted>\n") && text.ends_with("\n</turn_aborted>")
                });
            if interrupted || item["role"] == "assistant" {
                prefix = Some(hash.clone().finalize().into());
            }
        }
        serde_json::to_writer(&mut hash, item).ok()?;
    }
    Some(CodexTurn::Cli {
        current: hash.finalize().into(),
        prefix,
        interrupted,
    })
}

impl AcquireRequestBuildCtx<'_> {
    pub(super) fn codex_turn(&self, req: &AcquireRequest, auxiliary: bool) -> Option<CodexTurn> {
        use sha2::{Digest, Sha256};
        let body = self.inbound_body_json;
        if req.skip_session_gate
            || self.model_family != ModelFamily::Openai
            || self.inbound_proto != WireProtocol::OpenAiResponses
        {
            return None;
        }
        if self.has_previous_response_id
            || self.is_tool_continuation
            || self.has_trailing_tool_results
            || self.codex_slot_pin.is_some()
            || self.ctx.headers.contains_key("x-codex-turn-state")
        {
            return Some(CodexTurn::Serial);
        }
        if !req.self_contained_responses && !inline_text_history(body) {
            if !auxiliary
                && req.attempt_no == 1
                && self.facts.stream
                && self.effective_parent_session_id.is_none()
                && let Some(owner) = self.ctx.api_key.owner_id.as_deref()
                && let Some(turn) = cli_turn(body, owner, self.machine_id, self.sched_model)
            {
                return Some(turn);
            }
            return Some(CodexTurn::Serial);
        }
        if auxiliary
            || req.attempt_no != 1
            || !self.facts.stream
            || self.effective_parent_session_id.is_some()
        {
            return None;
        }
        // Only the digest survives cancellation. A retry can repeat the input or
        // append partial assistant output and a new user message to that history.
        let mut history = Sha256::new();
        serde_json::to_writer(
            &mut history,
            &(self.machine_id, self.sched_model, &body["instructions"]),
        )
        .ok()?;
        let mut previous = None;
        if let Some(items) = body["input"].as_array() {
            for (i, item) in items.iter().enumerate() {
                serde_json::to_writer(&mut history, item).ok()?;
                if item["role"] == "user" && i + 1 < items.len() {
                    previous = Some(history.clone().finalize().into());
                }
            }
        } else {
            serde_json::to_writer(&mut history, &body["input"]).ok()?;
        }
        Some(CodexTurn::Text {
            current: history.finalize().into(),
            previous,
        })
    }
}

#[test]
fn cli_resume_fingerprints_the_full_history_without_rewriting_it() {
    use serde_json::json;
    let user = |id: &str, text: &str| json!({"type":"message","role":"user","id":id,"content":[{"type":"input_text","text":text}]});
    let mut body = json!({"store":false,"stream":true,"input":[user("msg_first","question")],
        "tools":[{"type":"namespace","name":"local","tools":[{"type":"function","name":"read"}]},{"type":"web_search","external_web_access":false}],
        "client_metadata":{"session_id":"session","thread_id":"thread","x-codex-window-id":"win","x-codex-installation-id":"install"}});
    let classify = |value: &Value, owner: &str| cli_turn(value, owner, None, "gpt-5.4");
    let Some(CodexTurn::Cli { current, .. }) = classify(&body, "caller") else {
        panic!()
    };
    body["input"].as_array_mut().unwrap().extend([
        user("msg_abort", "<turn_aborted>\ninterrupted\n</turn_aborted>"),
        user("msg_next", "continue"),
    ]);
    let original = body.clone();
    let matches = |value: &Value, owner: &str| matches!(classify(value,owner),Some(CodexTurn::Cli {prefix:Some(prefix),interrupted:true,..}) if prefix==current);
    assert!(matches(&body, "caller"));
    assert_eq!(body, original);
    assert!(!matches(&body, "other"));
    assert!(!inline_text_history(&body));
    for path in [
        "/client_metadata/thread_id",
        "/client_metadata/x-codex-installation-id",
        "/input/0/id",
        "/input/0/content/0/text",
        "/input/1/content/0/text",
        "/tools/0/name",
    ] {
        let mut changed = body.clone();
        *changed.pointer_mut(path).unwrap() = json!("msg_other");
        assert!(!matches(&changed, "caller"), "{path}");
    }
    for extra in [
        json!({"previous_response_id":"resp_other"}),
        json!({"conversation":"c"}),
        json!({"turn_state":"state"}),
        json!({"encrypted_content":"opaque"}),
        json!({"tools":[{"type":"namespace","name":"a","tools":[{"type":"file_search"}]}]}),
        json!({"tools":[{"type":"web_search","id":"ws_1"}]}),
    ] {
        let mut invalid = body.clone();
        invalid
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        assert!(classify(&invalid, "caller").is_none());
    }
    for item in [
        json!({"type":"item_reference","id":"msg_other"}),
        json!({"type":"function_call","call_id":"c"}),
        json!({"type":"function_call_output","call_id":"c"}),
        json!({"type":"web_search_call"}),
        json!({"type":"reasoning","encrypted_content":"opaque"}),
    ] {
        let mut invalid = body.clone();
        invalid["input"].as_array_mut().unwrap().insert(1, item);
        assert!(classify(&invalid, "caller").is_none());
    }
    body["client_metadata"]["x-codex-turn-state"] = json!("state");
    assert!(classify(&body, "caller").is_none());
}

#[test]
fn codex_history_accepts_inline_restarts_but_not_stateful_items() {
    use serde_json::json;
    let message = |role: &str| {
        json!({"type":"message", "role":role,
        "content":[{"type":"input_text", "text":"context"}]})
    };
    let mut body = json!({"store":false, "tools":[{"type":"function","name":"lookup"}], "input":[message("developer"), message("developer"), message("user")]});
    assert!(self_contained_responses_history(&body));
    for text in [json!({"input":"retry"}), json!({"input":[message("user")]})] {
        assert!(inline_text_history(&text));
        assert!(!self_contained_responses_history(&text));
    }
    body["input"].as_array_mut().unwrap().extend([
        json!({"role":"assistant", "content":[{"type":"output_text","text":"answer"}]}),
        message("user"),
        message("user"),
    ]);
    assert!(self_contained_responses_history(&body));
    for extra in [
        json!({"previous_response_id":"resp_unknown"}),
        json!({"conversation":"conv_1"}),
        json!({"generate":false}),
        json!({"background":true}),
        json!({"store":true}),
        json!({"tools":[{"type":"file_search"}]}),
        json!({"client_metadata":{"x-codex-turn-state":"state"}}),
    ] {
        let mut invalid = body.clone();
        invalid
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        assert!(!self_contained_responses_history(&invalid));
        assert!(!inline_text_history(&invalid));
    }
    for item in [
        json!({"type":"reasoning","id":"rs_1","encrypted_content":"opaque"}),
        json!({"type":"function_call_output","call_id":"call_1"}),
        json!({"type":"item_reference","id":"msg_1"}),
        json!({"role":"user","content":[{"type":"input_file","file_id":"file_1"}]}),
    ] {
        let mut invalid = body.clone();
        invalid["input"].as_array_mut().unwrap().insert(3, item);
        assert!(!self_contained_responses_history(&invalid));
        assert!(!inline_text_history(&invalid));
    }
}

pub(super) struct AcquireRequestBuildCtx<'a> {
    pub(super) ctx: &'a UnifiedRequestContext,
    pub(super) facts: &'a gateway_ir::RoutingFacts,
    pub(super) inbound_proto: WireProtocol,
    pub(super) model_family: ModelFamily,
    pub(super) origin_pool_id: &'a PoolId,
    pub(super) jev_downgrade_pool_id: Option<&'a PoolId>,
    pub(super) panel_diagnostics: bool,
    pub(super) pinned_node_key: Option<&'a NodeKey>,
    /// The model is switched off for Google accounts; only API endpoints may serve it.
    pub(super) exclude_gemini_accounts: bool,
    pub(super) codex_slot_pin: Option<&'a NodeKey>,
    pub(super) codex_response_node: Option<&'a NodeKey>,
    pub(super) sched_model: &'a str,
    pub(super) gap_canonical_model: Option<&'static str>,
    pub(super) gap_client: Option<&'a Arc<crate::google_ai_plan::GoogleAiPlanClient>>,
    pub(super) gap_config: &'a GoogleAiPlanConfig,
    pub(super) gemini_transport_override: Option<GeminiTransportOverride>,
    pub(super) inbound_body_json: &'a Value,
    pub(super) has_previous_response_id: bool,
    pub(super) previous_response_expanded: bool,
    pub(super) input_audio: bool,
    pub(super) is_ephemeral_probe: bool,
    pub(super) has_stable_scheduler_session: bool,
    pub(super) codex_skip_session_gate: bool,
    pub(super) derived_skip_session_gate: bool,
    pub(super) scheduler_request_id: &'a CompactString,
    pub(super) machine_id: Option<&'a CompactString>,
    pub(super) session_id: &'a CompactString,
    pub(super) effective_legacy_session_id: Option<&'a CompactString>,
    pub(super) effective_session_id_source: Option<&'a CompactString>,
    pub(super) raw_session_id: Option<&'a str>,
    pub(super) effective_parent_session_id: Option<&'a CompactString>,
    pub(super) keep_pin_on_model_gate: bool,
    pub(super) session_affinity_first: bool,
    pub(super) gemini_quota_group: Option<&'a CompactString>,
    pub(super) gemini_model_group: Option<&'a CompactString>,
    pub(super) anthropic_prompt_risk: Option<AnthropicPromptRisk>,
    pub(super) quota_turn: Option<&'a quota_reads::QuotaTurn>,
    pub(super) is_tool_continuation: bool,
    pub(super) has_trailing_tool_results: bool,
    pub(super) deadline: Instant,
}

static CRAG_REDACTION_KEY: std::sync::LazyLock<Option<hmac::Key>> =
    std::sync::LazyLock::new(|| {
        [
            "VM2API_DB_SECRET",
            "KIN_DB_SECRET",
            "VM2API_API_KEY_HASH_SECRET",
            "KIN_API_KEY_HASH_SECRET",
        ]
        .into_iter()
        .find_map(|name| {
            let secret = zeroize::Zeroizing::new(std::env::var(name).ok()?);
            if secret.trim().is_empty() {
                return None;
            }
            let root = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
            let key = hmac::sign(&root, b"vm2api/crag/redaction/v1");
            Some(hmac::Key::new(hmac::HMAC_SHA256, key.as_ref()))
        })
    });

fn crag_redactor(
    engine: NativeRedactor,
    server_key: Option<&hmac::Key>,
    caller: &gateway_store::ApiKeyAuthRecord,
    session: Option<&str>,
) -> NativeRedactor {
    let session = session
        .and_then(gateway_proto::session_identity::sanitize_explicit_session_id)
        .filter(|s| !s.starts_with("gcache:") && !caller.id.trim().is_empty());
    let Some((key, session)) = server_key.zip(session) else {
        return engine.with_request_nonce(uuid::Uuid::new_v4().as_u128());
    };
    let mut scope = hmac::Context::with_key(key);
    for field in [
        caller.owner_id.as_deref().unwrap_or(""),
        caller.id.as_str(),
        session,
    ] {
        scope.update(&(field.len() as u64).to_be_bytes());
        scope.update(field.as_bytes());
    }
    engine.with_session_key(hmac::Key::new(hmac::HMAC_SHA256, scope.sign().as_ref()))
}

#[test]
fn crag_redaction_restores_only_values_in_the_current_attempt() {
    use gateway_ir::AttemptIdMap;
    use gateway_sanitize::redactor::{PlaceholderStyle, RedactorConfig, SseRedactionRestorer};
    use serde_json::json;

    let root = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, uuid::Uuid::new_v4().as_bytes());
    for style in [
        PlaceholderStyle::KinDoubleBracket,
        PlaceholderStyle::BracketLabeled,
    ] {
        let engine = NativeRedactor::new(RedactorConfig {
            words: vec!["value-a".into(), "value-b".into(), "REDACT".into()],
            placeholder_style: style,
            ..Default::default()
        });
        let mask = |key, owner: &str, caller: &str, session, mut body: Value| {
            let mut ids = AttemptIdMap::new();
            let api_key = gateway_store::ApiKeyAuthRecord {
                id: caller.into(),
                owner_id: Some(owner.into()),
                ..Default::default()
            };
            crag_redactor(engine.clone(), key, &api_key, session)
                .redact_json_value(&mut body, &mut ids)
                .unwrap();
            (body, ids)
        };
        let current = |body| mask(Some(&root), "tenant", "key", Some("session"), body);
        let (previous, _) = current(json!(["value-a", "value-b"]));
        let (reordered, _) = current(json!(["value-b", "value-a", "value-b"]));
        assert_eq!(previous[0], reordered[1]);
        assert_eq!(previous[1], reordered[0]);
        assert_eq!(reordered[0], reordered[2]);
        assert_ne!(previous[0], previous[1]);
        let token = previous[1].as_str().unwrap();
        let mut forged = token.as_bytes().to_vec();
        let pos = token.trim_end_matches(']').len() - 1;
        forged[pos] = if forged[pos] == b'F' { b'0' } else { b'F' };
        let mut stale = vec![
            previous[0].clone(),
            json!(String::from_utf8(forged).unwrap()),
            json!("[[KIN_REDACT_0001]]"),
            json!("[[KIN_REDACT_0001_0123456789ABCDEF0123456789ABCDEF]]"),
        ];
        for (owner, caller, session) in [
            ("tenant", "key", "other"),
            ("tenant", "other", "session"),
            ("other", "key", "session"),
        ] {
            let (foreign, _) = mask(Some(&root), owner, caller, Some(session), json!("value-b"));
            assert_ne!(foreign, previous[1]);
            stale.push(foreign);
        }
        let original = json!([stale, "value-b"]);
        let (mut echo, ids) = current(original.clone());
        assert_eq!(echo, json!([stale, token]));
        NativeRedactor::restore_json_value(&mut echo, &ids);
        assert_eq!(echo, original);
        for value in stale.iter().chain([&previous[1]]) {
            let text = value.as_str().unwrap();
            for split in 1..text.len() {
                let mut sse = SseRedactionRestorer::new();
                let restored = sse.push_chunk(&text[..split], &ids)
                    + &sse.push_chunk(&text[split..], &ids)
                    + &sse.flush(&ids);
                assert_eq!(restored, if text == token { "value-b" } else { text });
            }
        }
        for (key, caller, session) in [
            (None, "key", Some("session")),
            (Some(&root), "", Some("session")),
            (Some(&root), "key", None),
            (Some(&root), "key", Some("gcache:shared")),
        ] {
            let anonymous = || mask(key, "tenant", caller, session, json!("value-b")).0;
            assert_ne!(anonymous(), anonymous());
        }
    }
}

pub(super) struct AttemptPrepInput<'a> {
    pub(super) explicit_history_session: Option<&'a str>,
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
    pub(super) is_auxiliary_or_side_call: bool,
    pub(super) is_ephemeral_probe: bool,
    pub(super) has_stable_scheduler_session: bool,
    pub(super) sticky_switched: bool,
    pub(super) gemini_compact_trim_pass: u8,
    pub(super) gemini_state_mismatch_retry_salt: Option<u8>,
    pub(super) gemini_owner_scope_str: &'a Option<String>,
    pub(super) effective_pre_session_id: &'a Option<CompactString>,
    pub(super) direct_continuation_binding: &'a Option<GeminiToolContinuationEntry>,
    pub(super) conflicting_continuation_binding: &'a Option<GeminiToolContinuationEntry>,
    pub(super) continuation_call_ids: &'a [String],
    pub(super) trailing_tool_result_count: usize,
    pub(super) has_trailing_tool_results: bool,
    pub(super) turn_binding_is_api_key: bool,
    pub(super) anthropic_sanitizer_cfg: &'a AnthropicSanitizerConfig,
    pub(super) gemini_waf_cfg: &'a GeminiWafConfig,
    pub(super) native_redactor: &'a NativeRedactor,
}

#[derive(Clone, Debug)]
pub(super) struct PendingHomePathCommit {
    pub(super) session_key: Option<String>,
    pub(super) resp_key_prefix: String,
    pub(super) state: Arc<gateway_ir::HomePathSessionState>,
}

#[derive(Clone, Debug)]
pub(super) struct PendingBrandCommit {
    pub(super) session_key: Option<String>,
    pub(super) state: Arc<gateway_ir::BrandSessionState>,
}

pub(super) struct PreparedAttemptDraft {
    pub(super) history: Option<crate::tool_history::Pending>,
    pub(super) draft: AttemptDraft,
    pub(super) is_gemini_compact: bool,
    pub(super) attempt_continuation_binding: Option<GeminiToolContinuationEntry>,
    pub(super) session_acp: Option<GeminiSessionAcp>,
    pub(super) pending_sanitizer_commit: Option<(SanitizerChannel, SanitizerPrefixCommit)>,
    pub(super) pending_home_path_commit: Option<PendingHomePathCommit>,
    pub(super) pending_brand_commit: Option<PendingBrandCommit>,
    pub(super) attempt_continuation_call_ids: Vec<String>,
    pub(super) attempt_base_gemini_conv_id: Option<String>,
    pub(super) attempt_routed_gemini_conv_id: Option<String>,
    pub(super) attempt_gemini_lineage_lease: Option<GeminiLineageInflightGuard>,
    pub(super) attempt_draft_tool_validation: DraftToolHistoryValidation,
    pub(super) gemini_continuation_source: &'static str,
    pub(super) gemini_lineage_branched: bool,
    pub(super) gemini_fresh_branch_cold_seed: bool,
    pub(super) gemini_trailing_tool_ids_isolated: usize,
    pub(super) gemini_conflicting_conv_id: Option<String>,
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
            explicit_history_session,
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
            is_auxiliary_or_side_call,
            is_ephemeral_probe,
            has_stable_scheduler_session,
            sticky_switched,
            gemini_compact_trim_pass,
            gemini_state_mismatch_retry_salt,
            gemini_owner_scope_str,
            effective_pre_session_id,
            direct_continuation_binding,
            conflicting_continuation_binding,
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
        let has_inline_pdf = gateway_proto::wire::request_has_inline_pdf(shared_flat);
        let has_pdf_media = gateway_proto::wire::request_has_pdf_media(shared_flat);
        let has_non_inline_pdf = gateway_proto::wire::request_has_non_inline_pdf(shared_flat);
        let has_inline_office_documents =
            gateway_proto::wire::request_has_inline_office_documents(shared_flat);
        let has_office_documents = gateway_proto::wire::request_has_office_documents(shared_flat);
        let has_non_inline_office_documents =
            gateway_proto::wire::request_has_non_inline_office_documents(shared_flat);
        let has_native_media_options =
            gateway_proto::wire::request_has_native_media_options(shared_flat);
        let has_native_document_options =
            gateway_proto::wire::request_has_native_document_options(shared_flat);
        let compat = &routing_snap.raw["compatibility"];
        let passthrough = slot_ctx.official_passthrough
            || (facts.client_origin.is_verified_official_cc()
                && compat["official_cc_passthrough"] == true);
        if !passthrough {
            crate::tool_history::apply_minimum(
                &mut draft,
                target_channel,
                &compat["min_max_tokens"],
            );
        }
        let history = if !passthrough
            && !is_ephemeral_probe
            && compat["preserve_pruned_tool_results"] == true
        {
            crate::tool_history::begin(
                &self.tool_history,
                &mut draft,
                target_channel,
                &ctx.api_key.id,
                explicit_history_session,
                parsed_inbound
                    .raw_json()
                    .unwrap_or(&serde_json::Value::Null),
            )
        } else {
            None
        };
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
                | TargetChannel::GoogleAiPlan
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

        // Compute scoped base `conversation_id` for CRAGGemini non-compact stateful requests.
        let attempt_base_gemini_conv_id = if target_channel == TargetChannel::GeminiCrag
            && !is_gemini_compact
            && !is_ephemeral_probe
        {
            facts
                .session_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    effective_pre_session_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                })
                .map(|seed| {
                    derive_scoped_gemini_conversation_id_with_reset(
                        gemini_owner_scope_str.as_deref(),
                        Some(origin_pool_id.as_str()),
                        (!ctx.api_key.id.is_empty()).then_some(ctx.api_key.id.as_str()),
                        slot_ctx.account_id.as_str(),
                        seed,
                        slot_ctx.reset_generation,
                    )
                })
        } else {
            None
        };

        // Resolve account-scoped CRAGGemini tool-continuation binding and pin exact `conversation_id`.
        // Never bind to a prior continuation on an active account switch (`sticky_switched`),
        // partial/mutated batch mismatch, or reactive cold-start state-mismatch retry.
        let mut gemini_continuation_source: &'static str = "none";
        let mut gemini_conflicting_conv_id: Option<String> = None;
        let attempt_continuation_binding = if target_channel == TargetChannel::GeminiCrag
            && !is_gemini_compact
            && !sticky_switched
            && gemini_state_mismatch_retry_salt.is_none()
        {
            if let Some(binding) = direct_continuation_binding.as_ref().filter(|b| {
                b.account_id == slot_ctx.account_id
                    && continuation_binding_matches_inbound(
                        b,
                        continuation_call_ids,
                        trailing_tool_result_count,
                    )
            }) {
                gemini_continuation_source = "direct";
                Some(binding.clone())
            } else if has_trailing_tool_results {
                let by_conv = attempt_base_gemini_conv_id
                    .as_deref()
                    .and_then(|scoped_conv_id| {
                        self.gemini_tool_continuations()
                            .resolve_by_conv_id(scoped_conv_id)
                            .or_else(|| {
                                if !continuation_call_ids.is_empty() {
                                    return None;
                                }
                                let routed_cid = self
                                    .gemini_conversation_lineage()
                                    .lookup_prefix_route_conv_id(
                                        slot_ctx.account_id.as_str(),
                                        scoped_conv_id,
                                        &shared_flat.items,
                                    )?;
                                self.gemini_tool_continuations()
                                    .resolve_by_conv_id(&routed_cid)
                            })
                            .filter(|b| {
                                b.account_id == slot_ctx.account_id
                                    && continuation_binding_matches_inbound(
                                        b,
                                        continuation_call_ids,
                                        trailing_tool_result_count,
                                    )
                            })
                    });
                if by_conv.is_some() {
                    gemini_continuation_source = "by_conv";
                    by_conv
                } else if let Some(conflict) = conflicting_continuation_binding
                    .as_ref()
                    .filter(|b| b.account_id == slot_ctx.account_id)
                {
                    gemini_continuation_source = "partial_mismatch";
                    gemini_conflicting_conv_id = Some(conflict.conversation_id.clone());
                    None
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
        let avoid_conv_id = gemini_conflicting_conv_id.as_deref();

        let pre_tool_validation =
            if target_channel == TargetChannel::GeminiCrag && !is_gemini_compact {
                validate_gemini_tool_history_strictly_paired(
                    inbound_proto,
                    parsed_inbound.raw_json(),
                    &draft,
                )
            } else {
                DraftToolHistoryValidation::CleanNoTools
            };

        // Resolve stateful branch lineage so conflicting tabs / rewound histories isolate
        // onto deterministic `cs_<24hex>` `conversation_id`s without resetting shared `base_conv_id`.
        let (
            attempt_routed_gemini_conv_id,
            gemini_lineage_branched,
            gemini_fresh_branch_cold_seed,
            attempt_gemini_lineage_lease,
        ) = if let Some(ref binding) = attempt_continuation_binding {
            let lease = self
                .gemini_conversation_lineage()
                .reserve_conv_inflight(slot_ctx.account_id.as_str(), &binding.conversation_id);
            (Some(binding.conversation_id.clone()), false, false, lease)
        } else if let Some(ref base_cid) = attempt_base_gemini_conv_id {
            let base_has_unmatched_pending_tools = self
                .gemini_tool_continuations()
                .resolve_by_conv_id(base_cid)
                .is_some_and(|b| b.account_id == slot_ctx.account_id);
            let resolved = self.gemini_conversation_lineage().resolve_conversation_id(
                slot_ctx.account_id.as_str(),
                base_cid,
                &shared_flat.items,
                pre_tool_validation.is_self_consistent(),
                base_has_unmatched_pending_tools,
                continuation_call_ids,
                trailing_tool_result_count,
                gemini_state_mismatch_retry_salt,
                avoid_conv_id,
            );
            (
                Some(resolved.routed_conv_id),
                resolved.branched,
                resolved.fresh_branch,
                resolved.inflight_guard,
            )
        } else {
            (None, false, false, None)
        };

        if attempt_continuation_binding.is_some()
            || (gemini_lineage_branched && attempt_routed_gemini_conv_id.is_some())
        {
            let extra = &mut draft.passthrough_mut().extra_fields;
            if let Some(ref routed_cid) = attempt_routed_gemini_conv_id {
                extra.insert(
                    "gemini_continuation_conversation_id".to_owned(),
                    Value::String(routed_cid.clone()),
                );
            }
            if attempt_continuation_binding.is_some() {
                extra.remove("is_ephemeral_probe");
            }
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
            .then(|| attempt_routed_gemini_conv_id.clone())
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
        if has_pdf_media
            && matches!(
                target_channel,
                TargetChannel::GeminiCrag | TargetChannel::GoogleAiPlan
            )
            && !gemini_model_supports_native_pdf(facts.requested_model.as_str())
        {
            return Err((
                "unsupported_media_type",
                CanonicalStreamError {
                    code: "unsupported_media_type".into(),
                    message: "unsupported_media_type: native PDF is unavailable for the requested Gemini model family".to_owned(),
                    status: 400,
                    retryable: false,
                    is_context_length_exceeded: false,
                },
            ));
        }
        if has_office_documents
            && matches!(
                target_channel,
                TargetChannel::GeminiCrag | TargetChannel::GoogleAiPlan
            )
            && !gemini_model_supports_native_office_documents(facts.requested_model.as_str())
        {
            return Err((
                "unsupported_media_type",
                CanonicalStreamError {
                    code: "unsupported_media_type".into(),
                    message: "unsupported_media_type: native Office/OpenDocument files are unavailable for the requested Gemini model family".to_owned(),
                    status: 400,
                    retryable: false,
                    is_context_length_exceeded: false,
                },
            ));
        }
        let has_heic_images = target_channel == TargetChannel::GeminiCrag
            && gateway_proto::wire::has_heic_images(&shared_flat.items);
        let live_caps = async || {
            let path = if slot_ctx.account_id.is_empty() {
                "/internal/v1/messages".to_owned()
            } else {
                format!("/internal/v1/accounts/{}/messages", slot_ctx.account_id)
            };
            self.gemini_client()
                .resolve_target_capabilities(
                    vm_rec.as_deref(),
                    &path,
                    facts.requested_model.as_str(),
                )
                .await
        };
        if target_channel == TargetChannel::GeminiCrag
            && (gemini_attempt_is_zero_mode(slot_ctx, &draft, gemini_waf_cfg)
                || has_pdf_media
                || has_office_documents
                || has_native_media_options
                || has_heic_images)
        {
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
                    let live = live_caps().await;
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
            if has_non_inline_pdf {
                return Err((
                    "unsupported_media_type",
                    CanonicalStreamError {
                        code: "unsupported_media_type".into(),
                        message: "unsupported_media_type: CRAGGemini requires inline PDF data and does not accept fileData or file_id PDF references".to_owned(),
                        status: 400,
                        retryable: false,
                        is_context_length_exceeded: false,
                    },
                ));
            }
            if has_inline_pdf
                && worker_caps.and_then(|caps| caps.native_pdf_runtime_ready) == Some(false)
            {
                return Err((
                    "unsupported_media_type",
                    CanonicalStreamError {
                        code: "unsupported_media_type".into(),
                        message: "unsupported_media_type: target CRAGGemini worker reports native_pdf_runtime_ready=false".to_owned(),
                        status: 400,
                        retryable: false,
                        is_context_length_exceeded: false,
                    },
                ));
            }
            if has_inline_pdf && worker_caps.and_then(|caps| caps.native_pdf_v1) != Some(true) {
                return Err((
                    "unsupported_media_type",
                    CanonicalStreamError {
                        code: "unsupported_media_type".into(),
                        message: "unsupported_media_type: native PDF requires a CRAGGemini worker advertising native_pdf_v1; target worker is too old or unavailable".to_owned(),
                        status: 400,
                        retryable: false,
                        is_context_length_exceeded: false,
                    },
                ));
            }
            if has_non_inline_office_documents {
                return Err((
                    "unsupported_media_type",
                    CanonicalStreamError {
                        code: "unsupported_media_type".into(),
                        message: "unsupported_media_type: CRAGGemini requires inline Office/OpenDocument data and does not accept fileData or file_id Office references".to_owned(),
                        status: 400,
                        retryable: false,
                        is_context_length_exceeded: false,
                    },
                ));
            }
            if has_inline_office_documents
                && worker_caps.and_then(|caps| caps.native_office_documents_runtime_ready)
                    != Some(true)
            {
                return Err((
                    "unsupported_media_type",
                    CanonicalStreamError {
                        code: "unsupported_media_type".into(),
                        message: "unsupported_media_type: target CRAGGemini worker lacks verified native_office_documents_runtime_ready=true".to_owned(),
                        status: 400,
                        retryable: false,
                        is_context_length_exceeded: false,
                    },
                ));
            }
            if has_inline_office_documents
                && worker_caps.and_then(|caps| caps.native_office_documents_v1) != Some(true)
            {
                return Err((
                    "unsupported_media_type",
                    CanonicalStreamError {
                        code: "unsupported_media_type".into(),
                        message: "unsupported_media_type: native Office/OpenDocument files require a CRAGGemini worker advertising native_office_documents_v1; target worker is too old or unavailable".to_owned(),
                        status: 400,
                        retryable: false,
                        is_context_length_exceeded: false,
                    },
                ));
            }
            if has_native_document_options
                && worker_caps.and_then(|caps| caps.native_media_options_runtime_ready)
                    != Some(true)
            {
                return Err((
                    "unsupported_media_type",
                    CanonicalStreamError {
                        code: "unsupported_media_type".into(),
                        message: "unsupported_media_type: target CRAGGemini worker lacks verified native_media_options_runtime_ready=true for agy 1.6.1 media options".to_owned(),
                        status: 400,
                        retryable: false,
                        is_context_length_exceeded: false,
                    },
                ));
            }
            if has_native_document_options
                && worker_caps.and_then(|caps| caps.native_media_options_v1) != Some(true)
            {
                return Err((
                    "unsupported_media_type",
                    CanonicalStreamError {
                        code: "unsupported_media_type".into(),
                        message: "unsupported_media_type: agy 1.6.1 media options require a CRAGGemini worker advertising native_media_options_v1; target worker is too old or unavailable".to_owned(),
                        status: 400,
                        retryable: false,
                        is_context_length_exceeded: false,
                    },
                ));
            }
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
        let sanitizer_prefix_seed = if gemini_lineage_branched {
            attempt_routed_gemini_conv_id
                .as_deref()
                .or(prefix_session_seed)
        } else {
            prefix_session_seed
        };

        let home_path_key_scope = if ctx.api_key.id.is_empty() {
            "anon"
        } else {
            ctx.api_key.id.as_str()
        };
        let home_path_resp_key_prefix = format!(
            "{home_path_key_scope}:{}:{}:resp:",
            slot_ctx.slot_id, slot_ctx.reset_generation
        );
        // Short non-tool turns on an explicit session (e.g., Turn 1 with a short path prompt or
        // Turn 2 `"status?"`) set `is_ephemeral_probe = true` for scheduler/FIFO exemption, yet MUST
        // still look up and persist `SessionHomePathStore` bindings under the caller's stable
        // session ID. Prefer the canonical `effective_pre_session_id` over raw `facts.session_key`
        // so explicit header sessions stay stable across `previous_response_id` continuations,
        // while excluding shared Gemini `cachedContent` pins (`gcache:...`) from cross-caller
        // sharing. Truly anonymous probes (`!has_stable_scheduler_session`, random UUID) and
        // unvalidated session tokens are skipped; auxiliary side-calls and `count_tokens` may read
        // existing bindings without overwriting them.
        let sanitized_facts_session = facts
            .session_key
            .as_deref()
            .and_then(gateway_proto::session_identity::sanitize_explicit_session_id);
        let stable_non_cache_session = effective_pre_session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.starts_with("gcache:"));
        let home_path_seed_id = if has_stable_scheduler_session {
            if stable_non_cache_session.is_some() {
                stable_non_cache_session
                    .or_else(|| {
                        explicit_history_session
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                    })
                    .or(sanitized_facts_session)
            } else {
                // Shared Gemini `cachedContent` (`gcache:...`) must never merge independent
                // callers' bindings; only key when the caller also sent an explicit session key.
                sanitized_facts_session
            }
        } else {
            explicit_history_session
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    is_auxiliary_or_side_call
                        .then_some(sanitized_facts_session)
                        .flatten()
                })
        };
        let home_path_lookup_key = slot_ctx
            .home_path_unify
            .then(|| {
                home_path_seed_id.map(|seed| {
                    format!(
                        "{home_path_key_scope}:{}:{}:{seed}",
                        slot_ctx.slot_id, slot_ctx.reset_generation
                    )
                })
            })
            .flatten();
        let home_path_session_key = home_path_lookup_key.clone().filter(|_| {
            !is_auxiliary_or_side_call
                && ctx.endpoint_kind != InboundEndpointKind::AnthropicCountTokens
        });
        let inbound_prev_resp_id = slot_ctx
            .home_path_unify
            .then(|| {
                shared_flat
                    .passthrough
                    .previous_response_id
                    .as_deref()
                    .or_else(|| {
                        parsed_inbound.raw_json().and_then(|raw| {
                            let (body, outer) =
                                gateway_proto::session_identity::unwrap_ws_response_envelope(raw);
                            body.get("previous_response_id")
                                .or_else(|| outer.and_then(|o| o.get("previous_response_id")))
                                .and_then(Value::as_str)
                        })
                    })
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .flatten();
        if slot_ctx.home_path_unify {
            let target_native =
                gateway_sanitize::home_path_unify::SlotHomeTarget::resolve(slot_ctx).native;
            draft.home_path_seed = home_path_lookup_key
                .as_deref()
                .and_then(|k| self.session_home_paths().lookup(k, &target_native))
                .or_else(|| {
                    inbound_prev_resp_id.and_then(|prev_id| {
                        let k = format!("{home_path_resp_key_prefix}{prev_id}");
                        self.session_home_paths().lookup(&k, &target_native)
                    })
                });
        }
        let brand_session_active = (anthropic_sanitizer_cfg.enabled
            || anthropic_sanitizer_cfg.scrub_third_party_agent_headers)
            && matches!(
                target_channel,
                TargetChannel::CcNativeCrag | TargetChannel::CcNativeShm
            );
        let brand_lookup_key = brand_session_active
            .then(|| {
                home_path_seed_id.map(|seed| {
                    format!(
                        "{home_path_key_scope}:{}:{}:{seed}",
                        slot_ctx.slot_id, slot_ctx.reset_generation
                    )
                })
            })
            .flatten();
        let brand_session_key = brand_lookup_key.clone().filter(|_| {
            !is_auxiliary_or_side_call
                && ctx.endpoint_kind != InboundEndpointKind::AnthropicCountTokens
        });
        if brand_session_active {
            draft.brand_seed = brand_lookup_key
                .as_deref()
                .and_then(|k| self.session_brands().lookup(k));
        }

        let pending_sanitizer_commit = match run_sanitizer_with_prefix_cache(
            self.sanitizer_prefix_cache(),
            target_channel,
            &mut draft,
            slot_ctx,
            anthropic_sanitizer_cfg,
            gemini_waf_cfg,
            ctx.api_key.id.as_str(),
            sanitizer_prefix_seed,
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
        if target_channel == TargetChannel::GeminiCrag
            && (has_heic_images || gateway_proto::wire::has_heic_images(draft.items()))
        {
            let caps = match &session_acp {
                Some(session) => session.caps,
                None => live_caps().await,
            };
            if !caps.is_some_and(|c| {
                c.native_heic_images_v1 == Some(true)
                    && c.native_heic_images_runtime_ready == Some(true)
            }) {
                return Err((
                    "unsupported_media_type",
                    CanonicalStreamError {
                        code: "unsupported_media_type".into(),
                        message: "unsupported_media_type: HEIC/HEIF images require a CRAGGemini worker with native_heic_images_v1 and native_heic_images_runtime_ready (agy 1.6.5+)".to_owned(),
                        status: 400,
                        retryable: false,
                        is_context_length_exceeded: false,
                    },
                ));
            }
        }
        let pending_home_path_commit =
            draft
                .home_path_result
                .take()
                .map(|state| PendingHomePathCommit {
                    session_key: home_path_session_key,
                    resp_key_prefix: home_path_resp_key_prefix,
                    state: Arc::new(state),
                });
        let pending_brand_commit = draft.brand_result.take().map(|state| PendingBrandCommit {
            session_key: brand_session_key,
            state: Arc::new(state),
        });

        // CRAG can echo retained history. Never let an old numbered token resolve
        // against this attempt's secrets. Other channels own their replay policy.
        let scoped_redactor = (slot_ctx.redaction_enabled
            && matches!(
                target_channel,
                TargetChannel::CcNativeCrag
                    | TargetChannel::CcNativeShm
                    | TargetChannel::GeminiCrag
            ))
        .then(|| {
            crag_redactor(
                native_redactor.clone(),
                CRAG_REDACTION_KEY.as_ref(),
                &ctx.api_key,
                home_path_seed_id,
            )
        });
        let native_redactor = scoped_redactor.as_ref().unwrap_or(native_redactor);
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

        let should_isolate_trailing_tool_ids = target_channel == TargetChannel::GeminiCrag
            && !is_gemini_compact
            && !is_ephemeral_probe
            && attempt_continuation_binding.is_none()
            && has_trailing_tool_results
            && pre_tool_validation.is_self_consistent()
            && (gemini_state_mismatch_retry_salt.is_some()
                || avoid_conv_id.is_some()
                || gemini_fresh_branch_cold_seed);
        let gemini_trailing_tool_ids_isolated = if should_isolate_trailing_tool_ids {
            attempt_routed_gemini_conv_id.as_deref().map_or(0, |cid| {
                isolate_trailing_branch_tool_call_ids(&mut draft, cid)
            })
        } else {
            0
        };
        if attempt_continuation_binding.is_none()
            && (gemini_lineage_branched || gemini_trailing_tool_ids_isolated > 0)
        {
            attempt_continuation_call_ids.clear();
        }

        let attempt_draft_tool_validation =
            if target_channel == TargetChannel::GeminiCrag && !is_gemini_compact {
                validate_gemini_tool_history_strictly_paired(
                    inbound_proto,
                    parsed_inbound.raw_json(),
                    &draft,
                )
            } else {
                DraftToolHistoryValidation::CleanNoTools
            };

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
            history,
            draft,
            is_gemini_compact,
            attempt_continuation_binding,
            session_acp,
            pending_sanitizer_commit,
            pending_home_path_commit,
            pending_brand_commit,
            attempt_continuation_call_ids,
            attempt_base_gemini_conv_id,
            attempt_routed_gemini_conv_id,
            attempt_gemini_lineage_lease,
            attempt_draft_tool_validation,
            gemini_continuation_source,
            gemini_lineage_branched,
            gemini_fresh_branch_cold_seed,
            gemini_trailing_tool_ids_isolated,
            gemini_conflicting_conv_id,
            resolved_cache_ttl,
        })
    }
}

pub(super) struct SlotContextAssemblyInput<'a> {
    pub(super) resumes_codex_owner: bool,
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
    pub(super) home_path_unify: bool,
    pub(super) codex_mapped_model: &'a Option<String>,
    pub(super) jev_downgrade_model: Option<&'a str>,
    pub(super) ciphertext_scope: &'a CompactString,
    pub(super) gpt_model_policy: Option<&'a Value>,
}

pub fn model_supports_priority_in_gpt_policy(gpt_policy: &Value, model: &str) -> Option<bool> {
    let base = gateway_platform::codex_oauth::resolve_codex_fast_alias(model).0;
    let bare = base
        .split('/')
        .rfind(|s| !s.is_empty())
        .unwrap_or(base.as_str())
        .trim();
    if bare.is_empty() {
        return None;
    }
    let models = gpt_policy.get("models").and_then(Value::as_object)?;
    let row = models.get(bare).or_else(|| {
        models
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(bare))
            .map(|(_, v)| v)
    })?;
    let tiers = row
        .get("catalog")
        .and_then(|c| c.get("service_tiers"))
        .and_then(Value::as_array)?;
    if tiers.is_empty() {
        return None;
    }
    Some(tiers.iter().any(|t| {
        t.get("id")
            .and_then(Value::as_str)
            .is_some_and(|id| id.eq_ignore_ascii_case("priority"))
    }))
}

pub(super) fn is_unsupported_service_tier_400(status: http::StatusCode, err_text: &str) -> bool {
    if !matches!(
        status,
        http::StatusCode::BAD_REQUEST | http::StatusCode::UNPROCESSABLE_ENTITY
    ) {
        return false;
    }
    let lower = err_text.to_ascii_lowercase();
    if !lower.contains("service_tier") {
        return false;
    }
    lower.contains("unsupported")
        || lower.contains("not supported")
        || lower.contains("does not support")
        || lower.contains("unknown parameter")
        || lower.contains("unrecognized")
        || lower.contains("not available")
        || lower.contains("not allowed")
        || lower.contains("invalid value")
        || lower.contains("invalid_value")
        || lower.contains("invalid service_tier")
        || lower.contains("invalid parameter")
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
    /// The `claude-translation` plugin is configured to fail closed.
    Translation(CanonicalStreamError),
}

impl FailoverRunner {
    pub(super) fn assemble_attempt_slot_context(
        &self,
        input: SlotContextAssemblyInput<'_>,
    ) -> AssembledAttemptSlotContext {
        let SlotContextAssemblyInput {
            resumes_codex_owner,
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
            home_path_unify,
            codex_mapped_model,
            jev_downgrade_model,
            ciphertext_scope,
            gpt_model_policy,
        } = input;
        let continuation_account_changed = target_channel == TargetChannel::GeminiCrag
            && direct_continuation_binding
                .as_ref()
                .is_some_and(|b| b.account_id != *account_id);
        let mut prior_node = acquired.prior_node_key.as_ref();
        if matches!(
            target_channel,
            TargetChannel::CodexOAuth | TargetChannel::Siwc
        ) {
            prior_node = prior_node.or(acquired.parent_node_key.as_ref());
        }
        // The scheduler keeps stood_in on the replacement's sticky binding. Once
        // Gemini resumes that node, keep purifying history without resetting it again.
        let resuming_gemini_stand_in = target_channel == TargetChannel::GeminiCrag
            && acquired.stood_in
            && prior_node == Some(&node.node_key)
            && acquired.reset_generation == 0;
        // A borrowed slot can resume its own response, including a metadata-only
        // turn whose raw ID would otherwise be stripped by session purification.
        let sticky_switched = (!resumes_codex_owner
            && !resuming_gemini_stand_in
            && (prior_node.is_some_and(|pk| pk != node.node_key) || acquired.stood_in))
            || attempt_idx > 1
            || continuation_account_changed;
        let session_purified = sticky_switched
            || resuming_gemini_stand_in
            || (!resumes_codex_owner && acquired.sticky_generation > 1)
            || acquired.reset_generation > 0;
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

        let gemini_host_profile = (node.node_type == NodeType::GeminiEnv)
            .then(|| {
                self.fleet_store()
                    .gemini_host_profile(node.node_key.as_str())
            })
            .flatten();
        let virtual_cwd = vm_rec.as_ref().and_then(|v| v.virtual_cwd.clone());
        let slot_os_family = vm_rec
            .as_ref()
            .and_then(|v| {
                v.slot_os_family
                    .clone()
                    .or_else(|| v.is_kvm.then_some(CompactString::const_new("linux")))
            })
            .or_else(|| {
                gemini_host_profile
                    .as_ref()
                    .and_then(|p| p.slot_os_family.clone())
            });
        let effective_work_root = vm_rec
            .as_ref()
            .and_then(|v| v.slot_work_root.clone())
            .or_else(|| {
                gemini_host_profile
                    .as_ref()
                    .and_then(|p| p.slot_work_root.clone())
            });
        let slot_guest_home = vm_rec
            .as_ref()
            .and_then(|v| v.slot_guest_home.clone())
            .or_else(|| {
                gemini_host_profile
                    .as_ref()
                    .and_then(|p| p.slot_guest_home.clone())
            })
            .or_else(|| {
                // Production Linux bwrap `gemini-host.py` sandboxes run with `HOME=/home/agy`
                // even when no `vms/*.json` or host profile snapshot is present.
                (target_channel == TargetChannel::GeminiCrag
                    && effective_work_root.is_none()
                    && virtual_cwd.is_none()
                    && slot_os_family
                        .as_deref()
                        .is_none_or(|os| os.eq_ignore_ascii_case("linux")))
                .then(|| "/home/agy".to_owned())
            });
        let crag_memory_aligns_to_caller_cwd = vm_rec.as_ref().is_some_and(|v| {
            super::request_prep::vm_supports_caller_cwd_memory_align(self.engine(), v)
        });
        let crag_caller_paths_verbatim = vm_rec.as_ref().is_some_and(|v| {
            super::request_prep::vm_supports_caller_paths_verbatim(self.engine(), v)
        });
        let resolved_service_tier_policy = if matches!(
            target_channel,
            TargetChannel::CodexOAuth
                | TargetChannel::Siwc
                | TargetChannel::ApiDirect(
                    WireProtocol::OpenAiResponses | WireProtocol::OpenAiChat
                )
        ) {
            match acquired.prompt_policy.service_tier_policy {
                scheduler_proto::ServiceTierPolicy::FollowClient => {
                    gateway_ir::PoolServiceTierPolicy::FollowClient
                }
                scheduler_proto::ServiceTierPolicy::ForceFast => {
                    gateway_ir::PoolServiceTierPolicy::ForceFast
                }
                scheduler_proto::ServiceTierPolicy::ForceStandard => {
                    gateway_ir::PoolServiceTierPolicy::ForceStandard
                }
            }
        } else {
            gateway_ir::PoolServiceTierPolicy::FollowClient
        };
        let api_model_override = if matches!(target_channel, TargetChannel::ApiDirect(_)) {
            ep_rec.as_ref().map(|ep| {
                let explicit_pool =
                    !super::resolve_upstream_pool(ep, facts.requested_model.as_str()).is_empty();
                let selected = self
                    .api_direct_client()
                    .select_upstream_model(ep, facts.requested_model.as_str());
                let normalized = if target_channel
                    == TargetChannel::ApiDirect(WireProtocol::Anthropic)
                    && !explicit_pool
                {
                    gateway_proto::normalize_claude_dotted_model_alias(&selected).into_owned()
                } else if matches!(
                    target_channel,
                    TargetChannel::ApiDirect(
                        WireProtocol::OpenAiResponses | WireProtocol::OpenAiChat
                    )
                ) && (resolved_service_tier_policy
                    == gateway_ir::PoolServiceTierPolicy::ForceStandard
                    || (!explicit_pool
                        && resolved_service_tier_policy
                            == gateway_ir::PoolServiceTierPolicy::ForceFast))
                {
                    let base = gateway_platform::codex_oauth::resolve_codex_fast_alias(&selected).0;
                    if base != selected && !explicit_pool {
                        self.api_direct_client().select_upstream_model(ep, &base)
                    } else {
                        base
                    }
                } else {
                    selected
                };
                CompactString::from(normalized)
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
            slot_guest_home,
            crag_memory_aligns_to_caller_cwd,
            crag_caller_paths_verbatim,
            home_path_unify: home_path_unify
                && !target_channel.is_api_direct()
                && target_channel != TargetChannel::GoogleAiPlan,
            persona_preset: resolved_persona_preset,
            model_override: api_model_override.map(|s| s.to_string()).or_else(|| {
                matches!(
                    target_channel,
                    TargetChannel::CodexOAuth | TargetChannel::Siwc
                )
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
            thinking_signature_replace_override: if acquired.prompt_policy.mode
                == scheduler_proto::SystemPromptMode::ZeroInject
            {
                match acquired.prompt_policy.thinking_signature_replace_mode {
                    scheduler_proto::ThinkingSignatureReplaceMode::On => Some(true),
                    scheduler_proto::ThinkingSignatureReplaceMode::Off => Some(false),
                    scheduler_proto::ThinkingSignatureReplaceMode::Inherit => None,
                }
            } else {
                None
            },
            service_tier_policy: resolved_service_tier_policy,
            service_tier_priority_supported: None,
            service_tier_fallback_reason: None,
            ciphertext_scope: ciphertext_scope.clone(),
        };
        let mut slot_ctx = slot_ctx;
        if let Some(model) = jev_downgrade_model {
            slot_ctx.model_override = Some(model.to_owned());
        }
        if slot_ctx.service_tier_policy == gateway_ir::PoolServiceTierPolicy::ForceFast {
            let effective_model = slot_ctx
                .model_override
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(facts.requested_model.as_str());
            let priority_supported = self
                .gpt_priority_supported
                .get()
                .and_then(|resolver| resolver(effective_model))
                .or_else(|| {
                    gpt_model_policy
                        .and_then(|p| model_supports_priority_in_gpt_policy(p, effective_model))
                });
            if priority_supported == Some(false) {
                slot_ctx.service_tier_priority_supported = Some(false);
                slot_ctx.service_tier_fallback_reason =
                    Some(CompactString::const_new("model_unsupported"));
            } else {
                let scope = if !slot_ctx.slot_id.is_empty() {
                    slot_ctx.slot_id.as_str()
                } else if target_channel.is_api_direct() {
                    "openai_api_direct"
                } else {
                    "codex_vm"
                };
                let base_model =
                    gateway_platform::codex_oauth::resolve_codex_fast_alias(effective_model).0;
                if self.unfit_cache().is_unfit(
                    &gateway_platform::UnfitFeatureKey::UnsupportedField {
                        target_scope: CompactString::new(scope),
                        model: CompactString::new(base_model),
                        field_name: CompactString::const_new("service_tier:priority"),
                    },
                ) {
                    slot_ctx.service_tier_priority_supported = Some(false);
                    slot_ctx.service_tier_fallback_reason = Some(CompactString::const_new(
                        if target_channel.is_api_direct() {
                            "endpoint_unsupported"
                        } else {
                            "account_unsupported"
                        },
                    ));
                }
            }
        }
        AssembledAttemptSlotContext {
            sticky_switched,
            session_purified,
            stable_epoch_generation,
            attempt_outbound_epoch,
            is_official_aux,
            slot_ctx,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn normalize_and_materialize_request(
        &self,
        parsed_inbound: &ParsedInbound,
        target_channel: TargetChannel,
        headers: &HeaderMap,
        previous_metadata: Option<&super::session_stores::ResponseMetadata>,
        materialize_images_cfg: bool,
        deadline: Instant,
        eff_deadline_ms: u64,
        translation_scope: crate::prompt_translation::PromptTranslationScope<'_>,
        native_redactor: &NativeRedactor,
        redaction_enabled: bool,
        reply_injection: &mut Option<std::sync::Arc<dyn crate::prompt_translation::ReplyInjection>>,
        reply_filter: Option<crate::prompt_translation::OwnedFilter>,
        record_inbound_sig_stats: bool,
    ) -> Result<Arc<NormalizedFlatRequest>, Step2NormalizeAbort> {
        let mut parsed = parsed_inbound
            .parse_owned(headers)
            .map_err(Step2NormalizeAbort::ParseError)?;
        // The admission queue can outlive a cache entry. Verify ownership on
        // the exact snapshot we expand, including a miss followed by a fill.
        if !self
            .previous_responses()
            .expand_if(&mut parsed, |metadata| Some(metadata) == previous_metadata)
        {
            parsed.after_parse();
        }
        if parsed.facts.inbound_proto == WireProtocol::Anthropic
            && let Some(cipher) = self.thinking_sig_cipher()
            && cipher.is_enabled()
        {
            decrypt_inbound_anthropic_signatures(
                &mut parsed,
                cipher.as_ref(),
                record_inbound_sig_stats,
            );
        }
        if matches!(
            target_channel,
            TargetChannel::GeminiCrag
                | TargetChannel::GoogleAiPlan
                | TargetChannel::ApiDirect(WireProtocol::Gemini)
        ) {
            gateway_proto::wire::validate_inline_pdf_request(&mut parsed)
                .map_err(Step2NormalizeAbort::ParseError)?;
        }
        // Step 2b: the `claude-translation` plugin may rewrite the current user turn. It runs before
        // the image fetch so neither waits on the other, and inside the gateway's own deadline.
        // When the slot's native redaction is on, the redactor stays between the plugin and its
        // provider: text it would mask never leaves the box (the plugin then follows its own
        // failure policy).
        let redaction_filter =
            redaction_enabled.then_some(move |text: &str| native_redactor.would_redact(text));
        let outcome = crate::prompt_translation::translate_prompt(
            self.prompt_translator(),
            &mut parsed,
            translation_scope,
            crate::prompt_translation::PromptTranslationBudget {
                deadline,
                total_ms: eff_deadline_ms,
            },
            redaction_filter
                .as_ref()
                .map(|f| f as &(dyn Fn(&str) -> bool + Send + Sync)),
            reply_filter,
        )
        .await
        .map_err(Step2NormalizeAbort::Translation)?;
        // 无论本轮请求是否改写，流式与非流式响应都沿用引擎给出的句柄。
        *reply_injection = outcome.into_reply();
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

    pub(super) fn build_unified_acquire_request(
        &self,
        acq: &AcquireRequestBuildCtx<'_>,
        attempt_no: u32,
        mut excluded: Vec<NodeKey>,
        transient_tried: Vec<NodeKey>,
        runtime_model_gated: &[NodeKey],
        disable_queue: bool,
    ) -> AcquireRequest {
        let (pool_binding_mode, default_pool_id, allowed_pool_ids) = acq
            .ctx
            .api_key
            .resolve_scheduler_pool_scope(acq.origin_pool_id);
        let mut allowed_node_keys: Vec<NodeKey> = if acq.ctx.api_key.has_resource_scope()
            || acq.panel_diagnostics
            || pool_binding_mode == PoolBindingMode::StrictPool
            || !allowed_pool_ids.is_empty()
        {
            // Pool-bound keys authorize membership via the resolved pool; never intersect stale allowed_vms.
            Vec::new()
        } else {
            resolve_legacy_allowed_node_keys_for_request(
                &acq.ctx.api_key,
                acq.model_family,
                Some(acq.inbound_proto),
                Some(acq.facts.requested_model.as_str()),
                self.fleet_store().as_ref(),
            )
        };
        if acq.pinned_node_key.is_none() {
            if let Some(owner) = acq.codex_slot_pin {
                if allowed_node_keys.is_empty() {
                    allowed_node_keys.push(owner.clone());
                } else if allowed_node_keys.contains(owner) {
                    allowed_node_keys.retain(|nk| nk == owner);
                } else {
                    allowed_node_keys = vec![CompactString::const_new(
                        gateway_store::NO_ELIGIBLE_NODE_SENTINEL,
                    )];
                }
            }
        }
        let (sched_owner_id, strict_tenant_only) = acq
            .ctx
            .api_key
            .resolve_scheduler_owner_scope(acq.panel_diagnostics);
        let mut allowed_models = acq
            .ctx
            .api_key
            .effective_scheduler_allowed_models(acq.sched_model);
        if acq.sched_model != acq.facts.requested_model.as_str()
            && acq.ctx.api_key.allows_model(&acq.facts.requested_model)
            && !allowed_models.is_empty()
            && !allowed_models
                .iter()
                .any(|m| m.as_str() == "*" || m.eq_ignore_ascii_case(acq.sched_model))
        {
            allowed_models.push(CompactString::from(acq.sched_model));
        }
        let lower_model = acq.facts.requested_model.to_ascii_lowercase();
        let now_ms = self.engine().now_ms();
        if acq.model_family == ModelFamily::Openai
            && siwc_request_requires_ordinary_codex(
                acq.inbound_body_json,
                acq.input_audio,
                acq.previous_response_expanded,
            )
        {
            for vm in self.fleet_store().list_vms() {
                if vm.siwc_present
                    && !vm.codex_credential_present
                    && !excluded.contains(&vm.node_key)
                {
                    excluded.push(vm.node_key.clone());
                }
            }
        }
        let mut model_gated_node_keys = collect_model_gated_nodes_for_request(
            self.fleet_store().as_ref(),
            acq.sched_model,
            acq.pinned_node_key,
            acq.model_family,
            now_ms,
        );
        for nk in runtime_model_gated {
            if !model_gated_node_keys.contains(nk) {
                model_gated_node_keys.push(nk.clone());
            }
        }
        for nk in &model_gated_node_keys {
            if acq.pinned_node_key != Some(nk) && !excluded.contains(nk) {
                excluded.push(nk.clone());
            }
        }
        if acq.exclude_gemini_accounts {
            for n in &self.engine().config_snapshot().raw.nodes {
                if n.node_type == NodeType::GeminiEnv && !excluded.contains(&n.node_key) {
                    excluded.push(n.node_key.clone());
                }
            }
        }
        // Google AI Plan / dual-transport candidate filtering:
        // - Standalone `GoogleAiPlanOnly`: only GeminiEnv accounts with ready Google AI Plan OAuth credentials.
        // - Explicit `CragGeminiOnly`: exclude standalone-only Google AI Plan accounts.
        // - Normal routes: exclude standalone-only or strict `google_ai_plan` accounts when the
        //   requested model is outside the 4-model catalog or Google AI Plan OAuth is not ready.
        if let Some(gap) = acq.gap_client {
            let gap_store = gap.store();
            let model_in_gap_catalog = is_google_ai_plan_model(acq.facts.requested_model.as_str());
            let snap = self.engine().config_snapshot();
            let snap_nodes = &snap.raw.nodes;
            for n in snap_nodes {
                if acq.pinned_node_key == Some(&n.node_key) {
                    continue;
                }
                let should_exclude = match acq.gemini_transport_override {
                    Some(GeminiTransportOverride::GoogleAiPlanOnly) => {
                        n.node_type != NodeType::GeminiEnv
                            || !gap_store.is_account_ready(n.node_id.as_str())
                    }
                    Some(GeminiTransportOverride::CragGeminiOnly) => {
                        n.node_type == NodeType::GeminiEnv
                            && (gap_store.is_standalone_env(n.node_id.as_str())
                                || self.engine().is_node_crag_unavailable(n.node_key.as_str())
                                || is_model_only_from_overlay(
                                    &snap,
                                    n.node_key.as_str(),
                                    acq.facts.requested_model.as_str(),
                                    acq.gap_canonical_model,
                                ))
                    }
                    None => {
                        if n.node_type == NodeType::GeminiEnv {
                            let eid = n.node_id.as_str();
                            let is_standalone = gap_store.is_standalone_env(eid);
                            let strict_gap = gap_store.get_transport_mode(eid)
                                == GoogleAiPlanTransportMode::GoogleAiPlan;
                            if is_standalone || strict_gap {
                                !model_in_gap_catalog || !gap_store.is_account_ready(eid)
                            } else {
                                let (planned_ch, _) = resolve_gemini_target_channel_plan(
                                    eid,
                                    acq.facts.requested_model.as_str(),
                                    None,
                                    Some(gap.as_ref()),
                                    acq.gap_config,
                                );
                                planned_ch == TargetChannel::GeminiCrag
                                    && (self.engine().is_node_crag_unavailable(n.node_key.as_str())
                                        || is_model_only_from_overlay(
                                            &snap,
                                            n.node_key.as_str(),
                                            acq.facts.requested_model.as_str(),
                                            acq.gap_canonical_model,
                                        ))
                            }
                        } else {
                            false
                        }
                    }
                };
                if should_exclude && !excluded.contains(&n.node_key) {
                    excluded.push(n.node_key.clone());
                }
            }
        }
        // Codex compaction snapshots (foreground or async V2 background) have no state
        // dependency on the in-flight main turn; FIFO-serializing them stalls the whole
        // conversation for the compaction duration (#4181).
        let is_codex_compaction = acq.model_family == ModelFamily::Openai
            && !acq.has_previous_response_id
            && is_codex_compaction_request(&acq.ctx.headers, acq.inbound_body_json);
        let skip_session_gate = acq.panel_diagnostics
            || acq.is_ephemeral_probe
            || !acq.has_stable_scheduler_session
            || acq.codex_skip_session_gate
            || acq.derived_skip_session_gate
            || is_codex_compaction;
        let (anthropic_is_large_cold, anthropic_uncached_tokens) = acq
            .anthropic_prompt_risk
            .map(|risk| risk.for_attempt(attempt_no))
            .unwrap_or((false, None));
        let mut req = AcquireRequest {
            request_id: acq.scheduler_request_id.clone(),
            attempt_no,
            controller_epoch: self.config().controller_epoch.clone(),
            min_config_version: self.config().min_config_version,
            origin_pool_id: acq.origin_pool_id.clone(),
            jev_downgrade_pool_id: acq.jev_downgrade_pool_id.cloned(),
            api_key_scope: ApiKeyScope {
                resource_routes: Vec::new(),
                image_model_ids: None,
                api_key_id: acq.ctx.api_key.id.clone(),
                pool_binding_mode,
                default_pool_id,
                allowed_pool_ids,
                allowed_models,
                owner_id: sched_owner_id,
                strict_tenant_only,
                allowed_node_keys,
            },
            model: CompactString::from(acq.sched_model),
            input_audio: acq.input_audio,
            model_family: acq.model_family,
            protocol: CompactString::from(acq.inbound_proto.as_str()),
            // On failover `switch_to` (`attempt_no > 1`), clear sticky `machine_id` so a bad/full
            // machine affinity never pins retries onto the failing node!
            machine_id: if attempt_no > 1 {
                None
            } else {
                acq.machine_id.cloned()
            },
            session_id: acq.session_id.clone(),
            legacy_session_id: acq.effective_legacy_session_id.cloned(),
            session_id_source: acq.effective_session_id_source.cloned(),
            raw_session_id: acq.raw_session_id.map(Into::into),
            parent_session_id: acq.effective_parent_session_id.cloned(),
            is_ephemeral_probe: acq.is_ephemeral_probe
                || acq.panel_diagnostics
                    && acq
                        .pinned_node_key
                        .as_ref()
                        .is_some_and(|key| self.engine().uses_gemini_model_test(key)),
            no_queue: disable_queue,
            is_admin_diagnostic: acq.panel_diagnostics,
            pin_node_key: acq.pinned_node_key.cloned(),
            exclude_nodes: excluded,
            transient_tried_nodes: transient_tried,
            keep_pin_on_model_gate: acq.keep_pin_on_model_gate,
            model_gated_node_keys,
            skip_session_gate,
            session_affinity_first: acq.session_affinity_first,
            continuing_node_keys: Vec::new(),
            quota_group: acq.gemini_quota_group.cloned(),
            is_large_cold: anthropic_is_large_cold,
            estimated_uncached_tokens: anthropic_uncached_tokens,
            verified_quota_read: acq.quota_turn.and_then(|turn| turn.read.clone()),
            is_tool_continuation: acq.is_tool_continuation,
            has_trailing_tool_results: acq.has_trailing_tool_results,
            codex_response_node: acq.codex_response_node.cloned(),
            self_contained_responses: !skip_session_gate
                && acq.model_family == ModelFamily::Openai
                && acq.inbound_proto == WireProtocol::OpenAiResponses
                && !acq.has_previous_response_id
                && !acq.is_tool_continuation
                && acq.codex_slot_pin.is_none()
                && !acq.ctx.headers.contains_key("x-codex-turn-state")
                && self_contained_responses_history(acq.inbound_body_json),
            // Matches `isFableModel` in `src/lib/pool/upstream-error-policy.mjs:208` (`cc_native.rs:939`):
            // never misclassify `claude-opus-*` as Max-only Fable!
            is_fable_model: lower_model.contains("fable") || lower_model.contains("mythos"),
            model_group: acq.gemini_model_group.map(ToString::to_string),
            bypass_model_group_quota: acq.panel_diagnostics && acq.pinned_node_key.is_some(),
            max_wait_ms: Some(
                acq.deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis()
                    .min(u64::MAX as u128) as u64,
            ),
            requested_image_count: 0,
        };
        let overlay = self
            .fleet_store()
            .scope_overlay()
            .and_then(|ext| ext.resolve(&acq.ctx.api_key, &self.engine().config_snapshot().raw));
        if let Some(overlay) = overlay {
            overlay.narrow(&mut req.api_key_scope);
        }
        if acq.ctx.api_key.has_resource_scope() {
            let snapshot = self.engine().config_snapshot();
            // A trusted account pool cannot move an existing file or Response to another slot.
            if let (Some(pin), Some(pool)) = (
                acq.codex_slot_pin,
                acq.jev_downgrade_pool_id
                    .and_then(|id| snapshot.get_pool(id)),
            ) {
                req.exclude_nodes.extend(
                    pool.members
                        .iter()
                        .filter(|m| m.node_key != *pin)
                        .map(|m| m.node_key.clone()),
                );
            }
            let requested = acq
                .ctx
                .headers
                .get("x-vm2api-pool")
                .and_then(|v| v.to_str().ok());
            let routes = acq.ctx.api_key.resource_routes(
                &snapshot.raw,
                requested,
                Some(acq.model_family),
                acq.gemini_transport_override == Some(GeminiTransportOverride::GoogleAiPlanOnly),
            );
            (req.origin_pool_id, req.api_key_scope) = acq
                .ctx
                .api_key
                .resource_scheduler_scope(routes, req.api_key_scope);
        }
        req.continuing_node_keys = resolve_continuing_node_keys_for_family(
            self.engine(),
            acq.has_stable_scheduler_session,
            &req,
        );
        req
    }
}

pub(super) fn request_contains_input_audio(body: &Value, protocol: WireProtocol) -> bool {
    let items = match protocol {
        WireProtocol::OpenAiResponses => body.get("input"),
        WireProtocol::OpenAiChat => body.get("messages"),
        _ => return false,
    };
    let audio = |part: &Value| {
        matches!(
            part.get("type").and_then(Value::as_str),
            Some("input_audio" | "audio_url" | "audio")
        )
    };
    items.and_then(Value::as_array).is_some_and(|items| {
        items.iter().any(|item| {
            audio(item)
                || (matches!(
                    item.get("type").and_then(Value::as_str),
                    None | Some("message")
                ) && item
                    .get("content")
                    .and_then(Value::as_array)
                    .is_some_and(|parts| parts.iter().any(audio)))
        })
    })
}

fn mark_sig_untrusted(block: &mut gateway_ir::FlatBlock, readonly_protected: &mut bool) {
    match block {
        gateway_ir::FlatBlock::Thinking {
            signature: Some(sig),
            ..
        } => {
            sig.proto = gateway_ir::VendorProto::Anthropic;
            sig.origin_account_id = Some(CompactString::const_new(
                gateway_proto::wire::anthropic::REJECTED_THINKING_SIG_OWNER,
            ));
            sig.raw_signature =
                gateway_proto::wire::anthropic::REJECTED_THINKING_SIG_RAW.to_owned();
        }
        gateway_ir::FlatBlock::Text { signature, .. }
        | gateway_ir::FlatBlock::ToolCall { signature, .. } => {
            *signature = None;
            *readonly_protected = block.has_readonly_asset();
        }
        _ => {}
    }
}

fn decrypt_inbound_anthropic_signatures(
    parsed: &mut NormalizedFlatRequest,
    cipher: &gateway_proto::thinking_sig_cipher::ThinkingSigCipher,
    record_stats: bool,
) {
    let strip_unencrypted = cipher.strip_unencrypted_inbound();
    let mut thinking_blocks = 0u64;
    let mut encrypted_sigs = 0u64;
    let mut plaintext_sigs = 0u64;

    for item in &mut parsed.items {
        let is_opaque = matches!(
            &item.block,
            gateway_ir::FlatBlock::Thinking {
                sealed: Some(gateway_ir::SealedBlob::Opaque { .. }),
                ..
            }
        );
        if matches!(&item.block, gateway_ir::FlatBlock::Thinking { .. }) && !is_opaque {
            thinking_blocks = thinking_blocks.saturating_add(1);
        }

        // Defensively unwrap or strip any `v2sig1.` value inside Anthropic opaque payloads.
        if let gateway_ir::FlatBlock::Thinking {
            sealed:
                Some(gateway_ir::SealedBlob::Opaque {
                    proto: gateway_ir::VendorProto::Anthropic,
                    payload,
                }),
            ..
        } = &mut item.block
        {
            if let Some(obj) = payload.as_object_mut()
                && let Some(sig_str) = obj
                    .get("signature")
                    .and_then(Value::as_str)
                    .filter(|s| {
                        gateway_proto::thinking_sig_cipher::ThinkingSigCipher::is_envelope(s)
                    })
                    .map(str::to_owned)
            {
                if record_stats {
                    encrypted_sigs = encrypted_sigs.saturating_add(1);
                }
                match cipher.decrypt_inbound(&sig_str) {
                    Ok(dec) => {
                        obj.insert("signature".to_owned(), Value::String(dec.raw_signature));
                    }
                    Err(_) => {
                        obj.remove("signature");
                    }
                }
            }
            continue;
        }

        let sig_action = match &item.block {
            gateway_ir::FlatBlock::Thinking {
                signature: Some(sig),
                ..
            }
            | gateway_ir::FlatBlock::Text {
                signature: Some(sig),
                ..
            }
            | gateway_ir::FlatBlock::ToolCall {
                signature: Some(sig),
                ..
            } if !sig.raw_signature.is_empty() => {
                if gateway_proto::thinking_sig_cipher::ThinkingSigCipher::is_envelope(
                    &sig.raw_signature,
                ) {
                    Some((true, sig.raw_signature.clone()))
                } else {
                    Some((false, String::new()))
                }
            }
            _ => None,
        };
        let Some((is_env, env_str)) = sig_action else {
            continue;
        };
        if is_env {
            if record_stats {
                encrypted_sigs = encrypted_sigs.saturating_add(1);
            }
            match cipher.decrypt_inbound(&env_str) {
                Ok(dec) => {
                    let restored_owner = match dec.proto {
                        gateway_ir::VendorProto::Gemini => {
                            let existing =
                                gateway_proto::wire::gemini::lookup_gemini_signature_owner(
                                    &dec.raw_signature,
                                );
                            if existing.is_none()
                                && let Some(ref acct) = dec.origin_account_id
                            {
                                gateway_proto::wire::gemini::record_gemini_signature_owner(
                                    &dec.raw_signature,
                                    acct.as_str(),
                                );
                            }
                            dec.origin_account_id.clone().or(existing)
                        }
                        _ => {
                            let existing =
                                gateway_proto::wire::anthropic::lookup_anthropic_signature_owner(
                                    &dec.raw_signature,
                                );
                            if existing.as_deref()
                                == Some(gateway_proto::wire::anthropic::FOREIGN_ANTHROPIC_SIG_OWNER)
                            {
                                existing
                            } else {
                                if existing.is_none()
                                    && let Some(ref acct) = dec.origin_account_id
                                {
                                    gateway_proto::wire::anthropic::record_anthropic_signature_owner(
                                        &dec.raw_signature,
                                        acct.as_str(),
                                    );
                                }
                                dec.origin_account_id.clone().or(existing)
                            }
                        }
                    };
                    match &mut item.block {
                        gateway_ir::FlatBlock::Thinking {
                            signature: Some(sig),
                            ..
                        }
                        | gateway_ir::FlatBlock::Text {
                            signature: Some(sig),
                            ..
                        }
                        | gateway_ir::FlatBlock::ToolCall {
                            signature: Some(sig),
                            ..
                        } => {
                            sig.proto = dec.proto;
                            sig.origin_account_id = restored_owner;
                            sig.raw_signature = dec.raw_signature;
                        }
                        _ => {}
                    }
                }
                Err(_) => {
                    mark_sig_untrusted(&mut item.block, &mut item.readonly_protected);
                }
            }
        } else {
            if record_stats {
                plaintext_sigs = plaintext_sigs.saturating_add(1);
                cipher.record_plaintext_disposition(strip_unencrypted);
            }
            if strip_unencrypted {
                mark_sig_untrusted(&mut item.block, &mut item.readonly_protected);
            }
        }
    }

    if record_stats {
        cipher.record_inbound_scan(thinking_blocks, encrypted_sigs, plaintext_sigs);
    }
}
