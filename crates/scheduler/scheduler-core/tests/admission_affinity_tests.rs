use compact_str::CompactString;
use scheduler_core::{EngineOptions, SchedulerEngine};
use scheduler_proto::*;
use std::sync::Arc;
use std::time::Duration;

fn node_cfg(
    key: &str,
    nt: NodeType,
    id: &str,
    provider: Provider,
    tier: u16,
    max_conc: u32,
    max_sess: u32,
) -> BackendNodeConfig {
    BackendNodeConfig {
        node_key: CompactString::from(key),
        node_type: nt,
        node_id: CompactString::from(id),
        provider,
        protocol: None,
        owner_id: None,
        plan_tier: None,
        weight_tier_mode: WeightTierMode::Manual,
        weight_tier: tier,
        auto_weight_tier: None,
        sub_weight: 10,
        supported_models: vec![],
        capacity: NodeCapacityConfig {
            max_concurrency: max_conc,
            max_sessions: max_sess,
            ..Default::default()
        },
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
    }
}

fn member_cfg(key: &str, nt: NodeType, id: &str, order: i32) -> PoolMemberConfig {
    PoolMemberConfig {
        node_key: CompactString::from(key),
        node_type: nt,
        node_id: CompactString::from(id),
        enabled: true,
        member_role: MemberRole::Active,
        weight_tier_override: None,
        sub_weight_override: None,
        prompt_mask_override: None,
        member_order: order,
    }
}

fn base_req(
    req_id: &str,
    pool_id: &str,
    model: &str,
    family: ModelFamily,
    sid: &str,
    mid: Option<&str>,
) -> AcquireRequest {
    AcquireRequest {
        request_id: CompactString::from(req_id),
        attempt_no: 1,
        controller_epoch: CompactString::const_new("ep1"),
        min_config_version: 1,
        origin_pool_id: CompactString::from(pool_id),
        jev_downgrade_pool_id: None,
        api_key_scope: ApiKeyScope {
            api_key_id: CompactString::const_new("k1"),
            pool_binding_mode: PoolBindingMode::StrictPool,
            default_pool_id: Some(CompactString::from(pool_id)),
            allowed_pool_ids: vec![CompactString::from(pool_id)],
            ..Default::default()
        },
        model: CompactString::from(model),
        model_family: family,
        protocol: CompactString::const_new("anthropic"),
        machine_id: mid.map(CompactString::from),
        session_id: CompactString::from(sid),
        legacy_session_id: None,
        session_id_source: Some(CompactString::const_new("caller")),
        parent_session_id: None,
        is_ephemeral_probe: false,
        no_queue: false,
        is_admin_diagnostic: false,
        pin_node_key: None,
        exclude_nodes: vec![],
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
    }
}

fn release_ok(engine: &SchedulerEngine, lease_id: &str) {
    engine.release(ReleaseRequest {
        lease_id: CompactString::from(lease_id),
        outcome: ReleaseOutcome::Ok,
        http_status: None,
        error_class: None,
        error_signature: None,
        error_message: None,
        retry_after_sec: None,
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });
}

#[tokio::test]
async fn not_bootstrapped_returns_503() {
    let eng = SchedulerEngine::new(EngineOptions::default());
    let err = eng
        .acquire(base_req(
            "r1",
            "pool_1",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s1",
            None,
        ))
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), ErrorCode::SchedulerNotBootstrapped);
    assert_eq!(err.http_status_code(), 503);
}

#[tokio::test]
async fn min_config_version_barrier_waits_for_sync_then_succeeds() {
    let eng = Arc::new(SchedulerEngine::new(EngineOptions {
        config_barrier_timeout_ms: 1_500,
        ..Default::default()
    }));
    let snap = ConfigSnapshot {
        config_version: 1,
        pools: vec![PoolConfig {
            id: CompactString::const_new("pool_1"),
            members: vec![member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 1)],
            ..Default::default()
        }],
        nodes: vec![node_cfg(
            "claude_vm:vm1",
            NodeType::ClaudeVm,
            "vm1",
            Provider::Anthropic,
            8,
            4,
            4,
        )],
        ..Default::default()
    };
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snap.clone(),
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let eng_sync = Arc::clone(&eng);
    let snap2 = snap.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        eng_sync.sync_config(ConfigSyncRequest {
            config_version: 2,
            config_snapshot: snap2,
        });
    });

    let mut req = base_req(
        "r1",
        "pool_1",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s1",
        None,
    );
    req.min_config_version = 2;
    let resp = eng.acquire(req).await.unwrap();
    assert_eq!(resp.explain.config_version, 2);
}

#[tokio::test]
async fn min_config_version_barrier_times_out_when_stale() {
    let eng = SchedulerEngine::new(EngineOptions {
        config_barrier_timeout_ms: 40,
        ..Default::default()
    });
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("pool_1"),
                members: vec![member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 1)],
                ..Default::default()
            }],
            nodes: vec![node_cfg(
                "claude_vm:vm1",
                NodeType::ClaudeVm,
                "vm1",
                Provider::Anthropic,
                8,
                4,
                4,
            )],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });
    let mut req = base_req(
        "r1",
        "pool_1",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s1",
        None,
    );
    req.min_config_version = 99;
    let err = eng.acquire(req).await.err().unwrap();
    assert_eq!(err.code(), ErrorCode::ConfigVersionTimeout);
    assert_eq!(err.http_status_code(), 503);
}

#[tokio::test]
async fn fail_closed_pool_auth_missing_disabled_empty_and_unauthorized() {
    let eng = SchedulerEngine::new(EngineOptions::default());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![
                PoolConfig {
                    id: CompactString::const_new("pool_ok"),
                    members: vec![member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 1)],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("pool_disabled"),
                    enabled: false,
                    members: vec![member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 1)],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("pool_empty"),
                    members: vec![],
                    ..Default::default()
                },
            ],
            nodes: vec![node_cfg(
                "claude_vm:vm1",
                NodeType::ClaudeVm,
                "vm1",
                Provider::Anthropic,
                8,
                4,
                4,
            )],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    // Missing pool
    assert_eq!(
        eng.acquire(base_req(
            "r1",
            "pool_nope",
            "m",
            ModelFamily::Claude,
            "s1",
            None
        ))
        .await
        .err()
        .unwrap()
        .code(),
        ErrorCode::PoolUnavailable
    );

    // Disabled pool
    assert_eq!(
        eng.acquire(base_req(
            "r2",
            "pool_disabled",
            "m",
            ModelFamily::Claude,
            "s1",
            None
        ))
        .await
        .err()
        .unwrap()
        .code(),
        ErrorCode::PoolUnavailable
    );

    // Empty pool
    assert_eq!(
        eng.acquire(base_req(
            "r3",
            "pool_empty",
            "m",
            ModelFamily::Claude,
            "s1",
            None
        ))
        .await
        .err()
        .unwrap()
        .code(),
        ErrorCode::PoolUnavailable
    );

    // Unauthorized strict pool
    let mut unauth = base_req("r4", "pool_ok", "m", ModelFamily::Claude, "s1", None);
    unauth.api_key_scope.default_pool_id = None;
    unauth.api_key_scope.allowed_pool_ids = vec![CompactString::const_new("other_pool")];
    let err = eng.acquire(unauth).await.err().unwrap();
    assert_eq!(err.code(), ErrorCode::PoolForbidden);
    assert_eq!(err.http_status_code(), 403);
}

#[tokio::test]
async fn jev_downgrade_pool_exempts_strict_pool_whitelist_and_never_pollutes_origin_sticky() {
    let eng = SchedulerEngine::new(EngineOptions::default());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![
                PoolConfig {
                    id: CompactString::const_new("pool_main"),
                    members: vec![member_cfg(
                        "claude_vm:vm_main",
                        NodeType::ClaudeVm,
                        "vm_main",
                        1,
                    )],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("pool_jev_down"),
                    pool_role: PoolRole::Downgrade,
                    members: vec![member_cfg(
                        "claude_vm:vm_down",
                        NodeType::ClaudeVm,
                        "vm_down",
                        1,
                    )],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("pool_untrusted"),
                    pool_role: PoolRole::Standard,
                    members: vec![member_cfg(
                        "claude_vm:vm_down",
                        NodeType::ClaudeVm,
                        "vm_down",
                        1,
                    )],
                    ..Default::default()
                },
            ],
            nodes: vec![
                node_cfg(
                    "claude_vm:vm_main",
                    NodeType::ClaudeVm,
                    "vm_main",
                    Provider::Anthropic,
                    9,
                    4,
                    4,
                ),
                node_cfg(
                    "claude_vm:vm_down",
                    NodeType::ClaudeVm,
                    "vm_down",
                    Provider::Anthropic,
                    3,
                    4,
                    4,
                ),
            ],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    // Strict key only authorized for `pool_main`, NOT `pool_jev_down`!
    let mut req = base_req(
        "r_jev",
        "pool_main",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "sess_jev",
        Some("mach_1"),
    );
    req.jev_downgrade_pool_id = Some(CompactString::const_new("pool_jev_down"));
    let resp = eng
        .acquire(req)
        .await
        .expect("trusted downgrade must not 403");
    assert_eq!(resp.resolved_pool_id, "pool_jev_down");
    assert_eq!(resp.selected_node.node_key, "claude_vm:vm_down");
    assert!(resp.preserve_machine_home);
    assert!(resp.explain.is_downgraded);

    eng.commit(CommitRequest {
        lease_id: resp.lease_id.clone(),
    });
    release_ok(&eng, &resp.lease_id);

    // Verify zero machine stick written in EITHER pool_main OR pool_jev_down!
    let m_sticks = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Machine),
        machine_id: Some(CompactString::const_new("mach_1")),
        ..Default::default()
    });
    assert_eq!(
        m_sticks.total, 0,
        "JEV downgrade must NEVER pollute machine_sticks"
    );

    // Verify untrusted downgrade pool is strictly rejected with 403 PoolForbidden!
    let mut bad = base_req(
        "r_bad_jev",
        "pool_main",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "sess_jev2",
        Some("mach_1"),
    );
    bad.jev_downgrade_pool_id = Some(CompactString::const_new("pool_untrusted"));
    assert_eq!(
        eng.acquire(bad).await.err().unwrap().code(),
        ErrorCode::PoolForbidden
    );
}

#[tokio::test]
async fn jev_downgrade_still_enforces_tenant_and_model_boundaries() {
    let eng = SchedulerEngine::new(EngineOptions::default());
    let mut down_node = node_cfg(
        "claude_vm:vm_down",
        NodeType::ClaudeVm,
        "vm_down",
        Provider::Anthropic,
        5,
        4,
        4,
    );
    down_node.owner_id = Some(CompactString::const_new("tenant_b"));
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![
                PoolConfig {
                    id: CompactString::const_new("pool_main"),
                    members: vec![member_cfg(
                        "claude_vm:vm_main",
                        NodeType::ClaudeVm,
                        "vm_main",
                        1,
                    )],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("pool_down"),
                    pool_role: PoolRole::Downgrade,
                    members: vec![member_cfg(
                        "claude_vm:vm_down",
                        NodeType::ClaudeVm,
                        "vm_down",
                        1,
                    )],
                    ..Default::default()
                },
            ],
            nodes: vec![
                node_cfg(
                    "claude_vm:vm_main",
                    NodeType::ClaudeVm,
                    "vm_main",
                    Provider::Anthropic,
                    9,
                    4,
                    4,
                ),
                down_node,
            ],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let mut req = base_req(
        "r_t",
        "pool_main",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s1",
        None,
    );
    req.jev_downgrade_pool_id = Some(CompactString::const_new("pool_down"));
    req.api_key_scope.owner_id = Some(CompactString::const_new("tenant_a"));
    let err = eng.acquire(req).await.err().unwrap();
    assert_eq!(err.code(), ErrorCode::PoolExhausted);
    let env = err.to_envelope();
    assert_eq!(
        env.error.explain.unwrap().excluded[0].reason,
        ExcludeReason::TenantMismatch
    );
}

#[tokio::test]
async fn pin_node_key_requires_admin_diagnostic_and_routes_directly() {
    let eng = SchedulerEngine::new(EngineOptions::default());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("pool_1"),
                members: vec![
                    member_cfg("claude_vm:vm_hi", NodeType::ClaudeVm, "vm_hi", 1),
                    member_cfg("claude_vm:vm_lo", NodeType::ClaudeVm, "vm_lo", 2),
                ],
                ..Default::default()
            }],
            nodes: vec![
                node_cfg(
                    "claude_vm:vm_hi",
                    NodeType::ClaudeVm,
                    "vm_hi",
                    Provider::Anthropic,
                    10,
                    4,
                    4,
                ),
                node_cfg(
                    "claude_vm:vm_lo",
                    NodeType::ClaudeVm,
                    "vm_lo",
                    Provider::Anthropic,
                    1,
                    1,
                    1,
                ),
            ],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    // Normal key rejected
    let mut non_admin = base_req("r1", "pool_1", "m", ModelFamily::Claude, "s1", None);
    non_admin.pin_node_key = Some(CompactString::const_new("claude_vm:vm_lo"));
    assert_eq!(
        eng.acquire(non_admin).await.err().unwrap().code(),
        ErrorCode::Forbidden
    );

    // Admin diagnostic succeeds directly on vm_lo
    let mut admin = base_req("r2", "pool_1", "m", ModelFamily::Claude, "s2", None);
    admin.is_admin_diagnostic = true;
    admin.pin_node_key = Some(CompactString::const_new("claude_vm:vm_lo"));
    let resp = eng.acquire(admin).await.unwrap();
    assert_eq!(resp.selected_node.node_key, "claude_vm:vm_lo");
    assert_eq!(
        resp.explain.affinity.why,
        Some(AffinityWhy::PinnedDiagnostic)
    );

    // Second admin diagnostic on full vm_lo returns NodeBusy (503)
    let mut admin2 = base_req("r3", "pool_1", "m", ModelFamily::Claude, "s3", None);
    admin2.is_admin_diagnostic = true;
    admin2.pin_node_key = Some(CompactString::const_new("claude_vm:vm_lo"));
    assert_eq!(
        eng.acquire(admin2).await.err().unwrap().code(),
        ErrorCode::NodeBusy
    );

    release_ok(&eng, &resp.lease_id);
}

#[tokio::test]
async fn admin_diagnostic_pin_switch_never_fails_over_to_other_node() {
    let eng = SchedulerEngine::new(EngineOptions::default());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("pool_1"),
                members: vec![
                    member_cfg("claude_vm:vm_bad", NodeType::ClaudeVm, "vm_bad", 1),
                    member_cfg("claude_vm:vm_good", NodeType::ClaudeVm, "vm_good", 2),
                ],
                ..Default::default()
            }],
            nodes: vec![
                node_cfg(
                    "claude_vm:vm_bad",
                    NodeType::ClaudeVm,
                    "vm_bad",
                    Provider::Anthropic,
                    1,
                    1,
                    4,
                ),
                node_cfg(
                    "claude_vm:vm_good",
                    NodeType::ClaudeVm,
                    "vm_good",
                    Provider::Anthropic,
                    1,
                    1,
                    4,
                ),
            ],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        credential_health_states: vec![],
    });

    // Acquire pinned diagnostic lease on vm_bad while vm_good is healthy in the same pool.
    let mut admin = base_req("r_pin_1", "pool_1", "m", ModelFamily::Claude, "s_pin", None);
    admin.is_admin_diagnostic = true;
    admin.pin_node_key = Some(CompactString::const_new("claude_vm:vm_bad"));
    let acquired = eng.acquire(admin.clone()).await.unwrap();
    assert_eq!(acquired.selected_node.node_key, "claude_vm:vm_bad");
    assert_eq!(
        acquired.explain.affinity.why,
        Some(AffinityWhy::PinnedDiagnostic)
    );

    // Switching after failure on a pinned diagnostic request MUST fail closed rather than
    // silently routing attempt 2 to healthy vm_good.
    let mut next_attempt = admin;
    next_attempt.attempt_no = 2;
    let err = eng
        .switch(SwitchRequest {
            release_lease_id: acquired.lease_id.clone(),
            failure: FailureReport {
                http_status: 400,
                error_class: ErrorClass::PermanentBan,
                error_message: Some("This organization has been disabled".to_owned()),
                ..Default::default()
            },
            next_attempt,
        })
        .await
        .expect_err("pinned diagnostic switch must never fail over to another node");
    assert_eq!(err.code(), ErrorCode::PoolExhausted);
    let ScheduleError::PoolExhausted { explain, .. } = err else {
        panic!("expected PoolExhausted");
    };
    assert!(
        explain
            .excluded
            .iter()
            .any(|e| e.node == "claude_vm:vm_bad" && e.detail == "pinned_diagnostic_no_failover"),
        "expected pinned_diagnostic_no_failover exclusion detail, got: {:?}",
        explain.excluded
    );

    // Non-admin switch with pin_node_key must also be rejected as Forbidden.
    let normal = base_req("r_norm", "pool_1", "m", ModelFamily::Claude, "s_norm", None);
    let acq2 = eng.acquire(normal.clone()).await.unwrap();
    assert_eq!(acq2.selected_node.node_key, "claude_vm:vm_good");
    let mut forged_next = normal;
    forged_next.attempt_no = 2;
    forged_next.is_admin_diagnostic = false;
    forged_next.pin_node_key = Some(CompactString::const_new("claude_vm:vm_bad"));
    let forged_err = eng
        .switch(SwitchRequest {
            release_lease_id: acq2.lease_id.clone(),
            failure: FailureReport {
                http_status: 500,
                error_class: ErrorClass::Server5xx,
                ..Default::default()
            },
            next_attempt: forged_next,
        })
        .await
        .expect_err("non-admin pin_node_key on switch must be forbidden");
    assert_eq!(forged_err.code(), ErrorCode::Forbidden);
}

#[tokio::test]
async fn admin_diagnostic_pin_allows_unschedulable_and_cooled_gemini_without_affecting_normal_routing()
 {
    let eng = SchedulerEngine::new(EngineOptions::default());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![
                PoolConfig {
                    id: CompactString::const_new("pool_claude"),
                    members: vec![member_cfg(
                        "claude_vm:vm_off",
                        NodeType::ClaudeVm,
                        "vm_off",
                        1,
                    )],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("pool_gemini"),
                    members: vec![member_cfg(
                        "gemini_env:gem_off",
                        NodeType::GeminiEnv,
                        "gem_off",
                        1,
                    )],
                    ..Default::default()
                },
            ],
            nodes: vec![
                node_cfg(
                    "claude_vm:vm_off",
                    NodeType::ClaudeVm,
                    "vm_off",
                    Provider::Anthropic,
                    5,
                    1,
                    1,
                ),
                node_cfg(
                    "gemini_env:gem_off",
                    NodeType::GeminiEnv,
                    "gem_off",
                    Provider::Google,
                    5,
                    1,
                    1,
                ),
            ],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:vm_off"),
                schedulable: Some(false),
                ..Default::default()
            },
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("gemini_env:gem_off"),
                schedulable: Some(false),
                ..Default::default()
            },
        ],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    // Normal traffic must still exclude unschedulable nodes.
    let normal_claude = base_req("nc1", "pool_claude", "m", ModelFamily::Claude, "s1", None);
    assert_eq!(
        eng.acquire(normal_claude).await.err().unwrap().code(),
        ErrorCode::PoolExhausted
    );
    let normal_gem = base_req(
        "ng1",
        "pool_gemini",
        "gemini-2.5-pro",
        ModelFamily::Gemini,
        "s2",
        None,
    );
    assert_eq!(
        eng.acquire(normal_gem).await.err().unwrap().code(),
        ErrorCode::PoolExhausted
    );

    // Admin diagnostic pin succeeds on unschedulable Claude and Gemini slots.
    let mut pin_claude = base_req("pc1", "pool_claude", "m", ModelFamily::Claude, "s3", None);
    pin_claude.is_admin_diagnostic = true;
    pin_claude.pin_node_key = Some(CompactString::const_new("claude_vm:vm_off"));
    let rc = eng.acquire(pin_claude).await.unwrap();
    assert_eq!(rc.selected_node.node_key, "claude_vm:vm_off");
    release_ok(&eng, &rc.lease_id);

    let mut pin_gem = base_req(
        "pg1",
        "pool_gemini",
        "gemini-2.5-pro",
        ModelFamily::Gemini,
        "s4",
        None,
    );
    pin_gem.is_admin_diagnostic = true;
    pin_gem.pin_node_key = Some(CompactString::const_new("gemini_env:gem_off"));
    let rg = eng.acquire(pin_gem).await.unwrap();
    assert_eq!(rg.selected_node.node_key, "gemini_env:gem_off");
    // Put gem_off into cooldown via a 429 release; admin diagnostic pin on Gemini must still probe it.
    eng.release(ReleaseRequest {
        lease_id: rg.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::RateLimit429),
        error_signature: None,
        error_message: Some("quota".to_owned()),
        retry_after_sec: Some(60),
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });

    let mut pin_gem_cooled = base_req(
        "pg2",
        "pool_gemini",
        "gemini-2.5-pro",
        ModelFamily::Gemini,
        "s5",
        None,
    );
    pin_gem_cooled.is_admin_diagnostic = true;
    pin_gem_cooled.pin_node_key = Some(CompactString::const_new("gemini_env:gem_off"));
    let rg2 = eng.acquire(pin_gem_cooled).await.unwrap();
    assert_eq!(rg2.selected_node.node_key, "gemini_env:gem_off");
    release_ok(&eng, &rg2.lease_id);
}

#[tokio::test]
async fn admission_records_all_exclusion_reasons() {
    let eng = SchedulerEngine::new(EngineOptions::default());
    let mut n_disabled = node_cfg(
        "claude_vm:n_dis",
        NodeType::ClaudeVm,
        "n_dis",
        Provider::Anthropic,
        5,
        4,
        4,
    );
    n_disabled.enabled = false;
    let mut n_model = node_cfg(
        "claude_vm:n_mod",
        NodeType::ClaudeVm,
        "n_mod",
        Provider::Anthropic,
        5,
        4,
        4,
    );
    n_model.supported_models = vec![CompactString::const_new("claude-haiku-3")];

    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("pool_1"),
                members: vec![
                    PoolMemberConfig {
                        enabled: false,
                        ..member_cfg("claude_vm:m_dis", NodeType::ClaudeVm, "m_dis", 1)
                    },
                    member_cfg("claude_vm:n_dis", NodeType::ClaudeVm, "n_dis", 2),
                    member_cfg("claude_vm:n_mod", NodeType::ClaudeVm, "n_mod", 3),
                    member_cfg("claude_vm:n_unsched", NodeType::ClaudeVm, "n_unsched", 4),
                    member_cfg("claude_vm:n_hours", NodeType::ClaudeVm, "n_hours", 5),
                    member_cfg("claude_vm:n_quota", NodeType::ClaudeVm, "n_quota", 6),
                    member_cfg("claude_vm:n_mem", NodeType::ClaudeVm, "n_mem", 7),
                    member_cfg("claude_vm:n_proxy", NodeType::ClaudeVm, "n_proxy", 8),
                    member_cfg("claude_vm:n_lic", NodeType::ClaudeVm, "n_lic", 9),
                    member_cfg("claude_vm:n_ok", NodeType::ClaudeVm, "n_ok", 10),
                ],
                ..Default::default()
            }],
            nodes: vec![
                node_cfg(
                    "claude_vm:m_dis",
                    NodeType::ClaudeVm,
                    "m_dis",
                    Provider::Anthropic,
                    5,
                    4,
                    4,
                ),
                n_disabled,
                n_model,
                node_cfg(
                    "claude_vm:n_unsched",
                    NodeType::ClaudeVm,
                    "n_unsched",
                    Provider::Anthropic,
                    5,
                    4,
                    4,
                ),
                node_cfg(
                    "claude_vm:n_hours",
                    NodeType::ClaudeVm,
                    "n_hours",
                    Provider::Anthropic,
                    5,
                    4,
                    4,
                ),
                node_cfg(
                    "claude_vm:n_quota",
                    NodeType::ClaudeVm,
                    "n_quota",
                    Provider::Anthropic,
                    5,
                    4,
                    4,
                ),
                node_cfg(
                    "claude_vm:n_mem",
                    NodeType::ClaudeVm,
                    "n_mem",
                    Provider::Anthropic,
                    5,
                    4,
                    4,
                ),
                node_cfg(
                    "claude_vm:n_proxy",
                    NodeType::ClaudeVm,
                    "n_proxy",
                    Provider::Anthropic,
                    5,
                    4,
                    4,
                ),
                node_cfg(
                    "claude_vm:n_lic",
                    NodeType::ClaudeVm,
                    "n_lic",
                    Provider::Anthropic,
                    5,
                    4,
                    4,
                ),
                node_cfg(
                    "claude_vm:n_ok",
                    NodeType::ClaudeVm,
                    "n_ok",
                    Provider::Anthropic,
                    5,
                    4,
                    4,
                ),
            ],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:n_unsched"),
                schedulable: Some(false),
                ..Default::default()
            },
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:n_hours"),
                active_hours_ok: Some(false),
                ..Default::default()
            },
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:n_quota"),
                quota_util_5h_pct: Some(96.0),
                schedulable: Some(false),
                unschedulable_reason: Some(Some(CompactString::const_new("quota_5h_safety"))),
                ..Default::default()
            },
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:n_mem"),
                host_memory_pressure: Some(true),
                ..Default::default()
            },
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:n_proxy"),
                proxy_ready: Some(false),
                ..Default::default()
            },
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:n_lic"),
                crag_license_ok: Some(false),
                ..Default::default()
            },
        ],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let resp = eng
        .acquire(base_req(
            "r1",
            "pool_1",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s1",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.selected_node.node_key, "claude_vm:n_ok");
    let reasons: Vec<ExcludeReason> = resp.explain.excluded.iter().map(|e| e.reason).collect();
    assert!(reasons.contains(&ExcludeReason::MemberDisabled));
    assert!(reasons.contains(&ExcludeReason::NodeDisabled));
    assert!(reasons.contains(&ExcludeReason::ModelUnsupported));
    assert!(reasons.contains(&ExcludeReason::NotSchedulable));
    assert!(reasons.contains(&ExcludeReason::InactiveHours));
    assert!(
        resp.explain
            .excluded
            .iter()
            .any(|entry| entry.detail == "quota_5h_safety")
    );
    assert!(reasons.contains(&ExcludeReason::MemoryPressure));
    assert!(reasons.contains(&ExcludeReason::ProxyNotReady));
    assert!(reasons.contains(&ExcludeReason::LicenseInvalid));
    release_ok(&eng, &resp.lease_id);
}

#[tokio::test]
async fn scenario_b_machine_home_full_spills_immediately_and_preserves_home_binding() {
    let eng = SchedulerEngine::new(EngineOptions::default());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("pool_1"),
                intra_tier_strategy: IntraTierStrategy::CacheFirst,
                unbound_idle_first_window_seconds: 0,
                members: vec![
                    member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 1),
                    member_cfg("claude_vm:vm2", NodeType::ClaudeVm, "vm2", 2),
                ],
                ..Default::default()
            }],
            nodes: vec![
                node_cfg(
                    "claude_vm:vm1",
                    NodeType::ClaudeVm,
                    "vm1",
                    Provider::Anthropic,
                    9,
                    1,
                    1,
                ),
                node_cfg(
                    "claude_vm:vm2",
                    NodeType::ClaudeVm,
                    "vm2",
                    Provider::Anthropic,
                    7,
                    4,
                    4,
                ),
            ],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    // S1 binds machine m1 -> vm1 (highest tier)
    let r1 = eng
        .acquire(base_req(
            "r1",
            "pool_1",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s1",
            Some("m1"),
        ))
        .await
        .unwrap();
    assert_eq!(r1.selected_node.node_key, "claude_vm:vm1");
    assert!(!r1.stood_in);
    assert!(!r1.preserve_machine_home);
    eng.commit(CommitRequest {
        lease_id: r1.lease_id.clone(),
    });

    // While S1 occupies vm1 (cap 1/1), S2 on SAME machine m1 arrives -> MUST spill immediately to vm2!
    let t0 = std::time::Instant::now();
    let r2 = eng
        .acquire(base_req(
            "r2",
            "pool_1",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s2",
            Some("m1"),
        ))
        .await
        .unwrap();
    assert!(
        t0.elapsed() < Duration::from_millis(50),
        "Scenario B must spill with zero wait"
    );
    assert_eq!(r2.selected_node.node_key, "claude_vm:vm2");
    assert!(r2.stood_in);
    assert!(r2.preserve_machine_home);
    assert_eq!(
        r2.explain.affinity.why,
        Some(AffinityWhy::MachineHomeCapacitySpill)
    );

    // Commit S2 -> must NOT overwrite m1's home binding (vm1)!
    eng.commit(CommitRequest {
        lease_id: r2.lease_id.clone(),
    });
    release_ok(&eng, &r1.lease_id);
    release_ok(&eng, &r2.lease_id);

    // Check machine_sticks still points to vm1!
    let ms = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Machine),
        machine_id: Some(CompactString::const_new("m1")),
        ..Default::default()
    });
    assert_eq!(ms.total, 1);
    assert_eq!(ms.bindings[0].node_key, "claude_vm:vm1");

    // S3 on m1 now returns to vm1 automatically!
    let r3 = eng
        .acquire(base_req(
            "r3",
            "pool_1",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s3",
            Some("m1"),
        ))
        .await
        .unwrap();
    assert_eq!(r3.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(r3.explain.affinity.why, Some(AffinityWhy::MachineHomeHit));
    release_ok(&eng, &r3.lease_id);
}

#[tokio::test]
async fn scenario_c_default_d2_spill_immediately_skips_machine_stage_and_preserves_home() {
    let eng = SchedulerEngine::new(EngineOptions::default());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("pool_1"),
                // Build squeeze intentionally onto bound session's node; test overflow spill mechanics only.
                unbound_idle_first_window_seconds: 0,
                // D2 default: SpillImmediately + session_busy_wait_ms = 0
                members: vec![
                    member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 1),
                    member_cfg("claude_vm:vm2", NodeType::ClaudeVm, "vm2", 2),
                    member_cfg("claude_vm:vm3", NodeType::ClaudeVm, "vm3", 3),
                ],
                ..Default::default()
            }],
            nodes: vec![
                node_cfg(
                    "claude_vm:vm1",
                    NodeType::ClaudeVm,
                    "vm1",
                    Provider::Anthropic,
                    9,
                    1,
                    1,
                ),
                node_cfg(
                    "claude_vm:vm2",
                    NodeType::ClaudeVm,
                    "vm2",
                    Provider::Anthropic,
                    8,
                    4,
                    4,
                ),
                node_cfg(
                    "claude_vm:vm3",
                    NodeType::ClaudeVm,
                    "vm3",
                    Provider::Anthropic,
                    5,
                    4,
                    4,
                ),
            ],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    // Establish S1 pinned to vm1 and machine m1 homed on vm1
    let r1 = eng
        .acquire(base_req(
            "r1",
            "pool_1",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s1",
            Some("m1"),
        ))
        .await
        .unwrap();
    assert_eq!(r1.selected_node.node_key, "claude_vm:vm1");
    eng.commit(CommitRequest {
        lease_id: r1.lease_id.clone(),
    });
    release_ok(&eng, &r1.lease_id);

    // Another session S_other fills vm1 (cap 1/1)
    let ro = eng
        .acquire(base_req(
            "ro",
            "pool_1",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_other",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(ro.selected_node.node_key, "claude_vm:vm1");

    // Existing session S1 arrives again -> vm1 busy by other session -> D2 zero-wait immediate spill to vm2!
    let t0 = std::time::Instant::now();
    let r1_turn2 = eng
        .acquire(base_req(
            "r1_t2",
            "pool_1",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s1",
            Some("m1"),
        ))
        .await
        .unwrap();
    assert!(t0.elapsed() < Duration::from_millis(50));
    assert_eq!(r1_turn2.selected_node.node_key, "claude_vm:vm2");
    assert!(r1_turn2.preserve_machine_home);
    assert!(r1_turn2.stood_in);

    eng.commit(CommitRequest {
        lease_id: r1_turn2.lease_id.clone(),
    });
    release_ok(&eng, &r1_turn2.lease_id);
    release_ok(&eng, &ro.lease_id);

    // Transient busy spill acts as a temporary stand-in (preserving home pin vm1 & machine home vm1)!
    let ss = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Session),
        session_id: Some(CompactString::const_new("s1")),
        ..Default::default()
    });
    assert_eq!(ss.bindings[0].node_key, "claude_vm:vm1");
    assert_eq!(ss.bindings[0].generation, 1);
    assert!(r1_turn2.keep_session_pin);

    let ms = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Machine),
        machine_id: Some(CompactString::const_new("m1")),
        ..Default::default()
    });
    assert_eq!(ms.bindings[0].node_key, "claude_vm:vm1");

    // Once vm1 is free, S1 returns directly to its home node vm1!
    let r1_turn3 = eng
        .acquire(base_req(
            "r1_t3",
            "pool_1",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s1",
            Some("m1"),
        ))
        .await
        .unwrap();
    assert_eq!(r1_turn3.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(r1_turn3.explain.affinity.why, Some(AffinityWhy::SessionHit));
    release_ok(&eng, &r1_turn3.lease_id);
}

#[tokio::test]
async fn scenario_c_wait_then_spill_and_strict_policies() {
    let eng = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![
                PoolConfig {
                    id: CompactString::const_new("pool_wait"),
                    unbound_idle_first_window_seconds: 0,
                    session_overflow_policy: SessionOverflowPolicy::WaitThenSpill,
                    session_busy_wait_ms: 250,
                    members: vec![
                        member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 1),
                        member_cfg("claude_vm:vm2", NodeType::ClaudeVm, "vm2", 2),
                    ],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("pool_strict"),
                    unbound_idle_first_window_seconds: 0,
                    session_overflow_policy: SessionOverflowPolicy::Strict,
                    session_busy_wait_ms: 40,
                    members: vec![
                        member_cfg("claude_vm:vm3", NodeType::ClaudeVm, "vm3", 1),
                        member_cfg("claude_vm:vm4", NodeType::ClaudeVm, "vm4", 2),
                    ],
                    ..Default::default()
                },
            ],
            nodes: vec![
                node_cfg(
                    "claude_vm:vm1",
                    NodeType::ClaudeVm,
                    "vm1",
                    Provider::Anthropic,
                    9,
                    1,
                    1,
                ),
                node_cfg(
                    "claude_vm:vm2",
                    NodeType::ClaudeVm,
                    "vm2",
                    Provider::Anthropic,
                    8,
                    4,
                    4,
                ),
                node_cfg(
                    "claude_vm:vm3",
                    NodeType::ClaudeVm,
                    "vm3",
                    Provider::Anthropic,
                    9,
                    1,
                    1,
                ),
                node_cfg(
                    "claude_vm:vm4",
                    NodeType::ClaudeVm,
                    "vm4",
                    Provider::Anthropic,
                    8,
                    4,
                    4,
                ),
            ],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    // 1. WaitThenSpill: release vm1 after 30ms -> S1 gets SessionHitAfterWait on vm1!
    let r1 = eng
        .acquire(base_req(
            "w1",
            "pool_wait",
            "m",
            ModelFamily::Claude,
            "sw",
            None,
        ))
        .await
        .unwrap();
    eng.commit(CommitRequest {
        lease_id: r1.lease_id.clone(),
    });
    release_ok(&eng, &r1.lease_id);

    let holder = eng
        .acquire(base_req(
            "wh",
            "pool_wait",
            "m",
            ModelFamily::Claude,
            "other",
            None,
        ))
        .await
        .unwrap();
    let eng_rel = Arc::clone(&eng);
    let h_lid = holder.lease_id.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        release_ok(&eng_rel, &h_lid);
    });

    let r1_again = eng
        .acquire(base_req(
            "w2",
            "pool_wait",
            "m",
            ModelFamily::Claude,
            "sw",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(r1_again.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(
        r1_again.explain.affinity.why,
        Some(AffinityWhy::SessionHitAfterWait)
    );
    release_ok(&eng, &r1_again.lease_id);

    // 2. Strict: vm3 stays full -> returns 429 SessionNodeBusy!
    let rs1 = eng
        .acquire(base_req(
            "st1",
            "pool_strict",
            "m",
            ModelFamily::Claude,
            "ss",
            None,
        ))
        .await
        .unwrap();
    eng.commit(CommitRequest {
        lease_id: rs1.lease_id.clone(),
    });
    release_ok(&eng, &rs1.lease_id);

    let sholder = eng
        .acquire(base_req(
            "sh",
            "pool_strict",
            "m",
            ModelFamily::Claude,
            "other2",
            None,
        ))
        .await
        .unwrap();
    let err = eng
        .acquire(base_req(
            "st2",
            "pool_strict",
            "m",
            ModelFamily::Claude,
            "ss",
            None,
        ))
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), ErrorCode::SessionNodeBusy);
    assert_eq!(err.retry_after_sec(), Some(2));
    release_ok(&eng, &sholder.lease_id);
}

#[tokio::test]
async fn subagent_follows_parent_vm_and_respects_max_subagents_limit() {
    let eng = SchedulerEngine::new(EngineOptions::default());
    let mut vm1 = node_cfg(
        "claude_vm:vm1",
        NodeType::ClaudeVm,
        "vm1",
        Provider::Anthropic,
        5,
        8,
        8,
    );
    vm1.capacity.max_subagents_per_session = Some(1);
    let vm2 = node_cfg(
        "claude_vm:vm2",
        NodeType::ClaudeVm,
        "vm2",
        Provider::Anthropic,
        9,
        8,
        8,
    );

    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("pool_1"),
                members: vec![
                    member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 1),
                    member_cfg("claude_vm:vm2", NodeType::ClaudeVm, "vm2", 2),
                ],
                ..Default::default()
            }],
            nodes: vec![vm1, vm2],
            ..Default::default()
        },
        active_sticky_bindings: vec![StickyBindingDto {
            scope_kind: StickyScopeKind::Session,
            pool_id: CompactString::const_new("pool_1"),
            model_family: ModelFamily::Claude,
            identity_id: CompactString::const_new("parent-uuid"),
            node_key: CompactString::const_new("claude_vm:vm1"),
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::const_new("vm1"),
            machine_id: None,
            stood_in: false,
            bound_at_ms: scheduler_core::now_ms(),
            last_seen_ms: scheduler_core::now_ms(),
            expires_at_ms: scheduler_core::now_ms() + 60_000,
            hits: 1,
            generation: 1,
        }],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    // Subagent 1 follows parent on vm1 (even though vm2 has higher tier 9!)
    let mut sub1 = base_req(
        "sub1",
        "pool_1",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "sub-uuid-1",
        None,
    );
    sub1.parent_session_id = Some(CompactString::const_new("parent-uuid"));
    let r1 = eng.acquire(sub1).await.unwrap();
    assert_eq!(r1.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(
        r1.explain.affinity.why,
        Some(AffinityWhy::SubagentFollowParent)
    );

    // Subagent 2 exceeds vm1's max_subagents_per_session=1 -> spills to vm2!
    let mut sub2 = base_req(
        "sub2",
        "pool_1",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "sub-uuid-2",
        None,
    );
    sub2.parent_session_id = Some(CompactString::const_new("parent-uuid"));
    let r2 = eng.acquire(sub2).await.unwrap();
    assert_eq!(r2.selected_node.node_key, "claude_vm:vm2");

    release_ok(&eng, &r1.lease_id);
    release_ok(&eng, &r2.lease_id);
}

#[tokio::test]
async fn fallback_chain_depth_3_cycle_safe_and_turn2_continues_on_fallback_pool() {
    let eng = SchedulerEngine::new(EngineOptions::default());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![
                PoolConfig {
                    id: CompactString::const_new("p1"),
                    fallback_pool_id: Some(CompactString::const_new("p2")),
                    queue_wait_ms: 0,
                    members: vec![member_cfg("claude_vm:v1", NodeType::ClaudeVm, "v1", 1)],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("p2"),
                    fallback_pool_id: Some(CompactString::const_new("p1")), // cycle back!
                    queue_wait_ms: 0,
                    members: vec![member_cfg("claude_vm:v2", NodeType::ClaudeVm, "v2", 1)],
                    ..Default::default()
                },
            ],
            nodes: vec![
                node_cfg(
                    "claude_vm:v1",
                    NodeType::ClaudeVm,
                    "v1",
                    Provider::Anthropic,
                    9,
                    1,
                    1,
                ),
                node_cfg(
                    "claude_vm:v2",
                    NodeType::ClaudeVm,
                    "v2",
                    Provider::Anthropic,
                    8,
                    4,
                    4,
                ),
            ],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let scope = ApiKeyScope {
        api_key_id: CompactString::const_new("k1"),
        pool_binding_mode: PoolBindingMode::StrictPool,
        default_pool_id: Some(CompactString::const_new("p1")),
        allowed_pool_ids: vec![
            CompactString::const_new("p1"),
            CompactString::const_new("p2"),
        ],
        ..Default::default()
    };

    // Fill v1 in p1
    let mut fill = base_req("fill", "p1", "m", ModelFamily::Claude, "s_fill", None);
    fill.api_key_scope = scope.clone();
    let r_fill = eng.acquire(fill).await.unwrap();
    assert_eq!(r_fill.resolved_pool_id, "p1");

    // Turn 1 of s1 falls back to p2
    let mut t1 = base_req("t1", "p1", "m", ModelFamily::Claude, "s1", None);
    t1.api_key_scope = scope.clone();
    let r_t1 = eng.acquire(t1).await.unwrap();
    assert_eq!(r_t1.resolved_pool_id, "p2");
    assert_eq!(r_t1.selected_node.node_key, "claude_vm:v2");
    assert_eq!(
        r_t1.explain.fallback_chain,
        vec![CompactString::const_new("p2")]
    );
    eng.commit(CommitRequest {
        lease_id: r_t1.lease_id.clone(),
    });
    release_ok(&eng, &r_t1.lease_id);

    // Free v1 in p1! Turn 2 of s1 MUST stay on p2 (locate_existing_session_pool)!
    release_ok(&eng, &r_fill.lease_id);
    let mut t2 = base_req("t2", "p1", "m", ModelFamily::Claude, "s1", None);
    t2.api_key_scope = scope;
    let r_t2 = eng.acquire(t2).await.unwrap();
    assert_eq!(r_t2.resolved_pool_id, "p2");
    assert_eq!(r_t2.selected_node.node_key, "claude_vm:v2");
    assert_eq!(r_t2.explain.affinity.why, Some(AffinityWhy::SessionHit));
    release_ok(&eng, &r_t2.lease_id);
}

#[tokio::test]
async fn anthropic_cross_prompt_fallback_blocked_unless_explicitly_allowed() {
    let eng = SchedulerEngine::new(EngineOptions::default());
    let snap = |allow: bool| ConfigSnapshot {
        config_version: if allow { 2 } else { 1 },
        pools: vec![
            PoolConfig {
                id: CompactString::const_new("p_official"),
                provider_scope: ProviderScope::Anthropic,
                system_prompt_mode: SystemPromptMode::Official,
                fallback_pool_id: Some(CompactString::const_new("p_zero")),
                allow_cross_prompt_fallback: allow,
                queue_wait_ms: 0,
                members: vec![member_cfg("claude_vm:v1", NodeType::ClaudeVm, "v1", 1)],
                ..Default::default()
            },
            PoolConfig {
                id: CompactString::const_new("p_zero"),
                provider_scope: ProviderScope::Anthropic,
                system_prompt_mode: SystemPromptMode::ZeroInject,
                queue_wait_ms: 0,
                members: vec![member_cfg("claude_vm:v2", NodeType::ClaudeVm, "v2", 1)],
                ..Default::default()
            },
        ],
        nodes: vec![
            node_cfg(
                "claude_vm:v1",
                NodeType::ClaudeVm,
                "v1",
                Provider::Anthropic,
                9,
                1,
                1,
            ),
            node_cfg(
                "claude_vm:v2",
                NodeType::ClaudeVm,
                "v2",
                Provider::Anthropic,
                8,
                4,
                4,
            ),
        ],
        ..Default::default()
    };

    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snap(false),
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let scope = ApiKeyScope {
        api_key_id: CompactString::const_new("k1"),
        pool_binding_mode: PoolBindingMode::StrictPool,
        default_pool_id: Some(CompactString::const_new("p_official")),
        allowed_pool_ids: vec![
            CompactString::const_new("p_official"),
            CompactString::const_new("p_zero"),
        ],
        ..Default::default()
    };

    // Occupy v1
    let mut fill = base_req("f", "p_official", "m", ModelFamily::Claude, "s_f", None);
    fill.api_key_scope = scope.clone();
    let rf = eng.acquire(fill).await.unwrap();

    // Blocked when allow_cross_prompt_fallback=false
    let mut r1 = base_req("r1", "p_official", "m", ModelFamily::Claude, "s1", None);
    r1.api_key_scope = scope.clone();
    let err = eng.acquire(r1).await.err().unwrap();
    assert_eq!(err.code(), ErrorCode::PoolExhausted);

    // Allowed when allow_cross_prompt_fallback=true
    eng.sync_config(ConfigSyncRequest {
        config_version: 2,
        config_snapshot: snap(true),
    });
    let mut r2 = base_req("r2", "p_official", "m", ModelFamily::Claude, "s2", None);
    r2.api_key_scope = scope;
    let ok = eng.acquire(r2).await.unwrap();
    assert_eq!(ok.resolved_pool_id, "p_zero");
    assert_eq!(ok.prompt_policy.mode, SystemPromptMode::ZeroInject);

    release_ok(&eng, &rf.lease_id);
    release_ok(&eng, &ok.lease_id);
}

#[tokio::test]
async fn mixed_pool_isolates_stickiness_by_model_family_and_locks_prompt_policy_by_provider() {
    let eng = SchedulerEngine::new(EngineOptions::default());
    let mut claude_node = node_cfg(
        "claude_vm:c1",
        NodeType::ClaudeVm,
        "c1",
        Provider::Anthropic,
        9,
        4,
        4,
    );
    claude_node.supported_models = vec![CompactString::const_new("claude-sonnet-4")];
    let mut gemini_node = node_cfg(
        "gemini_env:g1",
        NodeType::GeminiEnv,
        "g1",
        Provider::Google,
        9,
        4,
        4,
    );
    gemini_node.supported_models = vec![CompactString::const_new("gemini-2.5-pro")];
    let mut codex_node = node_cfg(
        "codex_vm:o1",
        NodeType::CodexVm,
        "o1",
        Provider::Openai,
        9,
        4,
        4,
    );
    codex_node.supported_models = vec![CompactString::const_new("gpt-5")];

    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("pool_mixed"),
                provider_scope: ProviderScope::Mixed,
                system_prompt_mode: SystemPromptMode::ZeroInject,
                members: vec![
                    member_cfg("claude_vm:c1", NodeType::ClaudeVm, "c1", 1),
                    member_cfg("gemini_env:g1", NodeType::GeminiEnv, "g1", 2),
                    member_cfg("codex_vm:o1", NodeType::CodexVm, "o1", 3),
                ],
                ..Default::default()
            }],
            nodes: vec![claude_node, gemini_node, codex_node],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    // Same session_id + machine_id across Claude, Gemini, OpenAI in SAME mixed pool!
    let rc = eng
        .acquire(base_req(
            "rc",
            "pool_mixed",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "sid-shared",
            Some("mid-shared"),
        ))
        .await
        .unwrap();
    assert_eq!(rc.selected_node.node_key, "claude_vm:c1");
    assert_eq!(rc.prompt_policy.mode, SystemPromptMode::ZeroInject);
    assert_eq!(rc.prompt_policy.source, PromptPolicySource::Pool);
    eng.commit(CommitRequest {
        lease_id: rc.lease_id.clone(),
    });

    let rg = eng
        .acquire(base_req(
            "rg",
            "pool_mixed",
            "gemini-2.5-pro",
            ModelFamily::Gemini,
            "sid-shared",
            Some("mid-shared"),
        ))
        .await
        .unwrap();
    assert_eq!(rg.selected_node.node_key, "gemini_env:g1");
    assert_eq!(rg.prompt_policy.mode, SystemPromptMode::Passthrough);
    assert_eq!(rg.prompt_policy.source, PromptPolicySource::ProviderExempt);
    eng.commit(CommitRequest {
        lease_id: rg.lease_id.clone(),
    });

    let ro = eng
        .acquire(base_req(
            "ro",
            "pool_mixed",
            "gpt-5",
            ModelFamily::Openai,
            "sid-shared",
            Some("mid-shared"),
        ))
        .await
        .unwrap();
    assert_eq!(ro.selected_node.node_key, "codex_vm:o1");
    assert_eq!(ro.prompt_policy.mode, SystemPromptMode::Passthrough);
    assert_eq!(ro.prompt_policy.source, PromptPolicySource::ProviderExempt);
    eng.commit(CommitRequest {
        lease_id: ro.lease_id.clone(),
    });

    // All 3 families have independent sticky entries!
    let all_sticks = eng.query_sticky(&StickyQuery {
        pool_id: Some(CompactString::const_new("pool_mixed")),
        ..Default::default()
    });
    assert_eq!(all_sticks.total, 6, "3 session sticks + 3 machine sticks");

    release_ok(&eng, &rc.lease_id);
    release_ok(&eng, &rg.lease_id);
    release_ok(&eng, &ro.lease_id);
}

#[tokio::test]
async fn anthropic_inherit_global_override_append_and_official_prompt_policies() {
    let eng = SchedulerEngine::new(EngineOptions::default());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            global_prompt_policy: GlobalPromptPolicy {
                mode: SystemPromptMode::Official,
                preset: CompactString::const_new("official_303"),
                text: String::new(),
                client_system_policy: ClientSystemPolicy::PrependPool,
            },
            pools: vec![
                PoolConfig {
                    id: CompactString::const_new("p_inherit"),
                    provider_scope: ProviderScope::Anthropic,
                    system_prompt_mode: SystemPromptMode::InheritGlobal,
                    members: vec![member_cfg("claude_vm:v1", NodeType::ClaudeVm, "v1", 1)],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("p_override"),
                    provider_scope: ProviderScope::Anthropic,
                    system_prompt_mode: SystemPromptMode::Override,
                    system_prompt_text: "custom prompt".to_owned(),
                    client_system_policy: ClientSystemPolicy::AppendPool,
                    members: vec![member_cfg("claude_vm:v1", NodeType::ClaudeVm, "v1", 1)],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("p_append"),
                    provider_scope: ProviderScope::Anthropic,
                    system_prompt_mode: SystemPromptMode::Append,
                    system_prompt_text: "tail note".to_owned(),
                    members: vec![member_cfg("claude_vm:v1", NodeType::ClaudeVm, "v1", 1)],
                    ..Default::default()
                },
            ],
            nodes: vec![node_cfg(
                "claude_vm:v1",
                NodeType::ClaudeVm,
                "v1",
                Provider::Anthropic,
                5,
                8,
                8,
            )],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let r_inh = eng
        .acquire(base_req(
            "r1",
            "p_inherit",
            "m",
            ModelFamily::Claude,
            "s1",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(r_inh.prompt_policy.mode, SystemPromptMode::Official);
    assert_eq!(r_inh.prompt_policy.preset.as_deref(), Some("official_303"));
    assert_eq!(r_inh.prompt_policy.source, PromptPolicySource::Global);

    let r_ovr = eng
        .acquire(base_req(
            "r2",
            "p_override",
            "m",
            ModelFamily::Claude,
            "s2",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(r_ovr.prompt_policy.mode, SystemPromptMode::Override);
    assert_eq!(r_ovr.prompt_policy.text.as_deref(), Some("custom prompt"));
    assert_eq!(
        r_ovr.prompt_policy.client_system_policy,
        Some(ClientSystemPolicy::AppendPool)
    );

    let r_app = eng
        .acquire(base_req(
            "r3",
            "p_append",
            "m",
            ModelFamily::Claude,
            "s3",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(r_app.prompt_policy.mode, SystemPromptMode::Append);
    assert_eq!(r_app.prompt_policy.text.as_deref(), Some("tail note"));
    assert_eq!(r_app.prompt_policy.client_system_policy, None);

    release_ok(&eng, &r_inh.lease_id);
    release_ok(&eng, &r_ovr.lease_id);
    release_ok(&eng, &r_app.lease_id);
}

#[tokio::test]
async fn default_pool_inherit_global_never_coerces_to_passthrough() {
    let eng = SchedulerEngine::new(EngineOptions::default());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            // Malformed/recursive InheritGlobal in global_prompt_policy must fall back to Official, not Passthrough.
            global_prompt_policy: GlobalPromptPolicy {
                mode: SystemPromptMode::InheritGlobal,
                preset: CompactString::const_new(""),
                text: String::new(),
                client_system_policy: ClientSystemPolicy::PrependPool,
            },
            pools: vec![
                PoolConfig {
                    id: CompactString::const_new("p_default_anth"),
                    provider_scope: ProviderScope::Anthropic,
                    members: vec![member_cfg("claude_vm:v1", NodeType::ClaudeVm, "v1", 1)],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("p_default_openai"),
                    provider_scope: ProviderScope::Openai,
                    members: vec![member_cfg("codex_vm:o1", NodeType::CodexVm, "o1", 1)],
                    ..Default::default()
                },
            ],
            nodes: vec![
                node_cfg(
                    "claude_vm:v1",
                    NodeType::ClaudeVm,
                    "v1",
                    Provider::Anthropic,
                    5,
                    8,
                    8,
                ),
                node_cfg(
                    "codex_vm:o1",
                    NodeType::CodexVm,
                    "o1",
                    Provider::Openai,
                    5,
                    8,
                    8,
                ),
            ],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let r_anth = eng
        .acquire(base_req(
            "r_anth",
            "p_default_anth",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s1",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(r_anth.prompt_policy.mode, SystemPromptMode::Official);
    assert_eq!(
        r_anth.prompt_policy.preset.as_deref(),
        Some("official_full")
    );
    assert_eq!(r_anth.prompt_policy.source, PromptPolicySource::Global);

    let r_openai = eng
        .acquire(base_req(
            "r_openai",
            "p_default_openai",
            "gpt-5",
            ModelFamily::Openai,
            "s2",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(r_openai.prompt_policy.mode, SystemPromptMode::Passthrough);
    assert_eq!(
        r_openai.prompt_policy.source,
        PromptPolicySource::ProviderExempt
    );

    release_ok(&eng, &r_anth.lease_id);
    release_ok(&eng, &r_openai.lease_id);
}

#[tokio::test]
async fn ephemeral_probe_never_writes_sticky_or_active_sessions() {
    let eng = SchedulerEngine::new(EngineOptions::default());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("p1"),
                members: vec![member_cfg("claude_vm:v1", NodeType::ClaudeVm, "v1", 1)],
                ..Default::default()
            }],
            nodes: vec![node_cfg(
                "claude_vm:v1",
                NodeType::ClaudeVm,
                "v1",
                Provider::Anthropic,
                5,
                4,
                1,
            )],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let mut req = base_req("rp", "p1", "m", ModelFamily::Claude, "sp", Some("mp"));
    req.is_ephemeral_probe = true;
    let r = eng.acquire(req).await.unwrap();
    assert_eq!(eng.node_inflight("claude_vm:v1"), 1);
    assert_eq!(eng.node_active_sessions("claude_vm:v1"), 0);

    eng.commit(CommitRequest {
        lease_id: r.lease_id.clone(),
    });
    release_ok(&eng, &r.lease_id);

    assert_eq!(eng.query_sticky(&StickyQuery::default()).total, 0);
}

#[tokio::test]
async fn legacy_scope_key_and_allowed_node_keys_filtering() {
    let eng = SchedulerEngine::new(EngineOptions::default());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("pool_legacy"),
                members: vec![
                    member_cfg("claude_vm:v1", NodeType::ClaudeVm, "v1", 1),
                    member_cfg("claude_vm:v2", NodeType::ClaudeVm, "v2", 2),
                ],
                ..Default::default()
            }],
            nodes: vec![
                node_cfg(
                    "claude_vm:v1",
                    NodeType::ClaudeVm,
                    "v1",
                    Provider::Anthropic,
                    10,
                    4,
                    4,
                ),
                node_cfg(
                    "claude_vm:v2",
                    NodeType::ClaudeVm,
                    "v2",
                    Provider::Anthropic,
                    5,
                    4,
                    4,
                ),
            ],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let mut r = base_req(
        "r1",
        "pool_legacy",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s1",
        None,
    );
    r.api_key_scope = ApiKeyScope {
        api_key_id: CompactString::const_new("legacy_k"),
        pool_binding_mode: PoolBindingMode::LegacyScope,
        default_pool_id: None,
        allowed_pool_ids: vec![],
        allowed_node_keys: vec![CompactString::const_new("claude_vm:v2")],
        ..Default::default()
    };
    let resp = eng.acquire(r).await.unwrap();
    assert_eq!(resp.selected_node.node_key, "claude_vm:v2");
    assert_eq!(
        resp.explain.excluded[0].reason,
        ExcludeReason::KeyScopeFiltered
    );
    release_ok(&eng, &resp.lease_id);
}

#[tokio::test]
async fn openai_and_google_provider_scope_pools_always_lock_passthrough_prompt() {
    let eng = SchedulerEngine::new(EngineOptions::default());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![
                PoolConfig {
                    id: CompactString::const_new("p_openai"),
                    provider_scope: ProviderScope::Openai,
                    // Even if misconfigured with Official, Rust engine enforces passthrough!
                    system_prompt_mode: SystemPromptMode::Official,
                    members: vec![member_cfg("codex_vm:o1", NodeType::CodexVm, "o1", 1)],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("p_google"),
                    provider_scope: ProviderScope::Google,
                    system_prompt_mode: SystemPromptMode::Override,
                    system_prompt_text: "should never apply".to_owned(),
                    members: vec![member_cfg("gemini_env:g1", NodeType::GeminiEnv, "g1", 1)],
                    ..Default::default()
                },
            ],
            nodes: vec![
                node_cfg(
                    "codex_vm:o1",
                    NodeType::CodexVm,
                    "o1",
                    Provider::Openai,
                    8,
                    4,
                    4,
                ),
                node_cfg(
                    "gemini_env:g1",
                    NodeType::GeminiEnv,
                    "g1",
                    Provider::Google,
                    8,
                    4,
                    4,
                ),
            ],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let ro = eng
        .acquire(base_req(
            "ro",
            "p_openai",
            "gpt-5",
            ModelFamily::Openai,
            "s1",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(ro.prompt_policy.mode, SystemPromptMode::Passthrough);
    assert_eq!(ro.prompt_policy.source, PromptPolicySource::ProviderExempt);

    let rg = eng
        .acquire(base_req(
            "rg",
            "p_google",
            "gemini-2.5-pro",
            ModelFamily::Gemini,
            "s2",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(rg.prompt_policy.mode, SystemPromptMode::Passthrough);
    assert_eq!(rg.prompt_policy.source, PromptPolicySource::ProviderExempt);

    release_ok(&eng, &ro.lease_id);
    release_ok(&eng, &rg.lease_id);
}

#[tokio::test]
async fn fallback_chain_stops_at_max_depth_three() {
    let eng = SchedulerEngine::new(EngineOptions::default());
    let mk_pool = |id: &str, fb: Option<&str>, v: &str| PoolConfig {
        id: CompactString::from(id),
        fallback_pool_id: fb.map(CompactString::from),
        queue_wait_ms: 0,
        members: vec![member_cfg(
            &format!("claude_vm:{v}"),
            NodeType::ClaudeVm,
            v,
            1,
        )],
        ..Default::default()
    };
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![
                mk_pool("p1", Some("p2"), "v1"),
                mk_pool("p2", Some("p3"), "v2"),
                mk_pool("p3", Some("p4"), "v3"),
                mk_pool("p4", None, "v4"),
            ],
            nodes: vec![
                node_cfg(
                    "claude_vm:v1",
                    NodeType::ClaudeVm,
                    "v1",
                    Provider::Anthropic,
                    9,
                    1,
                    1,
                ),
                node_cfg(
                    "claude_vm:v2",
                    NodeType::ClaudeVm,
                    "v2",
                    Provider::Anthropic,
                    9,
                    1,
                    1,
                ),
                node_cfg(
                    "claude_vm:v3",
                    NodeType::ClaudeVm,
                    "v3",
                    Provider::Anthropic,
                    9,
                    1,
                    1,
                ),
                node_cfg(
                    "claude_vm:v4",
                    NodeType::ClaudeVm,
                    "v4",
                    Provider::Anthropic,
                    9,
                    4,
                    4,
                ),
            ],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let scope = ApiKeyScope {
        api_key_id: CompactString::const_new("k"),
        pool_binding_mode: PoolBindingMode::StrictPool,
        default_pool_id: Some(CompactString::const_new("p1")),
        allowed_pool_ids: vec![
            CompactString::const_new("p1"),
            CompactString::const_new("p2"),
            CompactString::const_new("p3"),
            CompactString::const_new("p4"),
        ],
        ..Default::default()
    };

    // Occupy v1, v2, v3 (pools at depth 1, 2, 3)
    let mut leases = Vec::new();
    for i in 1..=3 {
        let mut r = base_req(
            &format!("f{i}"),
            "p1",
            "m",
            ModelFamily::Claude,
            &format!("sf{i}"),
            None,
        );
        r.api_key_scope = scope.clone();
        leases.push(eng.acquire(r).await.unwrap().lease_id);
    }

    // 4th request must NOT traverse to depth-4 pool p4!
    let mut r4 = base_req("f4", "p1", "m", ModelFamily::Claude, "sf4", None);
    r4.api_key_scope = scope;
    let err = eng.acquire(r4).await.err().unwrap();
    assert_eq!(err.code(), ErrorCode::PoolExhausted);
    assert_eq!(
        err.to_envelope()
            .error
            .explain
            .unwrap()
            .fallback_chain
            .len(),
        2
    );

    for l in leases {
        release_ok(&eng, &l);
    }
}

#[tokio::test]
async fn cross_pool_sticky_isolation_for_same_session_and_machine() {
    let eng = SchedulerEngine::new(EngineOptions::default());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![
                PoolConfig {
                    id: CompactString::const_new("p_a"),
                    members: vec![member_cfg("claude_vm:va", NodeType::ClaudeVm, "va", 1)],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("p_b"),
                    members: vec![member_cfg("claude_vm:vb", NodeType::ClaudeVm, "vb", 1)],
                    ..Default::default()
                },
            ],
            nodes: vec![
                node_cfg(
                    "claude_vm:va",
                    NodeType::ClaudeVm,
                    "va",
                    Provider::Anthropic,
                    9,
                    4,
                    4,
                ),
                node_cfg(
                    "claude_vm:vb",
                    NodeType::ClaudeVm,
                    "vb",
                    Provider::Anthropic,
                    9,
                    4,
                    4,
                ),
            ],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let ra = eng
        .acquire(base_req(
            "ra",
            "p_a",
            "m",
            ModelFamily::Claude,
            "same-s",
            Some("same-m"),
        ))
        .await
        .unwrap();
    eng.commit(CommitRequest {
        lease_id: ra.lease_id.clone(),
    });

    let rb = eng
        .acquire(base_req(
            "rb",
            "p_b",
            "m",
            ModelFamily::Claude,
            "same-s",
            Some("same-m"),
        ))
        .await
        .unwrap();
    eng.commit(CommitRequest {
        lease_id: rb.lease_id.clone(),
    });

    assert_eq!(ra.selected_node.node_key, "claude_vm:va");
    assert_eq!(rb.selected_node.node_key, "claude_vm:vb");
    assert_eq!(eng.query_sticky(&StickyQuery::default()).total, 4);

    release_ok(&eng, &ra.lease_id);
    release_ok(&eng, &rb.lease_id);
}

#[tokio::test]
async fn strict_tenant_isolation_blocks_shared_unowned_nodes() {
    let eng = SchedulerEngine::new(EngineOptions::default());
    let mut owned = node_cfg(
        "claude_vm:owned",
        NodeType::ClaudeVm,
        "owned",
        Provider::Anthropic,
        5,
        4,
        4,
    );
    owned.owner_id = Some(CompactString::const_new("tenant_1"));
    let shared = node_cfg(
        "claude_vm:shared",
        NodeType::ClaudeVm,
        "shared",
        Provider::Anthropic,
        10,
        4,
        4,
    );

    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("p1"),
                members: vec![
                    member_cfg("claude_vm:shared", NodeType::ClaudeVm, "shared", 1),
                    member_cfg("claude_vm:owned", NodeType::ClaudeVm, "owned", 2),
                ],
                ..Default::default()
            }],
            nodes: vec![shared, owned],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let mut r = base_req("r1", "p1", "m", ModelFamily::Claude, "s1", None);
    r.api_key_scope.owner_id = Some(CompactString::const_new("tenant_1"));
    r.api_key_scope.strict_tenant_only = true;
    let resp = eng.acquire(r).await.unwrap();
    assert_eq!(resp.selected_node.node_key, "claude_vm:owned");
    assert_eq!(
        resp.explain.excluded[0].reason,
        ExcludeReason::TenantMismatch
    );
    release_ok(&eng, &resp.lease_id);
}

#[tokio::test]
async fn required_runtime_capabilities_filters_and_recovers_via_telemetry() {
    use std::collections::BTreeMap;

    let eng = SchedulerEngine::new(EngineOptions::default());
    let missing = node_cfg(
        "claude_vm:missing",
        NodeType::ClaudeVm,
        "missing",
        Provider::Anthropic,
        10,
        4,
        4,
    );
    let partial = node_cfg(
        "claude_vm:partial",
        NodeType::ClaudeVm,
        "partial",
        Provider::Anthropic,
        9,
        4,
        4,
    );
    let ready = node_cfg(
        "claude_vm:ready",
        NodeType::ClaudeVm,
        "ready",
        Provider::Anthropic,
        5,
        4,
        4,
    );

    let mut partial_caps = BTreeMap::new();
    partial_caps.insert("os_kvm_native_smbios".to_owned(), true);
    partial_caps.insert("vsock_transport_v1".to_owned(), false);

    let mut ready_caps = BTreeMap::new();
    ready_caps.insert("os_kvm_native_smbios".to_owned(), true);
    ready_caps.insert("vsock_transport_v1".to_owned(), true);

    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![
                PoolConfig {
                    id: CompactString::const_new("p_kvm"),
                    required_runtime_capabilities: vec![
                        "os_kvm_native_smbios".to_owned(),
                        "vsock_transport_v1".to_owned(),
                    ],
                    members: vec![
                        member_cfg("claude_vm:missing", NodeType::ClaudeVm, "missing", 1),
                        member_cfg("claude_vm:partial", NodeType::ClaudeVm, "partial", 2),
                        member_cfg("claude_vm:ready", NodeType::ClaudeVm, "ready", 3),
                    ],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("p_legacy"),
                    members: vec![
                        member_cfg("claude_vm:missing", NodeType::ClaudeVm, "missing", 1),
                        member_cfg("claude_vm:ready", NodeType::ClaudeVm, "ready", 2),
                    ],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("p_strict_single"),
                    required_runtime_capabilities: vec![
                        "os_kvm_native_smbios".to_owned(),
                        "vsock_transport_v1".to_owned(),
                    ],
                    members: vec![member_cfg(
                        "claude_vm:missing",
                        NodeType::ClaudeVm,
                        "missing",
                        1,
                    )],
                    ..Default::default()
                },
            ],
            nodes: vec![missing, partial, ready],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:partial"),
                runtime_capabilities: Some(partial_caps),
                ..Default::default()
            },
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:ready"),
                runtime_capabilities: Some(ready_caps.clone()),
                ..Default::default()
            },
        ],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    // Strict KVM pool admits only the node with all required capabilities=true.
    let resp = eng
        .acquire(base_req(
            "r_kvm_1",
            "p_kvm",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_kvm_1",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.selected_node.node_key, "claude_vm:ready");
    let cap_excluded: Vec<&str> = resp
        .explain
        .excluded
        .iter()
        .filter(|e| e.reason == ExcludeReason::CapabilityMismatch)
        .map(|e| e.node.as_str())
        .collect();
    assert_eq!(cap_excluded, vec!["claude_vm:missing", "claude_vm:partial"]);
    release_ok(&eng, &resp.lease_id);

    // Legacy pool without required_runtime_capabilities admits highest-tier node regardless of caps.
    let legacy_resp = eng
        .acquire(base_req(
            "r_leg_1",
            "p_legacy",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_leg_1",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(legacy_resp.selected_node.node_key, "claude_vm:missing");
    release_ok(&eng, &legacy_resp.lease_id);

    // Single-node strict pool fails closed until telemetry reports required capabilities=true.
    let err = eng
        .acquire(base_req(
            "r_strict_fail",
            "p_strict_single",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_strict_1",
            None,
        ))
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), ErrorCode::PoolExhausted);

    let explain = eng
        .explain(base_req(
            "r_strict_explain",
            "p_strict_single",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_strict_1",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(explain.explain.excluded.len(), 1);
    assert_eq!(
        explain.explain.excluded[0].reason,
        ExcludeReason::CapabilityMismatch
    );

    // Telemetry upgrade enables admission without config_version bump.
    let upd = eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:missing"),
            runtime_capabilities: Some(ready_caps),
            ..Default::default()
        }],
    });
    assert_eq!(upd.updated, 1);

    let recovered = eng
        .acquire(base_req(
            "r_strict_ok",
            "p_strict_single",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_strict_2",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(recovered.selected_node.node_key, "claude_vm:missing");
    release_ok(&eng, &recovered.lease_id);
}

fn two_node_engine() -> SchedulerEngine {
    let eng = SchedulerEngine::new(EngineOptions::default());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("pool_1"),
                members: vec![
                    member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 1),
                    member_cfg("claude_vm:vm2", NodeType::ClaudeVm, "vm2", 2),
                ],
                ..Default::default()
            }],
            nodes: vec![
                node_cfg(
                    "claude_vm:vm1",
                    NodeType::ClaudeVm,
                    "vm1",
                    Provider::Anthropic,
                    9,
                    4,
                    4,
                ),
                node_cfg(
                    "claude_vm:vm2",
                    NodeType::ClaudeVm,
                    "vm2",
                    Provider::Anthropic,
                    7,
                    4,
                    4,
                ),
            ],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });
    eng
}

/// 238 keep_pin_on_model_gate: home vm1 cannot serve this model (JS gate), so
/// the turn borrows vm2 and the next turn goes home. Off: the pin follows.
async fn model_gate_borrow_then_next_turn(keep_pin: bool) -> String {
    let eng = two_node_engine();
    let r1 = eng
        .acquire(base_req(
            "r1",
            "pool_1",
            "claude-opus-4-6",
            ModelFamily::Claude,
            "s1",
            Some("m1"),
        ))
        .await
        .unwrap();
    assert_eq!(r1.selected_node.node_key, "claude_vm:vm1");
    eng.commit(CommitRequest {
        lease_id: r1.lease_id.clone(),
    });
    release_ok(&eng, &r1.lease_id);

    let mut gated = base_req(
        "r2",
        "pool_1",
        "claude-fable-5",
        ModelFamily::Claude,
        "s1",
        Some("m1"),
    );
    gated.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:vm2")];
    gated.model_gated_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    gated.keep_pin_on_model_gate = keep_pin;
    let r2 = eng.acquire(gated).await.unwrap();
    assert_eq!(r2.selected_node.node_key, "claude_vm:vm2");
    eng.commit(CommitRequest {
        lease_id: r2.lease_id.clone(),
    });
    release_ok(&eng, &r2.lease_id);

    let r3 = eng
        .acquire(base_req(
            "r3",
            "pool_1",
            "claude-opus-4-6",
            ModelFamily::Claude,
            "s1",
            Some("m1"),
        ))
        .await
        .unwrap();
    release_ok(&eng, &r3.lease_id);
    r3.selected_node.node_key.to_string()
}

#[tokio::test]
async fn keep_pin_on_model_gate_borrows_without_moving_session_pin() {
    assert_eq!(
        model_gate_borrow_then_next_turn(true).await,
        "claude_vm:vm1"
    );
}

#[tokio::test]
async fn keep_pin_on_model_gate_off_lets_pin_follow_the_spill() {
    assert_eq!(
        model_gate_borrow_then_next_turn(false).await,
        "claude_vm:vm2"
    );
}

#[tokio::test]
async fn keep_pin_on_model_gate_does_not_cover_scope_filtering() {
    // Home dropped for a non-model reason (key scope only): pin follows, as 238
    // did for any non-model-gate exclusion.
    let eng = two_node_engine();
    let r1 = eng
        .acquire(base_req(
            "r1",
            "pool_1",
            "claude-opus-4-6",
            ModelFamily::Claude,
            "s1",
            None,
        ))
        .await
        .unwrap();
    eng.commit(CommitRequest {
        lease_id: r1.lease_id.clone(),
    });
    release_ok(&eng, &r1.lease_id);
    let mut scoped = base_req(
        "r2",
        "pool_1",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s1",
        None,
    );
    scoped.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:vm2")];
    scoped.keep_pin_on_model_gate = true;
    let r2 = eng.acquire(scoped).await.unwrap();
    eng.commit(CommitRequest {
        lease_id: r2.lease_id.clone(),
    });
    release_ok(&eng, &r2.lease_id);
    let r3 = eng
        .acquire(base_req(
            "r3",
            "pool_1",
            "claude-opus-4-6",
            ModelFamily::Claude,
            "s1",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(r3.selected_node.node_key, "claude_vm:vm2");
}

/// 238: a summary fork (own session id, parent = conversation) and a seatless
/// probe (conversation's own session id) land on the conversation's pinned
/// node, and leave no stick of their own.
#[tokio::test]
async fn ephemeral_summary_and_probe_follow_session_pin_without_sticking() {
    let eng = two_node_engine();
    // Pin s1 to vm2 by letting vm1 be unavailable for one committed turn.
    let mut first = base_req(
        "r1",
        "pool_1",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s1",
        None,
    );
    first.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:vm2")];
    let r1 = eng.acquire(first).await.unwrap();
    assert_eq!(r1.selected_node.node_key, "claude_vm:vm2");
    eng.commit(CommitRequest {
        lease_id: r1.lease_id.clone(),
    });
    release_ok(&eng, &r1.lease_id);

    let mut summary = base_req(
        "r2",
        "pool_1",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "sum-1",
        None,
    );
    summary.is_ephemeral_probe = true;
    summary.parent_session_id = Some(CompactString::const_new("s1"));
    let r2 = eng.acquire(summary).await.unwrap();
    assert_eq!(r2.selected_node.node_key, "claude_vm:vm2");
    assert_eq!(
        r2.explain.affinity.why,
        Some(AffinityWhy::EphemeralFollowSession)
    );
    assert!(
        !r2.stood_in,
        "EphemeralFollowSession on normal pinned slot must not set stood_in=true"
    );
    eng.commit(CommitRequest {
        lease_id: r2.lease_id.clone(),
    });
    release_ok(&eng, &r2.lease_id);

    let mut probe = base_req(
        "r3",
        "pool_1",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s1",
        None,
    );
    probe.is_ephemeral_probe = true;
    let r3 = eng.acquire(probe).await.unwrap();
    assert_eq!(r3.selected_node.node_key, "claude_vm:vm2");
    assert!(
        !r3.stood_in,
        "auxiliary/ephemeral probe following own pinned slot must keep stood_in=false"
    );
    release_ok(&eng, &r3.lease_id);

    // The summary session left no stick: a non-ephemeral request on it ranks fresh.
    let r4 = eng
        .acquire(base_req(
            "r4",
            "pool_1",
            "claude-opus-4-6",
            ModelFamily::Claude,
            "sum-1",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(r4.selected_node.node_key, "claude_vm:vm1");
}

/// 238 quotaGuardLevel `continuing` / filterByHostMemory: a node in the guard
/// band or on a memory-critical host keeps the conversations pinned to it and
/// refuses new ones.
async fn continuing_only_case(update: NodeTelemetryUpdate, reason: ExcludeReason) {
    let eng = two_node_engine();
    let r1 = eng
        .acquire(base_req(
            "r1",
            "pool_1",
            "claude-opus-4-6",
            ModelFamily::Claude,
            "s1",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(r1.selected_node.node_key, "claude_vm:vm1");
    eng.commit(CommitRequest {
        lease_id: r1.lease_id.clone(),
    });
    release_ok(&eng, &r1.lease_id);

    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![update],
    });

    let r2 = eng
        .acquire(base_req(
            "r2",
            "pool_1",
            "claude-opus-4-6",
            ModelFamily::Claude,
            "s1",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(
        r2.selected_node.node_key, "claude_vm:vm1",
        "pinned conversation stays"
    );
    release_ok(&eng, &r2.lease_id);

    let mut sub = base_req(
        "r3",
        "pool_1",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s1-sub",
        None,
    );
    sub.parent_session_id = Some(CompactString::const_new("s1"));
    let r3 = eng.acquire(sub).await.unwrap();
    assert_eq!(
        r3.selected_node.node_key, "claude_vm:vm1",
        "subagent follows parent"
    );
    release_ok(&eng, &r3.lease_id);

    let r4 = eng
        .acquire(base_req(
            "r4",
            "pool_1",
            "claude-opus-4-6",
            ModelFamily::Claude,
            "s2",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(
        r4.selected_node.node_key, "claude_vm:vm2",
        "new conversation goes elsewhere"
    );
    assert!(
        r4.explain
            .excluded
            .iter()
            .any(|e| e.reason == reason && e.node == "claude_vm:vm1")
    );
}

#[tokio::test]
async fn quota_guard_band_keeps_pinned_conversations_and_refuses_new_ones() {
    continuing_only_case(
        NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm1"),
            new_sessions_blocked: Some(true),
            ..Default::default()
        },
        ExcludeReason::NewSessionBlocked,
    )
    .await;
}

#[tokio::test]
async fn new_sessions_blocked_excludes_ephemeral_probe_and_honors_continuing_node_keys() {
    let eng = two_node_engine();
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:vm1"),
                new_sessions_blocked: Some(true),
                ..Default::default()
            },
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:vm2"),
                new_sessions_blocked: Some(true),
                ..Default::default()
            },
        ],
    });

    // Ephemeral probes without a pinned or continuing session MUST still be excluded
    // by `new_sessions_blocked` (zero behavior change when daily_session_gate is off).
    let mut probe = base_req(
        "r_probe_blocked",
        "pool_1",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s_probe_new",
        None,
    );
    probe.is_ephemeral_probe = true;
    let err = eng.acquire(probe).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::PoolExhausted);
    match err {
        ScheduleError::PoolExhausted { explain, .. } => {
            assert!(
                explain
                    .excluded
                    .iter()
                    .any(|e| e.node == "claude_vm:vm1"
                        && e.reason == ExcludeReason::NewSessionBlocked)
            );
            assert!(
                explain
                    .excluded
                    .iter()
                    .any(|e| e.node == "claude_vm:vm2"
                        && e.reason == ExcludeReason::NewSessionBlocked)
            );
        }
        other => panic!("unexpected error: {other:?}"),
    }

    // Verified cross-day committed session passed via `continuing_node_keys` is admitted.
    let mut resume = base_req(
        "r_resume_xday",
        "pool_1",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s_old_committed",
        None,
    );
    resume.continuing_node_keys = vec![CompactString::const_new("claude_vm:vm2")];
    let ok = eng.acquire(resume).await.unwrap();
    assert_eq!(ok.selected_node.node_key, "claude_vm:vm2");
    release_ok(&eng, &ok.lease_id);
}

#[tokio::test]
async fn host_memory_pressure_keeps_pinned_conversations_and_refuses_new_ones() {
    continuing_only_case(
        NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm1"),
            host_memory_pressure: Some(true),
            ..Default::default()
        },
        ExcludeReason::MemoryPressure,
    )
    .await;
}

#[tokio::test]
async fn live_snapshot_reflects_inflight_sessions_cooldowns_queue_depth_and_readonly_swrr() {
    let eng = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("pool_1"),
                queue_wait_ms: 400,
                queue_max: 10,
                members: vec![
                    member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 1),
                    member_cfg("claude_vm:vm2", NodeType::ClaudeVm, "vm2", 2),
                ],
                ..Default::default()
            }],
            nodes: vec![
                node_cfg(
                    "claude_vm:vm1",
                    NodeType::ClaudeVm,
                    "vm1",
                    Provider::Anthropic,
                    8,
                    1,
                    2,
                ),
                node_cfg(
                    "claude_vm:vm2",
                    NodeType::ClaudeVm,
                    "vm2",
                    Provider::Anthropic,
                    8,
                    1,
                    2,
                ),
            ],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    // Repeated live_snapshot calls while both nodes are free must never mutate SWRR state.
    let s1 = eng.live_snapshot();
    let s2 = eng.live_snapshot();
    let r1: Vec<_> = s1.pools[0]
        .ranked_nodes
        .iter()
        .map(|n| (n.node_key.clone(), n.rank))
        .collect();
    let r2: Vec<_> = s2.pools[0]
        .ranked_nodes
        .iter()
        .map(|n| (n.node_key.clone(), n.rank))
        .collect();
    assert_eq!(r1, r2);
    assert_eq!(r1[0].1, Some(0));
    assert_eq!(r1[1].1, Some(1));

    // Occupy vm1 with sess-1, then cool down vm2 via an error release.
    let l1 = eng
        .acquire(base_req(
            "req-1",
            "pool_1",
            "claude-opus-4-6",
            ModelFamily::Claude,
            "sess-1",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(l1.selected_node.node_key, "claude_vm:vm1");

    let l2 = eng
        .acquire(base_req(
            "req-2",
            "pool_1",
            "claude-opus-4-6",
            ModelFamily::Claude,
            "sess-2",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(l2.selected_node.node_key, "claude_vm:vm2");
    eng.release(ReleaseRequest {
        lease_id: l2.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(502),
        error_class: Some(ErrorClass::Server5xx),
        error_signature: None,
        error_message: Some("upstream_502".to_owned()),
        retry_after_sec: Some(15),
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });

    // Put sess-3 into the pool wait queue while vm1 is full and vm2 is cooled.
    let eng_wait = Arc::clone(&eng);
    let waiter = tokio::spawn(async move {
        eng_wait
            .acquire(base_req(
                "req-wait",
                "pool_1",
                "claude-opus-4-6",
                ModelFamily::Claude,
                "sess-3",
                None,
            ))
            .await
    });
    tokio::time::sleep(Duration::from_millis(25)).await;

    let live = eng.live_snapshot();
    assert!(live.ok);
    assert_eq!(live.global_queue_depth, 1);
    let pool = live.pools.iter().find(|p| p.pool_id == "pool_1").unwrap();
    assert_eq!(pool.queue_depth, 1);

    let vm1 = live
        .nodes
        .iter()
        .find(|n| n.node_key == "claude_vm:vm1")
        .unwrap();
    assert_eq!(vm1.in_flight, 1);
    assert_eq!(vm1.active_sessions, 1);
    assert_eq!(vm1.sessions.len(), 1);
    assert_eq!(vm1.sessions[0].session_id, "sess-1");
    assert_eq!(vm1.sessions[0].inflight, 1);
    assert!(vm1.sessions[0].is_primary);

    let vm2 = live
        .nodes
        .iter()
        .find(|n| n.node_key == "claude_vm:vm2")
        .unwrap();
    assert!(vm2.cooldown_left_ms > 0);
    assert_eq!(vm2.consecutive_failures, 1);

    let vm1_rank = pool
        .ranked_nodes
        .iter()
        .find(|r| r.node_key == "claude_vm:vm1")
        .unwrap();
    assert_eq!(
        vm1_rank.availability_state,
        PoolAvailabilityState::Available
    );
    assert!(vm1_rank.restricted);
    // vm1 has 1 in-flight against max_concurrency=1 while its session book is 1/2:
    // the saturation split names the real cause instead of the legacy collapsed seats_full.
    assert_eq!(
        vm1_rank.restrict_reasons,
        vec![RestrictReason::ConcurrencyFull]
    );
    assert_eq!(vm1_rank.rank, Some(0));
    assert_eq!(vm1_rank.exclude_reason, None);

    let vm2_rank = pool
        .ranked_nodes
        .iter()
        .find(|r| r.node_key == "claude_vm:vm2")
        .unwrap();
    assert_eq!(
        vm2_rank.availability_state,
        PoolAvailabilityState::Unavailable
    );
    assert!(!vm2_rank.restricted);
    assert_eq!(
        vm2_rank.unavailable_reasons,
        vec![UnavailableReason::HardFaultCooldown]
    );
    assert_eq!(vm2_rank.rank, None);
    assert_eq!(vm2_rank.exclude_reason.as_deref(), Some("cooldown"));

    // Release l1 so waiter wakes up and finishes cleanly.
    release_ok(&eng, &l1.lease_id);
    let l3 = waiter.await.unwrap().unwrap();
    release_ok(&eng, &l3.lease_id);
}

#[tokio::test]
async fn session_affinity_first_false_preserves_pin_after_stood_in_spill() {
    let eng = SchedulerEngine::new(EngineOptions::default());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("pool_1"),
                session_overflow_policy: SessionOverflowPolicy::SpillImmediately,
                members: vec![
                    member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 1),
                    member_cfg("claude_vm:vm2", NodeType::ClaudeVm, "vm2", 2),
                ],
                ..Default::default()
            }],
            nodes: vec![
                node_cfg(
                    "claude_vm:vm1",
                    NodeType::ClaudeVm,
                    "vm1",
                    Provider::Anthropic,
                    8,
                    1,
                    1,
                ),
                node_cfg(
                    "claude_vm:vm2",
                    NodeType::ClaudeVm,
                    "vm2",
                    Provider::Anthropic,
                    8,
                    2,
                    2,
                ),
            ],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    // Session "s-home" commits on vm1.
    let r1 = eng
        .acquire(base_req(
            "r1",
            "pool_1",
            "claude-opus-4-6",
            ModelFamily::Claude,
            "s-home",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(r1.selected_node.node_key, "claude_vm:vm1");
    eng.commit(CommitRequest {
        lease_id: r1.lease_id.clone(),
    });
    release_ok(&eng, &r1.lease_id);

    // Occupy vm1 with another session so "s-home" must spill to vm2.
    let mut hold_req = base_req(
        "r-hold",
        "pool_1",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s-other",
        None,
    );
    hold_req.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    let holder = eng.acquire(hold_req).await.unwrap();
    assert_eq!(holder.selected_node.node_key, "claude_vm:vm1");

    // 1. session_affinity_first = false -> commit on spillover node vm2 keeps pin on vm1.
    let mut spill_req = base_req(
        "r2",
        "pool_1",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s-home",
        None,
    );
    spill_req.session_affinity_first = false;
    let r2 = eng.acquire(spill_req).await.unwrap();
    assert_eq!(r2.selected_node.node_key, "claude_vm:vm2");
    assert!(r2.stood_in);
    eng.commit(CommitRequest {
        lease_id: r2.lease_id.clone(),
    });
    release_ok(&eng, &r2.lease_id);
    release_ok(&eng, &holder.lease_id);

    // Next turn of "s-home" returns to vm1!
    let r3 = eng
        .acquire(base_req(
            "r3",
            "pool_1",
            "claude-opus-4-6",
            ModelFamily::Claude,
            "s-home",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(r3.selected_node.node_key, "claude_vm:vm1");
    release_ok(&eng, &r3.lease_id);

    // 1b. session_affinity_first = true (default): a transient busy spill is still only a stand-in,
    //     so the home pin stays on vm1 and the next turn goes back there. A fresh session is used so
    //     no stand-in node is remembered from step 1.
    let r1b = eng
        .acquire(base_req(
            "r1b",
            "pool_1",
            "claude-opus-4-6",
            ModelFamily::Claude,
            "s-home-2",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(r1b.selected_node.node_key, "claude_vm:vm1");
    eng.commit(CommitRequest {
        lease_id: r1b.lease_id.clone(),
    });
    release_ok(&eng, &r1b.lease_id);
    let mut hold2_req = base_req(
        "r-hold-2",
        "pool_1",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s-other",
        None,
    );
    hold2_req.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    let holder2 = eng.acquire(hold2_req).await.unwrap();
    assert_eq!(holder2.selected_node.node_key, "claude_vm:vm1");
    let r3b = eng
        .acquire(base_req(
            "r3b",
            "pool_1",
            "claude-opus-4-6",
            ModelFamily::Claude,
            "s-home-2",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(r3b.selected_node.node_key, "claude_vm:vm2");
    assert!(r3b.stood_in);
    eng.commit(CommitRequest {
        lease_id: r3b.lease_id.clone(),
    });
    release_ok(&eng, &r3b.lease_id);
    release_ok(&eng, &holder2.lease_id);
    let r3c = eng
        .acquire(base_req(
            "r3c",
            "pool_1",
            "claude-opus-4-6",
            ModelFamily::Claude,
            "s-home-2",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(r3c.selected_node.node_key, "claude_vm:vm1");
    release_ok(&eng, &r3c.lease_id);

    // 2. session_affinity_first = true (default) -> commit on spillover node vm2 moves pin to vm2
    //    when home node vm1 is temporarily unavailable (e.g. rate-limit cooldown), whereas transient
    //    busy spill always preserves the home pin as a temporary stand-in.
    let mut cd_req = base_req(
        "r-cd-trigger",
        "pool_1",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s-cd-trigger",
        None,
    );
    cd_req.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    let cd_lease = eng.acquire(cd_req).await.unwrap();
    assert_eq!(cd_lease.selected_node.node_key, "claude_vm:vm1");
    eng.release(ReleaseRequest {
        lease_id: cd_lease.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::RateLimit429),
        error_signature: None,
        error_message: Some("rate limited".to_owned()),
        retry_after_sec: Some(60),
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });

    let r4 = eng
        .acquire(base_req(
            "r4",
            "pool_1",
            "claude-opus-4-6",
            ModelFamily::Claude,
            "s-home",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(r4.selected_node.node_key, "claude_vm:vm2");
    eng.commit(CommitRequest {
        lease_id: r4.lease_id.clone(),
    });
    release_ok(&eng, &r4.lease_id);
    eng.unrest(UnrestRequest {
        node_key: CompactString::const_new("claude_vm:vm1"),
        model_scope: None,
        permanent_only: false,
        ..Default::default()
    });

    let r5 = eng
        .acquire(base_req(
            "r5",
            "pool_1",
            "claude-opus-4-6",
            ModelFamily::Claude,
            "s-home",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(r5.selected_node.node_key, "claude_vm:vm2");
    release_ok(&eng, &r5.lease_id);
}

#[tokio::test]
async fn global_custom_prompt_mode_resolves_for_anthropic_and_blocks_cross_prompt_fallback_to_official()
 {
    let eng = SchedulerEngine::new(EngineOptions::default());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            global_prompt_policy: GlobalPromptPolicy {
                mode: SystemPromptMode::Custom,
                preset: CompactString::const_new("custom"),
                text: String::new(),
                client_system_policy: ClientSystemPolicy::PrependPool,
            },
            pools: vec![
                PoolConfig {
                    id: CompactString::const_new("p_custom_inherit"),
                    provider_scope: ProviderScope::Mixed,
                    system_prompt_mode: SystemPromptMode::InheritGlobal,
                    queue_wait_ms: 0,
                    members: vec![
                        member_cfg("claude_vm:v1", NodeType::ClaudeVm, "v1", 1),
                        member_cfg("codex_vm:o1", NodeType::CodexVm, "o1", 2),
                        member_cfg("gemini_env:g1", NodeType::GeminiEnv, "g1", 3),
                    ],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("p_custom_anth"),
                    provider_scope: ProviderScope::Anthropic,
                    system_prompt_mode: SystemPromptMode::InheritGlobal,
                    fallback_pool_id: Some(CompactString::const_new("p_official")),
                    allow_cross_prompt_fallback: false,
                    queue_wait_ms: 0,
                    members: vec![member_cfg("claude_vm:v1", NodeType::ClaudeVm, "v1", 1)],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("p_official"),
                    provider_scope: ProviderScope::Anthropic,
                    system_prompt_mode: SystemPromptMode::Official,
                    members: vec![member_cfg("claude_vm:v2", NodeType::ClaudeVm, "v2", 1)],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("p_custom_cross_allowed"),
                    provider_scope: ProviderScope::Anthropic,
                    system_prompt_mode: SystemPromptMode::InheritGlobal,
                    fallback_pool_id: Some(CompactString::const_new("p_official")),
                    allow_cross_prompt_fallback: true,
                    queue_wait_ms: 0,
                    members: vec![member_cfg("claude_vm:v1", NodeType::ClaudeVm, "v1", 1)],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("p_custom_peer"),
                    provider_scope: ProviderScope::Anthropic,
                    system_prompt_mode: SystemPromptMode::InheritGlobal,
                    fallback_pool_id: Some(CompactString::const_new("p_custom_target")),
                    allow_cross_prompt_fallback: false,
                    queue_wait_ms: 0,
                    members: vec![member_cfg("claude_vm:v1", NodeType::ClaudeVm, "v1", 1)],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("p_custom_target"),
                    provider_scope: ProviderScope::Anthropic,
                    system_prompt_mode: SystemPromptMode::InheritGlobal,
                    members: vec![member_cfg("claude_vm:v2", NodeType::ClaudeVm, "v2", 1)],
                    ..Default::default()
                },
            ],
            nodes: vec![
                node_cfg(
                    "claude_vm:v1",
                    NodeType::ClaudeVm,
                    "v1",
                    Provider::Anthropic,
                    8,
                    4,
                    4,
                ),
                node_cfg(
                    "claude_vm:v2",
                    NodeType::ClaudeVm,
                    "v2",
                    Provider::Anthropic,
                    5,
                    4,
                    4,
                ),
                node_cfg(
                    "codex_vm:o1",
                    NodeType::CodexVm,
                    "o1",
                    Provider::Openai,
                    8,
                    4,
                    4,
                ),
                node_cfg(
                    "gemini_env:g1",
                    NodeType::GeminiEnv,
                    "g1",
                    Provider::Google,
                    8,
                    4,
                    4,
                ),
            ],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let r_anth = eng
        .acquire(base_req(
            "r_custom_anth",
            "p_custom_inherit",
            "claude-sonnet-4-6",
            ModelFamily::Claude,
            "s_custom_1",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(r_anth.prompt_policy.mode, SystemPromptMode::Custom);
    assert_eq!(r_anth.prompt_policy.preset.as_deref(), Some("custom"));
    assert_eq!(r_anth.prompt_policy.source, PromptPolicySource::Global);

    let r_openai = eng
        .acquire(base_req(
            "r_custom_oai",
            "p_custom_inherit",
            "gpt-5",
            ModelFamily::Openai,
            "s_custom_2",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(r_openai.prompt_policy.mode, SystemPromptMode::Passthrough);
    assert_eq!(
        r_openai.prompt_policy.source,
        PromptPolicySource::ProviderExempt
    );

    let r_gem = eng
        .acquire(base_req(
            "r_custom_gem",
            "p_custom_inherit",
            "gemini-2.5-pro",
            ModelFamily::Gemini,
            "s_custom_3",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(r_gem.prompt_policy.mode, SystemPromptMode::Passthrough);
    assert_eq!(
        r_gem.prompt_policy.source,
        PromptPolicySource::ProviderExempt
    );

    release_ok(&eng, &r_anth.lease_id);
    release_ok(&eng, &r_openai.lease_id);
    release_ok(&eng, &r_gem.lease_id);

    // Put v1 unschedulable so p_custom_inherit tries fallback -> must NOT cross to Official.
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:v1"),
            schedulable: Some(false),
            ..Default::default()
        }],
    });

    let mut req_blocked = base_req(
        "r_custom_fb_block",
        "p_custom_anth",
        "claude-sonnet-4-6",
        ModelFamily::Claude,
        "s_custom_fb1",
        None,
    );
    req_blocked.api_key_scope.default_pool_id = Some(CompactString::const_new("p_custom_anth"));
    req_blocked.api_key_scope.allowed_pool_ids = vec![
        CompactString::const_new("p_custom_anth"),
        CompactString::const_new("p_official"),
    ];
    let fb_err = eng.acquire(req_blocked).await.unwrap_err();
    assert_eq!(fb_err.code(), ErrorCode::PoolExhausted);

    let mut req_cross_ok = base_req(
        "r_custom_fb_allow",
        "p_custom_cross_allowed",
        "claude-sonnet-4-6",
        ModelFamily::Claude,
        "s_custom_fb2",
        None,
    );
    req_cross_ok.api_key_scope.default_pool_id =
        Some(CompactString::const_new("p_custom_cross_allowed"));
    req_cross_ok.api_key_scope.allowed_pool_ids = vec![
        CompactString::const_new("p_custom_cross_allowed"),
        CompactString::const_new("p_official"),
    ];
    let fb_ok = eng.acquire(req_cross_ok).await.unwrap();
    assert_eq!(fb_ok.resolved_pool_id, "p_official");
    assert_eq!(fb_ok.prompt_policy.mode, SystemPromptMode::Official);
    release_ok(&eng, &fb_ok.lease_id);

    let mut req_peer_ok = base_req(
        "r_custom_peer_ok",
        "p_custom_peer",
        "claude-sonnet-4-6",
        ModelFamily::Claude,
        "s_custom_fb3",
        None,
    );
    req_peer_ok.api_key_scope.default_pool_id = Some(CompactString::const_new("p_custom_peer"));
    req_peer_ok.api_key_scope.allowed_pool_ids = vec![
        CompactString::const_new("p_custom_peer"),
        CompactString::const_new("p_custom_target"),
    ];
    let peer_ok = eng.acquire(req_peer_ok).await.unwrap();
    assert_eq!(peer_ok.resolved_pool_id, "p_custom_target");
    assert_eq!(peer_ok.prompt_policy.mode, SystemPromptMode::Custom);
    assert_eq!(peer_ok.prompt_policy.source, PromptPolicySource::Global);
    release_ok(&eng, &peer_ok.lease_id);
}

#[tokio::test]
async fn sticky_ssot_generations_reset_spill_and_subagent_parent_node() {
    let eng = SchedulerEngine::new(EngineOptions::default());
    let pool = PoolConfig {
        id: CompactString::const_new("pool_ssot"),
        session_overflow_policy: SessionOverflowPolicy::SpillImmediately,
        members: vec![
            member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 1),
            member_cfg("claude_vm:vm2", NodeType::ClaudeVm, "vm2", 2),
        ],
        ..Default::default()
    };
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![pool],
            nodes: vec![
                node_cfg(
                    "claude_vm:vm1",
                    NodeType::ClaudeVm,
                    "vm1",
                    Provider::Anthropic,
                    8,
                    4,
                    4,
                ),
                node_cfg(
                    "claude_vm:vm2",
                    NodeType::ClaudeVm,
                    "vm2",
                    Provider::Anthropic,
                    7,
                    4,
                    4,
                ),
            ],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    // Turn 1: fresh session -> vm1, gen 1
    let t1 = eng
        .acquire(base_req(
            "t1",
            "pool_ssot",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_ssot",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(t1.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(t1.prior_node_key, None);
    assert_eq!(t1.prior_generation, 0);
    assert!(!t1.keep_session_pin);
    assert_eq!(t1.reset_generation, 0);
    assert_eq!(t1.sticky_generation, 1);
    eng.commit(CommitRequest {
        lease_id: t1.lease_id.clone(),
    });
    release_ok(&eng, &t1.lease_id);

    // Turn 2: same slot -> vm1, prior_gen=1, sticky_generation=1
    let t2 = eng
        .acquire(base_req(
            "t2",
            "pool_ssot",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_ssot",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(t2.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(t2.prior_node_key.as_deref(), Some("claude_vm:vm1"));
    assert_eq!(t2.prior_generation, 1);
    assert!(!t2.keep_session_pin);
    assert_eq!(t2.reset_generation, 0);
    assert_eq!(t2.sticky_generation, 1);
    eng.commit(CommitRequest {
        lease_id: t2.lease_id.clone(),
    });
    release_ok(&eng, &t2.lease_id);

    // Temporary borrow/spill via model gate (keep_session_pin = true): must NOT move vm1 pin!
    let mut spill_req = base_req(
        "t_spill",
        "pool_ssot",
        "claude-opus-4",
        ModelFamily::Claude,
        "s_ssot",
        None,
    );
    spill_req.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:vm2")];
    spill_req.keep_pin_on_model_gate = true;
    spill_req.model_gated_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    let t_spill = eng.acquire(spill_req).await.unwrap();
    assert_eq!(t_spill.selected_node.node_key, "claude_vm:vm2");
    assert_eq!(t_spill.prior_node_key.as_deref(), Some("claude_vm:vm1"));
    assert_eq!(t_spill.prior_generation, 1);
    assert!(t_spill.keep_session_pin);
    assert_eq!(t_spill.sticky_generation, 2);
    eng.commit(CommitRequest {
        lease_id: t_spill.lease_id.clone(),
    });
    release_ok(&eng, &t_spill.lease_id);

    // Returning to vm1 restores exact prior gen=1
    let t_back = eng
        .acquire(base_req(
            "t_back",
            "pool_ssot",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_ssot",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(t_back.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(t_back.prior_node_key.as_deref(), Some("claude_vm:vm1"));
    assert_eq!(t_back.prior_generation, 1);
    assert_eq!(t_back.sticky_generation, 1);
    release_ok(&eng, &t_back.lease_id);

    // Switch A -> B -> A monotonically advances generation (1 -> 2 -> 3)
    let mut r_b = base_req(
        "r_b",
        "pool_ssot",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_ssot",
        None,
    );
    r_b.exclude_nodes = vec![CompactString::const_new("claude_vm:vm1")];
    let a_b = eng.acquire(r_b).await.unwrap();
    assert_eq!(a_b.selected_node.node_key, "claude_vm:vm2");
    assert_eq!(a_b.prior_node_key.as_deref(), Some("claude_vm:vm1"));
    assert_eq!(a_b.prior_generation, 1);
    assert_eq!(a_b.sticky_generation, 2);
    eng.commit(CommitRequest {
        lease_id: a_b.lease_id.clone(),
    });
    release_ok(&eng, &a_b.lease_id);

    let mut r_a2 = base_req(
        "r_a2",
        "pool_ssot",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_ssot",
        None,
    );
    r_a2.exclude_nodes = vec![CompactString::const_new("claude_vm:vm2")];
    let a_2 = eng.acquire(r_a2).await.unwrap();
    assert_eq!(a_2.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(a_2.prior_node_key.as_deref(), Some("claude_vm:vm2"));
    assert_eq!(a_2.prior_generation, 2);
    assert_eq!(a_2.sticky_generation, 3);
    eng.commit(CommitRequest {
        lease_id: a_2.lease_id.clone(),
    });
    release_ok(&eng, &a_2.lease_id);

    // Subagent cross-slot reports parent_node_key == vm1
    let mut sub_req = base_req(
        "r_sub",
        "pool_ssot",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_sub",
        None,
    );
    sub_req.parent_session_id = Some(CompactString::const_new("s_ssot"));
    sub_req.exclude_nodes = vec![CompactString::const_new("claude_vm:vm1")];
    let sub = eng.acquire(sub_req).await.unwrap();
    assert_eq!(sub.selected_node.node_key, "claude_vm:vm2");
    assert_eq!(sub.parent_node_key.as_deref(), Some("claude_vm:vm1"));
    release_ok(&eng, &sub.lease_id);

    // Explicit delete_sticky(record_reset: true) -> deleted == 1, wm == 3; nonexistent -> deleted == 0
    let del_missing = eng.delete_sticky(&StickyQuery {
        session_id: Some(CompactString::const_new("no_such_session")),
        record_reset: Some(false),
        ..Default::default()
    });
    assert_eq!(del_missing.deleted, 0);
    assert!(del_missing.reset_watermarks.is_empty());

    let del_hit = eng.delete_sticky(&StickyQuery {
        session_id: Some(CompactString::const_new("s_ssot")),
        ..Default::default()
    });
    assert_eq!(del_hit.deleted, 1);
    assert_eq!(del_hit.reset_watermarks.len(), 1);
    assert_eq!(del_hit.reset_watermarks[0].scope_key, "session:s_ssot");
    assert_eq!(del_hit.reset_watermarks[0].reset_generation, 3);

    // Pre-commit re-acquire after reset sees reset_generation=3, sticky_generation=4 even if dropped without commit
    let pre = eng
        .acquire(base_req(
            "r_pre",
            "pool_ssot",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_ssot",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(pre.prior_node_key, None);
    assert_eq!(pre.prior_generation, 0);
    assert_eq!(pre.reset_generation, 3);
    assert_eq!(pre.sticky_generation, 4);
    release_ok(&eng, &pre.lease_id);

    // Retry commits gen=4, consuming watermark monotonically for subsequent turn
    let post = eng
        .acquire(base_req(
            "r_post",
            "pool_ssot",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_ssot",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(post.reset_generation, 3);
    assert_eq!(post.sticky_generation, 4);
    eng.commit(CommitRequest {
        lease_id: post.lease_id.clone(),
    });
    release_ok(&eng, &post.lease_id);

    let settled = eng
        .acquire(base_req(
            "r_settled",
            "pool_ssot",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_ssot",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(settled.prior_node_key.as_deref(), Some("claude_vm:vm1"));
    assert_eq!(settled.prior_generation, 4);
    assert_eq!(settled.reset_generation, 0);
    assert_eq!(settled.sticky_generation, 4);
    release_ok(&eng, &settled.lease_id);

    // delete_sticky(record_reset: false) removes binding without emitting reset watermark
    let nr1 = eng
        .acquire(base_req(
            "nr1",
            "pool_ssot",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_no_wm",
            None,
        ))
        .await
        .unwrap();
    eng.commit(CommitRequest {
        lease_id: nr1.lease_id.clone(),
    });
    release_ok(&eng, &nr1.lease_id);
    let del_quiet = eng.delete_sticky(&StickyQuery {
        session_id: Some(CompactString::const_new("s_no_wm")),
        record_reset: Some(false),
        ..Default::default()
    });
    assert_eq!(del_quiet.deleted, 1);
    assert!(del_quiet.reset_watermarks.is_empty());
    let nr2 = eng
        .acquire(base_req(
            "nr2",
            "pool_ssot",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_no_wm",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(nr2.reset_generation, 0);
    assert_eq!(nr2.sticky_generation, 1);
    release_ok(&eng, &nr2.lease_id);
}

#[tokio::test]
async fn runtime_max_concurrency_and_kernel_busy_telemetry_guard_preserve_session_stick() {
    let eng = SchedulerEngine::new(EngineOptions::default());
    let snap = ConfigSnapshot {
        config_version: 1,
        pools: vec![PoolConfig {
            id: CompactString::const_new("pool_rt_guard"),
            session_overflow_policy: SessionOverflowPolicy::Strict,
            session_busy_wait_ms: 0,
            queue_wait_ms: 0,
            unbound_idle_first_window_seconds: 0,
            members: vec![member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 0)],
            ..Default::default()
        }],
        nodes: vec![node_cfg(
            "claude_vm:vm1",
            NodeType::ClaudeVm,
            "vm1",
            Provider::Anthropic,
            9,
            4,
            4,
        )],
        ..Default::default()
    };
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snap,
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    // Seed a committed session pin on vm1
    let seed = eng
        .acquire(base_req(
            "seed_pin",
            "pool_rt_guard",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_pin",
            None,
        ))
        .await
        .unwrap();
    eng.commit(CommitRequest {
        lease_id: seed.lease_id.clone(),
    });
    release_ok(&eng, &seed.lease_id);

    // 1. Dynamic runtime_max_concurrency clamps admission below static max_concurrency (4 -> 2)
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm1"),
            runtime_max_concurrency: Some(Some(2)),
            ..Default::default()
        }],
    });
    let live_clamped = eng.live_snapshot();
    assert_eq!(live_clamped.nodes[0].max_concurrency, 4);
    assert_eq!(live_clamped.nodes[0].effective_max_concurrency, 2);
    assert!(!live_clamped.nodes[0].kernel_busy);

    let mut req_a = base_req(
        "rt_a",
        "pool_rt_guard",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_a",
        None,
    );
    req_a.no_queue = true;
    let mut req_b = base_req(
        "rt_b",
        "pool_rt_guard",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_b",
        None,
    );
    req_b.no_queue = true;
    let mut req_c = base_req(
        "rt_c",
        "pool_rt_guard",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_c",
        None,
    );
    req_c.no_queue = true;

    let la = eng.acquire(req_a).await.unwrap();
    let lb = eng.acquire(req_b).await.unwrap();
    let err_c = eng.acquire(req_c.clone()).await.unwrap_err();
    assert_eq!(err_c.code(), ErrorCode::PoolExhausted);

    // Clearing runtime_max_concurrency (Some(None)) restores static ceiling 4
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm1"),
            runtime_max_concurrency: Some(None),
            ..Default::default()
        }],
    });
    assert_eq!(eng.live_snapshot().nodes[0].effective_max_concurrency, 4);
    let lc = eng.acquire(req_c).await.unwrap();
    release_ok(&eng, &la.lease_id);
    release_ok(&eng, &lb.lease_id);
    release_ok(&eng, &lc.lease_id);

    // 2. kernel_busy blocks reservations without marking node unschedulable or evicting SessionStick
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm1"),
            kernel_busy: Some(true),
            ..Default::default()
        }],
    });
    let live_busy = eng.live_snapshot();
    assert!(live_busy.nodes[0].schedulable);
    assert!(live_busy.nodes[0].kernel_busy);

    let mut req_pin_busy = base_req(
        "pin_busy",
        "pool_rt_guard",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_pin",
        None,
    );
    req_pin_busy.no_queue = true;
    let busy_err = eng.acquire(req_pin_busy).await.unwrap_err();
    assert_eq!(busy_err.code(), ErrorCode::SessionNodeBusy);
    let ScheduleError::SessionNodeBusy { explain, .. } = busy_err else {
        panic!("expected SessionNodeBusy");
    };
    assert!(
        explain
            .affinity
            .notes
            .iter()
            .any(|n| n.why == AffinityWhy::SessionSpillBusy && n.node == "claude_vm:vm1")
    );

    let sticks = eng.query_sticky(&StickyQuery {
        session_id: Some(CompactString::const_new("s_pin")),
        record_reset: Some(false),
        ..Default::default()
    });
    assert_eq!(sticks.bindings.len(), 1);
    assert_eq!(sticks.bindings[0].node_key, "claude_vm:vm1");

    // Once kernel_busy clears, s_pin resumes on vm1 with SessionHit
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm1"),
            kernel_busy: Some(false),
            ..Default::default()
        }],
    });
    let resumed = eng
        .acquire(base_req(
            "pin_resumed",
            "pool_rt_guard",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_pin",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resumed.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(resumed.explain.affinity.why, Some(AffinityWhy::SessionHit));
    release_ok(&eng, &resumed.lease_id);
}

#[tokio::test]
async fn kernel_ready_slots_zero_blocks_new_sessions_but_keeps_own_sticky_session() {
    let eng = SchedulerEngine::new(EngineOptions::default());
    let snap = ConfigSnapshot {
        config_version: 1,
        pools: vec![PoolConfig {
            id: CompactString::const_new("pool_ready_slots"),
            session_overflow_policy: SessionOverflowPolicy::Strict,
            session_busy_wait_ms: 0,
            queue_wait_ms: 0,
            unbound_idle_first_window_seconds: 0,
            members: vec![member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 0)],
            ..Default::default()
        }],
        nodes: vec![node_cfg(
            "claude_vm:vm1",
            NodeType::ClaudeVm,
            "vm1",
            Provider::Anthropic,
            9,
            4,
            4,
        )],
        ..Default::default()
    };
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snap,
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    // Seed a committed session pin on vm1 (the session whose process is resident in the kernel).
    let seed = eng
        .acquire(base_req(
            "seed_pin",
            "pool_ready_slots",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_pin",
            None,
        ))
        .await
        .unwrap();
    eng.commit(CommitRequest {
        lease_id: seed.lease_id.clone(),
    });
    release_ok(&eng, &seed.lease_id);

    // The wrap kernel reports every process slot taken (`ready_slots == 0`).
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::DataPlane,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm1"),
            kernel_ready_slots: Some(Some(0)),
            ..Default::default()
        }],
    });
    let live = eng.live_snapshot();
    let node = &live.nodes[0];
    assert!(node.schedulable, "a full kernel must not flip schedulable");
    assert_eq!(node.kernel_ready_slots, Some(0));
    // A full kernel and a full primary-session book are distinct causes (#4380).
    let pool = &live.pools[0];
    let entry = pool
        .ranked_nodes
        .iter()
        .find(|e| e.node_key == "claude_vm:vm1")
        .expect("vm1 must stay in the ranked pool view");
    assert!(
        entry.restricted,
        "kernel-ready-slots=0 must mark the node restricted in the rank view"
    );
    assert_eq!(entry.restrict_reasons, [RestrictReason::KernelBusy]);
    assert_eq!(node.restrict_reasons, entry.restrict_reasons);
    assert!(!node.kernel_busy);

    // A NEW session is refused admission for this node (nothing else in the pool).
    let mut req_new = base_req(
        "new_session",
        "pool_ready_slots",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_new",
        None,
    );
    req_new.no_queue = true;
    let err_new = eng.acquire(req_new).await.unwrap_err();
    assert_eq!(err_new.code(), ErrorCode::PoolExhausted);

    let mut admin = base_req(
        "diagnostic",
        "pool_ready_slots",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_admin",
        None,
    );
    admin.is_admin_diagnostic = true;
    admin.pin_node_key = Some(CompactString::const_new("claude_vm:vm1"));
    let diagnostic = eng.acquire(admin).await.unwrap();
    release_ok(&eng, &diagnostic.lease_id);

    // The session already resident on the kernel keeps being served by its own process.
    let resumed = eng
        .acquire(base_req(
            "pin_resumed",
            "pool_ready_slots",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_pin",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resumed.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(resumed.explain.affinity.why, Some(AffinityWhy::SessionHit));
    release_ok(&eng, &resumed.lease_id);

    // A freed slot re-admits new sessions again.
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::DataPlane,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm1"),
            kernel_ready_slots: Some(Some(2)),
            ..Default::default()
        }],
    });
    let mut req_new2 = base_req(
        "new_session2",
        "pool_ready_slots",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_new2",
        None,
    );
    req_new2.no_queue = true;
    let admitted = eng.acquire(req_new2).await.unwrap();
    assert_eq!(admitted.selected_node.node_key, "claude_vm:vm1");
    release_ok(&eng, &admitted.lease_id);
    let live2 = eng.live_snapshot();
    let entry2 = live2.pools[0]
        .ranked_nodes
        .iter()
        .find(|e| e.node_key == "claude_vm:vm1")
        .expect("vm1 must stay in the ranked pool view");
    assert!(
        !entry2.restricted,
        "a freed kernel must clear the rank-view restriction"
    );
}

#[tokio::test]
async fn kernel_ready_slots_not_reported_leaves_admission_to_the_seat_estimate() {
    let eng = SchedulerEngine::new(EngineOptions::default());
    let snap = ConfigSnapshot {
        config_version: 1,
        pools: vec![PoolConfig {
            id: CompactString::const_new("pool_ready_none"),
            session_overflow_policy: SessionOverflowPolicy::Strict,
            session_busy_wait_ms: 0,
            queue_wait_ms: 0,
            unbound_idle_first_window_seconds: 0,
            members: vec![member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 0)],
            ..Default::default()
        }],
        nodes: vec![node_cfg(
            "claude_vm:vm1",
            NodeType::ClaudeVm,
            "vm1",
            Provider::Anthropic,
            9,
            4,
            4,
        )],
        ..Default::default()
    };
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snap,
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    // No kernel report at all (a native or not-yet-probed slot): admission is unchanged.
    let mut req = base_req(
        "plain",
        "pool_ready_none",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_x",
        None,
    );
    req.no_queue = true;
    let got = eng.acquire(req).await.unwrap();
    assert_eq!(got.selected_node.node_key, "claude_vm:vm1");
    release_ok(&eng, &got.lease_id);
    let live = eng.live_snapshot();
    assert_eq!(live.nodes[0].kernel_ready_slots, None);
    // No numeric report must NOT look like a seat-saturated kernel in the rank view.
    let entry = live.pools[0]
        .ranked_nodes
        .iter()
        .find(|e| e.node_key == "claude_vm:vm1")
        .expect("vm1 must stay in the ranked pool view");
    assert!(
        !entry.restricted,
        "a node without a kernel report must not be restricted by this feature"
    );

    // An explicit withdrawal (`Some(None)`) after a numeric zero report clears the
    // capacity gate and wakes waiters (kernel switched to one that no longer reports).
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::DataPlane,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm1"),
            kernel_ready_slots: Some(Some(0)),
            ..Default::default()
        }],
    });
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::DataPlane,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm1"),
            kernel_ready_slots: Some(None),
            ..Default::default()
        }],
    });
    let live2 = eng.live_snapshot();
    assert_eq!(live2.nodes[0].kernel_ready_slots, None);
    let mut req2 = base_req(
        "after_withdrawal",
        "pool_ready_none",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_w",
        None,
    );
    req2.no_queue = true;
    let got2 = eng.acquire(req2).await.unwrap();
    assert_eq!(got2.selected_node.node_key, "claude_vm:vm1");
    release_ok(&eng, &got2.lease_id);
}

#[tokio::test]
async fn kernel_ready_slots_expire_despite_partial_updates_and_control_plane_replays() {
    let clock = Arc::new(scheduler_core::ManualClock::new(100_000));
    let eng = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    eng.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);
    let snap = ConfigSnapshot {
        config_version: 1,
        pools: vec![PoolConfig {
            id: CompactString::const_new("pool_ready_prod"),
            session_overflow_policy: SessionOverflowPolicy::Strict,
            session_busy_wait_ms: 0,
            queue_wait_ms: 0,
            unbound_idle_first_window_seconds: 0,
            members: vec![member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 0)],
            ..Default::default()
        }],
        nodes: vec![node_cfg(
            "claude_vm:vm1",
            NodeType::ClaudeVm,
            "vm1",
            Provider::Anthropic,
            9,
            4,
            4,
        )],
        ..Default::default()
    };
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snap,
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let key = CompactString::const_new("claude_vm:vm1");
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::DataPlane,
        nodes: vec![NodeTelemetryUpdate {
            node_key: key.clone(),
            kernel_ready_slots: Some(Some(0)),
            kernel_ready_slots_ttl_ms: Some(42_000),
            ..Default::default()
        }],
    });
    clock.advance_ms(41_999);
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::ControlPlane,
        nodes: vec![NodeTelemetryUpdate {
            node_key: key.clone(),
            kernel_ready_slots: Some(Some(2)),
            ..Default::default()
        }],
    });
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::DataPlane,
        nodes: vec![NodeTelemetryUpdate {
            node_key: key,
            external_in_flight: Some(0),
            ..Default::default()
        }],
    });
    assert_eq!(eng.live_snapshot().nodes[0].kernel_ready_slots, Some(0));
    clock.advance_ms(1);
    let expired = eng.live_snapshot();
    assert_eq!(expired.nodes[0].kernel_ready_slots, None);
    assert!(!expired.pools[0].ranked_nodes[0].restricted);
    let mut req = base_req(
        "expired",
        "pool_ready_prod",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_after_expiry",
        None,
    );
    req.no_queue = true;
    let lease = eng.acquire(req).await.unwrap();
    release_ok(&eng, &lease.lease_id);
}

#[tokio::test]
async fn keep_pin_on_model_gate_stand_in_remembers_reuses_reborrows_and_clears_on_ungated_spill() {
    let eng = SchedulerEngine::new(EngineOptions::default());
    let mut vm1_cfg = node_cfg(
        "claude_vm:vm1",
        NodeType::ClaudeVm,
        "vm1",
        Provider::Anthropic,
        9,
        1,
        4,
    );
    vm1_cfg.supported_models = vec![CompactString::const_new("claude-sonnet-4")];
    let snap = ConfigSnapshot {
        config_version: 1,
        pools: vec![PoolConfig {
            id: CompactString::const_new("pool_standin"),
            session_overflow_policy: SessionOverflowPolicy::SpillImmediately,
            unbound_idle_first_window_seconds: 0,
            members: vec![
                member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 0),
                member_cfg("claude_vm:vm2", NodeType::ClaudeVm, "vm2", 1),
                member_cfg("claude_vm:vm3", NodeType::ClaudeVm, "vm3", 2),
            ],
            ..Default::default()
        }],
        nodes: vec![
            // Home vm1 (tier 9, cap 1, sonnet-only), stand-in vm2 (tier 7, cap 2), higher-tier vm3 (tier 8, cap 1)
            vm1_cfg,
            node_cfg(
                "claude_vm:vm2",
                NodeType::ClaudeVm,
                "vm2",
                Provider::Anthropic,
                7,
                2,
                4,
            ),
            node_cfg(
                "claude_vm:vm3",
                NodeType::ClaudeVm,
                "vm3",
                Provider::Anthropic,
                8,
                1,
                4,
            ),
        ],
        ..Default::default()
    };
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snap,
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    // Seed s_home onto claude_vm:vm1
    let seed = eng
        .acquire(base_req(
            "t0",
            "pool_standin",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_home",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(seed.selected_node.node_key, "claude_vm:vm1");
    eng.commit(CommitRequest {
        lease_id: seed.lease_id.clone(),
    });
    release_ok(&eng, &seed.lease_id);

    // Hold vm3 busy during Turn 1 so Turn 1 borrows tier-7 vm2
    let mut hold_vm3_req = base_req(
        "hold_vm3",
        "pool_standin",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_other_vm3",
        None,
    );
    hold_vm3_req.exclude_nodes = vec![CompactString::const_new("claude_vm:vm1")];
    let hold_vm3 = eng.acquire(hold_vm3_req).await.unwrap();
    assert_eq!(hold_vm3.selected_node.node_key, "claude_vm:vm3");

    // Turn 1: model-gated on vm1 -> borrows vm2 and remembers stand_in_node = vm2
    let mut t1_req = base_req(
        "t1_gated",
        "pool_standin",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s_home",
        None,
    );
    t1_req.keep_pin_on_model_gate = true;
    t1_req.model_gated_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    let t1 = eng.acquire(t1_req).await.unwrap();
    assert_eq!(t1.selected_node.node_key, "claude_vm:vm2");
    assert!(t1.keep_session_pin);
    assert!(t1.stood_in);
    eng.commit(CommitRequest {
        lease_id: t1.lease_id.clone(),
    });
    release_ok(&eng, &t1.lease_id);
    release_ok(&eng, &hold_vm3.lease_id);

    // Home pin stays vm1
    let sticks_after_t1 = eng.query_sticky(&StickyQuery {
        session_id: Some(CompactString::const_new("s_home")),
        record_reset: Some(false),
        ..Default::default()
    });
    assert_eq!(sticks_after_t1.bindings[0].node_key, "claude_vm:vm1");

    // Turn 2: vm3 (tier 8) is now completely free, yet gated s_home hits remembered vm2 (tier 7)
    let mut t2_req = base_req(
        "t2_gated",
        "pool_standin",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s_home",
        None,
    );
    t2_req.keep_pin_on_model_gate = true;
    t2_req.model_gated_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    let t2 = eng.acquire(t2_req).await.unwrap();
    assert_eq!(t2.selected_node.node_key, "claude_vm:vm2");
    assert_eq!(
        t2.explain.affinity.why,
        Some(AffinityWhy::SessionStandInHit)
    );
    assert!(t2.keep_session_pin);
    assert!(t2.stood_in);
    eng.commit(CommitRequest {
        lease_id: t2.lease_id.clone(),
    });
    release_ok(&eng, &t2.lease_id);

    // Turn 3: ungated home turn lands on vm1 and MUST preserve stand_in_node = vm2
    let t3 = eng
        .acquire(base_req(
            "t3_home",
            "pool_standin",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_home",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(t3.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(t3.explain.affinity.why, Some(AffinityWhy::SessionHit));
    assert!(!t3.keep_session_pin);
    eng.commit(CommitRequest {
        lease_id: t3.lease_id.clone(),
    });
    release_ok(&eng, &t3.lease_id);

    // Turn 4: gated again -> still hits remembered vm2 (SessionStandInHit) despite vm3 being tier 8!
    let mut t4_req = base_req(
        "t4_gated",
        "pool_standin",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s_home",
        None,
    );
    t4_req.keep_pin_on_model_gate = true;
    t4_req.model_gated_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    let t4 = eng.acquire(t4_req).await.unwrap();
    assert_eq!(t4.selected_node.node_key, "claude_vm:vm2");
    assert_eq!(
        t4.explain.affinity.why,
        Some(AffinityWhy::SessionStandInHit)
    );
    eng.commit(CommitRequest {
        lease_id: t4.lease_id.clone(),
    });
    release_ok(&eng, &t4.lease_id);

    // Turn 5: stand-in vm2 becomes unschedulable -> re-borrows vm3 and updates stand_in_node to vm3
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm2"),
            schedulable: Some(false),
            ..Default::default()
        }],
    });
    let mut t5_req = base_req(
        "t5_reborrow",
        "pool_standin",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s_home",
        None,
    );
    t5_req.keep_pin_on_model_gate = true;
    t5_req.model_gated_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    let t5 = eng.acquire(t5_req).await.unwrap();
    assert_eq!(t5.selected_node.node_key, "claude_vm:vm3");
    assert!(t5.keep_session_pin);
    assert!(t5.stood_in);
    eng.commit(CommitRequest {
        lease_id: t5.lease_id.clone(),
    });
    release_ok(&eng, &t5.lease_id);

    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm2"),
            schedulable: Some(true),
            ..Default::default()
        }],
    });
    let mut t5_verify_req = base_req(
        "t5_verify_vm3",
        "pool_standin",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s_home",
        None,
    );
    t5_verify_req.keep_pin_on_model_gate = true;
    t5_verify_req.model_gated_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    let t5_verify = eng.acquire(t5_verify_req).await.unwrap();
    assert_eq!(t5_verify.selected_node.node_key, "claude_vm:vm3");
    assert_eq!(
        t5_verify.explain.affinity.why,
        Some(AffinityWhy::SessionStandInHit)
    );
    release_ok(&eng, &t5_verify.lease_id);

    // Turn 6: ungated spill due to home node cooldown migrates pinned_node to vm2 and clears stand_in_node (was vm3)
    let mut cd_vm1_req = base_req(
        "cd_vm1",
        "pool_standin",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_cd_vm1",
        None,
    );
    cd_vm1_req.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    let cd_vm1 = eng.acquire(cd_vm1_req).await.unwrap();
    assert_eq!(cd_vm1.selected_node.node_key, "claude_vm:vm1");
    eng.release(ReleaseRequest {
        lease_id: cd_vm1.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::RateLimit429),
        error_signature: None,
        error_message: Some("rate limited".to_owned()),
        retry_after_sec: Some(60),
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });
    let mut hold_vm3_t6_req = base_req(
        "hold_vm3_t6",
        "pool_standin",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_occupy_vm3",
        None,
    );
    hold_vm3_t6_req.exclude_nodes = vec![CompactString::const_new("claude_vm:vm1")];
    let hold_vm3_t6 = eng.acquire(hold_vm3_t6_req).await.unwrap();
    assert_eq!(hold_vm3_t6.selected_node.node_key, "claude_vm:vm3");

    let t6 = eng
        .acquire(base_req(
            "t6_ungated_spill",
            "pool_standin",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_home",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(t6.selected_node.node_key, "claude_vm:vm2");
    assert!(!t6.keep_session_pin);
    eng.commit(CommitRequest {
        lease_id: t6.lease_id.clone(),
    });
    release_ok(&eng, &t6.lease_id);
    eng.unrest(UnrestRequest {
        node_key: CompactString::const_new("claude_vm:vm1"),
        model_scope: None,
        permanent_only: false,
        ..Default::default()
    });
    release_ok(&eng, &hold_vm3_t6.lease_id);

    let sticks_after_t6 = eng.query_sticky(&StickyQuery {
        session_id: Some(CompactString::const_new("s_home")),
        record_reset: Some(false),
        ..Default::default()
    });
    assert_eq!(sticks_after_t6.bindings[0].node_key, "claude_vm:vm2");

    // Turn 7: gating vm2 proves stand_in_node (previously vm3) was cleared -> TierRanked, NOT SessionStandInHit
    let mut t7_req = base_req(
        "t7_prove_cleared",
        "pool_standin",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s_home",
        None,
    );
    t7_req.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:vm3")];
    t7_req.keep_pin_on_model_gate = true;
    t7_req.model_gated_node_keys = vec![CompactString::const_new("claude_vm:vm2")];
    let t7 = eng.acquire(t7_req).await.unwrap();
    assert_eq!(t7.selected_node.node_key, "claude_vm:vm3");
    assert_eq!(t7.explain.affinity.why, Some(AffinityWhy::TierRanked));
    release_ok(&eng, &t7.lease_id);
}

#[tokio::test]
async fn unbound_idle_first_prefers_idle_active_skips_occupied_machine_home_and_respects_fill_or_zero_window()
 {
    let eng = SchedulerEngine::new(EngineOptions::default());
    let mut standby_vm3 = member_cfg("claude_vm:vm3", NodeType::ClaudeVm, "vm3", 2);
    standby_vm3.member_role = MemberRole::Standby;
    let base_pool = PoolConfig {
        id: CompactString::const_new("pool_idle"),
        intra_tier_strategy: IntraTierStrategy::CacheFirst,
        unbound_idle_first_window_seconds: 3_600,
        machine_sticky_enabled: true,
        members: vec![
            member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 0),
            member_cfg("claude_vm:vm2", NodeType::ClaudeVm, "vm2", 1),
            standby_vm3,
            member_cfg("claude_vm:vm4", NodeType::ClaudeVm, "vm4", 3),
        ],
        ..Default::default()
    };
    let nodes = vec![
        node_cfg(
            "claude_vm:vm1",
            NodeType::ClaudeVm,
            "vm1",
            Provider::Anthropic,
            9,
            4,
            4,
        ),
        node_cfg(
            "claude_vm:vm2",
            NodeType::ClaudeVm,
            "vm2",
            Provider::Anthropic,
            9,
            4,
            4,
        ),
        node_cfg(
            "claude_vm:vm3",
            NodeType::ClaudeVm,
            "vm3",
            Provider::Anthropic,
            9,
            4,
            4,
        ),
        node_cfg(
            "claude_vm:vm4",
            NodeType::ClaudeVm,
            "vm4",
            Provider::Anthropic,
            7,
            4,
            4,
        ),
    ];
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![base_pool.clone()],
            nodes: nodes.clone(),
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    // Seed conversation s_occ on vm1 with machine_id = mach_1, then release so in_flight == 0
    let occ = eng
        .acquire(base_req(
            "occ_1",
            "pool_idle",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_occ",
            Some("mach_1"),
        ))
        .await
        .unwrap();
    assert_eq!(occ.selected_node.node_key, "claude_vm:vm1");
    eng.commit(CommitRequest {
        lease_id: occ.lease_id.clone(),
    });
    release_ok(&eng, &occ.lease_id);

    // 1a. Pure unbound session (no machine_id) skips occupied Tier-9 vm1, avoids Standby vm3
    //     and lower-tier vm4, and lands on same-tier idle Active vm2 with UnboundIdleFirst.
    let u_pure = eng
        .acquire(base_req(
            "u_pure",
            "pool_idle",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_unbound_pure",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(u_pure.selected_node.node_key, "claude_vm:vm2");
    assert_eq!(
        u_pure.explain.affinity.why,
        Some(AffinityWhy::UnboundIdleFirst)
    );
    release_ok(&eng, &u_pure.lease_id);

    // 1b. Under CacheFirst, a new session from the SAME machine mach_1 reuses its warm intra-tier
    //     home vm1 (`MachineHomeHit`) when vm1 has free capacity, while a foreign machine mach_2
    //     avoids occupied vm1 and lands on same-tier idle vm2 (`UnboundIdleFirst`).
    let u1_same_machine = eng
        .acquire(base_req(
            "u_1_same",
            "pool_idle",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_same_m1",
            Some("mach_1"),
        ))
        .await
        .unwrap();
    assert_eq!(u1_same_machine.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(
        u1_same_machine.explain.affinity.why,
        Some(AffinityWhy::MachineHomeHit)
    );
    release_ok(&eng, &u1_same_machine.lease_id);

    let u1 = eng
        .acquire(base_req(
            "u_1",
            "pool_idle",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_new1",
            Some("mach_2"),
        ))
        .await
        .unwrap();
    assert_eq!(u1.selected_node.node_key, "claude_vm:vm2");
    assert_eq!(u1.explain.affinity.why, Some(AffinityWhy::UnboundIdleFirst));
    eng.commit(CommitRequest {
        lease_id: u1.lease_id.clone(),
    });
    release_ok(&eng, &u1.lease_id);

    // Machine stick for mach_1 MUST remain on vm1
    let m_sticks = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Machine),
        machine_id: Some(CompactString::const_new("mach_1")),
        record_reset: Some(false),
        ..Default::default()
    });
    assert_eq!(m_sticks.bindings.len(), 1);
    assert_eq!(m_sticks.bindings[0].node_key, "claude_vm:vm1");

    // 2. When ALL Tier-9 Active nodes (vm1, vm2) are occupied by recent sessions,
    //    neither Standby vm3 NOR idle Tier-7 vm4 is promoted ahead of Active Tier 9!
    let u2 = eng
        .acquire(base_req(
            "u_2",
            "pool_idle",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_new2",
            None,
        ))
        .await
        .unwrap();
    assert!(
        u2.selected_node.node_key == "claude_vm:vm1"
            || u2.selected_node.node_key == "claude_vm:vm2",
        "Tier-7 idle vm4 and Standby vm3 must NEVER invert Active Tier-9 (got {})",
        u2.selected_node.node_key
    );
    release_ok(&eng, &u2.lease_id);

    // Free vm2's stick so vm2 is idle again while vm1 stays occupied by s_occ
    eng.delete_sticky(&StickyQuery {
        session_id: Some(CompactString::const_new("s_new1")),
        record_reset: Some(false),
        ..Default::default()
    });

    // 3. IntraTierStrategy::Fill bypasses idle_first & L2 machine_sticky -> packs vm1 via TierRanked
    let mut fill_pool = base_pool.clone();
    fill_pool.intra_tier_strategy = IntraTierStrategy::Fill;
    eng.sync_config(ConfigSyncRequest {
        config_version: 2,
        config_snapshot: ConfigSnapshot {
            config_version: 2,
            pools: vec![fill_pool],
            nodes: nodes.clone(),
            ..Default::default()
        },
    });
    let u_fill = eng
        .acquire(base_req(
            "u_fill",
            "pool_idle",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_fill",
            Some("mach_1"),
        ))
        .await
        .unwrap();
    assert_eq!(u_fill.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(u_fill.explain.affinity.why, Some(AffinityWhy::TierRanked));
    release_ok(&eng, &u_fill.lease_id);

    // 4. unbound_idle_first_window_seconds = 0 under CacheFirst disables idle_first -> hits machine_home vm1
    let mut zero_win_pool = base_pool;
    zero_win_pool.unbound_idle_first_window_seconds = 0;
    eng.sync_config(ConfigSyncRequest {
        config_version: 3,
        config_snapshot: ConfigSnapshot {
            config_version: 3,
            pools: vec![zero_win_pool],
            nodes,
            ..Default::default()
        },
    });
    let u_zero = eng
        .acquire(base_req(
            "u_zero",
            "pool_idle",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_zero",
            Some("mach_1"),
        ))
        .await
        .unwrap();
    assert_eq!(u_zero.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(
        u_zero.explain.affinity.why,
        Some(AffinityWhy::MachineHomeHit)
    );
    release_ok(&eng, &u_zero.lease_id);
}

#[tokio::test]
async fn stand_in_node_counts_as_occupied_for_unbound_idle_first_while_exempting_own_parent_and_expired()
 {
    let eng = SchedulerEngine::new(EngineOptions::default());
    let mut vm1_home = node_cfg(
        "claude_vm:vm1",
        NodeType::ClaudeVm,
        "vm1",
        Provider::Anthropic,
        9,
        2,
        1,
    );
    vm1_home.supported_models = vec![CompactString::const_new("claude-sonnet-4")];
    let mut vm2_standin = node_cfg(
        "claude_vm:vm2",
        NodeType::ClaudeVm,
        "vm2",
        Provider::Anthropic,
        8,
        2,
        1,
    );
    vm2_standin.sub_weight = 100;
    let nodes = vec![
        vm1_home,
        // Stand-in vm2 (tier 8, sub_weight 100) and idle peer vm3 (same tier 8, sub_weight 10):
        // UnboundIdleFirst still picks idle vm3 over higher-weight occupied vm2, while own subagent
        // and post-TTL requests deterministically prefer higher-weight vm2 via TierRanked.
        vm2_standin,
        node_cfg(
            "claude_vm:vm3",
            NodeType::ClaudeVm,
            "vm3",
            Provider::Anthropic,
            8,
            2,
            1,
        ),
    ];
    let pool = PoolConfig {
        id: CompactString::const_new("pool_standin_idle"),
        intra_tier_strategy: IntraTierStrategy::CacheFirst,
        unbound_idle_first_window_seconds: 3_600,
        members: vec![
            member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 0),
            member_cfg("claude_vm:vm2", NodeType::ClaudeVm, "vm2", 1),
            member_cfg("claude_vm:vm3", NodeType::ClaudeVm, "vm3", 2),
        ],
        ..Default::default()
    };
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![pool.clone()],
            nodes: nodes.clone(),
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    // 1. Seed conversation s_cached on sonnet-only home vm1, then borrow tier-8 vm2 on gated opus
    let t_home = eng
        .acquire(base_req(
            "si_home",
            "pool_standin_idle",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_cached",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(t_home.selected_node.node_key, "claude_vm:vm1");
    eng.commit(CommitRequest {
        lease_id: t_home.lease_id.clone(),
    });
    release_ok(&eng, &t_home.lease_id);

    let mut t_borrow_req = base_req(
        "si_borrow",
        "pool_standin_idle",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s_cached",
        None,
    );
    t_borrow_req.keep_pin_on_model_gate = true;
    t_borrow_req.model_gated_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    let t_borrow = eng.acquire(t_borrow_req).await.unwrap();
    assert_eq!(t_borrow.selected_node.node_key, "claude_vm:vm2");
    assert!(t_borrow.keep_session_pin);
    eng.commit(CommitRequest {
        lease_id: t_borrow.lease_id.clone(),
    });
    release_ok(&eng, &t_borrow.lease_id);

    // 2. Unbound opus conversation arrives while vm1 is model-gated and vm2 is s_cached's recent stand-in:
    //    MUST skip vm2 (tier 8) and take idle vm3 (tier 7) so s_cached keeps its stand-in cache!
    let u_stranger = eng
        .acquire(base_req(
            "si_stranger",
            "pool_standin_idle",
            "claude-opus-4-6",
            ModelFamily::Claude,
            "s_stranger",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(u_stranger.selected_node.node_key, "claude_vm:vm3");
    assert_eq!(
        u_stranger.explain.affinity.why,
        Some(AffinityWhy::UnboundIdleFirst)
    );
    eng.commit(CommitRequest {
        lease_id: u_stranger.lease_id.clone(),
    });
    release_ok(&eng, &u_stranger.lease_id);

    // s_cached's next gated opus turn still hits vm2 via SessionStandInHit without displacement
    let mut t_hit_req = base_req(
        "si_hit_again",
        "pool_standin_idle",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s_cached",
        None,
    );
    t_hit_req.keep_pin_on_model_gate = true;
    t_hit_req.model_gated_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    let t_hit = eng.acquire(t_hit_req).await.unwrap();
    assert_eq!(t_hit.selected_node.node_key, "claude_vm:vm2");
    assert_eq!(
        t_hit.explain.affinity.why,
        Some(AffinityWhy::SessionStandInHit)
    );
    release_ok(&eng, &t_hit.lease_id);

    // 3. Free vm3 so vm3 is idle again; s_cached's own subagent (parent_session_id = s_cached)
    //    is exempted from treating s_cached's stand_in_node as foreign occupancy -> lands on tier-8 vm2.
    eng.delete_sticky(&StickyQuery {
        session_id: Some(CompactString::const_new("s_stranger")),
        record_reset: Some(false),
        ..Default::default()
    });
    let mut child_req = base_req(
        "si_child",
        "pool_standin_idle",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s_cached_child",
        None,
    );
    child_req.parent_session_id = Some(CompactString::const_new("s_cached"));
    let child_res = eng.acquire(child_req).await.unwrap();
    assert_eq!(child_res.selected_node.node_key, "claude_vm:vm2");
    assert_eq!(
        child_res.explain.affinity.why,
        Some(AffinityWhy::TierRanked)
    );
    release_ok(&eng, &child_res.lease_id);

    // 4. Expired sticky TTL no longer holds stand_in_node occupied
    let mut short_ttl_pool = pool;
    short_ttl_pool.session_ttl_seconds = 0;
    eng.sync_config(ConfigSyncRequest {
        config_version: 2,
        config_snapshot: ConfigSnapshot {
            config_version: 2,
            pools: vec![short_ttl_pool],
            nodes,
            ..Default::default()
        },
    });
    let mut refresh_borrow_req = base_req(
        "si_refresh_ttl0",
        "pool_standin_idle",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s_cached",
        None,
    );
    refresh_borrow_req.keep_pin_on_model_gate = true;
    refresh_borrow_req.model_gated_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    let refresh_borrow = eng.acquire(refresh_borrow_req).await.unwrap();
    eng.commit(CommitRequest {
        lease_id: refresh_borrow.lease_id.clone(),
    });
    release_ok(&eng, &refresh_borrow.lease_id);
    tokio::time::sleep(Duration::from_millis(5)).await;

    let u_after_ttl = eng
        .acquire(base_req(
            "si_after_ttl",
            "pool_standin_idle",
            "claude-opus-4-6",
            ModelFamily::Claude,
            "s_after_ttl",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(u_after_ttl.selected_node.node_key, "claude_vm:vm2");
    assert_eq!(
        u_after_ttl.explain.affinity.why,
        Some(AffinityWhy::TierRanked)
    );
    release_ok(&eng, &u_after_ttl.lease_id);
}

#[tokio::test]
async fn sticky_session_disconnects_when_node_becomes_unschedulable_disabled_or_fallback_dies() {
    let eng = SchedulerEngine::new(EngineOptions::default());
    let primary_pool = PoolConfig {
        id: CompactString::const_new("pool_primary"),
        intra_tier_strategy: IntraTierStrategy::CacheFirst,
        session_sticky_enabled: true,
        machine_sticky_enabled: true,
        fallback_pool_id: Some(CompactString::const_new("pool_fallback")),
        members: vec![
            member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 0),
            member_cfg("claude_vm:vm2", NodeType::ClaudeVm, "vm2", 1),
        ],
        ..Default::default()
    };
    let fallback_pool = PoolConfig {
        id: CompactString::const_new("pool_fallback"),
        intra_tier_strategy: IntraTierStrategy::CacheFirst,
        session_sticky_enabled: true,
        machine_sticky_enabled: true,
        members: vec![member_cfg("claude_vm:fb1", NodeType::ClaudeVm, "fb1", 0)],
        ..Default::default()
    };
    let base_nodes = vec![
        node_cfg(
            "claude_vm:vm1",
            NodeType::ClaudeVm,
            "vm1",
            Provider::Anthropic,
            9,
            2,
            4,
        ),
        node_cfg(
            "claude_vm:vm2",
            NodeType::ClaudeVm,
            "vm2",
            Provider::Anthropic,
            8,
            2,
            4,
        ),
        node_cfg(
            "claude_vm:fb1",
            NodeType::ClaudeVm,
            "fb1",
            Provider::Anthropic,
            7,
            2,
            4,
        ),
    ];

    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![primary_pool.clone(), fallback_pool.clone()],
            nodes: base_nodes.clone(),
            ..Default::default()
        },
        active_sticky_bindings: vec![StickyBindingDto {
            scope_kind: StickyScopeKind::Session,
            pool_id: CompactString::const_new("pool_primary"),
            model_family: ModelFamily::Claude,
            identity_id: CompactString::const_new("s_hydrated_dead"),
            node_key: CompactString::const_new("claude_vm:vm2"),
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::const_new("vm2"),
            machine_id: None,
            stood_in: false,
            bound_at_ms: scheduler_core::now_ms(),
            last_seen_ms: scheduler_core::now_ms(),
            expires_at_ms: scheduler_core::now_ms() + 60_000,
            hits: 1,
            generation: 1,
        }],
        active_penalties: vec![],
        initial_telemetry: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm2"),
            schedulable: Some(false),
            unschedulable_reason: Some(Some(CompactString::const_new("bootstrap_unschedulable"))),
            ..Default::default()
        }],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    // 0. Bootstrap immediately evicts hydrated sticky pointing to an already-unschedulable node.
    assert_eq!(
        eng.query_sticky(&StickyQuery {
            session_id: Some(CompactString::const_new("s_hydrated_dead")),
            record_reset: Some(false),
            ..Default::default()
        })
        .total,
        0,
        "hydrated sticky targeting unschedulable node must be evicted on bootstrap"
    );

    // Restore vm2 to schedulable for Scenarios A-D.
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm2"),
            schedulable: Some(true),
            unschedulable_reason: Some(None),
            ..Default::default()
        }],
    });

    // 1. Bind session s1 + machine m1 to tier-9 vm1.
    let mut r1 = base_req(
        "r1",
        "pool_primary",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s1",
        Some("m1"),
    );
    r1.session_affinity_first = false;
    r1.api_key_scope.allowed_pool_ids = vec![
        CompactString::const_new("pool_primary"),
        CompactString::const_new("pool_fallback"),
    ];
    let l1 = eng.acquire(r1).await.unwrap();
    assert_eq!(l1.selected_node.node_key, "claude_vm:vm1");
    eng.commit(CommitRequest {
        lease_id: l1.lease_id.clone(),
    });
    release_ok(&eng, &l1.lease_id);

    // 2. Telemetry marks vm1 unschedulable -> sticky session & machine home disconnect immediately.
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm1"),
            schedulable: Some(false),
            unschedulable_reason: Some(Some(CompactString::const_new("manual_off"))),
            ..Default::default()
        }],
    });
    assert_eq!(
        eng.query_sticky(&StickyQuery {
            node_key: Some(CompactString::const_new("claude_vm:vm1")),
            record_reset: Some(false),
            ..Default::default()
        })
        .total,
        0,
        "telemetry schedulable=false must evict all session & machine sticks on vm1"
    );

    // Next turn (even with session_affinity_first=false!) must re-pin to vm2, not keep dead vm1.
    let mut r2 = base_req(
        "r2",
        "pool_primary",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s1",
        Some("m1"),
    );
    r2.session_affinity_first = false;
    let l2 = eng.acquire(r2).await.unwrap();
    assert_eq!(l2.selected_node.node_key, "claude_vm:vm2");
    assert!(!l2.keep_session_pin);
    eng.commit(CommitRequest {
        lease_id: l2.lease_id.clone(),
    });
    release_ok(&eng, &l2.lease_id);

    // Even if vm1 recovers later, s1 is now cleanly bound to vm2.
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm1"),
            schedulable: Some(true),
            unschedulable_reason: Some(None),
            ..Default::default()
        }],
    });
    let sticks_s1 = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Session),
        session_id: Some(CompactString::const_new("s1")),
        record_reset: Some(false),
        ..Default::default()
    });
    assert_eq!(sticks_s1.bindings.len(), 1);
    assert_eq!(sticks_s1.bindings[0].node_key, "claude_vm:vm2");

    // 3. sync_config disables vm2 -> sticky binding on vm2 is evicted immediately.
    let mut nodes_v2 = base_nodes.clone();
    nodes_v2[1].enabled = false;
    eng.sync_config(ConfigSyncRequest {
        config_version: 2,
        config_snapshot: ConfigSnapshot {
            config_version: 2,
            pools: vec![primary_pool.clone(), fallback_pool.clone()],
            nodes: nodes_v2,
            ..Default::default()
        },
    });
    assert_eq!(
        eng.query_sticky(&StickyQuery {
            node_key: Some(CompactString::const_new("claude_vm:vm2")),
            record_reset: Some(false),
            ..Default::default()
        })
        .total,
        0,
        "sync_config node.enabled=false must evict sticky bindings on vm2"
    );

    // Re-enable vm2 for stand-in & fallback tests.
    eng.sync_config(ConfigSyncRequest {
        config_version: 3,
        config_snapshot: ConfigSnapshot {
            config_version: 3,
            pools: vec![primary_pool.clone(), fallback_pool.clone()],
            nodes: base_nodes.clone(),
            ..Default::default()
        },
    });

    // 4. Stand-in node going unschedulable clears stand_in_node WITHOUT disconnecting healthy home pin.
    let l_si1 = eng
        .acquire(base_req(
            "si1",
            "pool_primary",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_si",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(l_si1.selected_node.node_key, "claude_vm:vm1");
    eng.commit(CommitRequest {
        lease_id: l_si1.lease_id.clone(),
    });
    release_ok(&eng, &l_si1.lease_id);

    let mut r_si2 = base_req(
        "si2",
        "pool_primary",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s_si",
        None,
    );
    r_si2.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:vm2")];
    r_si2.keep_pin_on_model_gate = true;
    r_si2.model_gated_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    let l_si2 = eng.acquire(r_si2).await.unwrap();
    assert_eq!(l_si2.selected_node.node_key, "claude_vm:vm2");
    eng.commit(CommitRequest {
        lease_id: l_si2.lease_id.clone(),
    });
    release_ok(&eng, &l_si2.lease_id);

    // Mark stand-in vm2 unschedulable: s_si home pin on vm1 MUST remain intact while stand_in is cleared.
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm2"),
            schedulable: Some(false),
            unschedulable_reason: Some(Some(CompactString::const_new("standin_off"))),
            ..Default::default()
        }],
    });
    let si_sticks = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Session),
        session_id: Some(CompactString::const_new("s_si")),
        record_reset: Some(false),
        ..Default::default()
    });
    assert_eq!(si_sticks.bindings.len(), 1);
    assert_eq!(si_sticks.bindings[0].node_key, "claude_vm:vm1");
    // Re-enabling vm2 proves stand_in_node was cleared (model-gated pick uses TierRanked, not SessionStandInHit).
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm2"),
            schedulable: Some(true),
            unschedulable_reason: Some(None),
            ..Default::default()
        }],
    });
    let mut r_si3 = base_req(
        "si3",
        "pool_primary",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s_si",
        None,
    );
    r_si3.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:vm2")];
    r_si3.keep_pin_on_model_gate = true;
    r_si3.model_gated_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    let l_si3 = eng.acquire(r_si3).await.unwrap();
    assert_eq!(l_si3.selected_node.node_key, "claude_vm:vm2");
    assert_eq!(l_si3.explain.affinity.why, Some(AffinityWhy::TierRanked));
    release_ok(&eng, &l_si3.lease_id);
    // Mark vm2 unschedulable again for fallback scenario below.
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm2"),
            schedulable: Some(false),
            ..Default::default()
        }],
    });

    // 5. Fallback pool sticky disconnects and returns to healthy start_pool when fallback node goes unschedulable.
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm1"),
            schedulable: Some(false),
            ..Default::default()
        }],
    });
    let mut r_fb1 = base_req(
        "fb1",
        "pool_primary",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_fb",
        None,
    );
    r_fb1.api_key_scope.allowed_pool_ids = vec![
        CompactString::const_new("pool_primary"),
        CompactString::const_new("pool_fallback"),
    ];
    let l_fb1 = eng.acquire(r_fb1).await.unwrap();
    assert_eq!(l_fb1.resolved_pool_id, "pool_fallback");
    assert_eq!(l_fb1.selected_node.node_key, "claude_vm:fb1");
    eng.commit(CommitRequest {
        lease_id: l_fb1.lease_id.clone(),
    });
    release_ok(&eng, &l_fb1.lease_id);

    // Primary vm1 recovers; fallback fb1 becomes unschedulable -> s_fb must return to pool_primary (vm1).
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:vm1"),
                schedulable: Some(true),
                unschedulable_reason: Some(None),
                ..Default::default()
            },
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:fb1"),
                schedulable: Some(false),
                unschedulable_reason: Some(Some(CompactString::const_new("fb_off"))),
                ..Default::default()
            },
        ],
    });
    let mut r_fb2 = base_req(
        "fb2",
        "pool_primary",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_fb",
        None,
    );
    r_fb2.api_key_scope.allowed_pool_ids = vec![
        CompactString::const_new("pool_primary"),
        CompactString::const_new("pool_fallback"),
    ];
    let l_fb2 = eng.acquire(r_fb2).await.unwrap();
    assert_eq!(l_fb2.resolved_pool_id, "pool_primary");
    assert_eq!(l_fb2.selected_node.node_key, "claude_vm:vm1");
    release_ok(&eng, &l_fb2.lease_id);
}

#[tokio::test]
async fn legacy_session_id_dual_read_migrates_sticky_to_v2_and_derived_skip_gate_keeps_cache_first_l1()
 {
    let eng = SchedulerEngine::new(EngineOptions::default());
    let pool = PoolConfig {
        id: CompactString::const_new("pool_gem"),
        intra_tier_strategy: IntraTierStrategy::CacheFirst,
        session_sticky_enabled: true,
        unbound_idle_first_window_seconds: 60,
        members: vec![
            member_cfg("gemini_env:g1", NodeType::GeminiEnv, "g1", 1),
            member_cfg("gemini_env:g2", NodeType::GeminiEnv, "g2", 2),
        ],
        ..Default::default()
    };
    let nodes = vec![
        node_cfg(
            "gemini_env:g1",
            NodeType::GeminiEnv,
            "g1",
            Provider::Google,
            8,
            4,
            8,
        ),
        node_cfg(
            "gemini_env:g2",
            NodeType::GeminiEnv,
            "g2",
            Provider::Google,
            8,
            4,
            8,
        ),
    ];
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![pool],
            nodes,
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    // 1. Seed a v1 sticky binding on g2 (order 2, whereas g1 is order 1).
    let mut r_v1 = base_req(
        "req-v1",
        "pool_gem",
        "gemini-2.5-pro",
        ModelFamily::Gemini,
        "sess-v1-legacy",
        None,
    );
    r_v1.protocol = CompactString::const_new("gemini");
    r_v1.exclude_nodes = vec![CompactString::const_new("gemini_env:g1")];
    r_v1.session_id_source = Some(CompactString::const_new("derived_multi_turn"));
    let l_v1 = eng.acquire(r_v1).await.unwrap();
    assert_eq!(l_v1.selected_node.node_key, "gemini_env:g2");
    eng.commit(CommitRequest {
        lease_id: l_v1.lease_id.clone(),
    });
    release_ok(&eng, &l_v1.lease_id);

    // 2. Upgraded v2 request passes `legacy_session_id = Some("sess-v1-legacy")` without pin:
    //    must read-fallback onto g2 (not cold-start on g1) and migrate sticky to `sess-v2-new`.
    let mut r_v2 = base_req(
        "req-v2",
        "pool_gem",
        "gemini-2.5-pro",
        ModelFamily::Gemini,
        "sess-v2-new",
        None,
    );
    r_v2.protocol = CompactString::const_new("gemini");
    r_v2.legacy_session_id = Some(CompactString::const_new("sess-v1-legacy"));
    r_v2.session_id_source = Some(CompactString::const_new("derived_multi_turn"));
    r_v2.skip_session_gate = true;
    let l_v2 = eng.acquire(r_v2).await.unwrap();
    assert_eq!(
        l_v2.selected_node.node_key, "gemini_env:g2",
        "v2 request must inherit existing v1 sticky node via legacy_session_id fallback"
    );
    assert_eq!(
        l_v2.prior_node_key.as_deref(),
        Some("gemini_env:g2"),
        "v1->v2 migration must preserve prior_node_key"
    );
    assert!(!l_v2.stood_in);
    assert!(l_v2.sticky_generation >= l_v1.sticky_generation);
    eng.commit(CommitRequest {
        lease_id: l_v2.lease_id.clone(),
    });
    release_ok(&eng, &l_v2.lease_id);

    let v2_sticks = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Session),
        session_id: Some(CompactString::const_new("sess-v2-new")),
        record_reset: Some(false),
        ..Default::default()
    });
    assert_eq!(v2_sticks.bindings.len(), 1);
    assert_eq!(v2_sticks.bindings[0].node_key, "gemini_env:g2");

    // 3. Occupy g2 with a foreign session within `unbound_idle_first_window_seconds` while g1 stays idle.
    let mut r_foreign = base_req(
        "req-foreign",
        "pool_gem",
        "gemini-2.5-pro",
        ModelFamily::Gemini,
        "sess-foreign-other",
        None,
    );
    r_foreign.protocol = CompactString::const_new("gemini");
    r_foreign.exclude_nodes = vec![CompactString::const_new("gemini_env:g1")];
    let l_foreign = eng.acquire(r_foreign).await.unwrap();
    assert_eq!(l_foreign.selected_node.node_key, "gemini_env:g2");
    eng.commit(CommitRequest {
        lease_id: l_foreign.lease_id.clone(),
    });

    // 4. Two concurrent `derived_multi_turn` requests for `sess-v2-new` with `skip_session_gate = true`
    //    must BOTH hit Stage 1 L1 sticky on g2 (NOT UnboundSkipOccupied to idle g1) AND run concurrently
    //    without blocking on SessionGate FIFO.
    let mut r_conc_a = base_req(
        "req-conc-a",
        "pool_gem",
        "gemini-2.5-pro",
        ModelFamily::Gemini,
        "sess-v2-new",
        None,
    );
    r_conc_a.protocol = CompactString::const_new("gemini");
    r_conc_a.session_id_source = Some(CompactString::const_new("derived_multi_turn"));
    r_conc_a.skip_session_gate = true;
    let l_conc_a = eng.acquire(r_conc_a).await.unwrap();
    assert_eq!(
        l_conc_a.selected_node.node_key, "gemini_env:g2",
        "derived skip_session_gate must preserve Stage 1 L1 sticky under CacheFirst occupancy"
    );

    let mut r_conc_b = base_req(
        "req-conc-b",
        "pool_gem",
        "gemini-2.5-pro",
        ModelFamily::Gemini,
        "sess-v2-new",
        None,
    );
    r_conc_b.protocol = CompactString::const_new("gemini");
    r_conc_b.session_id_source = Some(CompactString::const_new("derived_multi_turn"));
    r_conc_b.skip_session_gate = true;
    let l_conc_b = tokio::time::timeout(Duration::from_millis(500), eng.acquire(r_conc_b))
        .await
        .expect("derived skip_session_gate must not block behind FIFO SessionGate")
        .unwrap();
    assert_eq!(l_conc_b.selected_node.node_key, "gemini_env:g2");

    release_ok(&eng, &l_conc_b.lease_id);
    release_ok(&eng, &l_conc_a.lease_id);
    release_ok(&eng, &l_foreign.lease_id);
}

#[tokio::test]
async fn builtin_virtual_pool_empty_members_returns_retryable_503_and_recovers_after_sync() {
    let eng = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let mk_virtual_gemini = |members: Vec<PoolMemberConfig>| PoolConfig {
        id: CompactString::const_new("__virtual_gemini__"),
        name: "Virtual Legacy Gemini".into(),
        provider_scope: ProviderScope::Google,
        enabled: true,
        queue_wait_ms: 500,
        queue_max: 8,
        session_sticky_enabled: true,
        session_ttl_seconds: 1800,
        system_prompt_mode: SystemPromptMode::Passthrough,
        members,
        ..Default::default()
    };
    let custom_empty_pool = PoolConfig {
        id: CompactString::const_new("pool_custom_empty"),
        members: vec![],
        ..Default::default()
    };

    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![mk_virtual_gemini(vec![]), custom_empty_pool.clone()],
            nodes: vec![],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    // 1. Authorized request to empty built-in __virtual_gemini__ returns retryable 503 PoolExhausted
    //    (NOT non-retryable 403 PoolUnavailable) and fails fast without blocking in PoolAdmissionQueue.
    let mut r_virt = base_req(
        "req-virt-empty",
        "__virtual_gemini__",
        "gemini-2.5-pro",
        ModelFamily::Gemini,
        "sess-virt-1",
        None,
    );
    r_virt.protocol = CompactString::const_new("google");
    let t0 = std::time::Instant::now();
    let err = eng.acquire(r_virt).await.err().unwrap();
    assert_eq!(err.code(), ErrorCode::PoolExhausted);
    assert_eq!(err.http_status_code(), 503);
    assert!(err.retry_after_sec().unwrap_or(0) >= 1);
    assert!(
        t0.elapsed() < Duration::from_millis(250),
        "empty virtual pool must fail fast with 503 instead of stalling in PoolAdmissionQueue"
    );

    // 2. Unauthorized StrictPool caller hitting empty __virtual_gemini__ still gets 403 PoolForbidden.
    let mut r_unauth = base_req(
        "req-virt-unauth",
        "__virtual_gemini__",
        "gemini-2.5-pro",
        ModelFamily::Gemini,
        "sess-virt-unauth",
        None,
    );
    r_unauth.protocol = CompactString::const_new("google");
    r_unauth.api_key_scope.default_pool_id = None;
    r_unauth.api_key_scope.allowed_pool_ids = vec![CompactString::const_new("other_pool")];
    let err_unauth = eng.acquire(r_unauth).await.err().unwrap();
    assert_eq!(err_unauth.code(), ErrorCode::PoolForbidden);
    assert_eq!(err_unauth.http_status_code(), 403);

    // 3. Explicit custom empty pool preserves 403 PoolUnavailable contract.
    let err_custom = eng
        .acquire(base_req(
            "req-custom-empty",
            "pool_custom_empty",
            "m",
            ModelFamily::Claude,
            "sess-c1",
            None,
        ))
        .await
        .err()
        .unwrap();
    assert_eq!(err_custom.code(), ErrorCode::PoolUnavailable);
    assert_eq!(err_custom.http_status_code(), 403);

    // 4. After sync_config populates an enabled gemini_env member, scheduling and PoolAdmissionQueue both work.
    let g1 = node_cfg(
        "gemini_env:g1",
        NodeType::GeminiEnv,
        "g1",
        Provider::Google,
        5,
        1,
        1,
    );
    eng.sync_config(ConfigSyncRequest {
        config_version: 2,
        config_snapshot: ConfigSnapshot {
            config_version: 2,
            pools: vec![
                mk_virtual_gemini(vec![member_cfg(
                    "gemini_env:g1",
                    NodeType::GeminiEnv,
                    "g1",
                    0,
                )]),
                custom_empty_pool,
            ],
            nodes: vec![g1],
            ..Default::default()
        },
    });

    let mut r_ok1 = base_req(
        "req-virt-ok1",
        "__virtual_gemini__",
        "gemini-2.5-pro",
        ModelFamily::Gemini,
        "sess-q1",
        None,
    );
    r_ok1.protocol = CompactString::const_new("google");
    let l1 = eng.acquire(r_ok1).await.unwrap();
    assert_eq!(l1.selected_node.node_key, "gemini_env:g1");

    // Second concurrent request queues in PoolAdmissionQueue and wakes when l1 releases.
    let eng2 = Arc::clone(&eng);
    let mut r_ok2 = base_req(
        "req-virt-ok2",
        "__virtual_gemini__",
        "gemini-2.5-pro",
        ModelFamily::Gemini,
        "sess-q2",
        None,
    );
    r_ok2.protocol = CompactString::const_new("google");
    let waiter = tokio::spawn(async move { eng2.acquire(r_ok2).await });
    tokio::time::sleep(Duration::from_millis(40)).await;
    release_ok(&eng, &l1.lease_id);

    let l2 = tokio::time::timeout(Duration::from_millis(500), waiter)
        .await
        .expect("queued request must wake from PoolAdmissionQueue")
        .unwrap()
        .unwrap();
    assert_eq!(l2.selected_node.node_key, "gemini_env:g1");
    release_ok(&eng, &l2.lease_id);
}

#[tokio::test]
async fn idle_first_exempts_same_machine_id_under_skip_session_gate_and_without_machine_sticky() {
    let eng = SchedulerEngine::new(EngineOptions::default());
    let mut vm1 = node_cfg(
        "claude_vm:vm1",
        NodeType::ClaudeVm,
        "vm1",
        Provider::Anthropic,
        9,
        4,
        4,
    );
    vm1.sub_weight = 100;
    let mut vm2 = node_cfg(
        "claude_vm:vm2",
        NodeType::ClaudeVm,
        "vm2",
        Provider::Anthropic,
        9,
        4,
        4,
    );
    vm2.sub_weight = 10;
    let pool = PoolConfig {
        id: CompactString::const_new("pool_same_machine_idle"),
        intra_tier_strategy: IntraTierStrategy::CacheFirst,
        unbound_idle_first_window_seconds: 3_600,
        machine_sticky_enabled: false,
        members: vec![
            member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 0),
            member_cfg("claude_vm:vm2", NodeType::ClaudeVm, "vm2", 1),
        ],
        ..Default::default()
    };
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![pool],
            nodes: vec![vm1, vm2],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        ..Default::default()
    });

    let s1 = eng
        .acquire(base_req(
            "req_s1",
            "pool_same_machine_idle",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s1",
            Some("mach_1"),
        ))
        .await
        .unwrap();
    assert_eq!(s1.selected_node.node_key, "claude_vm:vm1");
    eng.commit(CommitRequest {
        lease_id: s1.lease_id.clone(),
    });
    release_ok(&eng, &s1.lease_id);

    let s2_same = eng
        .acquire(base_req(
            "req_s2_same",
            "pool_same_machine_idle",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s2",
            Some("mach_1"),
        ))
        .await
        .unwrap();
    assert_eq!(s2_same.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(s2_same.explain.affinity.why, Some(AffinityWhy::TierRanked));
    eng.commit(CommitRequest {
        lease_id: s2_same.lease_id.clone(),
    });
    release_ok(&eng, &s2_same.lease_id);

    let s1_active = eng
        .acquire(base_req(
            "req_s1_active",
            "pool_same_machine_idle",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s1",
            Some("mach_1"),
        ))
        .await
        .unwrap();
    assert_eq!(s1_active.selected_node.node_key, "claude_vm:vm1");

    let mut s2_skip_gate = base_req(
        "req_s2_skip_gate",
        "pool_same_machine_idle",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s2",
        Some("mach_1"),
    );
    s2_skip_gate.skip_session_gate = true;
    let s2_hit = eng.acquire(s2_skip_gate).await.unwrap();
    assert_eq!(s2_hit.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(s2_hit.explain.affinity.why, Some(AffinityWhy::SessionHit));
    release_ok(&eng, &s2_hit.lease_id);

    let s_foreign = eng
        .acquire(base_req(
            "req_foreign",
            "pool_same_machine_idle",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_foreign",
            Some("mach_2"),
        ))
        .await
        .unwrap();
    assert_eq!(s_foreign.selected_node.node_key, "claude_vm:vm2");
    assert_eq!(
        s_foreign.explain.affinity.why,
        Some(AffinityWhy::UnboundIdleFirst)
    );
    release_ok(&eng, &s_foreign.lease_id);

    // s1 is still in flight on vm1 with machine mach_1; releasing it must also drop its machine mapping,
    // otherwise the side map grows without bound while `active_sessions` is the only thing queried.
    assert_eq!(eng.node_active_sessions("claude_vm:vm1"), 1);
    assert_eq!(eng.node_active_session_machines("claude_vm:vm1"), 1);
    release_ok(&eng, &s1_active.lease_id);
    assert_eq!(eng.node_active_sessions("claude_vm:vm1"), 0);
    assert_eq!(eng.node_active_session_machines("claude_vm:vm1"), 0);
    assert_eq!(eng.node_active_session_machines("claude_vm:vm2"), 0);
}

#[tokio::test]
async fn idle_first_exemption_learns_machine_id_when_a_known_session_is_seen_again_with_one() {
    let eng = SchedulerEngine::new(EngineOptions::default());
    let mut vm1 = node_cfg(
        "claude_vm:vm1",
        NodeType::ClaudeVm,
        "vm1",
        Provider::Anthropic,
        9,
        4,
        4,
    );
    vm1.sub_weight = 100;
    let mut vm2 = node_cfg(
        "claude_vm:vm2",
        NodeType::ClaudeVm,
        "vm2",
        Provider::Anthropic,
        9,
        4,
        4,
    );
    vm2.sub_weight = 10;
    let pool = PoolConfig {
        id: CompactString::const_new("pool_learn_machine"),
        intra_tier_strategy: IntraTierStrategy::CacheFirst,
        unbound_idle_first_window_seconds: 3_600,
        machine_sticky_enabled: false,
        members: vec![
            member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 0),
            member_cfg("claude_vm:vm2", NodeType::ClaudeVm, "vm2", 1),
        ],
        ..Default::default()
    };
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![pool],
            nodes: vec![vm1, vm2],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        ..Default::default()
    });

    // s3 lands on vm1 first WITHOUT a machine id: its recent slot has machine_id = None.
    let s3_first = eng
        .acquire(base_req(
            "req_s3_first",
            "pool_learn_machine",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s3",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(s3_first.selected_node.node_key, "claude_vm:vm1");
    eng.commit(CommitRequest {
        lease_id: s3_first.lease_id.clone(),
    });
    release_ok(&eng, &s3_first.lease_id);

    // The same session s3 comes back to vm1 now carrying mach_1: the existing slot must learn it.
    let s3_again = eng
        .acquire(base_req(
            "req_s3_again",
            "pool_learn_machine",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s3",
            Some("mach_1"),
        ))
        .await
        .unwrap();
    assert_eq!(s3_again.selected_node.node_key, "claude_vm:vm1");
    eng.commit(CommitRequest {
        lease_id: s3_again.lease_id.clone(),
    });
    release_ok(&eng, &s3_again.lease_id);

    // A different conversation from the same machine is exempt from s3's slot (same machine), so it
    // stays on the higher-ranked vm1 instead of being pushed to vm2 as an unbound-idle-first spill.
    let s4_same_machine = eng
        .acquire(base_req(
            "req_s4_same_machine",
            "pool_learn_machine",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s4",
            Some("mach_1"),
        ))
        .await
        .unwrap();
    assert_eq!(s4_same_machine.selected_node.node_key, "claude_vm:vm1");
    release_ok(&eng, &s4_same_machine.lease_id);

    // Control: a request from another machine still avoids vm1's recent slot.
    let s5_other_machine = eng
        .acquire(base_req(
            "req_s5_other_machine",
            "pool_learn_machine",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s5",
            Some("mach_2"),
        ))
        .await
        .unwrap();
    assert_eq!(s5_other_machine.selected_node.node_key, "claude_vm:vm2");
    release_ok(&eng, &s5_other_machine.lease_id);
}

#[tokio::test]
async fn queue_recovery_wait_wakes_via_cooldown_heap_and_clears_transient_tried_while_preserving_hard_excludes()
 {
    let clock = Arc::new(scheduler_core::ManualClock::new(100_000));
    let eng = Arc::new(SchedulerEngine::with_clock(
        EngineOptions::default(),
        Arc::clone(&clock) as Arc<dyn scheduler_core::Clock>,
    ));
    let pool = PoolConfig {
        id: CompactString::const_new("pool_q_rec"),
        queue_max: 8,
        queue_wait_ms: 2_500,
        recovery_wait_ms: 2_500,
        members: vec![
            member_cfg("api_endpoint:ep1", NodeType::ApiEndpoint, "ep1", 1),
            member_cfg("api_endpoint:ep2", NodeType::ApiEndpoint, "ep2", 2),
        ],
        ..Default::default()
    };
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_q"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![pool],
            nodes: vec![
                node_cfg(
                    "api_endpoint:ep1",
                    NodeType::ApiEndpoint,
                    "ep1",
                    Provider::Anthropic,
                    10,
                    2,
                    4,
                ),
                node_cfg(
                    "api_endpoint:ep2",
                    NodeType::ApiEndpoint,
                    "ep2",
                    Provider::Anthropic,
                    5,
                    2,
                    4,
                ),
            ],
            ..Default::default()
        },
        ..Default::default()
    });

    // Put both ep1 and ep2 into 1s 429 cooldown (`until = 101_000`).
    for (i, expected_nk) in ["api_endpoint:ep1", "api_endpoint:ep2"]
        .into_iter()
        .enumerate()
    {
        let l = eng
            .acquire(base_req(
                &format!("seed-{i}"),
                "pool_q_rec",
                "claude-sonnet-4",
                ModelFamily::Claude,
                &format!("s-seed-{i}"),
                None,
            ))
            .await
            .unwrap();
        assert_eq!(l.selected_node.node_key, expected_nk);
        eng.release(ReleaseRequest {
            lease_id: l.lease_id,
            outcome: ReleaseOutcome::Error,
            http_status: Some(429),
            error_class: Some(ErrorClass::RateLimit429),
            error_signature: Some("rate_limit_error".to_owned()),
            error_message: None,
            retry_after_sec: Some(1),
            ttft_ms: None,
            tokens_used: None,
            quota_headers: None,
            cooldown_scope: None,
            exit_id: None,
            ..Default::default()
        });
    }

    // Request carries ep1 in hard `exclude_nodes` and ep2 in `transient_tried_nodes`.
    // When both are in 429 cooldown, request enters queue wait; upon recovery wake,
    // `transient_tried_nodes` clears so ep2 is chosen, while hard-excluded ep1 stays skipped.
    let mut wait_req = base_req(
        "req_wait_rec",
        "pool_q_rec",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_wait_rec",
        None,
    );
    wait_req.exclude_nodes = vec![CompactString::const_new("api_endpoint:ep1")];
    wait_req.transient_tried_nodes = vec![CompactString::const_new("api_endpoint:ep2")];

    let waiter = tokio::spawn({
        let eng = Arc::clone(&eng);
        async move { eng.acquire(wait_req).await }
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(eng.live_snapshot().pools[0].queue_depth, 1);

    clock.advance_ms(1_100);
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::DataPlane,
        nodes: vec![
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("api_endpoint:ep1"),
                ..Default::default()
            },
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("api_endpoint:ep2"),
                ..Default::default()
            },
        ],
    });

    let acq = waiter
        .await
        .unwrap()
        .expect("waiter must recover via queue");
    assert_eq!(acq.selected_node.node_key, "api_endpoint:ep2");
    assert_eq!(
        acq.explain.affinity.why,
        Some(AffinityWhy::PoolFullQueueWake)
    );
    release_ok(&eng, &acq.lease_id);
}

/// #3755 RecoveryWait: a request whose only way forward is a cooldown about to end waits in the
/// recovery queue and is woken by the `CooldownWakeupHeap` alone (no release, telemetry or unrest
/// event); R9 reports `queue_kind = recovery`.
#[tokio::test]
async fn recovery_wait_wakes_on_cooldown_expiry() {
    let clock = Arc::new(scheduler_core::ManualClock::new(100_000));
    let eng = Arc::new(SchedulerEngine::with_clock(
        EngineOptions::default(),
        Arc::clone(&clock) as Arc<dyn scheduler_core::Clock>,
    ));
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_qk"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("pool_qk"),
                queue_max: 8,
                queue_wait_ms: 2_500,
                recovery_wait_ms: 2_500,
                members: vec![member_cfg(
                    "api_endpoint:ep1",
                    NodeType::ApiEndpoint,
                    "ep1",
                    1,
                )],
                ..Default::default()
            }],
            nodes: vec![node_cfg(
                "api_endpoint:ep1",
                NodeType::ApiEndpoint,
                "ep1",
                Provider::Anthropic,
                10,
                2,
                4,
            )],
            ..Default::default()
        },
        ..Default::default()
    });
    let l = eng
        .acquire(base_req(
            "seed",
            "pool_qk",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s-seed",
            None,
        ))
        .await
        .unwrap();
    eng.release(ReleaseRequest {
        lease_id: l.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::RateLimit429),
        error_signature: Some("rate_limit_error".to_owned()),
        retry_after_sec: Some(1),
        ..Default::default()
    });

    let waiter = tokio::spawn({
        let eng = Arc::clone(&eng);
        async move {
            eng.acquire(base_req(
                "req_qk",
                "pool_qk",
                "claude-sonnet-4",
                ModelFamily::Claude,
                "s_qk",
                None,
            ))
            .await
        }
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(!waiter.is_finished());
    assert_eq!(eng.live_snapshot().pools[0].queue_depth, 1);
    // Only the clock moves past the cooldown: the heap's own timer must wake the ticket.
    clock.advance_ms(1_100);
    let acq = tokio::time::timeout(Duration::from_secs(5), waiter)
        .await
        .expect("woken by the cooldown heap")
        .unwrap()
        .expect("waiter recovers via queue");
    assert_eq!(acq.selected_node.node_key, "api_endpoint:ep1");
    assert_eq!(
        acq.explain.affinity.why,
        Some(AffinityWhy::PoolFullQueueWake)
    );
    assert_eq!(acq.explain.queue_kind, Some(QueueKind::Recovery));
    release_ok(&eng, &acq.lease_id);
}

#[tokio::test]
async fn handoff_pool_orders_waiters_by_tier_band_role_reset_and_enforces_band0_stage1_with_aging_promotion()
 {
    // Part A: Strict `(restricted_band ASC, member_role ASC, weight_tier DESC, Auto7dReset soonest)` ordering.
    let eng_rank = SchedulerEngine::new(EngineOptions::default());
    let mut stdby = member_cfg("claude_vm:stdby_t10", NodeType::ClaudeVm, "stdby_t10", 2);
    stdby.member_role = MemberRole::Standby;
    eng_rank.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_rank"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("pool_rank"),
                members: vec![
                    member_cfg("claude_vm:b1_t10", NodeType::ClaudeVm, "b1_t10", 1),
                    stdby,
                    member_cfg("claude_vm:act_t5", NodeType::ClaudeVm, "act_t5", 3),
                    member_cfg("claude_vm:act_t10", NodeType::ClaudeVm, "act_t10", 4),
                ],
                ..Default::default()
            }],
            nodes: vec![
                node_cfg(
                    "claude_vm:b1_t10",
                    NodeType::ClaudeVm,
                    "b1_t10",
                    Provider::Anthropic,
                    10,
                    2,
                    4,
                ),
                node_cfg(
                    "claude_vm:stdby_t10",
                    NodeType::ClaudeVm,
                    "stdby_t10",
                    Provider::Anthropic,
                    10,
                    2,
                    4,
                ),
                node_cfg(
                    "claude_vm:act_t5",
                    NodeType::ClaudeVm,
                    "act_t5",
                    Provider::Anthropic,
                    5,
                    2,
                    4,
                ),
                node_cfg(
                    "claude_vm:act_t10",
                    NodeType::ClaudeVm,
                    "act_t10",
                    Provider::Anthropic,
                    10,
                    2,
                    4,
                ),
            ],
            ..Default::default()
        },
        initial_telemetry: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:b1_t10"),
            quota_util_5h_pct: Some(88.0),
            ..Default::default()
        }],
        ..Default::default()
    });

    let acq_rank = eng_rank
        .acquire(base_req(
            "r_rank",
            "pool_rank",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_rank",
            None,
        ))
        .await
        .unwrap();
    let order_keys: Vec<&str> = acq_rank
        .explain
        .order
        .iter()
        .map(|o| o.node.as_str())
        .collect();
    assert_eq!(
        order_keys,
        vec![
            "claude_vm:act_t10",
            "claude_vm:act_t5",
            "claude_vm:stdby_t10",
            "claude_vm:b1_t10",
        ]
    );
    release_ok(&eng_rank, &acq_rank.lease_id);

    // Part B: `Auto7dReset` + `SoonestWindowReset` picks node resetting sooner.
    let mut n_late = node_cfg(
        "claude_vm:n_late",
        NodeType::ClaudeVm,
        "n_late",
        Provider::Anthropic,
        10,
        2,
        4,
    );
    n_late.weight_tier_mode = WeightTierMode::Auto7dReset;
    let mut n_soon = node_cfg(
        "claude_vm:n_soon",
        NodeType::ClaudeVm,
        "n_soon",
        Provider::Anthropic,
        10,
        2,
        4,
    );
    n_soon.weight_tier_mode = WeightTierMode::Auto7dReset;
    let now_wall = scheduler_core::now_ms();
    let eng_7d = SchedulerEngine::new(EngineOptions::default());
    eng_7d.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_7d"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("pool_7d"),
                members: vec![
                    member_cfg("claude_vm:n_late", NodeType::ClaudeVm, "n_late", 1),
                    member_cfg("claude_vm:n_soon", NodeType::ClaudeVm, "n_soon", 2),
                ],
                ..Default::default()
            }],
            nodes: vec![n_late, n_soon],
            ..Default::default()
        },
        initial_telemetry: vec![
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:n_late"),
                quota_reset_7d_at_ms: Some(Some(now_wall + 5 * 86_400_000)),
                ..Default::default()
            },
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:n_soon"),
                quota_reset_7d_at_ms: Some(Some(now_wall + 3_600_000)),
                ..Default::default()
            },
        ],
        ..Default::default()
    });
    let acq_7d = eng_7d
        .acquire(base_req(
            "r_7d",
            "pool_7d",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_7d",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(acq_7d.selected_node.node_key, "claude_vm:n_soon");
    release_ok(&eng_7d, &acq_7d.lease_id);

    // Part C: `PoolAdmissionQueue` 5s aging promotion lets aged Normal beat newer Continuing.
    let clock = Arc::new(scheduler_core::ManualClock::new(1_000_000));
    let eng_age = Arc::new(SchedulerEngine::with_clock(
        EngineOptions::default(),
        Arc::clone(&clock) as Arc<dyn scheduler_core::Clock>,
    ));
    eng_age.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_age"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("pool_age"),
                queue_max: 8,
                queue_wait_ms: 3_000,
                recovery_wait_ms: 3_000,
                members: vec![member_cfg("claude_vm:age1", NodeType::ClaudeVm, "age1", 1)],
                ..Default::default()
            }],
            nodes: vec![node_cfg(
                "claude_vm:age1",
                NodeType::ClaudeVm,
                "age1",
                Provider::Anthropic,
                10,
                1,
                4,
            )],
            ..Default::default()
        },
        ..Default::default()
    });

    // Seed continuing session pin for `s_cont`, then hold the single concurrency slot.
    let seed = eng_age
        .acquire(base_req(
            "seed_cont",
            "pool_age",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_cont",
            None,
        ))
        .await
        .unwrap();
    eng_age.commit(CommitRequest {
        lease_id: seed.lease_id.clone(),
    });
    release_ok(&eng_age, &seed.lease_id);

    let holder = eng_age
        .acquire(base_req(
            "hold",
            "pool_age",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_hold",
            None,
        ))
        .await
        .unwrap();

    let (wake_tx, mut wake_rx) = tokio::sync::mpsc::unbounded_channel::<&'static str>();
    let w_norm = tokio::spawn({
        let eng = Arc::clone(&eng_age);
        let tx = wake_tx.clone();
        async move {
            let acq = eng
                .acquire(base_req(
                    "w_norm",
                    "pool_age",
                    "claude-sonnet-4",
                    ModelFamily::Claude,
                    "s_norm",
                    None,
                ))
                .await
                .unwrap();
            let _ = tx.send("normal");
            acq
        }
    });
    tokio::time::sleep(Duration::from_millis(25)).await;
    clock.advance_ms(5_100);
    let w_cont = tokio::spawn({
        let eng = Arc::clone(&eng_age);
        let tx = wake_tx;
        async move {
            let acq = eng
                .acquire(base_req(
                    "w_cont",
                    "pool_age",
                    "claude-sonnet-4",
                    ModelFamily::Claude,
                    "s_cont",
                    None,
                ))
                .await
                .unwrap();
            let _ = tx.send("continuing");
            acq
        }
    });
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert_eq!(eng_age.live_snapshot().pools[0].queue_depth, 2);

    release_ok(&eng_age, &holder.lease_id);
    let first = wake_rx.recv().await.unwrap();
    assert_eq!(
        first, "normal",
        "Normal ticket aged >= 5,000ms must outrank newer Continuing ticket on handoff"
    );
    let norm_acq = w_norm.await.unwrap();
    release_ok(&eng_age, &norm_acq.lease_id);
    let second = wake_rx.recv().await.unwrap();
    assert_eq!(second, "continuing");
    let cont_acq = w_cont.await.unwrap();
    release_ok(&eng_age, &cont_acq.lease_id);
}

#[tokio::test]
async fn slot_switch_releases_l1_keeps_l2_until_expiry() {
    // §12-3: a slot switch releases only the L1 session pin; the L2 device binding stays on
    // its home until `expires_at_ms`, even after the switched turn commits elsewhere.
    let clock = Arc::new(scheduler_core::ManualClock::new(1_000_000));
    let eng = SchedulerEngine::with_clock(
        EngineOptions::default(),
        Arc::clone(&clock) as Arc<dyn scheduler_core::Clock>,
    );
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_sw_atom"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("pool_sw_atom"),
                machine_ttl_seconds: 60,
                members: vec![
                    member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 1),
                    member_cfg("claude_vm:vm2", NodeType::ClaudeVm, "vm2", 2),
                ],
                ..Default::default()
            }],
            nodes: vec![
                node_cfg(
                    "claude_vm:vm1",
                    NodeType::ClaudeVm,
                    "vm1",
                    Provider::Anthropic,
                    10,
                    4,
                    4,
                ),
                node_cfg(
                    "claude_vm:vm2",
                    NodeType::ClaudeVm,
                    "vm2",
                    Provider::Anthropic,
                    5,
                    4,
                    4,
                ),
            ],
            ..Default::default()
        },
        ..Default::default()
    });

    // Turn 1: binds BOTH L1 (session) and L2 (machine) to vm1.
    let t1 = eng
        .acquire(base_req(
            "t1_atom",
            "pool_sw_atom",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_atom",
            Some("m_atom"),
        ))
        .await
        .unwrap();
    assert_eq!(t1.selected_node.node_key, "claude_vm:vm1");
    eng.commit(CommitRequest {
        lease_id: t1.lease_id.clone(),
    });
    release_ok(&eng, &t1.lease_id);

    let l1_before = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Session),
        session_id: Some(CompactString::const_new("s_atom")),
        ..Default::default()
    });
    assert_eq!(l1_before.bindings[0].node_key, "claude_vm:vm1");
    let l2_before = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Machine),
        machine_id: Some(CompactString::const_new("m_atom")),
        ..Default::default()
    });
    assert_eq!(l2_before.bindings[0].node_key, "claude_vm:vm1");

    // Turn 2: acquires vm1, then switches on 429 -> unbinds L1 from vm1 (L2 stays), bumps
    // reset_generation!
    let t2 = eng
        .acquire(base_req(
            "t2_atom",
            "pool_sw_atom",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_atom",
            Some("m_atom"),
        ))
        .await
        .unwrap();
    assert_eq!(t2.selected_node.node_key, "claude_vm:vm1");

    let mut next_req = base_req(
        "t2_atom",
        "pool_sw_atom",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_atom",
        Some("m_atom"),
    );
    next_req.attempt_no = 2;
    next_req.transient_tried_nodes = vec![CompactString::const_new("claude_vm:vm1")];
    let switched = eng
        .switch(SwitchRequest {
            release_lease_id: t2.lease_id,
            failure: FailureReport {
                http_status: 429,
                error_class: ErrorClass::RateLimit429,
                error_signature: Some("rate_limit_error".to_owned()),
                ..Default::default()
            },
            next_attempt: next_req,
        })
        .await
        .unwrap();
    assert_eq!(switched.selected_node.node_key, "claude_vm:vm2");
    assert_eq!(
        switched.prior_node_key.as_deref(),
        Some("claude_vm:vm1"),
        "switch preserves prior_node_key hint for gateway slot_switched detection"
    );
    assert!(
        switched.reset_generation >= 1,
        "switch must bump reset_generation watermark"
    );

    // L1 binding to vm1 is released immediately upon switch; L2 stays on vm1.
    let l1_mid = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Session),
        session_id: Some(CompactString::const_new("s_atom")),
        ..Default::default()
    });
    assert!(
        l1_mid
            .bindings
            .iter()
            .all(|b| b.node_key != "claude_vm:vm1"),
        "L1 session stick must unbind from vm1 on switch: {:?}",
        l1_mid.bindings
    );
    let l2_mid = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Machine),
        machine_id: Some(CompactString::const_new("m_atom")),
        ..Default::default()
    });
    assert_eq!(
        l2_mid
            .bindings
            .iter()
            .map(|b| b.node_key.as_str())
            .collect::<Vec<_>>(),
        vec!["claude_vm:vm1"],
        "L2 machine stick must stay on vm1 after a slot switch"
    );

    eng.commit(CommitRequest {
        lease_id: switched.lease_id.clone(),
    });
    release_ok(&eng, &switched.lease_id);
    let machine_home = |eng: &SchedulerEngine| {
        eng.query_sticky(&StickyQuery {
            scope_kind: Some(StickyScopeKind::Machine),
            machine_id: Some(CompactString::const_new("m_atom")),
            ..Default::default()
        })
        .bindings
        .iter()
        .map(|b| b.node_key.to_string())
        .collect::<Vec<_>>()
    };
    assert_eq!(
        machine_home(&eng),
        vec!["claude_vm:vm1".to_owned()],
        "committing the switched turn on vm2 must not move the live L2 home"
    );
    let drained = eng.drain_persistence(DrainRequest::default()).unwrap();
    assert!(
        drained
            .sticky_reset_watermarks
            .iter()
            .any(|w| w.scope_key == "session:s_atom" && w.reset_generation >= 1),
        "switch must persist bumped session reset watermark: {:?}",
        drained.sticky_reset_watermarks
    );

    // The binding ends at its own `expires_at_ms`; after that the next fresh session from the
    // machine binds wherever it lands.
    clock.advance_ms(59_000);
    assert_eq!(machine_home(&eng), vec!["claude_vm:vm1".to_owned()]);
    clock.advance_ms(2_000);
    assert!(
        machine_home(&eng).is_empty(),
        "L2 must lapse at expires_at_ms"
    );
    let t3 = eng
        .acquire(base_req(
            "t3_atom",
            "pool_sw_atom",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_atom_new",
            Some("m_atom"),
        ))
        .await
        .unwrap();
    eng.commit(CommitRequest {
        lease_id: t3.lease_id.clone(),
    });
    release_ok(&eng, &t3.lease_id);
    assert_eq!(
        machine_home(&eng),
        vec![t3.selected_node.node_key.to_string()]
    );
}

#[tokio::test]
async fn account_invalid_clears_l2() {
    // Only an invalid account (auth_dead / permanent ban / operator disable) or node removal may
    // drop L2; every other hard-unavailable state releases L1 only (§12-3).
    let bind = |reason: Option<&'static str>, permanent: bool| async move {
        let eng = SchedulerEngine::new(EngineOptions::default());
        eng.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep_inv"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                pools: vec![PoolConfig {
                    id: CompactString::const_new("pool_inv"),
                    members: vec![
                        member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 1),
                        member_cfg("claude_vm:vm2", NodeType::ClaudeVm, "vm2", 2),
                    ],
                    ..Default::default()
                }],
                nodes: vec![
                    node_cfg(
                        "claude_vm:vm1",
                        NodeType::ClaudeVm,
                        "vm1",
                        Provider::Anthropic,
                        10,
                        4,
                        4,
                    ),
                    node_cfg(
                        "claude_vm:vm2",
                        NodeType::ClaudeVm,
                        "vm2",
                        Provider::Anthropic,
                        5,
                        4,
                        4,
                    ),
                ],
                ..Default::default()
            },
            ..Default::default()
        });
        let t1 = eng
            .acquire(base_req(
                "t1_inv",
                "pool_inv",
                "claude-sonnet-4",
                ModelFamily::Claude,
                "s_inv",
                Some("m_inv"),
            ))
            .await
            .unwrap();
        assert_eq!(t1.selected_node.node_key, "claude_vm:vm1");
        eng.commit(CommitRequest {
            lease_id: t1.lease_id.clone(),
        });
        release_ok(&eng, &t1.lease_id);
        if permanent {
            eng.release(ReleaseRequest {
                lease_id: eng
                    .acquire(base_req(
                        "t2_inv",
                        "pool_inv",
                        "claude-sonnet-4",
                        ModelFamily::Claude,
                        "s_inv",
                        Some("m_inv"),
                    ))
                    .await
                    .unwrap()
                    .lease_id,
                outcome: ReleaseOutcome::Error,
                http_status: Some(403),
                error_class: Some(ErrorClass::PermanentBan),
                error_signature: Some("permission_error".to_owned()),
                error_message: Some("This organization has been disabled.".to_owned()),
                ..Default::default()
            });
        } else {
            eng.update_telemetry(TelemetryBatchRequest {
                source: TelemetrySource::DataPlane,
                nodes: vec![NodeTelemetryUpdate {
                    node_key: CompactString::const_new("claude_vm:vm1"),
                    schedulable: Some(false),
                    unschedulable_reason: Some(reason.map(CompactString::const_new)),
                    ..Default::default()
                }],
            });
        }
        let count = |scope| {
            eng.query_sticky(&StickyQuery {
                scope_kind: Some(scope),
                ..Default::default()
            })
            .bindings
            .iter()
            .filter(|b| b.node_key == "claude_vm:vm1")
            .count()
        };
        (
            count(StickyScopeKind::Session),
            count(StickyScopeKind::Machine),
        )
    };

    // Account invalid -> L1 and L2 both cleared.
    for reason in ["auth_dead", "verification_required", "manual_off"] {
        assert_eq!(bind(Some(reason), false).await, (0, 0), "{reason}");
    }
    assert_eq!(bind(None, true).await, (0, 0), "permanent ban");
    // Hard-unavailable but account still valid -> only L1 released.
    for reason in ["proxy_not_ready", "env_offline", "ban_suspected"] {
        assert_eq!(bind(Some(reason), false).await, (0, 1), "{reason}");
    }
}

#[tokio::test]
async fn pool_allowed_models_golden_fixture_and_scheduler_enforcement() {
    use scheduler_core::admission::{
        classify_anthropic_model_tier, model_matches_allowlist, model_matches_pool_allowlist,
    };

    let golden = include_str!("../../../../test/fixtures/pool-model-allowlist-golden.json");
    let extract_str = |segment: &str, key: &str| -> Option<String> {
        let needle = format!("\"{key}\": \"");
        let start = segment.find(&needle)? + needle.len();
        let rest = &segment[start..];
        let end = rest.find('"')?;
        Some(rest[..end].to_string())
    };

    let mut tier_checked = 0usize;
    let mut match_checked = 0usize;
    for line in golden.lines() {
        let trimmed = line.trim();
        if trimmed.contains("\"tier\":") {
            let model = extract_str(trimmed, "model").unwrap();
            let expected = if trimmed.contains("\"tier\": \"new\"") {
                Some("new")
            } else if trimmed.contains("\"tier\": \"legacy\"") {
                Some("legacy")
            } else {
                None
            };
            assert_eq!(
                classify_anthropic_model_tier(&model),
                expected,
                "golden tier mismatch for {model}"
            );
            tier_checked += 1;
        } else if trimmed.contains("\"allowlist\":") && trimmed.contains("\"allowed\":") {
            let a_start = trimmed.find('[').unwrap() + 1;
            let a_end = trimmed.find(']').unwrap();
            let allowlist: Vec<CompactString> = trimmed[a_start..a_end]
                .split(',')
                .map(|s| s.trim().trim_matches('"'))
                .filter(|s| !s.is_empty())
                .map(CompactString::from)
                .collect();
            let model = extract_str(trimmed, "model").unwrap();
            let allowed = trimmed.contains("\"allowed\": true");
            assert_eq!(
                model_matches_pool_allowlist(&allowlist, &model),
                allowed,
                "golden match mismatch for allowlist={allowlist:?} model={model}"
            );
            match_checked += 1;
        }
    }
    assert!(tier_checked >= 25 && match_checked >= 30);

    // Anti-prefix regression on node model_allowlist
    assert!(model_matches_allowlist(
        &[CompactString::const_new("claude-sonnet-5")],
        "claude-sonnet-5"
    ));
    assert!(!model_matches_allowlist(
        &[CompactString::const_new("claude-sonnet-5")],
        "claude-sonnet-5-5"
    ));
    assert!(!model_matches_allowlist(
        &[CompactString::const_new("claude-fable-5")],
        "claude-fable-5-2"
    ));
    assert!(model_matches_allowlist(
        &[CompactString::const_new("claude-opus-5-5")],
        "claude-opus-5.5"
    ));

    // End-to-end admission + static pin enforcement for pool.allowed_models
    let eng = SchedulerEngine::new(EngineOptions::default());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: PoolId::from("pool_legacy_zero"),
                slug: CompactString::const_new("legacy-zero"),
                name: CompactString::const_new("Legacy Zero"),
                provider_scope: ProviderScope::Anthropic,
                system_prompt_mode: SystemPromptMode::ZeroInject,
                allowed_models: vec![CompactString::const_new("@anthropic:legacy")],
                members: vec![member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 0)],
                ..Default::default()
            }],
            nodes: vec![node_cfg(
                "claude_vm:vm1",
                NodeType::ClaudeVm,
                "vm1",
                Provider::Anthropic,
                8,
                8,
                8,
            )],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    // Legacy model succeeds
    let ok_lease = eng
        .acquire(base_req(
            "req_leg_ok",
            "pool_legacy_zero",
            "claude-haiku-4-5-20251001",
            ModelFamily::Claude,
            "s_leg",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(ok_lease.selected_node.node_key, "claude_vm:vm1");
    release_ok(&eng, &ok_lease.lease_id);

    // New >=5-5 model denied
    let denied = eng
        .acquire(base_req(
            "req_new_denied",
            "pool_legacy_zero",
            "claude-opus-5-5",
            ModelFamily::Claude,
            "s_new",
            None,
        ))
        .await
        .err()
        .unwrap();
    assert_eq!(denied.code(), ErrorCode::PoolExhausted);

    // Static handoff filter (`request_matches_static_node`) must also enforce pool.allowed_models
    let static_member = member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 0);
    let static_node = node_cfg(
        "claude_vm:vm1",
        NodeType::ClaudeVm,
        "vm1",
        Provider::Anthropic,
        8,
        8,
        8,
    );
    let static_pool = PoolConfig {
        id: PoolId::from("pool_legacy_zero"),
        slug: CompactString::const_new("legacy-zero"),
        name: CompactString::const_new("Legacy Zero"),
        provider_scope: ProviderScope::Anthropic,
        system_prompt_mode: SystemPromptMode::ZeroInject,
        allowed_models: vec![CompactString::const_new("@anthropic:legacy")],
        members: vec![static_member.clone()],
        ..Default::default()
    };
    let req_ok_static = base_req(
        "req_static_ok",
        "pool_legacy_zero",
        "claude-sonnet-4-6",
        ModelFamily::Claude,
        "s_stat_ok",
        None,
    );
    assert!(scheduler_core::admission::request_matches_static_node(
        &static_pool,
        &static_member,
        &static_node,
        &req_ok_static,
    ));
    let req_denied_static = base_req(
        "req_static_denied",
        "pool_legacy_zero",
        "claude-sonnet-5-5",
        ModelFamily::Claude,
        "s_stat_no",
        None,
    );
    assert!(!scheduler_core::admission::request_matches_static_node(
        &static_pool,
        &static_member,
        &static_node,
        &req_denied_static,
    ));
}

// ---------------------------------------------------------------------------------------------
// R7 sticky escape on the in-memory quality EWMA (design §4.2 / §12-3, sub2api thresholds).
// ---------------------------------------------------------------------------------------------

fn release_ok_with_ttft(engine: &SchedulerEngine, lease_id: &str, ttft_ms: u64) {
    engine.release(ReleaseRequest {
        lease_id: CompactString::from(lease_id),
        outcome: ReleaseOutcome::Ok,
        ttft_ms: Some(ttft_ms),
        ..Default::default()
    });
}

/// Node-attributed failure that only sinks the node (no ban, no cooldown): the L1 node stays
/// admitted, so the escape decision is driven by the EWMA alone.
fn release_transport_failure(engine: &SchedulerEngine, lease_id: &str) {
    engine.release(ReleaseRequest {
        lease_id: CompactString::from(lease_id),
        outcome: ReleaseOutcome::Error,
        error_class: Some(ErrorClass::Transport),
        retry_after_sec: Some(0),
        ..Default::default()
    });
}

fn escape_pool(id: &str, nodes: &[(&str, &str)]) -> PoolConfig {
    PoolConfig {
        id: CompactString::from(id),
        unbound_idle_first_window_seconds: 0,
        slot_switch_enqueue_buffer_ms: 40,
        members: nodes
            .iter()
            .enumerate()
            .map(|(i, (key, nid))| member_cfg(key, NodeType::ClaudeVm, nid, i as i32 + 1))
            .collect(),
        ..Default::default()
    }
}

fn escape_node(key: &str, id: &str, tier: u16) -> BackendNodeConfig {
    node_cfg(key, NodeType::ClaudeVm, id, Provider::Anthropic, tier, 4, 4)
}

fn boot_escape_engine(pools: Vec<PoolConfig>, nodes: Vec<BackendNodeConfig>) -> SchedulerEngine {
    let eng = SchedulerEngine::new(EngineOptions::default());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools,
            nodes,
            ..Default::default()
        },
        ..Default::default()
    });
    eng
}

/// Turn 1 of `sid` pinned onto `home` (L1 + L2 for `mid`), released with `ttft_ms`.
async fn pin_session_with_ttft(
    eng: &SchedulerEngine,
    pool: &str,
    home: &str,
    sid: &str,
    mid: Option<&str>,
    ttft_ms: Option<u64>,
) {
    let mut r = base_req(
        &format!("{sid}-t1"),
        pool,
        "claude-sonnet-4",
        ModelFamily::Claude,
        sid,
        mid,
    );
    r.api_key_scope.allowed_node_keys = vec![CompactString::from(home)];
    let t1 = eng.acquire(r).await.unwrap();
    assert_eq!(t1.selected_node.node_key, home);
    eng.commit(CommitRequest {
        lease_id: t1.lease_id.clone(),
    });
    match ttft_ms {
        Some(ms) => release_ok_with_ttft(eng, &t1.lease_id, ms),
        None => release_ok(eng, &t1.lease_id),
    }
}

#[tokio::test]
async fn sticky_escape_on_ttft_ewma() {
    let eng = boot_escape_engine(
        vec![escape_pool(
            "pool_ttft",
            &[("claude_vm:vm1", "vm1"), ("claude_vm:vm2", "vm2")],
        )],
        vec![
            escape_node("claude_vm:vm1", "vm1", 8),
            escape_node("claude_vm:vm2", "vm2", 8),
        ],
    );
    pin_session_with_ttft(
        &eng,
        "pool_ttft",
        "claude_vm:vm1",
        "s1",
        Some("m1"),
        Some(15_000),
    )
    .await;

    // EWMA == threshold (15000ms) is not "strictly above": the session stays home.
    let t2 = eng
        .acquire(base_req(
            "s1-t2",
            "pool_ttft",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s1",
            Some("m1"),
        ))
        .await
        .unwrap();
    assert_eq!(t2.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(t2.explain.affinity.why, Some(AffinityWhy::SessionHit));
    assert!(t2.explain.sticky_escape.is_none());
    assert!(t2.explain.slot_switch.is_none());
    eng.commit(CommitRequest {
        lease_id: t2.lease_id.clone(),
    });
    // 0.2 * 40000 + 0.8 * 15000 = 20000ms > 15000ms.
    release_ok_with_ttft(&eng, &t2.lease_id, 40_000);
    let q = eng.node_quality("claude_vm:vm1").unwrap();
    assert!((q.ttft_ms.unwrap() - 20_000.0).abs() < 1e-6);
    assert_eq!(q.error_rate, 0.0);

    let started = std::time::Instant::now();
    let t3 = eng
        .acquire(base_req(
            "s1-t3",
            "pool_ttft",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s1",
            Some("m1"),
        ))
        .await
        .unwrap();
    assert_eq!(t3.selected_node.node_key, "claude_vm:vm2");
    assert_eq!(
        t3.explain.sticky_escape,
        Some(StickyEscapeExplain {
            node: CompactString::const_new("claude_vm:vm1"),
            reason: StickyEscapeReason::Ttft,
            error_rate: 0.0,
            ttft_ms: Some(20_000),
        })
    );
    // R4/R5: the escape is a slot switch and waits out the enqueue buffer.
    let sw = t3
        .explain
        .slot_switch
        .clone()
        .expect("escape must be a slot switch");
    assert_eq!(sw.cause, SlotSwitchCause::StickyEscape);
    assert_eq!(sw.buffer_ms, 40);
    assert_eq!(sw.dispatchable_at_ms, sw.entered_at_ms + 40);
    assert!(started.elapsed() >= Duration::from_millis(40));
    // The prior home is reported so the gateway runs the slot-switch sanitize; the pin is
    // released, not borrowed (no stand-in).
    assert_eq!(t3.prior_node_key.as_deref(), Some("claude_vm:vm1"));
    assert!(!t3.stood_in);
    assert!(!t3.keep_session_pin);
    // The L1 stick was released at escape time (before the new slot commits).
    let released = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Session),
        session_id: Some(CompactString::const_new("s1")),
        ..Default::default()
    });
    assert!(
        released.bindings.is_empty(),
        "escape must release L1 before the switch: {:?}",
        released.bindings
    );
    eng.commit(CommitRequest {
        lease_id: t3.lease_id.clone(),
    });
    release_ok(&eng, &t3.lease_id);

    // Only L1 moved; the live L2 device stick stays on vm1 until it expires (R3).
    let ss = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Session),
        session_id: Some(CompactString::const_new("s1")),
        ..Default::default()
    });
    assert_eq!(ss.bindings.len(), 1);
    assert_eq!(ss.bindings[0].node_key, "claude_vm:vm2");
    let ms = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Machine),
        machine_id: Some(CompactString::const_new("m1")),
        ..Default::default()
    });
    assert_eq!(ms.bindings.len(), 1);
    assert_eq!(ms.bindings[0].node_key, "claude_vm:vm1");

    // The next turn is an ordinary L1 hit on the new home.
    let t4 = eng
        .acquire(base_req(
            "s1-t4",
            "pool_ttft",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s1",
            Some("m1"),
        ))
        .await
        .unwrap();
    assert_eq!(t4.selected_node.node_key, "claude_vm:vm2");
    assert_eq!(t4.explain.affinity.why, Some(AffinityWhy::SessionHit));
    assert!(t4.explain.sticky_escape.is_none());
    release_ok(&eng, &t4.lease_id);
}

#[tokio::test]
async fn sticky_escape_on_error_rate() {
    let eng = boot_escape_engine(
        vec![escape_pool(
            "pool_err",
            &[("claude_vm:vm3", "vm3"), ("claude_vm:vm4", "vm4")],
        )],
        vec![
            escape_node("claude_vm:vm3", "vm3", 8),
            escape_node("claude_vm:vm4", "vm4", 8),
        ],
    );
    pin_session_with_ttft(&eng, "pool_err", "claude_vm:vm3", "s1", None, None).await;

    // Three node-attributed failures from OTHER sessions on vm3 (release path).
    let only_vm3 = |rid: &str, sid: &str| {
        let mut r = base_req(
            rid,
            "pool_err",
            "claude-sonnet-4",
            ModelFamily::Claude,
            sid,
            None,
        );
        r.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:vm3")];
        r
    };
    for i in 0..3 {
        let l = eng
            .acquire(only_vm3(&format!("x{i}"), &format!("other-{i}")))
            .await
            .unwrap();
        assert_eq!(l.selected_node.node_key, "claude_vm:vm3");
        release_transport_failure(&eng, &l.lease_id);
    }
    // A request fault is the client's, not the node's: it must not count.
    let rf = eng.acquire(only_vm3("rf", "other-rf")).await.unwrap();
    eng.release(ReleaseRequest {
        lease_id: rf.lease_id.clone(),
        outcome: ReleaseOutcome::Error,
        http_status: Some(400),
        error_class: Some(ErrorClass::RequestProtocol),
        ..Default::default()
    });
    // 0.2, 0.36, 0.488: not above 0.5 yet -> a dry-run keeps s1 home.
    let q = eng.node_quality("claude_vm:vm3").unwrap();
    assert!((q.error_rate - 0.488).abs() < 1e-9, "got {}", q.error_rate);
    assert_eq!(q.samples, 4);
    let dry = eng
        .explain(base_req(
            "s1-dry",
            "pool_err",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s1",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(
        dry.selected_node.unwrap().node_key,
        "claude_vm:vm3",
        "0.488 must not escape"
    );
    assert!(dry.explain.sticky_escape.is_none());

    // Fourth failure through `/schedule/switch` (Try Loop path): 0.5904 > 0.5.
    let x = eng.acquire(only_vm3("x3", "other-3")).await.unwrap();
    let mut next = base_req(
        "x3",
        "pool_err",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "other-3",
        None,
    );
    next.attempt_no = 2;
    next.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:vm4")];
    let switched = eng
        .switch(SwitchRequest {
            release_lease_id: x.lease_id.clone(),
            failure: FailureReport {
                error_class: ErrorClass::Transport,
                retry_after_sec: Some(0),
                ..Default::default()
            },
            next_attempt: next,
        })
        .await
        .unwrap();
    assert_eq!(switched.selected_node.node_key, "claude_vm:vm4");
    release_ok(&eng, &switched.lease_id);
    let q = eng.node_quality("claude_vm:vm3").unwrap();
    assert!((q.error_rate - 0.5904).abs() < 1e-9, "got {}", q.error_rate);
    assert_eq!(q.ttft_ms, None);

    let t2 = eng
        .acquire(base_req(
            "s1-t2",
            "pool_err",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s1",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(t2.selected_node.node_key, "claude_vm:vm4");
    let esc = t2.explain.sticky_escape.clone().unwrap();
    assert_eq!(esc.node, "claude_vm:vm3");
    assert_eq!(esc.reason, StickyEscapeReason::ErrorRate);
    assert!((esc.error_rate - 0.5904).abs() < 1e-9);
    assert_eq!(esc.ttft_ms, None);
    assert_eq!(
        t2.explain.slot_switch.as_ref().map(|s| s.cause),
        Some(SlotSwitchCause::StickyEscape)
    );
    assert_eq!(t2.prior_node_key.as_deref(), Some("claude_vm:vm3"));
    release_ok(&eng, &t2.lease_id);
}

/// Decision 3 (Q4 = B): a full L1 node is NOT a sticky escape. With escape enabled and a free
/// same-tier node available, the default `SpillImmediately` policy still borrows a stand-in
/// without waiting and without the slot-switch buffer, keeps L1 and L2 on the home node, and the
/// session goes back home once the home node is free. The explain reports `SessionSpillBusy`, not
/// `sticky_escape`.
#[tokio::test]
async fn sticky_escape_concurrency_full() {
    let mut pool = escape_pool(
        "pool_cf",
        &[("claude_vm:vm1", "vm1"), ("claude_vm:vm2", "vm2")],
    );
    // Large enough that a buffered switch would be unmistakable in the elapsed time.
    pool.slot_switch_enqueue_buffer_ms = 500;
    assert!(pool.sticky_escape_enabled);
    assert_eq!(
        pool.session_overflow_policy,
        SessionOverflowPolicy::SpillImmediately
    );
    let eng = boot_escape_engine(
        vec![pool],
        vec![
            // Home: one seat, so a single other session fills it.
            node_cfg(
                "claude_vm:vm1",
                NodeType::ClaudeVm,
                "vm1",
                Provider::Anthropic,
                8,
                1,
                1,
            ),
            escape_node("claude_vm:vm2", "vm2", 8),
        ],
    );
    pin_session_with_ttft(
        &eng,
        "pool_cf",
        "claude_vm:vm1",
        "s1",
        Some("m1"),
        Some(1_000),
    )
    .await;

    // Another session takes vm1's only seat.
    let mut hold = base_req(
        "hold",
        "pool_cf",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s-other",
        None,
    );
    hold.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    let holder = eng.acquire(hold).await.unwrap();
    assert_eq!(holder.selected_node.node_key, "claude_vm:vm1");

    let started = std::time::Instant::now();
    let t2 = eng
        .acquire(base_req(
            "s1-t2",
            "pool_cf",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s1",
            Some("m1"),
        ))
        .await
        .unwrap();
    // No wait and no slot-switch buffer.
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "busy spill must not wait out the switch buffer: {:?}",
        started.elapsed()
    );
    assert!(t2.explain.slot_switch.is_none());
    // A stand-in borrow, not an escape.
    assert_eq!(t2.selected_node.node_key, "claude_vm:vm2");
    assert!(t2.stood_in);
    assert!(t2.keep_session_pin);
    assert!(t2.preserve_machine_home);
    assert!(t2.explain.sticky_escape.is_none());
    assert!(
        t2.explain
            .affinity
            .notes
            .iter()
            .any(|n| n.why == AffinityWhy::SessionSpillBusy && n.node == "claude_vm:vm1"),
        "busy home must be reported as SessionSpillBusy: {:?}",
        t2.explain.affinity.notes
    );
    eng.commit(CommitRequest {
        lease_id: t2.lease_id.clone(),
    });
    release_ok(&eng, &t2.lease_id);
    release_ok(&eng, &holder.lease_id);

    // Busy is not a failure sample: vm1 only saw s1's turn 1 and the holder, both successful.
    let q = eng.node_quality("claude_vm:vm1").unwrap();
    assert_eq!(q.error_rate, 0.0);
    assert_eq!(q.samples, 2);

    // L1 and L2 both stay on vm1.
    let ss = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Session),
        session_id: Some(CompactString::const_new("s1")),
        ..Default::default()
    });
    assert_eq!(ss.bindings.len(), 1);
    assert_eq!(ss.bindings[0].node_key, "claude_vm:vm1");
    let ms = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Machine),
        machine_id: Some(CompactString::const_new("m1")),
        ..Default::default()
    });
    assert_eq!(ms.bindings.len(), 1);
    assert_eq!(ms.bindings[0].node_key, "claude_vm:vm1");

    // vm1 is free again: the session goes home as an ordinary L1 hit.
    let t3 = eng
        .acquire(base_req(
            "s1-t3",
            "pool_cf",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s1",
            Some("m1"),
        ))
        .await
        .unwrap();
    assert_eq!(t3.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(t3.explain.affinity.why, Some(AffinityWhy::SessionHit));
    assert!(!t3.stood_in);
    assert!(t3.explain.sticky_escape.is_none());
    assert!(t3.explain.slot_switch.is_none());
    release_ok(&eng, &t3.lease_id);
}

/// R9: `quality` is the selected node's in-memory EWMA at decision time; absent before the node
/// has a sample, and the JSON omits the key then.
#[tokio::test]
async fn explain_quality_reports_selected_node_ewma() {
    let eng = boot_escape_engine(
        vec![escape_pool(
            "pool_q",
            &[("claude_vm:vm1", "vm1"), ("claude_vm:vm2", "vm2")],
        )],
        vec![
            escape_node("claude_vm:vm1", "vm1", 8),
            escape_node("claude_vm:vm2", "vm2", 8),
        ],
    );
    let mut r1 = base_req(
        "q1",
        "pool_q",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s1",
        None,
    );
    r1.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    let t1 = eng.acquire(r1).await.unwrap();
    assert!(t1.explain.quality.is_none());
    assert!(
        serde_json::to_value(&t1.explain)
            .unwrap()
            .get("quality")
            .is_none()
    );
    eng.commit(CommitRequest {
        lease_id: t1.lease_id.clone(),
    });
    release_ok_with_ttft(&eng, &t1.lease_id, 2_000);

    // A node-attributed failure on vm1 from another session: 0.2 * 1 + 0.8 * 0 = 0.2.
    let mut other = base_req(
        "q-other",
        "pool_q",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s-other",
        None,
    );
    other.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    let o = eng.acquire(other).await.unwrap();
    release_transport_failure(&eng, &o.lease_id);

    let t2 = eng
        .acquire(base_req(
            "q2",
            "pool_q",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s1",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(t2.selected_node.node_key, "claude_vm:vm1");
    let q = t2.explain.quality.clone().expect("vm1 has samples");
    assert!((q.error_rate_ewma - 0.2).abs() < 1e-9, "{q:?}");
    assert_eq!(q.ttft_ewma_ms, Some(2_000));
    assert_eq!(q.samples, 2);
    release_ok(&eng, &t2.lease_id);
}

#[tokio::test]
async fn sticky_escape_stays_in_priority_group_and_skips_tool_loops_strict_and_disabled() {
    let mut strict = escape_pool(
        "p_strict",
        &[("claude_vm:s1", "s1"), ("claude_vm:s2", "s2")],
    );
    strict.session_overflow_policy = SessionOverflowPolicy::Strict;
    let mut off = escape_pool("p_off", &[("claude_vm:o1", "o1"), ("claude_vm:o2", "o2")]);
    off.sticky_escape_enabled = false;
    let eng = boot_escape_engine(
        vec![
            escape_pool("p_tier", &[("claude_vm:hi", "hi"), ("claude_vm:lo", "lo")]),
            escape_pool("p_tool", &[("claude_vm:t1", "t1"), ("claude_vm:t2", "t2")]),
            strict,
            off,
        ],
        vec![
            escape_node("claude_vm:hi", "hi", 9),
            escape_node("claude_vm:lo", "lo", 5),
            escape_node("claude_vm:t1", "t1", 8),
            escape_node("claude_vm:t2", "t2", 8),
            escape_node("claude_vm:s1", "s1", 8),
            escape_node("claude_vm:s2", "s2", 8),
            escape_node("claude_vm:o1", "o1", 8),
            escape_node("claude_vm:o2", "o2", 8),
        ],
    );
    for (pool, home, sid) in [
        ("p_tier", "claude_vm:hi", "sess-tier"),
        ("p_tool", "claude_vm:t1", "sess-tool"),
        ("p_strict", "claude_vm:s1", "sess-strict"),
        ("p_off", "claude_vm:o1", "sess-off"),
    ] {
        seed_node_ttft_samples(&eng, pool, home, sid, &[30_000]).await;
        pin_session_with_ttft(&eng, pool, home, sid, None, Some(30_000)).await;
        assert!(eng.node_quality(home).unwrap().ttft_ms.unwrap() > 15_000.0);
    }

    let turn = |rid: &str, pool: &str, sid: &str| {
        base_req(rid, pool, "claude-sonnet-4", ModelFamily::Claude, sid, None)
    };
    let stays = |resp: &AcquireResponse, home: &str| {
        assert_eq!(resp.selected_node.node_key, home);
        assert_eq!(resp.explain.affinity.why, Some(AffinityWhy::SessionHit));
        assert!(resp.explain.sticky_escape.is_none());
        assert!(resp.explain.slot_switch.is_none());
    };

    // P4: the only free peer is a lower weight tier -> quality never pushes the session down.
    let r = eng
        .acquire(turn("tier-t2", "p_tier", "sess-tier"))
        .await
        .unwrap();
    stays(&r, "claude_vm:hi");
    release_ok(&eng, &r.lease_id);

    // Mid-tool-loop continuation stays home; the next fresh user turn escapes.
    let mut tool = turn("tool-t2", "p_tool", "sess-tool");
    tool.is_tool_continuation = true;
    let r = eng.acquire(tool).await.unwrap();
    stays(&r, "claude_vm:t1");
    release_ok(&eng, &r.lease_id);
    // `/explain` reports the escape but is read-only: no L1 release, no buffer.
    let dry = eng
        .explain(turn("tool-dry", "p_tool", "sess-tool"))
        .await
        .unwrap();
    assert_eq!(dry.selected_node.unwrap().node_key, "claude_vm:t2");
    assert_eq!(
        dry.explain.sticky_escape.as_ref().map(|e| e.reason),
        Some(StickyEscapeReason::Ttft)
    );
    assert!(dry.explain.slot_switch.is_none());
    let r = eng
        .acquire(turn("tool-t3", "p_tool", "sess-tool"))
        .await
        .unwrap();
    assert_eq!(r.selected_node.node_key, "claude_vm:t2");
    assert_eq!(
        r.explain.sticky_escape.as_ref().map(|e| e.reason),
        Some(StickyEscapeReason::Ttft)
    );
    release_ok(&eng, &r.lease_id);

    // `Strict` overflow pools and pools with escape disabled keep the L1 stick.
    let r = eng
        .acquire(turn("strict-t2", "p_strict", "sess-strict"))
        .await
        .unwrap();
    stays(&r, "claude_vm:s1");
    release_ok(&eng, &r.lease_id);
    let r = eng
        .acquire(turn("off-t2", "p_off", "sess-off"))
        .await
        .unwrap();
    stays(&r, "claude_vm:o1");
    release_ok(&eng, &r.lease_id);
}

#[tokio::test]
async fn quality_ewma_is_leader_only_memory_and_resets_on_role_change() {
    let eng = boot_escape_engine(
        vec![escape_pool("p_role", &[("claude_vm:r1", "r1")])],
        vec![escape_node("claude_vm:r1", "r1", 8)],
    );
    let acquire_release = |rid: &'static str| {
        let eng = &eng;
        async move {
            let l = eng
                .acquire(base_req(
                    rid,
                    "p_role",
                    "claude-sonnet-4",
                    ModelFamily::Claude,
                    rid,
                    None,
                ))
                .await
                .unwrap();
            release_ok_with_ttft(eng, &l.lease_id, 30_000);
        }
    };

    acquire_release("lead-1").await;
    assert_eq!(eng.node_quality("claude_vm:r1").unwrap().samples, 1);

    // A demoted (standby) engine neither keeps nor maintains the EWMA.
    assert_eq!(eng.set_role(Role::Standby), Role::Leader);
    assert!(eng.node_quality("claude_vm:r1").is_none());
    acquire_release("standby-1").await;
    assert!(eng.node_quality("claude_vm:r1").is_none());

    // A new Leader term starts from zero.
    assert_eq!(eng.set_role(Role::Leader), Role::Standby);
    assert!(eng.node_quality("claude_vm:r1").is_none());
    acquire_release("lead-2").await;
    let q = eng.node_quality("claude_vm:r1").unwrap();
    assert_eq!(q.samples, 1);
    assert_eq!(q.ttft_ms, Some(30_000.0));

    // Re-asserting the same role is not a term change.
    assert_eq!(eng.set_role(Role::Leader), Role::Leader);
    assert_eq!(eng.node_quality("claude_vm:r1").unwrap().samples, 1);
}

#[tokio::test]
async fn joint_pool_queue_delivers_fallback_slot_when_origin_ticket_closes() {
    let mut origin = escape_pool("p_origin", &[("claude_vm:n1", "n1")]);
    origin.queue_max = 4;
    origin.queue_wait_ms = 2_000;
    origin.fallback_pool_id = Some(CompactString::const_new("p_fb"));

    let mut fb = escape_pool("p_fb", &[("claude_vm:n2", "n2")]);
    fb.queue_max = 4;
    fb.queue_wait_ms = 2_000;

    let eng = Arc::new(boot_escape_engine(
        vec![origin, fb],
        vec![
            node_cfg(
                "claude_vm:n1",
                NodeType::ClaudeVm,
                "n1",
                Provider::Anthropic,
                8,
                1,
                1,
            ),
            node_cfg(
                "claude_vm:n2",
                NodeType::ClaudeVm,
                "n2",
                Provider::Anthropic,
                8,
                1,
                1,
            ),
        ],
    ));

    // Saturate both origin and fallback single-slot nodes.
    let h1 = eng
        .acquire(base_req(
            "hold-origin",
            "p_origin",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s-hold-1",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(h1.selected_node.node_key, "claude_vm:n1");

    let h2 = eng
        .acquire(base_req(
            "hold-fb",
            "p_fb",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s-hold-2",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(h2.selected_node.node_key, "claude_vm:n2");

    // Joint wait enters both `p_origin` (idx 0) and `p_fb` (idx 1).
    let mut wait_req = base_req(
        "joint-waiter",
        "p_origin",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s-wait",
        None,
    );
    wait_req
        .api_key_scope
        .allowed_pool_ids
        .push(CompactString::const_new("p_fb"));
    let waiter = tokio::spawn({
        let eng = Arc::clone(&eng);
        async move { eng.acquire(wait_req).await }
    });
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert!(!waiter.is_finished());

    // On current_thread runtime, releasing fallback sends a slot on branch 1 and sets
    // `claimed = true`; immediately releasing origin causes `pop_next_matching` to prune
    // the claimed ticket and close branch 0 BEFORE the waiter task polls `select!`.
    release_ok(&eng, &h2.lease_id);
    release_ok(&eng, &h1.lease_id);

    let acq = tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .expect("joint waiter must not stall")
        .unwrap()
        .expect("branch 0 closing must not drop branch 1's delivered slot");
    assert_eq!(acq.selected_node.node_key, "claude_vm:n2");
    release_ok(&eng, &acq.lease_id);
}

#[tokio::test]
async fn sticky_escape_keeps_l1_without_downgrade_when_peer_races_full() {
    let mut pool = escape_pool(
        "p_escape_race",
        &[
            ("claude_vm:vm1", "vm1"),
            ("claude_vm:vm2", "vm2"),
            ("claude_vm:vm_low", "vm_low"),
        ],
    );
    pool.slot_switch_enqueue_buffer_ms = 80;
    let eng = Arc::new(boot_escape_engine(
        vec![pool],
        vec![
            escape_node("claude_vm:vm1", "vm1", 8),
            node_cfg(
                "claude_vm:vm2",
                NodeType::ClaudeVm,
                "vm2",
                Provider::Anthropic,
                8,
                1,
                1,
            ),
            escape_node("claude_vm:vm_low", "vm_low", 4),
        ],
    ));

    seed_node_ttft_samples(
        &eng,
        "p_escape_race",
        "claude_vm:vm1",
        "warm-race",
        &[40_000],
    )
    .await;
    pin_session_with_ttft(
        &eng,
        "p_escape_race",
        "claude_vm:vm1",
        "s1",
        Some("m1"),
        Some(40_000),
    )
    .await;

    // Next turn sees vm1 TTFT EWMA > 15s and enters the 80ms escape buffer.
    let escaping = tokio::spawn({
        let eng = Arc::clone(&eng);
        async move {
            eng.acquire(base_req(
                "s1-race",
                "p_escape_race",
                "claude-sonnet-4",
                ModelFamily::Claude,
                "s1",
                Some("m1"),
            ))
            .await
        }
    });
    tokio::time::sleep(Duration::from_millis(20)).await;

    // While `escaping` is in the buffer, another session claims vm2's only slot.
    let mut hog_req = base_req(
        "hog-vm2",
        "p_escape_race",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s-hog",
        None,
    );
    hog_req.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:vm2")];
    let hog = eng.acquire(hog_req).await.unwrap();
    assert_eq!(hog.selected_node.node_key, "claude_vm:vm2");

    // Now no same/higher-tier peer is free: must NOT unbind L1 or downgrade to vm_low;
    // must keep L1 on vm1.
    let kept = tokio::time::timeout(Duration::from_secs(2), escaping)
        .await
        .expect("escaping turn finishes")
        .unwrap()
        .unwrap();
    assert_eq!(kept.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(kept.explain.affinity.why, Some(AffinityWhy::SessionHit));
    assert!(kept.explain.sticky_escape.is_none());
    assert!(kept.explain.slot_switch.is_none());

    let l1 = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Session),
        session_id: Some(CompactString::const_new("s1")),
        ..Default::default()
    });
    assert_eq!(l1.bindings.len(), 1);
    assert_eq!(l1.bindings[0].node_key, "claude_vm:vm1");

    release_ok(&eng, &kept.lease_id);
    release_ok(&eng, &hog.lease_id);

    // Once vm2 is free again, the next turn cleanly escapes to vm2 and drops L1 before commit.
    let switched = eng
        .acquire(base_req(
            "s1-escape-ok",
            "p_escape_race",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s1",
            Some("m1"),
        ))
        .await
        .unwrap();
    assert_eq!(switched.selected_node.node_key, "claude_vm:vm2");
    assert!(switched.explain.sticky_escape.is_some());
    assert_eq!(
        switched.explain.slot_switch.as_ref().map(|s| s.cause),
        Some(SlotSwitchCause::StickyEscape)
    );
    release_ok(&eng, &switched.lease_id);
}

#[tokio::test]
async fn jev_downgrade_ewma_escape_preserves_machine_home_and_never_pollutes_l2() {
    let mut origin_pool = escape_pool("p_origin", &[("claude_vm:vm_main", "vm_main")]);
    origin_pool.machine_sticky_enabled = true;
    let mut down_pool = escape_pool(
        "p_jev_down",
        &[("claude_vm:dn1", "dn1"), ("claude_vm:dn2", "dn2")],
    );
    down_pool.pool_role = PoolRole::Downgrade;
    down_pool.machine_sticky_enabled = true;
    down_pool.session_sticky_enabled = true;

    let eng = boot_escape_engine(
        vec![origin_pool, down_pool],
        vec![
            escape_node("claude_vm:vm_main", "vm_main", 10),
            escape_node("claude_vm:dn1", "dn1", 10),
            escape_node("claude_vm:dn2", "dn2", 10),
        ],
    );

    // Turn 1: JEV downgrade pins L1 in `p_jev_down` to `dn1`, degrades `dn1` EWMA TTFT > 15s
    // (2 samples), and must NOT write an L2 machine_stick.
    let mut warm_req = base_req(
        "jev-esc-warm",
        "p_origin",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s-jev-warm",
        None,
    );
    warm_req.jev_downgrade_pool_id = Some(CompactString::const_new("p_jev_down"));
    warm_req.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:dn1")];
    let warm = eng.acquire(warm_req).await.unwrap();
    eng.commit(CommitRequest {
        lease_id: warm.lease_id.clone(),
    });
    release_ok_with_ttft(&eng, &warm.lease_id, 40_000);

    let mut t1_req = base_req(
        "jev-esc-t1",
        "p_origin",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s-jev-esc",
        Some("m-jev"),
    );
    t1_req.jev_downgrade_pool_id = Some(CompactString::const_new("p_jev_down"));
    t1_req.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:dn1")];
    let t1 = eng.acquire(t1_req).await.unwrap();
    assert_eq!(t1.resolved_pool_id, "p_jev_down");
    assert_eq!(t1.selected_node.node_key, "claude_vm:dn1");
    assert!(t1.preserve_machine_home);
    eng.commit(CommitRequest {
        lease_id: t1.lease_id.clone(),
    });
    release_ok_with_ttft(&eng, &t1.lease_id, 40_000);

    let m_before = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Machine),
        machine_id: Some(CompactString::const_new("m-jev")),
        ..Default::default()
    });
    assert_eq!(m_before.total, 0);

    // Turn 2: Same downgraded session escapes from `dn1` to peer `dn2`.
    // Must preserve `preserve_machine_home` & `stood_in` and still NEVER pollute `machine_sticks`.
    let mut t2_req = base_req(
        "jev-esc-t2",
        "p_origin",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s-jev-esc",
        Some("m-jev"),
    );
    t2_req.jev_downgrade_pool_id = Some(CompactString::const_new("p_jev_down"));
    let t2 = eng.acquire(t2_req).await.unwrap();
    assert_eq!(t2.resolved_pool_id, "p_jev_down");
    assert_eq!(t2.selected_node.node_key, "claude_vm:dn2");
    assert!(t2.explain.sticky_escape.is_some());
    assert!(
        t2.preserve_machine_home,
        "JEV downgrade EWMA escape must keep preserve_machine_home=true"
    );
    assert!(
        t2.stood_in,
        "JEV downgrade EWMA escape must keep stood_in=true"
    );

    eng.commit(CommitRequest {
        lease_id: t2.lease_id.clone(),
    });
    release_ok(&eng, &t2.lease_id);

    let l1_after = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Session),
        pool_id: Some(CompactString::const_new("p_jev_down")),
        session_id: Some(CompactString::const_new("s-jev-esc")),
        ..Default::default()
    });
    assert_eq!(l1_after.bindings.len(), 1);
    assert_eq!(l1_after.bindings[0].node_key, "claude_vm:dn2");

    let m_after = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Machine),
        machine_id: Some(CompactString::const_new("m-jev")),
        ..Default::default()
    });
    assert_eq!(
        m_after.total, 0,
        "JEV downgrade EWMA escape + commit must NEVER pollute L2 machine_sticks"
    );
}

#[tokio::test]
async fn sticky_escape_reserves_probe_budget_slot_for_home_fallback() {
    let mut member_specs: Vec<(String, String)> =
        vec![("claude_vm:vm_home".to_owned(), "vm_home".to_owned())];
    let mut nodes = vec![escape_node("claude_vm:vm_home", "vm_home", 8)];
    for i in 0..64 {
        let key = format!("claude_vm:vm_p{i:02}");
        let id = format!("vm_p{i:02}");
        let mut peer = escape_node(&key, &id, 8);
        peer.capacity.max_subagents_per_session = Some(0);
        nodes.push(peer);
        member_specs.push((key, id));
    }
    let refs: Vec<(&str, &str)> = member_specs
        .iter()
        .map(|(k, id)| (k.as_str(), id.as_str()))
        .collect();
    let mut pool = escape_pool("p_r7_r8", &refs);
    pool.slot_switch_enqueue_buffer_ms = 1;
    let eng = boot_escape_engine(vec![pool], nodes);

    seed_node_ttft_samples(
        &eng,
        "p_r7_r8",
        "claude_vm:vm_home",
        "warm-r7-r8",
        &[40_000],
    )
    .await;
    pin_session_with_ttft(
        &eng,
        "p_r7_r8",
        "claude_vm:vm_home",
        "s-r7-r8",
        None,
        Some(40_000),
    )
    .await;

    let mut turn2 = base_req(
        "s-r7-r8-t2",
        "p_r7_r8",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s-r7-r8",
        None,
    );
    turn2.parent_session_id = Some(CompactString::const_new("parent-r7-r8"));
    turn2.no_queue = true;

    let resp = eng
        .acquire(turn2)
        .await
        .expect("healthy L1 home must still have 1 reserved probe slot for fallback");
    assert_eq!(resp.selected_node.node_key, "claude_vm:vm_home");
    assert_eq!(resp.explain.affinity.why, Some(AffinityWhy::SessionHit));
    assert!(resp.explain.sticky_escape.is_none());
    assert!(resp.explain.probe_budget_used <= 64);
    assert_eq!(resp.explain.probe_budget_used, 64);

    let l1 = eng.query_sticky(&StickyQuery {
        scope_kind: Some(StickyScopeKind::Session),
        pool_id: Some(CompactString::const_new("p_r7_r8")),
        session_id: Some(CompactString::const_new("s-r7-r8")),
        ..Default::default()
    });
    assert_eq!(l1.bindings.len(), 1);
    assert_eq!(l1.bindings[0].node_key, "claude_vm:vm_home");
    release_ok(&eng, &resp.lease_id);
}

#[tokio::test]
async fn sticky_escape_respects_deadline_short_buffer_and_zero_budget() {
    let mut pool = escape_pool(
        "p_esc_dl",
        &[
            ("claude_vm:vm_home", "vm_home"),
            ("claude_vm:vm_peer", "vm_peer"),
        ],
    );
    pool.slot_switch_enqueue_buffer_ms = 250;
    let eng = boot_escape_engine(
        vec![pool],
        vec![
            escape_node("claude_vm:vm_home", "vm_home", 10),
            node_cfg(
                "claude_vm:vm_peer",
                NodeType::ClaudeVm,
                "vm_peer",
                Provider::Anthropic,
                10,
                1,
                1,
            ),
        ],
    );

    // Pin session to `vm_home` with slow TTFT EWMA (2 samples) so StickyEscape triggers when peers are healthy.
    seed_node_ttft_samples(
        &eng,
        "p_esc_dl",
        "claude_vm:vm_home",
        "warm-esc-dl",
        &[40_000],
    )
    .await;
    pin_session_with_ttft(
        &eng,
        "p_esc_dl",
        "claude_vm:vm_home",
        "s_short_esc",
        None,
        Some(40_000),
    )
    .await;

    // Subcase A1: remaining deadline (30ms) < slot_switch_enqueue_buffer_ms (250ms), peer available ->
    // skips 250ms switch buffer immediately (~0ms) and reserves home slot cleanly within deadline.
    let short_req_a = base_req(
        "esc-short-a",
        "p_esc_dl",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_short_esc",
        None,
    );
    let t_a1 = std::time::Instant::now();
    let resp_a1 = eng
        .acquire_with_deadline(
            short_req_a,
            Some(tokio::time::Instant::now() + Duration::from_millis(30)),
        )
        .await
        .unwrap();
    assert_eq!(resp_a1.selected_node.node_key, "claude_vm:vm_home");
    assert!(resp_a1.explain.sticky_escape.is_none());
    assert!(
        t_a1.elapsed() < Duration::from_millis(120),
        "short-budget StickyEscape slept through enqueue buffer: {:?}",
        t_a1.elapsed()
    );
    release_ok(&eng, &resp_a1.lease_id);

    // Subcase A2: fill `vm_peer` (concurrency=1) so peer is full, then repeat with 30ms remaining ->
    // still returns `vm_home` without sleeping through the 250ms switch buffer.
    let mut peer_hold_req = base_req(
        "esc-peer-hold",
        "p_esc_dl",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_other_peer",
        None,
    );
    peer_hold_req.exclude_nodes = vec![CompactString::const_new("claude_vm:vm_home")];
    let peer_hold = eng.acquire(peer_hold_req).await.unwrap();
    assert_eq!(peer_hold.selected_node.node_key, "claude_vm:vm_peer");

    let short_req_b = base_req(
        "esc-short-b",
        "p_esc_dl",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_short_esc",
        None,
    );
    let t_a2 = std::time::Instant::now();
    let resp_a2 = eng
        .acquire_with_deadline(
            short_req_b,
            Some(tokio::time::Instant::now() + Duration::from_millis(30)),
        )
        .await
        .unwrap();
    assert_eq!(resp_a2.selected_node.node_key, "claude_vm:vm_home");
    assert!(resp_a2.explain.sticky_escape.is_none());
    assert!(
        t_a2.elapsed() < Duration::from_millis(120),
        "short-budget StickyEscape with busy peer exceeded deadline: {:?}",
        t_a2.elapsed()
    );
    release_ok(&eng, &resp_a2.lease_id);
    release_ok(&eng, &peer_hold.lease_id);

    // Subcase B: zero remaining budget (`deadline = now`) never reserves either peer or home slot.
    let zero_req = base_req(
        "esc-zero",
        "p_esc_dl",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_short_esc",
        None,
    );
    let t_b = std::time::Instant::now();
    let err_b = eng
        .acquire_with_deadline(zero_req, Some(tokio::time::Instant::now()))
        .await
        .unwrap_err();
    assert!(
        matches!(err_b, ScheduleError::PoolExhausted { .. }),
        "expected PoolExhausted for 0ms remaining budget, got {err_b:?}"
    );
    assert!(
        t_b.elapsed() < Duration::from_millis(80),
        "zero-budget StickyEscape stalled: {:?}",
        t_b.elapsed()
    );
    assert_eq!(eng.health().active_leases, 0);
}

#[tokio::test]
async fn joint_queue_expired_explicit_deadline_rejects_cooldown_wakeup_handoff_and_releases_reservation()
 {
    let clock = Arc::new(scheduler_core::ManualClock::new(100_000));
    let eng = Arc::new(SchedulerEngine::with_clock(
        EngineOptions::default(),
        Arc::clone(&clock) as Arc<dyn scheduler_core::Clock>,
    ));
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_q_exp_dl"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("pool_q_exp_dl"),
                queue_max: 8,
                queue_wait_ms: 5_000,
                recovery_wait_ms: 5_000,
                members: vec![member_cfg(
                    "api_endpoint:ep1",
                    NodeType::ApiEndpoint,
                    "ep1",
                    1,
                )],
                ..Default::default()
            }],
            nodes: vec![node_cfg(
                "api_endpoint:ep1",
                NodeType::ApiEndpoint,
                "ep1",
                Provider::Anthropic,
                10,
                2,
                4,
            )],
            ..Default::default()
        },
        ..Default::default()
    });

    let seed = eng
        .acquire(base_req(
            "seed",
            "pool_q_exp_dl",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s-seed",
            None,
        ))
        .await
        .unwrap();
    eng.release(ReleaseRequest {
        lease_id: seed.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::RateLimit429),
        error_signature: Some("rate_limit_error".to_owned()),
        retry_after_sec: Some(1),
        ..Default::default()
    });

    let clock_adv = Arc::clone(&clock);
    let waiter = tokio::spawn({
        let eng = Arc::clone(&eng);
        async move {
            eng.acquire_with_deadline(
                base_req(
                    "req_expired_dl",
                    "pool_q_exp_dl",
                    "claude-sonnet-4",
                    ModelFamily::Claude,
                    "s-wait",
                    None,
                ),
                Some(tokio::time::Instant::now() + Duration::from_millis(60)),
            )
            .await
        }
    });

    // Wait until the waiter is queued, then advance ManualClock past the 1s cooldown
    // WITHOUT triggering cooldown_wakeups.notify. When the explicit 60ms deadline expires,
    // wait_joint_pool_queues must reject any wakeup handoff and leave zero active leases.
    for _ in 0..40 {
        if eng.pool_queue_depth("pool_q_exp_dl") > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(eng.pool_queue_depth("pool_q_exp_dl"), 1);
    clock_adv.advance_ms(2_000);

    let err = waiter.await.unwrap().unwrap_err();
    assert!(
        matches!(err, ScheduleError::PoolExhausted { .. }),
        "expired explicit deadline must reject cooldown wakeup handoff, got {err:?}"
    );
    assert_eq!(eng.pool_queue_depth("pool_q_exp_dl"), 0);
    assert_eq!(eng.health().active_leases, 0);

    let follow = eng
        .acquire(base_req(
            "req_after_expired_dl",
            "pool_q_exp_dl",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s-after",
            None,
        ))
        .await
        .expect("no slot leak after expired deadline rejection");
    release_ok(&eng, &follow.lease_id);
}

#[tokio::test]
async fn acquire_and_switch_respect_caller_max_wait_ms() {
    let mut pool = escape_pool("p_dl", &[("claude_vm:n1", "n1")]);
    pool.queue_max = 4;
    pool.queue_wait_ms = 5_000;
    pool.slot_switch_enqueue_buffer_ms = 200;

    let eng = boot_escape_engine(
        vec![pool],
        vec![node_cfg(
            "claude_vm:n1",
            NodeType::ClaudeVm,
            "n1",
            Provider::Anthropic,
            8,
            1,
            1,
        )],
    );

    // Hold the single slot so a queued acquire would wait 5s without `max_wait_ms`.
    let hold = eng
        .acquire(base_req(
            "hold-dl",
            "p_dl",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s-hold",
            None,
        ))
        .await
        .unwrap();

    let mut bounded = base_req(
        "bounded-acq",
        "p_dl",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s-wait",
        None,
    );
    bounded.max_wait_ms = Some(35);
    let t0 = std::time::Instant::now();
    let err = eng.acquire(bounded).await.unwrap_err();
    assert!(matches!(err, ScheduleError::PoolExhausted { .. }));
    assert!(
        t0.elapsed() < Duration::from_millis(300),
        "queue wait exceeded caller max_wait_ms: {:?}",
        t0.elapsed()
    );

    // A switch whose remaining caller budget is below the 200ms enqueue buffer fails
    // immediately instead of sleeping past the caller deadline.
    let mut next = base_req(
        "bounded-sw",
        "p_dl",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s-hold",
        None,
    );
    next.attempt_no = 2;
    next.max_wait_ms = Some(20);
    let t1 = std::time::Instant::now();
    let sw_err = eng
        .switch(SwitchRequest {
            release_lease_id: hold.lease_id.clone(),
            failure: FailureReport {
                http_status: 502,
                error_class: ErrorClass::Server5xx,
                ..Default::default()
            },
            next_attempt: next,
        })
        .await
        .unwrap_err();
    assert!(matches!(sw_err, ScheduleError::PoolExhausted { .. }));
    assert!(
        t1.elapsed() < Duration::from_millis(120),
        "switch enqueue buffer slept past caller max_wait_ms: {:?}",
        t1.elapsed()
    );
}

#[tokio::test]
async fn session_gate_zero_max_wait_fails_fast_without_default_60s_fallback() {
    let mut pool = escape_pool("p_gate_zero", &[("claude_vm:n1", "n1")]);
    pool.session_queue_timeout_ms = 5_000;
    let eng = boot_escape_engine(
        vec![pool],
        vec![node_cfg(
            "claude_vm:n1",
            NodeType::ClaudeVm,
            "n1",
            Provider::Anthropic,
            8,
            4,
            4,
        )],
    );

    // Hold SessionGate for session `s_zero`.
    let hold = eng
        .acquire(base_req(
            "hold-gate-zero",
            "p_gate_zero",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_zero",
            None,
        ))
        .await
        .unwrap();

    // Same-session request with `max_wait_ms: Some(0)` MUST fail fast rather than treating `0` as 60s.
    let mut zero_req = base_req(
        "zero-gate-req",
        "p_gate_zero",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_zero",
        None,
    );
    zero_req.max_wait_ms = Some(0);
    let t0 = std::time::Instant::now();
    let err = eng.acquire(zero_req).await.unwrap_err();
    assert!(
        matches!(err, ScheduleError::SessionQueueTimeout),
        "expected SessionQueueTimeout, got {err:?}"
    );
    assert!(
        t0.elapsed() < Duration::from_millis(500),
        "SessionGate with 0ms max_wait fell back to long wait: {:?}",
        t0.elapsed()
    );

    release_ok(&eng, &hold.lease_id);
}

#[tokio::test]
async fn ensure_fresh_snapshot_respects_request_max_wait_ms() {
    let pool = escape_pool("p_cfg_dl", &[("claude_vm:n1", "n1")]);
    let eng = boot_escape_engine(
        vec![pool],
        vec![node_cfg(
            "claude_vm:n1",
            NodeType::ClaudeVm,
            "n1",
            Provider::Anthropic,
            8,
            4,
            4,
        )],
    );

    let mut req = base_req(
        "cfg-barrier-dl",
        "p_cfg_dl",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s-cfg-dl",
        None,
    );
    req.min_config_version = 99;
    req.max_wait_ms = Some(30);
    let t0 = std::time::Instant::now();
    let err = eng.acquire(req).await.unwrap_err();
    assert!(
        matches!(
            err,
            ScheduleError::ConfigVersionTimeout {
                requested: 99,
                current: 1
            }
        ),
        "expected ConfigVersionTimeout, got {err:?}"
    );
    assert!(
        t0.elapsed() < Duration::from_millis(500),
        "config barrier slept past caller max_wait_ms: {:?}",
        t0.elapsed()
    );
}

#[tokio::test]
async fn mixed_pool_full_queue_wake_never_dispatches_across_native_model_families() {
    let codex_member = member_cfg("codex_vm:gpt1", NodeType::CodexVm, "gpt1", 0);
    let gemini_member = member_cfg("gemini_env:gem1", NodeType::GeminiEnv, "gem1", 1);
    let codex_node = node_cfg(
        "codex_vm:gpt1",
        NodeType::CodexVm,
        "gpt1",
        Provider::Openai,
        8,
        1,
        1,
    );
    let gemini_node = node_cfg(
        "gemini_env:gem1",
        NodeType::GeminiEnv,
        "gem1",
        Provider::Google,
        8,
        1,
        1,
    );
    let pool = PoolConfig {
        id: PoolId::from("pool_mixed_handoff"),
        slug: CompactString::const_new("mixed-handoff"),
        name: CompactString::const_new("Mixed Handoff"),
        provider_scope: ProviderScope::Mixed,
        queue_wait_ms: 1_500,
        queue_max: 16,
        members: vec![codex_member.clone(), gemini_member.clone()],
        ..Default::default()
    };

    let req_gem_probe = base_req(
        "req_static_gem",
        "pool_mixed_handoff",
        "gemini-2.5-pro",
        ModelFamily::Gemini,
        "s_gem_static",
        None,
    );
    let req_gpt_probe = base_req(
        "req_static_gpt",
        "pool_mixed_handoff",
        "gpt-5.4",
        ModelFamily::Openai,
        "s_gpt_static",
        None,
    );
    assert!(!scheduler_core::admission::request_matches_static_node(
        &pool,
        &codex_member,
        &codex_node,
        &req_gem_probe,
    ));
    assert!(!scheduler_core::admission::request_matches_static_node(
        &pool,
        &gemini_member,
        &gemini_node,
        &req_gpt_probe,
    ));
    assert!(scheduler_core::admission::request_matches_static_node(
        &pool,
        &gemini_member,
        &gemini_node,
        &req_gem_probe,
    ));
    assert!(scheduler_core::admission::request_matches_static_node(
        &pool,
        &codex_member,
        &codex_node,
        &req_gpt_probe,
    ));

    let eng = Arc::new(boot_escape_engine(
        vec![pool],
        vec![codex_node, gemini_node],
    ));

    // Fill both 1-concurrency native slots in the mixed pool.
    let gpt_hold = eng
        .acquire(base_req(
            "gpt-hold",
            "pool_mixed_handoff",
            "gpt-5.4",
            ModelFamily::Openai,
            "s-gpt-1",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(gpt_hold.selected_node.node_key, "codex_vm:gpt1");

    let gem_hold = eng
        .acquire(base_req(
            "gem-hold",
            "pool_mixed_handoff",
            "gemini-2.5-pro",
            ModelFamily::Gemini,
            "s-gem-1",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(gem_hold.selected_node.node_key, "gemini_env:gem1");

    // Enqueue a second Gemini request while `gemini_env:gem1` is saturated.
    let eng_waiter = Arc::clone(&eng);
    let waiter = tokio::spawn(async move {
        eng_waiter
            .acquire(base_req(
                "gem-queued",
                "pool_mixed_handoff",
                "gemini-2.5-pro",
                ModelFamily::Gemini,
                "s-gem-2",
                None,
            ))
            .await
    });

    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(
        !waiter.is_finished(),
        "Gemini request must wait in pool queue"
    );

    // Releasing the Codex slot MUST NOT wake the queued Gemini request onto `codex_vm:gpt1`.
    release_ok_with_ttft(&eng, &gpt_hold.lease_id, 20);
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(
        !waiter.is_finished(),
        "releasing CodexVm in mixed pool must not hand off to queued Gemini request"
    );

    // Releasing the Gemini slot now wakes the queued Gemini request onto `gemini_env:gem1`.
    release_ok_with_ttft(&eng, &gem_hold.lease_id, 20);
    let woken = tokio::time::timeout(Duration::from_secs(1), waiter)
        .await
        .expect("queued Gemini request must wake after Gemini slot releases")
        .unwrap()
        .unwrap();
    assert_eq!(woken.selected_node.node_key, "gemini_env:gem1");
    assert_eq!(
        woken.explain.affinity.why,
        Some(AffinityWhy::PoolFullQueueWake)
    );
    release_ok_with_ttft(&eng, &woken.lease_id, 20);
}

fn boot_escape_engine_with_clock(
    pools: Vec<PoolConfig>,
    nodes: Vec<BackendNodeConfig>,
    clock: Arc<dyn scheduler_core::Clock>,
) -> SchedulerEngine {
    let eng = SchedulerEngine::with_clock(EngineOptions::default(), clock);
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools,
            nodes,
            ..Default::default()
        },
        ..Default::default()
    });
    eng
}

async fn seed_node_ttft_samples(
    eng: &SchedulerEngine,
    pool: &str,
    node_key: &str,
    prefix: &str,
    samples_ms: &[u64],
) {
    for (idx, &ttft) in samples_ms.iter().enumerate() {
        let mut r = base_req(
            &format!("{prefix}-{idx}"),
            pool,
            "claude-sonnet-4",
            ModelFamily::Claude,
            &format!("{prefix}-sid-{idx}"),
            None,
        );
        r.api_key_scope.allowed_node_keys = vec![CompactString::from(node_key)];
        let acq = eng.acquire(r).await.unwrap();
        assert_eq!(acq.selected_node.node_key, node_key);
        eng.commit(CommitRequest {
            lease_id: acq.lease_id.clone(),
        });
        release_ok_with_ttft(eng, &acq.lease_id, ttft);
    }
}

/// #4280 scenario 1: when all same-tier peers also have high TTFT (> 15s), a pinned
/// long-context session must stay on its home slot with 0 ping-pong switches and 0
/// `reset_watermark` bumps.
#[tokio::test]
async fn sticky_escape_does_not_ping_pong_when_all_peers_also_have_high_ttft() {
    let eng = boot_escape_engine(
        vec![escape_pool(
            "pool_4280",
            &[("claude_vm:vm_a", "vm_a"), ("claude_vm:vm_b", "vm_b")],
        )],
        vec![
            escape_node("claude_vm:vm_a", "vm_a", 8),
            escape_node("claude_vm:vm_b", "vm_b", 8),
        ],
    );

    seed_node_ttft_samples(
        &eng,
        "pool_4280",
        "claude_vm:vm_a",
        "warm-a",
        &[20_000, 20_000],
    )
    .await;
    seed_node_ttft_samples(
        &eng,
        "pool_4280",
        "claude_vm:vm_b",
        "warm-b",
        &[20_000, 20_000],
    )
    .await;
    assert!(eng.node_quality("claude_vm:vm_a").unwrap().ttft_ms.unwrap() > 15_000.0);
    assert!(eng.node_quality("claude_vm:vm_b").unwrap().ttft_ms.unwrap() > 15_000.0);

    // Pin session `s-4280` onto `vm_a` and drain prior persistence noise.
    pin_session_with_ttft(
        &eng,
        "pool_4280",
        "claude_vm:vm_a",
        "s-4280",
        Some("m-4280"),
        Some(20_000),
    )
    .await;
    let _ = eng.drain_persistence(DrainRequest::default());

    for turn in 2..=7 {
        let resp = eng
            .acquire(base_req(
                &format!("s-4280-t{turn}"),
                "pool_4280",
                "claude-sonnet-4",
                ModelFamily::Claude,
                "s-4280",
                Some("m-4280"),
            ))
            .await
            .unwrap();
        assert_eq!(
            resp.selected_node.node_key, "claude_vm:vm_a",
            "turn {turn} must stay pinned on vm_a when vm_b is equally slow"
        );
        assert_eq!(resp.explain.affinity.why, Some(AffinityWhy::SessionHit));
        assert!(
            resp.explain.sticky_escape.is_none(),
            "turn {turn} must not trigger sticky_escape: {:?}",
            resp.explain.sticky_escape
        );
        assert!(
            resp.explain.slot_switch.is_none(),
            "turn {turn} must not enter slot_switch"
        );
        assert_eq!(resp.reset_generation, 0);
        assert_eq!(resp.sticky_generation, 1);
        eng.commit(CommitRequest {
            lease_id: resp.lease_id.clone(),
        });
        release_ok_with_ttft(&eng, &resp.lease_id, 20_000);
    }

    let drained = eng.drain_persistence(DrainRequest::default()).unwrap();
    assert!(
        drained.sticky_reset_watermarks.is_empty(),
        "must record 0 reset_watermark increments when no escape occurs: {:?}",
        drained.sticky_reset_watermarks
    );
}

/// #4280 scenario 2: TTFT escape must require >= 2 TTFT samples (no single-sample trip),
/// still escape to a genuinely fast healthy peer, and enforce a per-session cooldown so the
/// session does not bounce back immediately even if the original node recovers or the new
/// node also observes high TTFT.
#[tokio::test]
async fn sticky_escape_requires_min_samples_allows_healthy_peer_and_respects_session_cooldown() {
    let clock = Arc::new(scheduler_core::ManualClock::new(1_000_000));
    let eng = boot_escape_engine_with_clock(
        vec![escape_pool(
            "pool_cd",
            &[("claude_vm:vm_a", "vm_a"), ("claude_vm:vm_b", "vm_b")],
        )],
        vec![
            escape_node("claude_vm:vm_a", "vm_a", 8),
            escape_node("claude_vm:vm_b", "vm_b", 8),
        ],
        Arc::clone(&clock) as Arc<dyn scheduler_core::Clock>,
    );

    // Peer `vm_b` is genuinely fast (2s).
    seed_node_ttft_samples(&eng, "pool_cd", "claude_vm:vm_b", "fast-b", &[2_000, 2_000]).await;

    // Turn 1 pins `s-cd` onto `vm_a` with only ONE slow TTFT sample (25s).
    pin_session_with_ttft(
        &eng,
        "pool_cd",
        "claude_vm:vm_a",
        "s-cd",
        Some("m-cd"),
        Some(25_000),
    )
    .await;

    // Single slow sample must NOT trigger TTFT escape on Turn 2.
    let t2 = eng
        .acquire(base_req(
            "s-cd-t2",
            "pool_cd",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s-cd",
            Some("m-cd"),
        ))
        .await
        .unwrap();
    assert_eq!(
        t2.selected_node.node_key, "claude_vm:vm_a",
        "single slow TTFT sample must not trigger escape"
    );
    assert!(t2.explain.sticky_escape.is_none());
    eng.commit(CommitRequest {
        lease_id: t2.lease_id.clone(),
    });
    release_ok_with_ttft(&eng, &t2.lease_id, 25_000);

    // Now `vm_a` has 2 slow TTFT samples (> 15s) and `vm_b` is fast (2s) -> Turn 3 escapes to `vm_b`.
    let t3 = eng
        .acquire(base_req(
            "s-cd-t3",
            "pool_cd",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s-cd",
            Some("m-cd"),
        ))
        .await
        .unwrap();
    assert_eq!(t3.selected_node.node_key, "claude_vm:vm_b");
    assert_eq!(
        t3.explain.sticky_escape.as_ref().map(|e| e.reason),
        Some(StickyEscapeReason::Ttft)
    );
    eng.commit(CommitRequest {
        lease_id: t3.lease_id.clone(),
    });
    // `vm_b` now starts receiving 500K-context slow TTFT (30s) too!
    release_ok_with_ttft(&eng, &t3.lease_id, 30_000);
    // Drive `vm_b` above 15s EWMA with multiple slow samples while `vm_a` recovers to 2s.
    seed_node_ttft_samples(
        &eng,
        "pool_cd",
        "claude_vm:vm_b",
        "slow-b",
        &[30_000, 30_000, 30_000, 30_000],
    )
    .await;
    seed_node_ttft_samples(
        &eng,
        "pool_cd",
        "claude_vm:vm_a",
        "recover-a",
        &[2_000, 2_000, 2_000, 2_000, 2_000, 2_000, 2_000, 2_000],
    )
    .await;
    assert!(eng.node_quality("claude_vm:vm_b").unwrap().ttft_ms.unwrap() > 15_000.0);
    assert!(eng.node_quality("claude_vm:vm_a").unwrap().ttft_ms.unwrap() < 10_000.0);

    // Advance 30s: still inside per-session escape cooldown -> must NOT bounce back to `vm_a`.
    clock.advance_ms(30_000);
    let t4 = eng
        .acquire(base_req(
            "s-cd-t4",
            "pool_cd",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s-cd",
            Some("m-cd"),
        ))
        .await
        .unwrap();
    assert_eq!(
        t4.selected_node.node_key, "claude_vm:vm_b",
        "session must not secondary-escape within cooldown window"
    );
    assert!(t4.explain.sticky_escape.is_none());
    eng.commit(CommitRequest {
        lease_id: t4.lease_id.clone(),
    });
    release_ok(&eng, &t4.lease_id);

    // Advance past the per-session escape cooldown -> can escape to recovered `vm_a`.
    clock.advance_ms(300_000);
    let t5 = eng
        .acquire(base_req(
            "s-cd-t5",
            "pool_cd",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s-cd",
            Some("m-cd"),
        ))
        .await
        .unwrap();
    assert_eq!(t5.selected_node.node_key, "claude_vm:vm_a");
    assert_eq!(
        t5.explain.sticky_escape.as_ref().map(|e| e.reason),
        Some(StickyEscapeReason::Ttft)
    );
    release_ok(&eng, &t5.lease_id);
}

/// #4280 scenario 3: error-rate escape must check peer quality (no escape if peer also has
/// high or borderline error rate; escapes normally when peer is genuinely healthy).
#[tokio::test]
async fn sticky_escape_error_rate_checks_peer_quality_and_hysteresis() {
    let eng = boot_escape_engine(
        vec![escape_pool(
            "pool_err_peer",
            &[("claude_vm:vm1", "vm1"), ("claude_vm:vm2", "vm2")],
        )],
        vec![
            escape_node("claude_vm:vm1", "vm1", 8),
            escape_node("claude_vm:vm2", "vm2", 8),
        ],
    );
    pin_session_with_ttft(&eng, "pool_err_peer", "claude_vm:vm1", "s-err", None, None).await;

    let fail_n = |node_key: &'static str, prefix: &'static str, count: usize| {
        let eng = &eng;
        async move {
            for i in 0..count {
                let mut r = base_req(
                    &format!("{prefix}-{i}"),
                    "pool_err_peer",
                    "claude-sonnet-4",
                    ModelFamily::Claude,
                    &format!("{prefix}-s-{i}"),
                    None,
                );
                r.api_key_scope.allowed_node_keys = vec![CompactString::from(node_key)];
                let l = eng.acquire(r).await.unwrap();
                assert_eq!(l.selected_node.node_key, node_key);
                release_transport_failure(eng, &l.lease_id);
            }
        }
    };

    // Drive both `vm1` and `vm2` above 0.5 error rate (4 failures -> ~0.5904 > 0.5).
    fail_n("claude_vm:vm1", "fail-vm1", 4).await;
    fail_n("claude_vm:vm2", "fail-vm2", 4).await;
    assert!(eng.node_quality("claude_vm:vm1").unwrap().error_rate > 0.5);
    assert!(eng.node_quality("claude_vm:vm2").unwrap().error_rate > 0.5);

    let t2 = eng
        .acquire(base_req(
            "s-err-t2",
            "pool_err_peer",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s-err",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(
        t2.selected_node.node_key, "claude_vm:vm1",
        "must not escape to vm2 when vm2 also exceeds error_rate threshold"
    );
    assert!(t2.explain.sticky_escape.is_none());
    release_ok(&eng, &t2.lease_id);
    let drained_t2 = eng.drain_persistence(DrainRequest::default()).unwrap();
    assert!(
        !drained_t2
            .sticky_reset_watermarks
            .iter()
            .any(|w| w.scope_key == "session:s-err"),
        "s-err must have 0 reset_watermark increments when peer is also unhealthy: {:?}",
        drained_t2.sticky_reset_watermarks
    );

    // Borderline peer (`0.488`, below 0.5 but 1 failure away from >0.5) must ALSO be rejected.
    for i in 0..32 {
        let mut r = base_req(
            &format!("reset-vm2-{i}"),
            "pool_err_peer",
            "claude-sonnet-4",
            ModelFamily::Claude,
            &format!("reset-vm2-s-{i}"),
            None,
        );
        r.api_key_scope.allowed_node_keys = vec![CompactString::from("claude_vm:vm2")];
        let l = eng.acquire(r).await.unwrap();
        release_ok(&eng, &l.lease_id);
    }
    fail_n("claude_vm:vm2", "border-vm2", 3).await;
    let border_err = eng.node_quality("claude_vm:vm2").unwrap().error_rate;
    assert!(
        (0.45..=0.5).contains(&border_err),
        "expected borderline error_rate ~0.488, got {border_err}"
    );
    let t2b = eng
        .acquire(base_req(
            "s-err-t2b",
            "pool_err_peer",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s-err",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(
        t2b.selected_node.node_key, "claude_vm:vm1",
        "must not escape to borderline peer vm2 ({border_err})"
    );
    assert!(t2b.explain.sticky_escape.is_none());
    release_ok(&eng, &t2b.lease_id);
    let drained_t2b = eng.drain_persistence(DrainRequest::default()).unwrap();
    assert!(
        !drained_t2b
            .sticky_reset_watermarks
            .iter()
            .any(|w| w.scope_key == "session:s-err"),
        "s-err must have 0 reset_watermark increments when peer is borderline: {:?}",
        drained_t2b.sticky_reset_watermarks
    );

    // Recover `vm2` with enough successes so its error rate is genuinely healthy (< 0.2),
    // while keeping `vm1` above 0.5.
    for i in 0..8 {
        let mut r = base_req(
            &format!("ok-vm2-{i}"),
            "pool_err_peer",
            "claude-sonnet-4",
            ModelFamily::Claude,
            &format!("ok-vm2-s-{i}"),
            None,
        );
        r.api_key_scope.allowed_node_keys = vec![CompactString::from("claude_vm:vm2")];
        let l = eng.acquire(r).await.unwrap();
        release_ok(&eng, &l.lease_id);
    }
    fail_n("claude_vm:vm1", "fail-vm1-again", 2).await;
    assert!(eng.node_quality("claude_vm:vm1").unwrap().error_rate > 0.5);
    assert!(eng.node_quality("claude_vm:vm2").unwrap().error_rate < 0.2);

    let t3 = eng
        .acquire(base_req(
            "s-err-t3",
            "pool_err_peer",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s-err",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(t3.selected_node.node_key, "claude_vm:vm2");
    assert_eq!(
        t3.explain.sticky_escape.as_ref().map(|e| e.reason),
        Some(StickyEscapeReason::ErrorRate)
    );
    release_ok(&eng, &t3.lease_id);
}
