use compact_str::CompactString;
use scheduler_core::{EngineOptions, ManualClock, SchedulerEngine};
use scheduler_proto::*;
use std::sync::Arc;

fn codex_node(
    id: &str,
    account_key: Option<&str>,
    limit_override: Option<u32>,
) -> BackendNodeConfig {
    let nk = CompactString::from(format!("codex_vm:{id}"));
    BackendNodeConfig {
        node_key: nk,
        node_type: NodeType::CodexVm,
        node_id: CompactString::from(id),
        provider: Provider::Openai,
        protocol: Some(CompactString::const_new("openai")),
        owner_id: None,
        plan_tier: Some(CompactString::const_new("plus")),
        weight_tier_mode: WeightTierMode::Manual,
        weight_tier: 5,
        auto_weight_tier: None,
        sub_weight: 10,
        supported_models: vec![],
        capacity: NodeCapacityConfig {
            max_concurrency: 8,
            max_sessions: 0,
            max_primary_sessions: None,
            max_subagents_per_session: None,
            max_rpm: None,
            ..Default::default()
        },
        enabled: true,
        temp_unschedulable_until_ms: None,
        temp_unschedulable_reason: None,
        quota_override: limit_override.map(|lim| NodeQuotaOverride {
            daily_image_limit: Some(lim),
            ..Default::default()
        }),
        model_allowlist: vec![],
        active_hours_window: None,
        account_session_key: account_key.map(CompactString::from),
        has_spendable_credits: None,
        codex_credits_expires_at_ms: None,
        codex_credits_balance: None,
    }
}

fn pool_for(nodes: &[BackendNodeConfig]) -> PoolConfig {
    PoolConfig {
        id: CompactString::const_new("__virtual_codex__"),
        provider_scope: ProviderScope::Openai,
        enabled: true,
        session_sticky_enabled: false,
        machine_sticky_enabled: false,
        queue_wait_ms: 0,
        recovery_wait_ms: 0,
        session_busy_wait_ms: 0,
        members: nodes
            .iter()
            .enumerate()
            .map(|(i, n)| PoolMemberConfig {
                node_key: n.node_key.clone(),
                node_type: n.node_type,
                node_id: n.node_id.clone(),
                enabled: true,
                member_role: MemberRole::Active,
                weight_tier_override: None,
                sub_weight_override: None,
                prompt_mask_override: None,
                member_order: i as i32,
            })
            .collect(),
        ..Default::default()
    }
}

fn boot_engine(
    clock: Arc<ManualClock>,
    daily_image_limit: u32,
    nodes: Vec<BackendNodeConfig>,
    initial_telemetry: Vec<NodeTelemetryUpdate>,
) -> Arc<SchedulerEngine> {
    boot_engine_queued(clock, daily_image_limit, nodes, initial_telemetry, 0)
}

fn boot_engine_queued(
    clock: Arc<ManualClock>,
    daily_image_limit: u32,
    nodes: Vec<BackendNodeConfig>,
    initial_telemetry: Vec<NodeTelemetryUpdate>,
    queue_wait_ms: u64,
) -> Arc<SchedulerEngine> {
    let eng = Arc::new(SchedulerEngine::with_clock(EngineOptions::default(), clock));
    let mut pool = pool_for(&nodes);
    pool.queue_wait_ms = queue_wait_ms;
    let snap = ConfigSnapshot {
        config_version: 1,
        codex_quota: CodexQuotaPolicy {
            daily_image_limit,
            ..Default::default()
        },
        pools: vec![pool],
        nodes,
        ..Default::default()
    };
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snap,
        initial_telemetry,
        active_sticky_bindings: vec![],
        sticky_reset_watermarks: vec![],
        active_penalties: vec![],
        daily_session_creations: vec![],
        credential_health_states: vec![],
    });
    eng
}

fn test_scope() -> ApiKeyScope {
    ApiKeyScope {
        api_key_id: CompactString::const_new("k-test"),
        pool_binding_mode: PoolBindingMode::StrictPool,
        default_pool_id: Some(CompactString::const_new("__virtual_codex__")),
        allowed_pool_ids: vec![CompactString::const_new("__virtual_codex__")],
        ..Default::default()
    }
}

fn image_req(id: &str, count: u32) -> AcquireRequest {
    AcquireRequest {
        request_id: CompactString::from(id),
        origin_pool_id: CompactString::const_new("__virtual_codex__"),
        api_key_scope: test_scope(),
        model: CompactString::const_new("gpt-image-2.6-flare"),
        model_family: ModelFamily::Openai,
        protocol: CompactString::const_new("openai.images"),
        session_id: CompactString::from(format!("sess-{id}")),
        no_queue: true,
        requested_image_count: count,
        ..Default::default()
    }
}

fn text_req(id: &str) -> AcquireRequest {
    AcquireRequest {
        request_id: CompactString::from(id),
        origin_pool_id: CompactString::const_new("__virtual_codex__"),
        api_key_scope: test_scope(),
        model: CompactString::const_new("gpt-6.3-astra"),
        model_family: ModelFamily::Openai,
        protocol: CompactString::const_new("openai.responses"),
        session_id: CompactString::from(format!("sess-{id}")),
        no_queue: true,
        requested_image_count: 0,
        ..Default::default()
    }
}

fn paused_image_slot(id: &str) -> NodeTelemetryUpdate {
    NodeTelemetryUpdate {
        node_key: format!("codex_vm:{id}").into(),
        openai_degraded_restricted: Some(true),
        restrict_images_on_degraded: Some(true),
        ..Default::default()
    }
}

#[tokio::test]
async fn paused_image_slot_preserves_recovery_wait_for_a_peer() {
    for reason in ["rate_limit_429", "overloaded_529"] {
        let clock = Arc::new(ManualClock::new(1_770_000_000_000));
        let engine = boot_engine_queued(
            clock.clone(),
            5,
            vec![
                codex_node("paused", None, None),
                codex_node("peer", None, None),
            ],
            vec![paused_image_slot("paused")],
            2500,
        );
        let mut snapshot = engine.config_snapshot().raw.clone();
        snapshot.config_version += 1;
        snapshot.pools[0].recovery_wait_ms = 2500;
        assert!(
            engine
                .sync_config(ConfigSyncRequest {
                    config_version: snapshot.config_version,
                    config_snapshot: snapshot
                })
                .applied
        );
        let snap = engine.config_snapshot();
        let rt = snap.get_node_rt("codex_vm:peer").unwrap();
        {
            let mut st = rt.inner.lock();
            st.node_cooldown_until_ms = engine.now_ms() + 250;
            st.node_cooldown_reason = Some(reason.into());
            st.sync_fast(&rt.fast);
        }
        let mut req = image_req("recovery", 1);
        req.no_queue = false;
        let waiting = engine.acquire(req);
        tokio::pin!(waiting);
        let result = tokio::select! {
            biased;
            result = &mut waiting => result,
            _ = tokio::task::yield_now() => {
                assert_eq!(engine.live_snapshot().pools[0].queue_depth, 1);
                clock.advance_ms(251);
                waiting.await
            }
        };
        let acquired = result.expect("a cooling peer should recover in the same pool");
        assert_eq!(acquired.selected_node.node_key, "codex_vm:peer");
        assert_eq!(acquired.explain.queue_kind, Some(QueueKind::Recovery));
        engine.release(ReleaseRequest {
            lease_id: acquired.lease_id,
            outcome: ReleaseOutcome::Ok,
            ..Default::default()
        });
        assert_eq!(
            engine.daily_image_counts("codex_vm:paused", "UTC", engine.now_ms()),
            (0, 0)
        );
    }
}

#[tokio::test]
async fn paused_image_slot_preserves_capacity_and_transient_retry_queues() {
    for transient in [false, true] {
        let mut peer = codex_node("peer", None, None);
        peer.capacity.max_concurrency = 1;
        let engine = boot_engine_queued(
            Arc::new(ManualClock::new(1_770_000_000_000)),
            5,
            vec![codex_node("paused", None, None), peer],
            vec![paused_image_slot("paused")],
            2500,
        );
        let held = engine.acquire(image_req("held", 1)).await.unwrap();
        let mut req = image_req("waiting", 1);
        req.no_queue = false;
        if transient {
            req.transient_tried_nodes
                .push(held.selected_node.node_key.clone());
        }
        let waiting = engine.acquire(req);
        tokio::pin!(waiting);
        tokio::select! {
            biased;
            result = &mut waiting => panic!("premature response for transient={transient}: {result:?}"),
            _ = tokio::task::yield_now() => {}
        }
        assert_eq!(engine.live_snapshot().pools[0].queue_depth, 1);
        engine.release(ReleaseRequest {
            lease_id: held.lease_id,
            outcome: ReleaseOutcome::Ok,
            ..Default::default()
        });
        let won = waiting.await.unwrap();
        assert_eq!(won.explain.queue_kind, Some(QueueKind::Capacity));
        assert_eq!(won.selected_node.node_id, "peer");
        engine.release(ReleaseRequest {
            lease_id: won.lease_id,
            outcome: ReleaseOutcome::Ok,
            ..Default::default()
        });
    }
}

#[tokio::test]
async fn paused_image_slot_preserves_daily_limit() {
    let engine = boot_engine_queued(
        Arc::new(ManualClock::new(1_770_000_000_000)),
        2,
        vec![
            codex_node("paused", None, None),
            codex_node("peer", None, None),
        ],
        vec![paused_image_slot("paused"), used_today("peer", 2)],
        2500,
    );
    let mut req = image_req("daily", 1);
    req.no_queue = false;
    let error = engine.acquire(req).await.unwrap_err();
    assert!(error.explain().unwrap().daily_image_limit_exhausted);
    assert_eq!(error.retry_after_sec(), Some(76_800));
}

#[tokio::test]
async fn paused_image_pool_neither_waits_nor_charges_a_fallback_account() {
    let clock = Arc::new(ManualClock::new(1_770_000_000_000));
    let nodes = [
        codex_node("local", None, None),
        codex_node("other", None, None),
    ];
    let engine = boot_engine(clock, 5, nodes.to_vec(), vec![]);
    let mut origin = pool_for(&nodes[..1]);
    let mut other = pool_for(&nodes[1..]);
    other.id = "fallback".into();
    origin.fallback_pool_id = Some(other.id.clone());
    origin.queue_wait_ms = 30_000;
    let mut request = image_req("paused", 1);
    request.no_queue = false;
    request
        .api_key_scope
        .allowed_pool_ids
        .push(other.id.clone());
    let mut snapshot = engine.config_snapshot().raw.clone();
    snapshot.config_version += 1;
    snapshot.pools = vec![origin, other];
    assert!(
        engine
            .sync_config(ConfigSyncRequest {
                config_version: snapshot.config_version,
                config_snapshot: snapshot,
            })
            .applied
    );
    engine.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::ControlPlane,
        nodes: vec![NodeTelemetryUpdate {
            node_key: nodes[0].node_key.clone(),
            openai_degraded_restricted: Some(true),
            restrict_images_on_degraded: Some(true),
            ..Default::default()
        }],
    });
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        engine.acquire(request.clone()),
    )
    .await
    .expect("paused account must not enter the queue");
    assert!(
        result.is_err(),
        "a paused pool dispatched to a different pool"
    );
    let err = result.unwrap_err();
    assert_eq!(err.code(), ErrorCode::PoolExhausted);
    assert!(
        err.explain()
            .unwrap()
            .excluded
            .iter()
            .any(|e| e.detail == "openai_degraded_images_paused")
    );
    for node in &nodes {
        assert_eq!(
            engine.daily_image_counts(&node.node_key, "UTC", engine.now_ms()),
            (0, 0)
        );
    }
    request.request_id = "routed".into();
    request.api_key_scope.resource_routes = request
        .api_key_scope
        .allowed_pool_ids
        .iter()
        .zip(nodes.iter())
        .map(|(pool, node)| ResourceRoute {
            pool_id: pool.clone(),
            node_keys: vec![node.node_key.clone()],
            preferred: false,
        })
        .collect();
    let acquired = engine
        .acquire(request)
        .await
        .expect("explicitly authorized second pool");
    assert_eq!(acquired.selected_node.node_id, "other");
    engine.release(ReleaseRequest {
        lease_id: acquired.lease_id,
        outcome: ReleaseOutcome::Ok,
        ..Default::default()
    });
}

#[tokio::test]
async fn global_daily_image_limit_caps_images_spills_to_peer_and_never_blocks_text() {
    let now = 1_770_000_000_000u64;
    let clock = Arc::new(ManualClock::new(now));
    let n1 = codex_node("v1", Some("openai:acct1"), None);
    let n2 = codex_node("v2", Some("openai:acct2"), None);
    let eng = boot_engine(clock.clone(), 2, vec![n1, n2], vec![]);

    let mut picked_v1 = 0u32;
    let mut picked_v2 = 0u32;
    for i in 0..4 {
        let resp = eng
            .acquire(image_req(&format!("img-{i}"), 1))
            .await
            .expect("image within 2+2 total budget must succeed");
        if resp.selected_node.node_id == "v1" {
            picked_v1 += 1;
        } else {
            picked_v2 += 1;
        }
        eng.commit(CommitRequest {
            lease_id: resp.lease_id.clone(),
        });
        eng.release(ReleaseRequest {
            lease_id: resp.lease_id,
            outcome: ReleaseOutcome::Ok,
            ..Default::default()
        });
    }
    assert_eq!(picked_v1, 2);
    assert_eq!(picked_v2, 2);

    let err = eng
        .acquire(image_req("img-5", 1))
        .await
        .expect_err("5th image must be rejected once both accounts hit 2/2");
    match err {
        ScheduleError::PoolExhausted { explain, .. } => {
            assert_eq!(explain.excluded.len(), 2);
            assert!(
                explain
                    .excluded
                    .iter()
                    .all(|e| e.reason == ExcludeReason::QuotaExhausted
                        && e.detail.contains("daily_image_limit=2/2")),
                "expected daily_image_limit=2/2 exclusions, got {:?}",
                explain.excluded
            );
        }
        other => panic!("expected NoCandidate, got {other:?}"),
    }

    let text_ok = eng
        .acquire(text_req("txt-1"))
        .await
        .expect("text request must bypass daily_image_limit even when image quota is full");
    eng.commit(CommitRequest {
        lease_id: text_ok.lease_id.clone(),
    });
    eng.release(ReleaseRequest {
        lease_id: text_ok.lease_id,
        outcome: ReleaseOutcome::Ok,
        ..Default::default()
    });

    clock.advance_ms(86_400_000);
    let next_day_ok = eng
        .acquire(image_req("img-next-day", 1))
        .await
        .expect("next day rollover must reset daily image budget");
    eng.commit(CommitRequest {
        lease_id: next_day_ok.lease_id.clone(),
    });
    eng.release(ReleaseRequest {
        lease_id: next_day_ok.lease_id,
        outcome: ReleaseOutcome::Ok,
        ..Default::default()
    });
}

#[tokio::test]
async fn shared_account_slots_aggregate_and_per_slot_three_way_override_works() {
    let now = 1_770_000_000_000u64;
    let clock = Arc::new(ManualClock::new(now));

    let n1 = codex_node("v1", Some("openai:shared"), None);
    let n2 = codex_node("v2", Some("openai:shared"), None);
    let n3 = codex_node("v3", Some("openai:vip"), Some(0));
    let eng = boot_engine(clock, 2, vec![n1, n2, n3], vec![]);

    for i in 0..2 {
        let mut req = image_req(&format!("shared-{i}"), 1);
        req.exclude_nodes.push(NodeKey::from("codex_vm:v3"));
        let resp = eng
            .acquire(req)
            .await
            .expect("first 2 images across shared account must succeed");
        eng.commit(CommitRequest {
            lease_id: resp.lease_id.clone(),
        });
        eng.release(ReleaseRequest {
            lease_id: resp.lease_id,
            outcome: ReleaseOutcome::Ok,
            ..Default::default()
        });
    }
    let mut third_shared = image_req("shared-3", 1);
    third_shared
        .exclude_nodes
        .push(NodeKey::from("codex_vm:v3"));
    assert!(
        eng.acquire(third_shared).await.is_err(),
        "3rd image across shared-account slots v1+v2 must be blocked at 2/2"
    );

    for i in 0..5 {
        let resp = eng
            .acquire(image_req(&format!("vip-{i}"), 1))
            .await
            .expect("v3 with daily_image_limit=0 override must be unlimited");
        assert_eq!(resp.selected_node.node_id, "v3");
        eng.commit(CommitRequest {
            lease_id: resp.lease_id.clone(),
        });
        eng.release(ReleaseRequest {
            lease_id: resp.lease_id,
            outcome: ReleaseOutcome::Ok,
            ..Default::default()
        });
    }
}

#[tokio::test]
async fn atomic_concurrency_rollback_zero_commit_and_restart_hydration() {
    let now = 1_770_000_000_000u64;
    let clock = Arc::new(ManualClock::new(now));

    let n1 = codex_node("v1", Some("openai:acct1"), Some(5));
    let init_telem = vec![NodeTelemetryUpdate {
        node_key: NodeKey::from("codex_vm:v1"),
        daily_images_used: Some(3),
        ..Default::default()
    }];
    let eng = boot_engine(clock, 0, vec![n1], init_telem);

    assert!(
        eng.acquire(image_req("too-big", 3)).await.is_err(),
        "n=3 must not fit when 3/5 already used"
    );

    let failed = eng
        .acquire(image_req("will-fail", 2))
        .await
        .expect("n=2 fits in remaining 2");
    eng.release(ReleaseRequest {
        lease_id: failed.lease_id,
        outcome: ReleaseOutcome::Aborted,
        ..Default::default()
    });
    assert_eq!(eng.daily_image_counts("openai:acct1", "UTC", now), (3, 0));

    let rejected_400 = eng
        .acquire(image_req("bad-prompt", 1))
        .await
        .expect("n=1 fits after rollback");
    eng.commit_with_images(rejected_400.lease_id.clone(), Some(0));
    eng.release(ReleaseRequest {
        lease_id: rejected_400.lease_id,
        outcome: ReleaseOutcome::Ok,
        ..Default::default()
    });
    assert_eq!(eng.daily_image_counts("openai:acct1", "UTC", now), (3, 0));

    let mut handles = Vec::new();
    for i in 0..8 {
        let e = Arc::clone(&eng);
        handles.push(tokio::spawn(async move {
            e.acquire(image_req(&format!("race-{i}"), 1)).await
        }));
    }
    let mut winners = Vec::new();
    for h in handles {
        if let Ok(Ok(resp)) = h.await {
            winners.push(resp);
        }
    }
    assert_eq!(
        winners.len(),
        2,
        "atomic daily_image_limit must admit EXACTLY 2 of 8 racing image requests"
    );
    for w in winners {
        eng.commit(CommitRequest {
            lease_id: w.lease_id.clone(),
        });
        eng.release(ReleaseRequest {
            lease_id: w.lease_id,
            outcome: ReleaseOutcome::Ok,
            ..Default::default()
        });
    }
    assert_eq!(eng.daily_image_counts("openai:acct1", "UTC", now), (5, 0));

    let mut admin = image_req("admin-diag", 1);
    admin.is_admin_diagnostic = true;
    admin.pin_node_key = Some(NodeKey::from("codex_vm:v1"));
    let admin_ok = eng
        .acquire(admin)
        .await
        .expect("admin diagnostic pin must bypass daily_image_limit");
    eng.release(ReleaseRequest {
        lease_id: admin_ok.lease_id,
        outcome: ReleaseOutcome::Ok,
        ..Default::default()
    });
}

fn used_today(id: &str, used: u32) -> NodeTelemetryUpdate {
    NodeTelemetryUpdate {
        node_key: NodeKey::from(format!("codex_vm:{id}")),
        daily_images_used: Some(used),
        ..Default::default()
    }
}

#[tokio::test]
async fn all_accounts_at_the_limit_fail_at_once_instead_of_queueing() {
    let clock = Arc::new(ManualClock::new(1_770_000_000_000));
    let nodes = vec![
        codex_node("v1", Some("openai:acct1"), None),
        codex_node("v2", Some("openai:acct2"), None),
    ];
    let telemetry = vec![used_today("v1", 2), used_today("v2", 2)];
    let eng = boot_engine_queued(clock.clone(), 2, nodes, telemetry, 30_000);

    let mut req = image_req("img", 1);
    req.no_queue = false;
    let err = tokio::time::timeout(std::time::Duration::from_secs(5), eng.acquire(req))
        .await
        .expect("must not wait in the pool queue")
        .expect_err("both accounts are at the limit");
    assert!(err.explain().unwrap().daily_image_limit_exhausted);
    assert_eq!(err.retry_after_sec(), Some(76_800));

    clock.advance_ms(76_800_000);
    eng.acquire(image_req("next-day", 1))
        .await
        .expect("the new day starts from zero");
}

#[tokio::test]
async fn queued_image_request_never_spends_a_limited_accounts_text_capacity() {
    let clock = Arc::new(ManualClock::new(1_770_000_000_000));
    let mut limited = codex_node("v1", Some("openai:acct1"), None);
    limited.capacity.max_rpm = Some(2);
    let mut busy = codex_node("v2", Some("openai:acct2"), None);
    busy.capacity.max_concurrency = 1;
    let telemetry = vec![used_today("v1", 2)];
    let eng = boot_engine_queued(clock, 2, vec![limited, busy], telemetry, 5_000);

    let held = eng.acquire(image_req("held", 1)).await.unwrap();
    assert_eq!(held.selected_node.node_id, "v2");

    let waiter = {
        let eng = Arc::clone(&eng);
        let mut req = image_req("queued", 1);
        req.no_queue = false;
        tokio::spawn(async move { eng.acquire(req).await })
    };
    for i in 0..2 {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!waiter.is_finished());
        let mut req = text_req(&format!("t{i}"));
        req.exclude_nodes.push(NodeKey::from("codex_vm:v2"));
        let turn = eng.acquire(req).await.expect("text RPM must stay intact");
        eng.release(ReleaseRequest {
            lease_id: turn.lease_id,
            outcome: ReleaseOutcome::Ok,
            ..Default::default()
        });
    }
    eng.release(ReleaseRequest {
        lease_id: held.lease_id,
        outcome: ReleaseOutcome::Ok,
        ..Default::default()
    });
    let won = waiter.await.unwrap().expect("the freed account serves it");
    assert_eq!(won.selected_node.node_id, "v2");
}
