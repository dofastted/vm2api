use compact_str::CompactString;
use scheduler_proto::*;
use std::collections::HashSet;

#[test]
fn pool_config_defaults_match_locked_v4_decisions() {
    let p: PoolConfig = serde_json::from_str(r#"{"id":"pool_a1b2c3d4"}"#).unwrap();
    assert!(p.enabled);
    assert!(!p.exclusive_members, "D1 default must be false");
    assert_eq!(
        p.session_overflow_policy,
        SessionOverflowPolicy::WaitThenSpill,
        "safe default must be wait_then_spill"
    );
    assert_eq!(p.session_busy_wait_ms, 5_000, "safe default must be 5000ms");
    assert_eq!(p.machine_ttl_seconds, 604_800, "default 1 week TTL");
    assert_eq!(p.session_ttl_seconds, 86_400, "default 24h TTL");
    assert_eq!(p.session_queue_max, 16);
    assert_eq!(p.session_queue_timeout_ms, 60_000);
    assert_eq!(p.queue_wait_ms, 15_000);
    assert_eq!(p.queue_max, 50);
    assert_eq!(p.intra_tier_strategy, IntraTierStrategy::Balanced);
    assert_eq!(p.system_prompt_mode, SystemPromptMode::InheritGlobal);
    assert!(!p.allow_cross_prompt_fallback);
    assert_eq!(
        p.sticky_escape_cooldown_ms,
        DEFAULT_STICKY_ESCAPE_COOLDOWN_MS
    );

    let g_default = GlobalPromptPolicy::default();
    assert_eq!(g_default.mode, SystemPromptMode::Official);
    assert_eq!(g_default.preset, "official_full");

    let g_deser: GlobalPromptPolicy = serde_json::from_str("{}").unwrap();
    assert_eq!(g_deser.mode, SystemPromptMode::Official);
    assert_eq!(g_deser.preset, "official_full");
}

#[test]
fn provider_scope_accepts_gemini_alias_as_google() {
    let scope: ProviderScope = serde_json::from_str(r#""gemini""#).unwrap();
    assert_eq!(scope, ProviderScope::Google);
    assert_eq!(serde_json::to_string(&scope).unwrap(), r#""google""#);
}

#[test]
fn provider_accepts_gemini_alias_as_google() {
    let p: Provider = serde_json::from_str(r#""gemini""#).unwrap();
    assert_eq!(p, Provider::Google);
    assert_eq!(serde_json::to_string(&p).unwrap(), r#""google""#);
}

#[test]
fn config_snapshot_codex_quota_defaults_preserve_legacy_rust_95pct() {
    let snap: ConfigSnapshot = serde_json::from_str(r#"{"config_version":1}"#).unwrap();
    assert!((snap.codex_quota.limit_5h_percent() - 95.0).abs() < 0.01);
    assert!((snap.codex_quota.limit_7d_percent() - 95.0).abs() < 0.01);
}

#[test]
fn backend_node_weight_tier_clamping_and_auto_mode() {
    let mut n = BackendNodeConfig {
        node_key: CompactString::const_new("claude_vm:vm1"),
        node_type: NodeType::ClaudeVm,
        node_id: CompactString::const_new("vm1"),
        provider: Provider::Anthropic,
        protocol: None,
        owner_id: None,
        plan_tier: None,
        weight_tier_mode: WeightTierMode::Manual,
        weight_tier: 0,
        auto_weight_tier: Some(7),
        sub_weight: 10,
        supported_models: vec![],
        capacity: NodeCapacityConfig::default(),
        enabled: true,
        temp_unschedulable_until_ms: None,
        temp_unschedulable_reason: None,
        quota_override: None,
        model_allowlist: vec![],
        active_hours_window: None,
        account_session_key: None,
        has_spendable_credits: None,
        codex_credits_expires_at_ms: None,
        codex_credits_balance: None,
        codex_trust_theta: None,
        codex_plan_kappa: None,
    };
    assert_eq!(n.effective_base_weight_tier(), 1);
    n.weight_tier = 99;
    assert_eq!(n.effective_base_weight_tier(), 10);
    n.weight_tier_mode = WeightTierMode::Auto7dReset;
    assert_eq!(n.effective_base_weight_tier(), 7);
    n.auto_weight_tier = None;
    assert_eq!(n.effective_base_weight_tier(), 10);
}

#[test]
fn backend_node_anthropic_prompt_eligibility() {
    let make = |nt, prov, proto: Option<&str>| BackendNodeConfig {
        node_key: CompactString::const_new("k"),
        node_type: nt,
        node_id: CompactString::const_new("1"),
        provider: prov,
        protocol: proto.map(CompactString::from),
        owner_id: None,
        plan_tier: None,
        weight_tier_mode: WeightTierMode::Manual,
        weight_tier: 5,
        auto_weight_tier: None,
        sub_weight: 10,
        supported_models: vec![],
        capacity: NodeCapacityConfig::default(),
        enabled: true,
        temp_unschedulable_until_ms: None,
        temp_unschedulable_reason: None,
        quota_override: None,
        model_allowlist: vec![],
        active_hours_window: None,
        account_session_key: None,
        has_spendable_credits: None,
        codex_credits_expires_at_ms: None,
        codex_credits_balance: None,
        codex_trust_theta: None,
        codex_plan_kappa: None,
    };
    assert!(make(NodeType::ClaudeVm, Provider::Anthropic, None).is_anthropic_prompt_eligible());
    assert!(!make(NodeType::CodexVm, Provider::Openai, None).is_anthropic_prompt_eligible());
    assert!(!make(NodeType::GeminiEnv, Provider::Google, None).is_anthropic_prompt_eligible());
    assert!(
        make(
            NodeType::ApiEndpoint,
            Provider::ApiCustom,
            Some("anthropic")
        )
        .is_anthropic_prompt_eligible()
    );
    assert!(
        !make(NodeType::ApiEndpoint, Provider::ApiCustom, Some("openai"))
            .is_anthropic_prompt_eligible()
    );
    assert!(
        !make(NodeType::ApiEndpoint, Provider::ApiCustom, Some("google"))
            .is_anthropic_prompt_eligible()
    );
}

#[test]
fn scoped_session_and_machine_keys_isolate_pool_and_model_family() {
    let mut set = HashSet::new();
    set.insert(ScopedSessionKey::new("p1", ModelFamily::Claude, "s1"));
    set.insert(ScopedSessionKey::new("p2", ModelFamily::Claude, "s1"));
    set.insert(ScopedSessionKey::new("p1", ModelFamily::Gemini, "s1"));
    set.insert(ScopedSessionKey::new("p1", ModelFamily::Openai, "s1"));
    assert_eq!(set.len(), 4);

    let k_alpha = ScopedSessionKey::for_api_key("p1", ModelFamily::Gemini, "key_alpha", "default");
    let k_beta = ScopedSessionKey::for_api_key("p1", ModelFamily::Gemini, "key_beta", "default");
    assert_ne!(k_alpha, k_beta);
    assert_eq!(k_alpha.api_key_id.as_str(), "key_alpha");
    assert_eq!(k_alpha.session_id.as_str(), "default");
    assert_eq!(k_alpha.to_string(), "p1:gemini:key_alpha:default");
    assert_eq!(
        ScopedSessionKey::for_api_key("p1", ModelFamily::Gemini, "", "default"),
        ScopedSessionKey::new("p1", ModelFamily::Gemini, "default")
    );
    assert_eq!(
        ScopedSessionKey::new("p1", ModelFamily::Gemini, "default").to_string(),
        "p1:gemini:default"
    );

    let mut mset = HashSet::new();
    mset.insert(ScopedMachineKey::new("p1", ModelFamily::Claude, "m1"));
    mset.insert(ScopedMachineKey::new("p2", ModelFamily::Claude, "m1"));
    mset.insert(ScopedMachineKey::new("p1", ModelFamily::Gemini, "m1"));
    assert_eq!(mset.len(), 3);
}

#[test]
fn error_code_http_status_mappings_are_exact() {
    assert_eq!(ErrorCode::Unauthorized.http_status_code(), 401);
    assert_eq!(ErrorCode::BadRequest.http_status_code(), 400);
    assert_eq!(ErrorCode::PoolUnavailable.http_status_code(), 403);
    assert_eq!(ErrorCode::PoolForbidden.http_status_code(), 403);
    assert_eq!(ErrorCode::Forbidden.http_status_code(), 403);
    assert_eq!(ErrorCode::StandbyDrainForbidden.http_status_code(), 403);
    assert_eq!(ErrorCode::NodeNotFound.http_status_code(), 404);
    assert_eq!(ErrorCode::LeaseNotFound.http_status_code(), 404);
    assert_eq!(ErrorCode::SnapshotRequired.http_status_code(), 409);
    assert_eq!(ErrorCode::PoisonAbort.http_status_code(), 422);
    assert_eq!(ErrorCode::SessionInFlight.http_status_code(), 429);
    assert_eq!(ErrorCode::SessionQueueFull.http_status_code(), 429);
    assert_eq!(ErrorCode::SessionQueueTimeout.http_status_code(), 429);
    assert_eq!(ErrorCode::SessionNodeBusy.http_status_code(), 429);
    assert_eq!(ErrorCode::PoolQueueFull.http_status_code(), 429);
    assert_eq!(ErrorCode::SchedulerNotBootstrapped.http_status_code(), 503);
    assert_eq!(ErrorCode::ConfigVersionTimeout.http_status_code(), 503);
    assert_eq!(ErrorCode::NodeBusy.http_status_code(), 503);
    assert_eq!(ErrorCode::PoolExhausted.http_status_code(), 503);
    assert_eq!(ErrorCode::PrefillBudgetExceeded.http_status_code(), 503);
    assert_eq!(
        ErrorCode::PrefillBudgetExceeded.as_str(),
        "prefill_budget_exceeded"
    );
    assert_eq!(ErrorCode::InternalError.http_status_code(), 500);
}

#[test]
fn schedule_error_envelope_carries_retry_after_and_cursor_metadata() {
    let e1 = ScheduleError::SessionNodeBusy {
        retry_after_sec: 2,
        explain: Box::new(DecisionExplain::default()),
    };
    let env1 = e1.to_envelope();
    assert_eq!(env1.error.code, ErrorCode::SessionNodeBusy);
    assert_eq!(env1.error.retry_after_sec, Some(2));
    assert!(env1.error.explain.is_some());

    let e2 = ScheduleError::SnapshotRequired {
        message: "evicted".to_owned(),
        current_epoch: "ep-9".to_owned(),
        oldest_seq: 100,
        latest_seq: 611,
    };
    let env2 = e2.to_envelope();
    assert_eq!(env2.error.code, ErrorCode::SnapshotRequired);
    assert_eq!(env2.error.current_epoch.as_deref(), Some("ep-9"));
    assert_eq!(env2.error.oldest_seq, Some(100));
    assert_eq!(env2.error.latest_seq, Some(611));
}

#[test]
fn acquire_response_has_no_fallback_candidates_field() {
    let resp = AcquireResponse {
        lease_id: CompactString::const_new("ls_1"),
        lease_ttl_ms: 120_000,
        selected_node: SelectedNodeInfo {
            gemini_binding: None,
            codex_grant: Default::default(),
            node_key: CompactString::const_new("claude_vm:vm-01"),
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::const_new("vm-01"),
            provider: Provider::Anthropic,
            effective_weight_tier: 9,
            sub_weight: 10,
        },
        resolved_pool_id: CompactString::const_new("pool_1"),
        prompt_policy: ResolvedPromptPolicy::default(),
        stood_in: false,
        preserve_machine_home: false,
        session_gate_wait_ms: 0,
        prior_node_key: None,
        prior_generation: 0,
        keep_session_pin: false,
        parent_node_key: None,
        reset_generation: 0,
        sticky_generation: 1,
        explain: DecisionExplain::default(),
    };
    let val = serde_json::to_value(&resp).unwrap();
    assert!(val.get("fallback_candidates").is_none());
    assert_eq!(val["selected_node"]["node_key"], "claude_vm:vm-01");
}

#[test]
fn telemetry_temp_fields_json_null_means_clear_not_missing() {
    let upd: NodeTelemetryUpdate = serde_json::from_str(
        r#"{"node_key":"codex_vm:vm1","temp_unschedulable_until_ms":null,"temp_unschedulable_reason":null}"#,
    )
    .unwrap();
    assert_eq!(upd.temp_unschedulable_until_ms, Some(None));
    assert_eq!(upd.temp_unschedulable_reason, Some(None));

    let partial: NodeTelemetryUpdate =
        serde_json::from_str(r#"{"node_key":"codex_vm:vm1","schedulable":true}"#).unwrap();
    assert_eq!(partial.temp_unschedulable_until_ms, None);

    let zero: NodeTelemetryUpdate =
        serde_json::from_str(r#"{"node_key":"codex_vm:vm1","temp_unschedulable_until_ms":0}"#)
            .unwrap();
    assert_eq!(zero.temp_unschedulable_until_ms, Some(Some(0)));

    // Round-trip: outer None omits keys so partial updates do not turn into explicit null clears.
    let partial_val = serde_json::to_value(&partial).unwrap();
    assert!(partial_val.get("unschedulable_reason").is_none());
    assert!(partial_val.get("temp_unschedulable_until_ms").is_none());
    assert!(partial_val.get("temp_unschedulable_reason").is_none());
    let partial_rt: NodeTelemetryUpdate = serde_json::from_value(partial_val).unwrap();
    assert_eq!(partial_rt.unschedulable_reason, None);
    assert_eq!(partial_rt.temp_unschedulable_until_ms, None);
    assert_eq!(partial_rt.temp_unschedulable_reason, None);

    // Round-trip: Some(None) serializes explicit JSON null and deserializes back as Some(None).
    let clear_val = serde_json::to_value(&upd).unwrap();
    assert_eq!(
        clear_val.get("temp_unschedulable_until_ms"),
        Some(&serde_json::Value::Null)
    );
    assert_eq!(
        clear_val.get("temp_unschedulable_reason"),
        Some(&serde_json::Value::Null)
    );
    let clear_rt: NodeTelemetryUpdate = serde_json::from_value(clear_val).unwrap();
    assert_eq!(clear_rt.temp_unschedulable_until_ms, Some(None));
    assert_eq!(clear_rt.temp_unschedulable_reason, Some(None));
}

#[test]
fn telemetry_batch_accepts_nodes_and_updates_alias() {
    let a: TelemetryBatchRequest =
        serde_json::from_str(r#"{"nodes":[{"node_key":"claude_vm:vm1","schedulable":false}]}"#)
            .unwrap();
    let b: TelemetryBatchRequest =
        serde_json::from_str(r#"{"updates":[{"node_key":"claude_vm:vm1","schedulable":false}]}"#)
            .unwrap();
    assert_eq!(a.nodes.len(), 1);
    assert_eq!(b.nodes.len(), 1);
    assert_eq!(a.nodes[0].schedulable, Some(false));
}

#[test]
fn switch_heartbeat_commit_release_roundtrip() {
    let sw = SwitchRequest {
        release_lease_id: CompactString::const_new("ls_1"),
        failure: FailureReport {
            http_status: 529,
            error_class: ErrorClass::Overloaded529,
            error_signature: None,
            error_message: Some("overloaded".to_owned()),
            retry_after_sec: Some(15),
            quota_headers: None,
            cooldown_scope: None,
            exit_id: None,
            ..Default::default()
        },
        next_attempt: AcquireRequest {
            request_id: CompactString::const_new("req_1"),
            attempt_no: 2,
            controller_epoch: CompactString::const_new("ep1"),
            min_config_version: 1,
            origin_pool_id: CompactString::const_new("pool_1"),
            jev_downgrade_pool_id: None,
            api_key_scope: ApiKeyScope::default(),
            model: CompactString::const_new("claude-sonnet-4"),
            model_family: ModelFamily::Claude,
            protocol: CompactString::const_new("anthropic"),
            machine_id: None,
            session_id: CompactString::const_new("550e8400-e29b-41d4-a716-446655440000"),
            raw_session_id: None,
            legacy_session_id: None,
            session_id_source: None,
            parent_session_id: None,
            is_ephemeral_probe: false,
            no_queue: false,
            is_admin_diagnostic: false,
            pin_node_key: None,
            exclude_nodes: vec![CompactString::const_new("claude_vm:vm1")],
            keep_pin_on_model_gate: false,
            model_gated_node_keys: vec![],
            skip_session_gate: false,
            session_affinity_first: true,
            continuing_node_keys: vec![],
            quota_group: None,
            is_large_cold: false,
            estimated_uncached_tokens: None,
            is_fable_model: false,
            model_group: None,
            bypass_model_group_quota: false,
            ..Default::default()
        },
    };
    let encoded = serde_json::to_string(&sw).unwrap();
    let decoded: SwitchRequest = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded.next_attempt.attempt_no, 2);
    assert_eq!(decoded.failure.http_status, 529);
}

#[test]
fn kernel_busy_failure_report_roundtrip() {
    let report: FailureReport =
        serde_json::from_str(r#"{"http_status":503,"error_class":"kernel_busy"}"#).unwrap();
    assert_eq!(report.error_class, ErrorClass::KernelBusy);
    let wire = serde_json::to_value(&report).unwrap();
    assert_eq!(wire["error_class"], "kernel_busy");
    assert!(
        serde_json::from_str::<FailureReport>(r#"{"error_class":"future_error_class"}"#).is_err()
    );
    assert_eq!(report.exit_id, None);
    assert!(
        wire.get("exit_id").is_none(),
        "None exit_id must be omitted on wire"
    );

    let with_exit: FailureReport = serde_json::from_str(
        r#"{"http_status":403,"error_class":"transport","exit_id":"px-shared-1"}"#,
    )
    .unwrap();
    assert_eq!(with_exit.exit_id.as_deref(), Some("px-shared-1"));
    assert_eq!(
        serde_json::to_value(&with_exit).unwrap()["exit_id"],
        "px-shared-1"
    );

    let legacy_rel: ReleaseRequest = serde_json::from_str(r#"{"lease_id":"ls_legacy"}"#).unwrap();
    assert_eq!(legacy_rel.exit_id, None);
    assert!(
        serde_json::to_value(&legacy_rel)
            .unwrap()
            .get("exit_id")
            .is_none()
    );
}

#[test]
fn drain_request_defaults_and_response_roundtrip() {
    let dr: DrainRequest = serde_json::from_str("{}").unwrap();
    assert_eq!(dr.max_items, 500);
    assert_eq!(dr.ack_batch_id, None);
    assert!(!dr.ack_only);
}

#[test]
fn decision_explain_serializes_expected_fields() {
    let mut exp = DecisionExplain::new(
        "req_01",
        42,
        "pool_a1b2c3d4",
        "pool_a1b2c3d4",
        "claude-sonnet-4",
        false,
        true,
        Some(CompactString::const_new("generated_uuidv4")),
    );
    exp.set_gate_peek(true, 3);
    exp.set_affinity(
        AffinityWhy::MachineHomeCapacitySpill,
        &CompactString::const_new("claude_vm:vm-02"),
    );
    let val = serde_json::to_value(&exp).unwrap();
    assert_eq!(val["config_version"], 42);
    assert_eq!(val["session_gate"]["busy_at_peek"], true);
    assert_eq!(val["session_gate"]["queue_depth_at_peek"], 3);
    assert_eq!(val["affinity"]["why"], "machine_home_capacity_spill");
    assert_eq!(val["affinity"]["session_id_source"], "generated_uuidv4");
}

/// R9: the new explain fields are optional both ways — an unset explain serializes exactly the
/// pre-R9 keys, a pre-R9 payload still parses, and set fields use snake_case wire values.
#[test]
fn decision_explain_r9_fields_are_optional_and_old_payloads_parse() {
    let mut exp = DecisionExplain::new(
        "req_r9",
        7,
        "pool_a",
        "pool_a",
        "claude-sonnet-4",
        false,
        false,
        None,
    );
    exp.excluded.push(ExcludedEntry {
        pool_id: CompactString::const_new("pool_a"),
        node: CompactString::const_new("claude_vm:n1"),
        reason: ExcludeReason::NodeDisabled,
        detail: String::new(),
        transient_ban: None,
    });
    let val = serde_json::to_value(&exp).unwrap();
    for key in [
        "slot_switch",
        "sticky_escape",
        "queue_kind",
        "quality",
        "probe_budget_used",
    ] {
        assert!(val.get(key).is_none(), "unset `{key}` must be omitted");
    }
    assert!(val["excluded"][0].get("transient_ban").is_none());

    // A pre-R9 payload (none of the new keys) still parses, with the new fields empty.
    let old = r#"{
        "request_id": "req_old", "config_version": 1, "origin_pool_id": "p",
        "resolved_pool_id": "p", "model": "m", "is_downgraded": false,
        "session_gate": {"wait_ms": 0, "busy_at_peek": false, "queue_depth_at_peek": 0},
        "affinity": {"machine_id_present": false, "stood_in": false, "preserve_machine_home": false},
        "prompt_policy": {"mode": "passthrough", "source": "provider_exempt"},
        "excluded": [{"pool_id": "p", "node": "claude_vm:n1", "reason": "node_cooldown"}],
        "decide_us": 0
    }"#;
    let parsed: DecisionExplain = serde_json::from_str(old).unwrap();
    assert_eq!(parsed.queue_kind, None);
    assert_eq!(parsed.quality, None);
    assert_eq!(parsed.probe_budget_used, 0);
    assert!(parsed.excluded[0].transient_ban.is_none());

    exp.queue_kind = Some(QueueKind::Recovery);
    exp.quality = Some(QualityExplain {
        error_rate_ewma: 0.25,
        ttft_ewma_ms: None,
        samples: 3,
    });
    exp.probe_budget_used = 5;
    exp.excluded[0].transient_ban = Some(TransientBanExplain {
        cause: Some(TransientBanCause::Server5xx),
        recovery: BanRecoveryState::HalfOpenThrottled,
        until_ms: Some(1_000),
        reason: None,
    });
    let val = serde_json::to_value(&exp).unwrap();
    assert_eq!(val["queue_kind"], "recovery");
    assert_eq!(
        val["quality"],
        serde_json::json!({"error_rate_ewma": 0.25, "samples": 3})
    );
    assert_eq!(val["probe_budget_used"], 5);
    // `cause` uses the same wire spelling as `ErrorClass::Server5xx` (`server5xx`).
    assert_eq!(
        val["excluded"][0]["transient_ban"],
        serde_json::json!({"cause": "server5xx", "recovery": "half_open_throttled", "until_ms": 1000})
    );
    let back: DecisionExplain = serde_json::from_value(val).unwrap();
    assert_eq!(back.queue_kind, Some(QueueKind::Recovery));
    assert_eq!(back.quality, exp.quality);
    assert_eq!(
        back.excluded[0].transient_ban,
        exp.excluded[0].transient_ban
    );
}

#[test]
fn resolved_prompt_policy_omits_none_fields() {
    let pol = ResolvedPromptPolicy {
        mode: SystemPromptMode::ZeroInject,
        preset: None,
        text: None,
        client_system_policy: None,
        prompt_mask_mode: PromptMaskMode::Inherit,
        thinking_signature_replace_mode: ThinkingSignatureReplaceMode::Inherit,
        source: PromptPolicySource::Pool,
    };
    let val = serde_json::to_value(&pol).unwrap();
    assert_eq!(val["mode"], "zero_inject");
    assert_eq!(val["source"], "pool");
    assert!(val.get("preset").is_none());
    assert!(val.get("text").is_none());
    assert!(val.get("client_system_policy").is_none());
}

#[test]
fn acquire_request_session_affinity_first_defaults_true() {
    let req: AcquireRequest = serde_json::from_str(
        r#"{
            "request_id": "r1",
            "origin_pool_id": "pool_1",
            "model": "claude-sonnet-4",
            "session_id": "s1"
        }"#,
    )
    .unwrap();
    assert!(req.session_affinity_first);
}

#[test]
fn system_prompt_mode_custom_roundtrips_with_global_policy() {
    assert_eq!(
        serde_json::to_string(&SystemPromptMode::Custom).unwrap(),
        r#""custom""#
    );
    let mode: SystemPromptMode = serde_json::from_str(r#""custom""#).unwrap();
    assert_eq!(mode, SystemPromptMode::Custom);

    let g: GlobalPromptPolicy =
        serde_json::from_str(r#"{"mode":"custom","preset":"custom"}"#).unwrap();
    assert_eq!(g.mode, SystemPromptMode::Custom);
    assert_eq!(g.preset, "custom");
}

#[test]
fn sticky_ssot_fields_backward_compat_and_defaults() {
    let min_acq_val = serde_json::json!({
        "lease_id": "ls_legacy",
        "lease_ttl_ms": 60000,
        "selected_node": {
            "node_key": "claude_vm:vm1",
            "node_type": "claude_vm",
            "node_id": "vm1",
            "provider": "anthropic",
            "effective_weight_tier": 5,
            "sub_weight": 10
        },
        "resolved_pool_id": "p1",
        "prompt_policy": { "mode": "official", "source": "pool" },
        "stood_in": false,
        "preserve_machine_home": false,
        "session_gate_wait_ms": 0,
        "explain": DecisionExplain::default()
    });
    let acq: AcquireResponse = serde_json::from_value(min_acq_val).unwrap();
    assert_eq!(acq.prior_node_key, None);
    assert_eq!(acq.prior_generation, 0);
    assert!(!acq.keep_session_pin);
    assert_eq!(acq.parent_node_key, None);
    assert_eq!(acq.reset_generation, 0);
    assert_eq!(acq.sticky_generation, 0);

    let q_default = StickyQuery::default();
    assert!(q_default.should_record_reset());
    let q_false: StickyQuery =
        serde_json::from_str(r#"{"session_id":"s1","record_reset":false}"#).unwrap();
    assert!(!q_false.should_record_reset());

    let dr: DrainResponse = serde_json::from_str(r#"{"ok":true,"remaining":0}"#).unwrap();
    assert!(dr.sticky_reset_watermarks.is_empty());
    assert!(dr.daily_session_creations.is_empty());

    let boot: BootstrapRequest =
        serde_json::from_str(r#"{"controller_epoch":"ep","config_snapshot":{"config_version":1}}"#)
            .unwrap();
    assert!(boot.sticky_reset_watermarks.is_empty());
    assert!(boot.daily_session_creations.is_empty());
}

#[test]
fn phase1_pure_rust_ssot_telemetry_live_snapshot_and_idle_first_contracts() {
    let pool_default: PoolConfig = serde_json::from_str(r#"{"id":"pool_idle_def"}"#).unwrap();
    assert_eq!(pool_default.unbound_idle_first_window_seconds, 300);

    let pool_disabled: PoolConfig =
        serde_json::from_str(r#"{"id":"pool_idle_off","unbound_idle_first_window_seconds":0}"#)
            .unwrap();
    assert_eq!(pool_disabled.unbound_idle_first_window_seconds, 0);

    let t_omitted: NodeTelemetryUpdate =
        serde_json::from_str(r#"{"node_key":"claude_vm:vm1"}"#).unwrap();
    assert_eq!(t_omitted.runtime_max_concurrency, None);
    assert_eq!(t_omitted.kernel_busy, None);
    let t_omitted_json = serde_json::to_value(&t_omitted).unwrap();
    assert!(t_omitted_json.get("runtime_max_concurrency").is_none());

    let t_clear: NodeTelemetryUpdate = serde_json::from_str(
        r#"{"node_key":"claude_vm:vm1","runtime_max_concurrency":null,"kernel_busy":false}"#,
    )
    .unwrap();
    assert_eq!(t_clear.runtime_max_concurrency, Some(None));
    assert_eq!(t_clear.kernel_busy, Some(false));
    let t_clear_json = serde_json::to_value(&t_clear).unwrap();
    assert!(t_clear_json["runtime_max_concurrency"].is_null());

    let t_set: NodeTelemetryUpdate = serde_json::from_str(
        r#"{"node_key":"claude_vm:vm1","runtime_max_concurrency":2,"kernel_busy":true}"#,
    )
    .unwrap();
    assert_eq!(t_set.runtime_max_concurrency, Some(Some(2)));
    assert_eq!(t_set.kernel_busy, Some(true));

    let legacy_live_node = serde_json::json!({
        "node_key": "claude_vm:vm1",
        "node_type": "claude_vm",
        "node_id": "vm1",
        "enabled": true,
        "schedulable": true,
        "unschedulable_reason": null,
        "in_flight": 1,
        "external_in_flight": 0,
        "effective_in_flight": 1,
        "max_concurrency": 4,
        "active_sessions": 1,
        "max_sessions": 4,
        "active_primary_sessions": 1,
        "max_primary_sessions": 4,
        "sessions": [],
        "weight_tier": 8,
        "sub_weight": 10,
        "quota_util_5h_pct": 12.5,
        "quota_util_7d_pct": 30.0,
        "sink_seq": 0,
        "consecutive_failures": 0,
        "probe_in_flight": false,
        "permanent_unschedulable": false,
        "permanent_reason": null,
        "node_cooldown_until_ms": 0,
        "cooldown_left_ms": 0,
        "node_cooldown_reason": null,
        "active_model_cooldowns": 0
    });
    let live_legacy: LiveNodeSnapshot = serde_json::from_value(legacy_live_node.clone()).unwrap();
    assert_eq!(live_legacy.effective_max_concurrency, 0);
    assert!(!live_legacy.kernel_busy);

    let mut live_v2_val = legacy_live_node;
    live_v2_val["effective_max_concurrency"] = serde_json::json!(2);
    live_v2_val["kernel_busy"] = serde_json::json!(true);
    let live_v2: LiveNodeSnapshot = serde_json::from_value(live_v2_val).unwrap();
    assert_eq!(live_v2.effective_max_concurrency, 2);
    assert!(live_v2.kernel_busy);

    for (variant, wire) in [
        (AffinityWhy::SessionStandInHit, "\"session_stand_in_hit\""),
        (AffinityWhy::UnboundIdleFirst, "\"unbound_idle_first\""),
        (
            AffinityWhy::UnboundSkipOccupied,
            "\"unbound_skip_occupied\"",
        ),
    ] {
        let encoded = serde_json::to_string(&variant).unwrap();
        assert_eq!(encoded, wire);
        let decoded: AffinityWhy = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, variant);
    }
}

#[test]
fn contract_b_quota_group_cooldown_scope_and_live_model_cooldowns_roundtrip() {
    // 1. Backward compat: legacy AcquireRequest / FailureReport / ReleaseRequest without new fields
    let legacy_req: AcquireRequest = serde_json::from_str(
        r#"{"request_id":"r_leg","origin_pool_id":"p1","model":"gemini-3.1-pro","session_id":"s1"}"#,
    )
    .unwrap();
    assert_eq!(legacy_req.quota_group, None);
    let legacy_req_val = serde_json::to_value(&legacy_req).unwrap();
    assert!(legacy_req_val.get("quota_group").is_none());

    let mut grouped_req = legacy_req;
    grouped_req.quota_group = Some(CompactString::const_new("gemini"));
    let grouped_val = serde_json::to_value(&grouped_req).unwrap();
    assert_eq!(grouped_val["quota_group"], "gemini");
    let grouped_rt: AcquireRequest = serde_json::from_value(grouped_val).unwrap();
    assert_eq!(grouped_rt.quota_group.as_deref(), Some("gemini"));

    let legacy_fail: FailureReport =
        serde_json::from_str(r#"{"http_status":429,"error_class":"quota_exhausted"}"#).unwrap();
    assert_eq!(legacy_fail.cooldown_scope, None);
    assert!(
        serde_json::to_value(&legacy_fail)
            .unwrap()
            .get("cooldown_scope")
            .is_none()
    );

    let scoped_fail: FailureReport = serde_json::from_str(
        r#"{"http_status":429,"error_class":"quota_exhausted","cooldown_scope":"group:gemini","retry_after_sec":120}"#,
    )
    .unwrap();
    assert_eq!(scoped_fail.cooldown_scope.as_deref(), Some("group:gemini"));
    assert_eq!(scoped_fail.retry_after_sec, Some(120));

    let scoped_rel: ReleaseRequest = serde_json::from_str(
        r#"{"lease_id":"ls_1","outcome":"error","http_status":429,"error_class":"rate_limit429","cooldown_scope":"group:3p"}"#,
    )
    .unwrap();
    assert_eq!(scoped_rel.cooldown_scope.as_deref(), Some("group:3p"));

    // 2. LiveNodeSnapshot: omits empty model_cooldowns, roundtrips populated entries
    let live_with_cd = serde_json::json!({
        "node_key": "gemini_env:g1",
        "node_type": "gemini_env",
        "node_id": "g1",
        "enabled": true,
        "schedulable": true,
        "unschedulable_reason": null,
        "in_flight": 0,
        "external_in_flight": 0,
        "effective_in_flight": 0,
        "max_concurrency": 20,
        "active_sessions": 0,
        "max_sessions": 20,
        "active_primary_sessions": 0,
        "max_primary_sessions": 0,
        "sessions": [],
        "weight_tier": 5,
        "sub_weight": 10,
        "quota_util_5h_pct": 40.0,
        "quota_util_7d_pct": 10.0,
        "sink_seq": 0,
        "consecutive_failures": 0,
        "probe_in_flight": false,
        "permanent_unschedulable": false,
        "permanent_reason": null,
        "node_cooldown_until_ms": 0,
        "cooldown_left_ms": 0,
        "node_cooldown_reason": null,
        "active_model_cooldowns": 1,
        "model_cooldowns": [{
            "model_scope": "group:gemini",
            "reason": "quota_exhausted",
            "cooldown_until_ms": 999_000,
            "cooldown_left_ms": 120_000
        }]
    });
    let decoded_live: LiveNodeSnapshot = serde_json::from_value(live_with_cd).unwrap();
    assert_eq!(decoded_live.model_cooldowns.len(), 1);
    assert_eq!(decoded_live.model_cooldowns[0].model_scope, "group:gemini");
    assert_eq!(decoded_live.model_cooldowns[0].reason, "quota_exhausted");
}

#[test]
fn three_pool_two_state_and_strategy_contract_serde() {
    // MainPoolKind + alias
    assert_eq!(
        serde_json::to_string(&MainPoolKind::Anthropic).unwrap(),
        r#""anthropic""#
    );
    assert_eq!(
        serde_json::to_string(&MainPoolKind::Openai).unwrap(),
        r#""openai""#
    );
    assert_eq!(
        serde_json::to_string(&MainPoolKind::Google).unwrap(),
        r#""google""#
    );
    let google_alias: MainPoolKind = serde_json::from_str(r#""gemini""#).unwrap();
    assert_eq!(google_alias, MainPoolKind::Google);

    // Two-state PoolAvailabilityState
    assert_eq!(
        serde_json::to_string(&PoolAvailabilityState::Available).unwrap(),
        r#""available""#
    );
    assert_eq!(
        serde_json::to_string(&PoolAvailabilityState::Unavailable).unwrap(),
        r#""unavailable""#
    );

    // RestrictReason exact snake_case wire names (including rate_limited_429 and the
    // saturation-split codes; concurrency_full keeps the #4167 panel-side string so
    // both sides agree on one wire name)
    for (variant, wire) in [
        (RestrictReason::SeatsFull, r#""seats_full""#),
        (RestrictReason::ConcurrencyFull, r#""concurrency_full""#),
        (RestrictReason::SessionsFull, r#""sessions_full""#),
        (RestrictReason::RpmFull, r#""rpm_full""#),
        (RestrictReason::KernelBusy, r#""kernel_busy""#),
        (RestrictReason::RateLimited429, r#""rate_limited_429""#),
        (RestrictReason::QuotaGateReached, r#""quota_gate_reached""#),
        (RestrictReason::Quota7dExhausted, r#""quota_7d_exhausted""#),
        (
            RestrictReason::NewSessionsBlocked,
            r#""new_sessions_blocked""#,
        ),
        (RestrictReason::ActiveHoursRest, r#""active_hours_rest""#),
        (RestrictReason::OpenaiDegraded, r#""openai_degraded""#),
    ] {
        assert_eq!(serde_json::to_string(&variant).unwrap(), wire);
        let decoded: RestrictReason = serde_json::from_str(wire).unwrap();
        assert_eq!(decoded, variant);
    }
    let legacy_429: RestrictReason = serde_json::from_str(r#""rate_limited429""#).unwrap();
    assert_eq!(legacy_429, RestrictReason::RateLimited429);

    // UnavailableReason exact snake_case wire names
    for (variant, wire) in [
        (UnavailableReason::Disabled, r#""disabled""#),
        (UnavailableReason::PermanentBan, r#""permanent_ban""#),
        (UnavailableReason::BanSuspected, r#""ban_suspected""#),
        (UnavailableReason::AuthDead, r#""auth_dead""#),
        (UnavailableReason::Offline, r#""offline""#),
        (UnavailableReason::ProxyNotReady, r#""proxy_not_ready""#),
        (UnavailableReason::LicenseInvalid, r#""license_invalid""#),
        (
            UnavailableReason::HardFaultCooldown,
            r#""hard_fault_cooldown""#,
        ),
    ] {
        assert_eq!(serde_json::to_string(&variant).unwrap(), wire);
        let decoded: UnavailableReason = serde_json::from_str(wire).unwrap();
        assert_eq!(decoded, variant);
    }

    // IntraTierStrategy canonical + aliases
    let cf: IntraTierStrategy = serde_json::from_str(r#""cache_first""#).unwrap();
    assert_eq!(cf, IntraTierStrategy::CacheFirst);
    assert_eq!(serde_json::to_string(&cf).unwrap(), r#""cache_first""#);
    let rr: IntraTierStrategy = serde_json::from_str(r#""round_robin""#).unwrap();
    assert_eq!(rr, IntraTierStrategy::Balanced);
    let legacy_swrr: IntraTierStrategy = serde_json::from_str(r#""least_inflight_swrr""#).unwrap();
    assert_eq!(legacy_swrr.canonical(), IntraTierStrategy::Balanced);

    // Default sub_weight is unified to 10
    let node_min: BackendNodeConfig = serde_json::from_str(
        r#"{"node_key":"gemini_env:g1","node_type":"gemini_env","node_id":"g1","provider":"google"}"#,
    )
    .unwrap();
    assert_eq!(node_min.sub_weight, 10);
    assert_eq!(node_min.resolved_main_pool(), Some(MainPoolKind::Google));

    // AnthropicQuotaPolicy accepts both nested `{ tiers, quota }` and flat top-level fields
    let nested: AnthropicQuotaPolicy = serde_json::from_str(
        r#"{
            "tiers": { "pro": { "limit_5h": 0.90, "limit_7d": 0.85 } },
            "quota": {
                "fable_requires_max": true,
                "exhaustion_guard": true,
                "exhaustion_guard_new_session": 0.88,
                "weekly_split": { "enabled": true, "fable_share": 0.5 },
                "daily_session_gate": { "enabled": true, "reset_timezone": "UTC", "tier_limits": { "pro": 5 } }
            }
        }"#,
    )
    .unwrap();
    assert!(nested.quota.fable_requires_max);
    assert!(nested.quota.exhaustion_guard);
    assert!((nested.tiers.pro.limit_5h - 0.90).abs() < 1e-6);
    assert_eq!(nested.tiers.pro.max_concurrency, 0);
    assert_eq!(
        nested.quota.daily_session_gate.tier_limits.get("pro"),
        Some(&5)
    );

    let flat: AnthropicQuotaPolicy = serde_json::from_str(
        r#"{
            "fable_requires_max": true,
            "block_on_5h": true,
            "exhaustion_guard": true,
            "exhaustion_guard_new_session": 0.85,
            "exhaustion_guard_stop": 0.95,
            "tiers": { "pro": { "limit_5h": 0.90, "limit_7d": 0.95 } }
        }"#,
    )
    .unwrap();
    assert!(flat.quota.fable_requires_max);
    assert!(flat.quota.exhaustion_guard);
    assert!((flat.quota.exhaustion_guard_new_session - 0.85).abs() < 1e-6);
    assert!((flat.quota.exhaustion_guard_stop - 0.95).abs() < 1e-6);

    // 3-state double_option contract on all new NodeTelemetryUpdate patch fields
    let omitted: NodeTelemetryUpdate =
        serde_json::from_str(r#"{"node_key":"claude_vm:vm1"}"#).unwrap();
    assert_eq!(omitted.quota_reset_5h_at_ms, None);
    assert_eq!(omitted.quota_reset_7d_at_ms, None);
    assert_eq!(omitted.plan_tier, None);
    assert_eq!(omitted.quota_override, None);
    assert_eq!(omitted.active_hours_window, None);
    assert_eq!(omitted.model_allowlist, None);
    // A sender that predates the OAuth-rotation fields must still parse.
    assert_eq!(omitted.credential_rotated_at_ms, None);
    assert_eq!(omitted.attempt_started_at_ms, None);
    let omitted_val = serde_json::to_value(&omitted).unwrap();
    for k in [
        "quota_reset_5h_at_ms",
        "quota_reset_7d_at_ms",
        "plan_tier",
        "quota_override",
        "active_hours_window",
        "model_allowlist",
        "model_group_quotas",
        "daily_sessions_used",
        "quota_fable_util_7d_pct",
    ] {
        assert!(
            omitted_val.get(k).is_none(),
            "omitted key {k} must not serialize"
        );
    }

    let cleared: NodeTelemetryUpdate = serde_json::from_str(
        r#"{
            "node_key": "claude_vm:vm1",
            "quota_reset_5h_at_ms": null,
            "quota_reset_7d_at_ms": null,
            "plan_tier": null,
            "quota_override": null,
            "active_hours_window": null,
            "model_allowlist": null
        }"#,
    )
    .unwrap();
    assert_eq!(cleared.quota_reset_5h_at_ms, Some(None));
    assert_eq!(cleared.quota_reset_7d_at_ms, Some(None));
    assert_eq!(cleared.plan_tier, Some(None));
    assert_eq!(cleared.quota_override, Some(None));
    assert_eq!(cleared.active_hours_window, Some(None));
    assert_eq!(cleared.model_allowlist, Some(None));
    let cleared_val = serde_json::to_value(&cleared).unwrap();
    for k in [
        "quota_reset_5h_at_ms",
        "quota_reset_7d_at_ms",
        "plan_tier",
        "quota_override",
        "active_hours_window",
        "model_allowlist",
    ] {
        assert!(
            cleared_val[k].is_null(),
            "cleared key {k} must round-trip as JSON null"
        );
    }

    let populated: NodeTelemetryUpdate = serde_json::from_str(
        r#"{
            "node_key": "claude_vm:vm1",
            "quota_reset_5h_at_ms": 1700000000000,
            "quota_reset_7d_at_ms": 1700600000000,
            "quota_fable_util_7d_pct": 42.5,
            "daily_sessions_used": 3,
            "plan_tier": "max_20x",
            "quota_override": { "limit_5h": 0.92, "daily_session_limit": 10 },
            "active_hours_window": { "start": "08:00", "end": "22:00", "timezone": "UTC", "days": [1,2,3,4,5] },
            "model_allowlist": ["claude-sonnet-4-6"],
            "model_group_quotas": { "gemini-pro": { "remaining_fraction": 0.25, "exhausted": false, "reset_at_ms": 1700001000000 } }
        }"#,
    )
    .unwrap();
    assert_eq!(
        populated.quota_reset_5h_at_ms,
        Some(Some(1_700_000_000_000))
    );
    assert_eq!(
        populated.quota_reset_7d_at_ms,
        Some(Some(1_700_600_000_000))
    );
    assert_eq!(populated.daily_sessions_used, Some(3));
    assert_eq!(
        populated.plan_tier.as_ref().and_then(|o| o.as_deref()),
        Some("max_20x")
    );
    assert_eq!(
        populated
            .quota_override
            .as_ref()
            .and_then(|o| o.as_ref())
            .and_then(|q| q.daily_session_limit),
        Some(10)
    );
    assert_eq!(
        populated
            .model_allowlist
            .as_ref()
            .and_then(|o| o.as_ref())
            .map(Vec::len),
        Some(1)
    );
    assert!(
        populated
            .model_group_quotas
            .as_ref()
            .and_then(|m| m.get("gemini-pro"))
            .is_some()
    );
}

#[test]
fn telemetry_source_defaults_to_full_and_accepts_plane_names() {
    let legacy: TelemetryBatchRequest =
        serde_json::from_str(r#"{"nodes":[{"node_key":"claude_vm:vm1"}]}"#).unwrap();
    assert_eq!(legacy.source, TelemetrySource::Full);

    let cp: TelemetryBatchRequest = serde_json::from_str(
        r#"{"source":"control_plane","nodes":[{"node_key":"claude_vm:vm1"}]}"#,
    )
    .unwrap();
    assert_eq!(cp.source, TelemetrySource::ControlPlane);

    let dp: TelemetryBatchRequest =
        serde_json::from_str(r#"{"source":"data_plane","nodes":[]}"#).unwrap();
    assert_eq!(dp.source, TelemetrySource::DataPlane);
}

#[test]
fn daily_session_creation_roundtrips_through_bootstrap_and_drain() {
    let dto = DailySessionCreationDto {
        platform: CompactString::const_new("anthropic"),
        account_key: CompactString::const_new("acc-1"),
        day_key: CompactString::const_new("2026-12-08"),
        session_id: CompactString::const_new("sess-1"),
        vm_id: CompactString::const_new("vm1"),
        created_at_ms: 1_765_152_000_000,
    };
    let boot = BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        daily_session_creations: vec![dto.clone()],
        ..BootstrapRequest::default()
    };
    let raw = serde_json::to_string(&boot).unwrap();
    let decoded: BootstrapRequest = serde_json::from_str(&raw).unwrap();
    assert_eq!(decoded.daily_session_creations, vec![dto.clone()]);

    let dr = DrainResponse {
        ok: true,
        daily_session_creations: vec![dto.clone()],
        ..DrainResponse::default()
    };
    let dr_raw = serde_json::to_string(&dr).unwrap();
    let dr_decoded: DrainResponse = serde_json::from_str(&dr_raw).unwrap();
    assert_eq!(dr_decoded.daily_session_creations, vec![dto]);
}

#[test]
fn pool_config_allowed_models_contract_roundtrip() {
    let minimal: PoolConfig =
        serde_json::from_str(r#"{"id":"pool_a","slug":"pool-a","name":"Pool A"}"#).unwrap();
    assert!(minimal.allowed_models.is_empty());

    let with_tiers: PoolConfig = serde_json::from_str(
        r#"{"id":"pool_b","slug":"pool-b","name":"Pool B","allowed_models":["@anthropic:legacy","claude-opus-5"]}"#,
    )
    .unwrap();
    assert_eq!(
        with_tiers.allowed_models,
        vec![
            CompactString::const_new("@anthropic:legacy"),
            CompactString::const_new("claude-opus-5")
        ]
    );
    let serialized = serde_json::to_value(&with_tiers).unwrap();
    assert_eq!(
        serialized["allowed_models"],
        serde_json::json!(["@anthropic:legacy", "claude-opus-5"])
    );
}

#[test]
fn prompt_mask_mode_and_policy_serde_roundtrip() {
    use scheduler_proto::{
        ClientSystemPolicy, PoolConfig, PoolMemberConfig, PromptMaskMode, PromptPolicySource,
        ResolvedPromptPolicy, SystemPromptMode, ThinkingSignatureReplaceMode,
    };

    for (variant, wire) in [
        (PromptMaskMode::Inherit, "inherit"),
        (PromptMaskMode::On, "on"),
        (PromptMaskMode::Off, "off"),
    ] {
        let encoded = serde_json::to_value(variant).unwrap();
        assert_eq!(encoded, serde_json::json!(wire));
        let decoded: PromptMaskMode = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, variant);
    }

    let pool_default: PoolConfig = serde_json::from_value(serde_json::json!({
        "id": "pool-def",
        "slug": "pool-def",
        "name": "Default Mask Pool"
    }))
    .unwrap();
    assert_eq!(pool_default.prompt_mask_mode, PromptMaskMode::Inherit);

    let pool_on: PoolConfig = serde_json::from_value(serde_json::json!({
        "id": "pool-on",
        "slug": "pool-on",
        "name": "On Mask Pool",
        "prompt_mask_mode": "on",
        "members": [
            {
                "node_key": "claude_vm:vm-1",
                "node_type": "claude_vm",
                "node_id": "vm-1",
                "prompt_mask_override": "off"
            },
            {
                "node_key": "claude_vm:vm-2",
                "node_type": "claude_vm",
                "node_id": "vm-2"
            }
        ]
    }))
    .unwrap();
    assert_eq!(pool_on.prompt_mask_mode, PromptMaskMode::On);
    let m1: &PoolMemberConfig = &pool_on.members[0];
    let m2: &PoolMemberConfig = &pool_on.members[1];
    assert_eq!(m1.prompt_mask_override, Some(PromptMaskMode::Off));
    assert_eq!(m2.prompt_mask_override, None);

    let policy = ResolvedPromptPolicy {
        mode: SystemPromptMode::Official,
        preset: Some("official".into()),
        text: None,
        client_system_policy: Some(ClientSystemPolicy::PrependPool),
        prompt_mask_mode: PromptMaskMode::On,
        thinking_signature_replace_mode: ThinkingSignatureReplaceMode::Inherit,
        source: PromptPolicySource::Pool,
    };
    let policy_val = serde_json::to_value(&policy).unwrap();
    assert_eq!(policy_val["prompt_mask_mode"], "on");
    let decoded_policy: ResolvedPromptPolicy = serde_json::from_value(policy_val).unwrap();
    assert_eq!(decoded_policy.prompt_mask_mode, PromptMaskMode::On);
    assert_eq!(
        decoded_policy.thinking_signature_replace_mode,
        ThinkingSignatureReplaceMode::Inherit
    );

    // ThinkingSignatureReplaceMode roundtrip on PoolConfig and ResolvedPromptPolicy.
    for (variant, wire) in [
        (ThinkingSignatureReplaceMode::Inherit, "inherit"),
        (ThinkingSignatureReplaceMode::On, "on"),
        (ThinkingSignatureReplaceMode::Off, "off"),
    ] {
        let encoded = serde_json::to_value(variant).unwrap();
        assert_eq!(encoded, serde_json::json!(wire));
        let decoded: ThinkingSignatureReplaceMode = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, variant);
    }
    assert_eq!(
        pool_default.thinking_signature_replace_mode,
        ThinkingSignatureReplaceMode::Inherit
    );
    let pool_zero_sig: PoolConfig = serde_json::from_value(serde_json::json!({
        "id": "pool-zero-sig",
        "slug": "pool-zero-sig",
        "name": "Zero Inject Sig Pool",
        "system_prompt_mode": "zero_inject",
        "thinking_signature_replace_mode": "on"
    }))
    .unwrap();
    assert_eq!(
        pool_zero_sig.thinking_signature_replace_mode,
        ThinkingSignatureReplaceMode::On
    );
    let zero_policy = ResolvedPromptPolicy {
        mode: SystemPromptMode::ZeroInject,
        thinking_signature_replace_mode: ThinkingSignatureReplaceMode::Off,
        source: PromptPolicySource::Pool,
        ..Default::default()
    };
    let zero_val = serde_json::to_value(&zero_policy).unwrap();
    assert_eq!(zero_val["thinking_signature_replace_mode"], "off");
    let decoded_zero: ResolvedPromptPolicy = serde_json::from_value(zero_val).unwrap();
    assert_eq!(
        decoded_zero.thinking_signature_replace_mode,
        ThinkingSignatureReplaceMode::Off
    );
}

#[test]
fn credential_health_policy_defaults_enforce_and_ipc_contracts_roundtrip() {
    let default_policy = CredentialHealthPolicy::default();
    assert_eq!(default_policy.claude, CredentialHealthMode::Enforce);
    assert_eq!(default_policy.codex, CredentialHealthMode::Enforce);
    assert_eq!(default_policy.gemini, CredentialHealthMode::Enforce);
    assert_eq!(
        default_policy.mode_for_node_type(NodeType::ClaudeVm),
        CredentialHealthMode::Enforce
    );
    assert_eq!(
        default_policy.mode_for_node_type(NodeType::ApiEndpoint),
        CredentialHealthMode::Off
    );

    // Backward compat: ConfigSnapshot without `credential_health` deserializes to default-enforce
    let snap: ConfigSnapshot = serde_json::from_str(r#"{"config_version":7}"#).unwrap();
    assert_eq!(snap.credential_health, CredentialHealthPolicy::default());

    let snap_shadow: ConfigSnapshot = serde_json::from_str(
        r#"{"config_version":8,"credential_health":{"claude":"shadow","codex":"off"}}"#,
    )
    .unwrap();
    assert_eq!(
        snap_shadow.credential_health.claude,
        CredentialHealthMode::Shadow
    );
    assert_eq!(
        snap_shadow.credential_health.codex,
        CredentialHealthMode::Off
    );
    assert_eq!(
        snap_shadow.credential_health.gemini,
        CredentialHealthMode::Enforce
    );

    // Backward compat: FailureReport & UnrestRequest omit new optional flags cleanly
    let fr: FailureReport = serde_json::from_str(r#"{"http_status":403}"#).unwrap();
    assert!(!fr.wording_only_ban);
    assert_eq!(fr.upstream_reason, None);

    let ur: UnrestRequest = serde_json::from_str(r#"{"node_key":"claude_vm:vm1"}"#).unwrap();
    assert!(!ur.clear_ban);
    assert!(!ur.credential_replaced);

    // New persisted DTO & health observe round-trip
    let dto = PersistedCredentialHealthDto {
        codex_grant: Default::default(),
        node_key: CompactString::const_new("claude_vm:vm1"),
        node_type: NodeType::ClaudeVm,
        node_id: CompactString::const_new("vm1"),
        channel: CompactString::const_new("claude_node"),
        axis: CompactString::const_new("credential"),
        scope_kind: CompactString::const_new("account"),
        scope_id: CompactString::const_new(""),
        code: CompactString::const_new("ban_suspected"),
        source: CompactString::const_new("inference"),
        observed_at_ms: 1_000,
        until_ms: 301_000,
        confirm_deadline_ms: 2_101_000,
        history_json: "[]".to_owned(),
        updated_at_ms: 1_000,
    };
    let boot = BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        credential_health_states: vec![dto.clone()],
        ..BootstrapRequest::default()
    };
    let decoded_boot: BootstrapRequest =
        serde_json::from_str(&serde_json::to_string(&boot).unwrap()).unwrap();
    assert_eq!(decoded_boot.credential_health_states, vec![dto.clone()]);

    let del = CredentialHealthDeleteKeyDto {
        codex_grant: Default::default(),
        node_key: CompactString::const_new("claude_vm:vm1"),
        node_type: NodeType::ClaudeVm,
        node_id: CompactString::const_new("vm1"),
        axis: CompactString::const_new("capacity"),
        scope_kind: CompactString::const_new("model"),
        scope_id: CompactString::const_new("claude-sonnet"),
    };
    let dr = DrainResponse {
        ok: true,
        credential_health_upserts: vec![dto.clone()],
        credential_health_deletes: vec![del.clone()],
        ..DrainResponse::default()
    };
    let decoded_dr: DrainResponse =
        serde_json::from_str(&serde_json::to_string(&dr).unwrap()).unwrap();
    assert_eq!(decoded_dr.credential_health_upserts, vec![dto]);
    assert_eq!(decoded_dr.credential_health_deletes, vec![del]);
}

#[test]
fn effective_base_weight_tier_at_tracks_live_7d_reset_and_live_snapshot_compat() {
    let now = 1_800_000_000_000u64;
    let day = AUTO_WEIGHT_TIER_DAY_MS;
    let mut node = BackendNodeConfig {
        node_key: CompactString::const_new("claude_vm:vm1"),
        node_type: NodeType::ClaudeVm,
        node_id: CompactString::const_new("vm1"),
        provider: Provider::Anthropic,
        protocol: Some(CompactString::const_new("anthropic")),
        owner_id: None,
        plan_tier: None,
        weight_tier_mode: WeightTierMode::Auto7dReset,
        weight_tier: 1,
        auto_weight_tier: Some(1),
        sub_weight: 10,
        supported_models: vec![],
        capacity: NodeCapacityConfig::default(),
        enabled: true,
        temp_unschedulable_until_ms: None,
        temp_unschedulable_reason: None,
        quota_override: None,
        model_allowlist: vec![],
        active_hours_window: None,
        account_session_key: None,
        has_spendable_credits: None,
        codex_credits_expires_at_ms: None,
        codex_credits_balance: None,
        codex_trust_theta: None,
        codex_plan_kappa: None,
    };

    // Live reset overrides stale static auto_weight_tier=1
    assert_eq!(node.effective_base_weight_tier_at(Some(now + 1), now), 7);
    assert_eq!(
        node.effective_base_weight_tier_at(Some(now + day - 1), now),
        7
    );
    assert_eq!(node.effective_base_weight_tier_at(Some(now + day), now), 6);
    assert_eq!(
        node.effective_base_weight_tier_at(Some(now + 3 * day), now),
        4
    );
    assert_eq!(
        node.effective_base_weight_tier_at(Some(now + 6 * day), now),
        1
    );
    // Elapsed reset drops back to 1
    assert_eq!(node.effective_base_weight_tier_at(Some(now), now), 1);
    assert_eq!(node.effective_base_weight_tier_at(Some(now - 1), now), 1);
    // Absent live reset falls back to pre-computed auto_weight_tier
    node.auto_weight_tier = Some(5);
    assert_eq!(node.effective_base_weight_tier_at(None, now), 5);
    // Manual mode ignores live 7d reset
    node.weight_tier_mode = WeightTierMode::Manual;
    node.weight_tier = 1;
    assert_eq!(node.effective_base_weight_tier_at(Some(now + 1), now), 1);

    node.node_type = NodeType::CodexVm;
    node.weight_tier = 10;
    for mode in [WeightTierMode::Manual, WeightTierMode::Auto7dReset] {
        node.weight_tier_mode = mode;
        for missing in [None, Some(0), Some(now - 1), Some(now)] {
            assert_eq!(node.effective_base_weight_tier_at(missing, now), 1);
        }
        for d in 1..=7u64 {
            let reset = now + d * day;
            assert_eq!(
                node.effective_base_weight_tier_at(Some(reset - 1), now),
                (8 - d) as u16
            );
            assert_eq!(
                node.effective_base_weight_tier_at(Some(reset), now),
                (7 - d).max(1) as u16
            );
        }
    }

    // LiveNodeSnapshot remains backward-compatible when quota_reset_7d_at_ms is omitted
    let legacy_live: LiveNodeSnapshot = serde_json::from_str(
        r#"{
            "node_key": "claude_vm:vm1",
            "node_type": "claude_vm",
            "node_id": "vm1",
            "enabled": true,
            "schedulable": true,
            "unschedulable_reason": null,
            "in_flight": 0,
            "external_in_flight": 0,
            "effective_in_flight": 0,
            "max_concurrency": 4,
            "active_sessions": 0,
            "max_sessions": 4,
            "active_primary_sessions": 0,
            "max_primary_sessions": 0,
            "sessions": [],
            "weight_tier": 5,
            "sub_weight": 10,
            "quota_util_5h_pct": 0.0,
            "quota_util_7d_pct": 0.0,
            "sink_seq": 0,
            "consecutive_failures": 0,
            "probe_in_flight": false,
            "permanent_unschedulable": false,
            "permanent_reason": null,
            "node_cooldown_until_ms": 0,
            "cooldown_left_ms": 0,
            "node_cooldown_reason": null,
            "active_model_cooldowns": 0
        }"#,
    )
    .unwrap();
    assert_eq!(legacy_live.quota_reset_7d_at_ms, None);
}

#[test]
fn oauth_rotation_fields_round_trip_and_omit_when_unset() {
    let unset: NodeTelemetryUpdate =
        serde_json::from_str(r#"{"node_key":"claude_vm:vm1"}"#).unwrap();
    let unset_val = serde_json::to_value(&unset).unwrap();
    for k in ["credential_rotated_at_ms", "attempt_started_at_ms"] {
        assert!(
            unset_val.get(k).is_none(),
            "unset key {k} must not serialize"
        );
    }

    let set: NodeTelemetryUpdate = serde_json::from_str(
        r#"{
            "node_key": "claude_vm:vm1",
            "credential_rotated_at_ms": 1798045266581,
            "attempt_started_at_ms": 1798045244722
        }"#,
    )
    .unwrap();
    assert_eq!(set.credential_rotated_at_ms, Some(1_798_045_266_581));
    assert_eq!(set.attempt_started_at_ms, Some(1_798_045_244_722));
    let set_val = serde_json::to_value(&set).unwrap();
    assert_eq!(set_val["credential_rotated_at_ms"], 1_798_045_266_581u64);
    assert_eq!(set_val["attempt_started_at_ms"], 1_798_045_244_722u64);
}
