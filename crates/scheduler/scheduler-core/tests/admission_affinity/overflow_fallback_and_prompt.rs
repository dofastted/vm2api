use super::fixtures::*;
use compact_str::CompactString;
use scheduler_core::{EngineOptions, SchedulerEngine};
use scheduler_proto::*;
use std::sync::Arc;
use std::time::Duration;

pub(crate) async fn scenario_b_machine_home_full_spills_immediately_and_preserves_home_binding() {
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

pub(crate) async fn scenario_c_default_d2_spill_immediately_skips_machine_stage_and_preserves_home()
{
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

pub(crate) async fn scenario_c_wait_then_spill_and_strict_policies() {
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

pub(crate) async fn subagent_follows_parent_vm_and_respects_max_subagents_limit() {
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

    // A legacy routing row cannot establish parentage. Start the parent on vm1.
    let mut parent = base_req(
        "root",
        "pool_1",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "parent-uuid",
        None,
    );
    parent.exclude_nodes.push("claude_vm:vm2".into());
    let root = eng.acquire(parent).await.unwrap();
    assert_eq!(root.selected_node.node_key, "claude_vm:vm1");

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

    release_ok(&eng, &root.lease_id);
    release_ok(&eng, &r1.lease_id);
    release_ok(&eng, &r2.lease_id);
}

#[tokio::test]
async fn codex_audio_child_follows_fallback_parent_after_primary_recovers() {
    let eng = SchedulerEngine::new(EngineOptions::default());
    let vm = NodeType::CodexVm;
    let pool = |id: &str, slot: &str| PoolConfig {
        id: id.into(),
        members: vec![member_cfg(&format!("codex_vm:{slot}"), vm, slot, 1)],
        queue_wait_ms: 0,
        ..Default::default()
    };
    let mut primary = pool("primary", "b");
    primary.fallback_pool_id = Some("fallback".into());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: "ep1".into(),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![primary, pool("fallback", "a")],
            nodes: vec![
                node_cfg("codex_vm:a", vm, "a", Provider::Openai, 1, 2, 2),
                node_cfg("codex_vm:b", vm, "b", Provider::Openai, 1, 2, 2),
            ],
            ..Default::default()
        },
        ..Default::default()
    });
    let mut req = base_req(
        "bind",
        "primary",
        "gpt-6.3-astra",
        ModelFamily::Openai,
        "parent",
        None,
    );
    req.protocol = "openai.responses".into();
    req.api_key_scope.allowed_pool_ids.push("fallback".into());
    req.exclude_nodes.push("codex_vm:b".into());
    let parent = eng.acquire(req.clone()).await.unwrap();
    assert_eq!(parent.resolved_pool_id, "fallback");
    eng.commit(CommitRequest {
        lease_id: parent.lease_id.clone(),
    });
    release_ok(&eng, &parent.lease_id);

    req.exclude_nodes.clear();
    req.request_id = "audio-rejection".into();
    req.input_audio = true;
    let audio = eng.acquire(req.clone()).await.unwrap();
    assert_eq!(audio.selected_node.node_key, "codex_vm:a");
    eng.release(ReleaseRequest {
        lease_id: audio.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(400),
        error_signature: Some("codex_audio_unsupported".into()),
        ..Default::default()
    });
    req.request_id = "continue-resp-a".into();
    req.session_id = "child".into();
    req.parent_session_id = Some("parent".into());
    req.is_tool_continuation = true;
    let err = eng.acquire(req).await.unwrap_err();
    let ScheduleError::PoolExhausted { explain, .. } = err else {
        panic!("{err:?}")
    };
    assert!(
        explain
            .excluded
            .iter()
            .any(|e| e.node == "codex_vm:a" && e.detail == "codex_audio_unsupported")
    );
}

pub(crate) async fn fallback_chain_depth_3_cycle_safe_and_turn2_continues_on_fallback_pool() {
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

pub(crate) async fn anthropic_cross_prompt_fallback_blocked_unless_explicitly_allowed() {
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

pub(crate) async fn mixed_pool_isolates_stickiness_by_model_family_and_locks_prompt_policy_by_provider()
 {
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

pub(crate) async fn anthropic_inherit_global_override_append_and_official_prompt_policies() {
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

pub(crate) async fn default_pool_inherit_global_never_coerces_to_passthrough() {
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

pub(crate) async fn ephemeral_probe_never_writes_sticky_or_active_sessions() {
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

pub(crate) async fn legacy_scope_key_and_allowed_node_keys_filtering() {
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
async fn gemini_acquire_applies_explicit_mixed_pool_text_only() {
    for mode in [SystemPromptMode::Override, SystemPromptMode::Append] {
        for scope in [ProviderScope::Mixed, ProviderScope::Google] {
            let eng = SchedulerEngine::new(EngineOptions::default());
            eng.bootstrap(BootstrapRequest {
                controller_epoch: "gemini-mask".into(),
                role: Role::Leader,
                config_version: Some(1),
                config_snapshot: ConfigSnapshot {
                    config_version: 1,
                    pools: vec![PoolConfig {
                        id: "google-test".into(),
                        provider_scope: scope,
                        system_prompt_mode: mode,
                        system_prompt_text: "explicit pool instructions".into(),
                        prompt_mask_mode: PromptMaskMode::On,
                        members: vec![member_cfg("gemini_env:g1", NodeType::GeminiEnv, "g1", 1)],
                        ..Default::default()
                    }],
                    nodes: vec![node_cfg(
                        "gemini_env:g1",
                        NodeType::GeminiEnv,
                        "g1",
                        Provider::Google,
                        8,
                        4,
                        4,
                    )],
                    ..Default::default()
                },
                ..Default::default()
            });
            let result = eng
                .acquire(base_req(
                    "req",
                    "google-test",
                    "gemini-2.5-pro",
                    ModelFamily::Gemini,
                    "session",
                    None,
                ))
                .await
                .unwrap();
            let policy = result.prompt_policy;
            assert_eq!(policy.prompt_mask_mode, PromptMaskMode::On);
            if scope == ProviderScope::Mixed {
                assert_eq!(policy.source, PromptPolicySource::Pool);
                assert_eq!(policy.mode, mode);
                assert_eq!(policy.text.as_deref(), Some("explicit pool instructions"));
            } else {
                assert_eq!(policy.source, PromptPolicySource::ProviderExempt);
                assert!(policy.text.is_none());
            }
            release_ok(&eng, &result.lease_id);
        }
    }
}

pub(crate) async fn openai_and_google_provider_scope_pools_always_lock_passthrough_prompt() {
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

pub(crate) async fn fallback_chain_stops_at_max_depth_three() {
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

pub(crate) async fn cross_pool_sticky_isolation_for_same_session_and_machine() {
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

pub(crate) async fn strict_tenant_isolation_blocks_shared_unowned_nodes() {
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
    // The tenant owner match only constrains free-roaming (legacy-scope) keys;
    // explicitly pool-bound keys take their grant from pool membership
    // (see pool_bound_key_schedules_unowned_members).
    r.api_key_scope.pool_binding_mode = PoolBindingMode::LegacyScope;
    r.api_key_scope.default_pool_id = None;
    r.api_key_scope.allowed_pool_ids = vec![];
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

/// Regression: for an explicitly pool-bound key, pool membership is the grant —
/// an UNOWNED member slot is no longer silently dropped by the tenant filter.
/// Aligns with the gateway rule "pool-bound keys authorize membership via the
/// resolved pool" (attempt_prep).
pub(crate) async fn pool_bound_key_schedules_unowned_members() {
    let eng = SchedulerEngine::new(EngineOptions::default());
    // Pool contains a single unowned (platform) slot: before the fix this request
    // was excluded down to zero candidates by TenantMismatch.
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
                members: vec![member_cfg(
                    "claude_vm:shared",
                    NodeType::ClaudeVm,
                    "shared",
                    1,
                )],
                ..Default::default()
            }],
            nodes: vec![shared],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    // base_req is StrictPool-bound by default; owner + strict flag stay set to
    // prove the pool binding is no longer vetoed by the owner match.
    let mut r = base_req("r1", "p1", "m", ModelFamily::Claude, "s1", None);
    r.api_key_scope.owner_id = Some(CompactString::const_new("tenant_1"));
    r.api_key_scope.strict_tenant_only = true;
    let resp = eng.acquire(r).await.unwrap();
    assert_eq!(resp.selected_node.node_key, "claude_vm:shared");
    assert!(
        resp.explain
            .excluded
            .iter()
            .all(|e| e.reason != ExcludeReason::TenantMismatch)
    );
    release_ok(&eng, &resp.lease_id);
}

/// The pool grant does NOT exempt OWNED members: once a slot is explicitly
/// assigned (or tenant-transferred) to another user, even a key bound to the
/// pool keeps failing the owner match — explicit ownership must revoke access.
pub(crate) async fn pool_bound_key_still_blocked_by_foreign_owned_member() {
    let eng = SchedulerEngine::new(EngineOptions::default());
    let mut foreign = node_cfg(
        "claude_vm:foreign",
        NodeType::ClaudeVm,
        "foreign",
        Provider::Anthropic,
        10,
        4,
        4,
    );
    foreign.owner_id = Some(CompactString::const_new("tenant_b"));

    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("p1"),
                members: vec![member_cfg(
                    "claude_vm:foreign",
                    NodeType::ClaudeVm,
                    "foreign",
                    1,
                )],
                ..Default::default()
            }],
            nodes: vec![foreign],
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
    r.api_key_scope.owner_id = Some(CompactString::const_new("tenant_a"));
    let err = eng.acquire(r).await.err().unwrap();
    assert_eq!(err.code(), ErrorCode::PoolExhausted);
    let env = err.to_envelope();
    assert_eq!(
        env.error.explain.unwrap().excluded[0].reason,
        ExcludeReason::TenantMismatch
    );
}

pub(crate) async fn required_runtime_capabilities_filters_and_recovers_via_telemetry() {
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

pub(crate) async fn global_custom_prompt_mode_resolves_for_anthropic_and_blocks_cross_prompt_fallback_to_official()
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

pub(crate) async fn builtin_virtual_pool_empty_members_returns_retryable_503_and_recovers_after_sync()
 {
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

pub(crate) async fn pool_allowed_models_golden_fixture_and_scheduler_enforcement() {
    use scheduler_core::admission::{
        classify_anthropic_model_tier, model_matches_allowlist, model_matches_pool_allowlist,
    };

    let golden = include_str!("../../../../../test/fixtures/pool-model-allowlist-golden.json");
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
