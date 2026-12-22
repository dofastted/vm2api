use super::fixtures::*;
use compact_str::CompactString;
use scheduler_core::{EngineOptions, SchedulerEngine};
use scheduler_proto::*;
use std::sync::Arc;
use std::time::Duration;

pub(crate) async fn not_bootstrapped_returns_503() {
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

pub(crate) async fn min_config_version_barrier_waits_for_sync_then_succeeds() {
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

pub(crate) async fn min_config_version_barrier_times_out_when_stale() {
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

pub(crate) async fn fail_closed_pool_auth_missing_disabled_empty_and_unauthorized() {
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

pub(crate) async fn jev_downgrade_pool_exempts_strict_pool_whitelist_and_never_pollutes_origin_sticky()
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
    let mut scoped = req.clone();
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

    scoped.request_id = "scoped_jev".into();
    scoped.api_key_scope.allowed_node_keys = vec!["claude_vm:vm_main".into()];
    scoped.api_key_scope.resource_routes = vec![ResourceRoute {
        pool_id: "pool_main".into(),
        node_keys: scoped.api_key_scope.allowed_node_keys.clone(),
        preferred: false,
    }];
    let downgraded = eng.acquire(scoped.clone()).await.unwrap();
    assert_eq!(downgraded.selected_node.node_key, "claude_vm:vm_down");
    assert_eq!(
        eng.acquire(scoped.clone()).await.unwrap().lease_id,
        downgraded.lease_id
    );
    release_ok(&eng, &downgraded.lease_id);
    scoped.no_queue = true;
    scoped.request_id = "scoped_model".into();
    scoped.api_key_scope.allowed_models = vec!["other".into()];
    assert_eq!(
        eng.acquire(scoped.clone()).await.unwrap_err().code(),
        ErrorCode::PoolExhausted
    );
    scoped.api_key_scope.allowed_models.clear();
    scoped.api_key_scope.owner_id = Some("other".into());
    scoped.api_key_scope.strict_tenant_only = true;
    assert_eq!(
        eng.acquire(scoped).await.unwrap_err().code(),
        ErrorCode::PoolExhausted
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
async fn mixed_pool_resource_routes_use_runtime_by_node_key() {
    const ACCOUNT: &str = "claude_vm:a";
    const CHANNEL: &str = "api_endpoint:c";
    for channel_first in [false, true] {
        let mut members = vec![
            member_cfg(ACCOUNT, NodeType::ClaudeVm, "a", 1),
            member_cfg(CHANNEL, NodeType::ApiEndpoint, "c", 2),
        ];
        if channel_first {
            members.reverse();
        }
        let provider = Provider::Anthropic;
        let eng = boot_escape_engine(
            vec![PoolConfig {
                id: "mixed".into(),
                members,
                ..Default::default()
            }],
            vec![
                node_cfg(ACCOUNT, NodeType::ClaudeVm, "a", provider, 4, 1, 4),
                node_cfg(CHANNEL, NodeType::ApiEndpoint, "c", provider, 4, 1, 4),
            ],
        );
        for (id, ready, expected) in [("offline", false, CHANNEL), ("online", true, ACCOUNT)] {
            eng.update_telemetry(TelemetryBatchRequest {
                source: TelemetrySource::Full,
                nodes: vec![NodeTelemetryUpdate {
                    node_key: ACCOUNT.into(),
                    proxy_ready: Some(ready),
                    ..Default::default()
                }],
            });
            let mut req = base_req(
                id,
                "mixed",
                "claude-sonnet-4",
                ModelFamily::Claude,
                id,
                None,
            );
            req.no_queue = true;
            req.api_key_scope.allowed_node_keys = vec![ACCOUNT.into(), CHANNEL.into()];
            for key in [ACCOUNT, CHANNEL] {
                req.api_key_scope.resource_routes.push(ResourceRoute {
                    pool_id: "mixed".into(),
                    node_keys: vec![key.into()],
                    preferred: false,
                });
            }
            let resp = eng.acquire(req).await.unwrap();
            assert_eq!(
                resp.selected_node.node_key, expected,
                "channel_first={channel_first} {id}"
            );
            let live = eng.live_snapshot();
            assert_eq!(live.nodes.len(), 2);
            for node in live.nodes {
                assert_eq!(node.in_flight, u32::from(node.node_key == expected));
            }
            release_ok(&eng, &resp.lease_id);
            for node in eng.live_snapshot().nodes {
                assert_eq!(node.in_flight, 0, "{} after {id}", node.node_key);
            }
        }
    }
}

#[tokio::test]
async fn resource_session_returns_to_later_account_but_not_channel() {
    let eng = SchedulerEngine::new(EngineOptions::default());
    let mut snap = ConfigSnapshot {
        config_version: 1,
        trusted_downgrade_pool_ids: vec!["c".into()],
        ..Default::default()
    };
    let mut req = base_req(
        "first",
        "a",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "session",
        None,
    );
    req.api_key_scope.allowed_pool_ids.clear();
    for (id, ty, key) in [
        ("a", NodeType::ClaudeVm, "claude_vm:a"),
        ("b", NodeType::ClaudeVm, "claude_vm:b"),
        ("c", NodeType::ApiEndpoint, "api_endpoint:c"),
    ] {
        snap.pools.push(PoolConfig {
            id: id.into(),
            members: vec![member_cfg(key, ty, id, 1)],
            ..Default::default()
        });
        snap.nodes
            .push(node_cfg(key, ty, id, Provider::Anthropic, 4, 1, 4));
        req.api_key_scope.allowed_pool_ids.push(id.into());
        req.api_key_scope.allowed_node_keys.push(key.into());
        req.api_key_scope.resource_routes.push(ResourceRoute {
            pool_id: id.into(),
            node_keys: vec![key.into()],
            preferred: false,
        });
    }
    eng.bootstrap(BootstrapRequest {
        controller_epoch: "ep1".into(),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snap,
        ..Default::default()
    });
    // Both pools keep a live binding after the switch back to A. Exercise actual
    // capacity pressure so the losing pool remains eligible on the following turn.
    req.no_queue = true;
    for (turn, busy, expected, prior, generation) in [
        (1, None, "a", None, 1),
        (2, Some("a"), "b", Some("claude_vm:a"), 2),
        (3, None, "b", Some("claude_vm:b"), 2),
        (4, Some("b"), "a", Some("claude_vm:b"), 3),
        (5, None, "a", Some("claude_vm:a"), 3),
    ] {
        let blocker = if let Some(pool) = busy {
            let other = base_req(
                &format!("busy-{pool}"),
                pool,
                "claude-sonnet-4",
                ModelFamily::Claude,
                "other",
                None,
            );
            Some(eng.acquire(other).await.unwrap())
        } else {
            None
        };
        req.request_id = format!("turn-{turn}").into();
        let resp = eng.acquire(req.clone()).await.unwrap();
        assert_eq!(resp.resolved_pool_id, expected, "turn {turn}");
        assert_eq!(resp.prior_node_key.as_deref(), prior, "turn {turn}");
        assert_eq!(resp.sticky_generation, generation, "turn {turn}");
        eng.commit(CommitRequest {
            lease_id: resp.lease_id.clone(),
        });
        release_ok(&eng, &resp.lease_id);
        if let Some(blocker) = blocker {
            release_ok(&eng, &blocker.lease_id);
        }
    }
    let reset = eng.delete_sticky(&StickyQuery {
        session_id: Some(req.session_id.clone()),
        ..Default::default()
    });
    assert_eq!(reset.deleted, 2);
    req.request_id = "after-reset".into();
    let after_reset = eng.acquire(req.clone()).await.unwrap();
    assert!(after_reset.prior_node_key.is_none());
    assert_eq!(after_reset.reset_generation, 3);
    assert_eq!(after_reset.sticky_generation, 4);
    release_ok(&eng, &after_reset.lease_id);

    for (id, session, skipped, expected) in [
        ("first", "account", 1, "b"),
        ("second", "account", 0, "b"),
        ("third", "channel", 2, "c"),
        ("fourth", "channel", 0, "a"),
    ] {
        req.request_id = id.into();
        req.session_id = session.into();
        req.exclude_nodes = req.api_key_scope.allowed_node_keys[..skipped].to_vec();
        let resp = eng.acquire(req.clone()).await.unwrap();
        assert_eq!(resp.resolved_pool_id, expected, "{id}");
        eng.commit(CommitRequest {
            lease_id: resp.lease_id.clone(),
        });
        release_ok(&eng, &resp.lease_id);
    }
    req.request_id = "priority".into();
    req.session_id = "account".into();
    req.api_key_scope.resource_routes[0].preferred = true;
    let resp = eng.acquire(req.clone()).await.unwrap();
    assert_eq!(resp.resolved_pool_id, "a");
    release_ok(&eng, &resp.lease_id);

    req.request_id = "channel_downgrade".into();
    req.jev_downgrade_pool_id = Some("c".into());
    req.no_queue = true;
    let resp = eng.acquire(req.clone()).await.unwrap();
    assert_eq!(resp.selected_node.node_key, "api_endpoint:c");
    req.api_key_scope.allowed_pool_ids.pop();
    req.api_key_scope.allowed_node_keys.pop();
    req.api_key_scope.resource_routes.pop();
    assert_eq!(
        eng.acquire(req.clone())
            .await
            .unwrap_err()
            .http_status_code(),
        403
    );
    release_ok(&eng, &resp.lease_id);
    req.request_id = "unauthorized_channel".into();
    assert_eq!(
        eng.acquire(req.clone()).await.unwrap_err().code(),
        ErrorCode::PoolExhausted
    );
    req.request_id = "legacy_rollback".into();
    req.api_key_scope = ApiKeyScope {
        api_key_id: "legacy".into(),
        pool_binding_mode: PoolBindingMode::LegacyScope,
        owner_id: Some("__platform__".into()),
        strict_tenant_only: true,
        ..Default::default()
    };
    assert_eq!(
        eng.acquire(req).await.unwrap().selected_node.node_key,
        "api_endpoint:c"
    );
}

pub(crate) async fn jev_downgrade_still_enforces_tenant_and_model_boundaries() {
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

pub(crate) async fn pin_node_key_requires_admin_diagnostic_and_routes_directly() {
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

pub(crate) async fn admin_diagnostic_pin_switch_never_fails_over_to_other_node() {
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

pub(crate) async fn admin_diagnostic_pin_allows_unschedulable_and_cooled_gemini_without_affecting_normal_routing()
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

pub(crate) async fn admission_records_all_exclusion_reasons() {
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
