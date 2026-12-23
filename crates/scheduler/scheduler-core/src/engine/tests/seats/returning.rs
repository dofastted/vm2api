use super::*;
use scheduler_proto::AcquireResponse;

const VENDORS: [NodeType; 3] = [NodeType::ClaudeVm, NodeType::CodexVm, NodeType::GeminiEnv];

/// Two accounts with one seat each and `overflow` extra for returning sessions.
/// B is only a fallback: a lower tier.
fn accounts(kind: NodeType, limit: u32, overflow: u32) -> BootstrapRequest {
    let codex = kind == NodeType::CodexVm;
    let mut cfg = two_vms(codex, true);
    let snap = &mut cfg.config_snapshot;
    for (node, member) in snap.nodes.iter_mut().zip(&mut snap.pools[0].members) {
        if kind == NodeType::GeminiEnv {
            node.node_type = kind;
            node.provider = Provider::Google;
            node.protocol = Some("gemini".into());
            node.node_key = format!("gemini_env:{}", node.node_id).into();
            member.node_type = kind;
            member.node_key = node.node_key.clone();
        }
        node.capacity = scheduler_proto::NodeCapacityConfig {
            max_concurrency: limit,
            // As the panel sends them: only OpenAI has no session window by default.
            max_sessions: if codex { 0 } else { limit },
            max_primary_sessions: Some(limit),
            sticky_overflow: overflow,
            ..Default::default()
        };
    }
    snap.nodes[0].weight_tier = 10;
    snap.nodes[1].weight_tier = 1;
    if kind == NodeType::GeminiEnv {
        snap.pools[0].provider_scope = ProviderScope::Google;
        snap.pools[0].main_pool = Some(MainPoolKind::Google);
    }
    cfg
}

fn ask(kind: NodeType, session: &str, request: &str) -> AcquireRequest {
    let mut req = platform_request(kind == NodeType::CodexVm, session, None);
    if kind == NodeType::GeminiEnv {
        req.model = "gemini-2.5-pro".into();
        req.model_family = ModelFamily::Gemini;
        req.protocol = "gemini".into();
    }
    req.request_id = request.into();
    req.no_queue = true;
    req
}

fn running(engine: &SchedulerEngine) -> [u32; 2] {
    let live = engine.live_snapshot();
    ["A", "B"].map(|id| {
        let node = live.nodes.iter().find(|n| n.node_id == id).unwrap();
        assert_eq!(node.active_sessions, node.in_flight);
        node.in_flight
    })
}

fn finish(engine: &SchedulerEngine, lease: &AcquireResponse, outcome: ReleaseOutcome) {
    engine.release(ReleaseRequest {
        lease_id: lease.lease_id.clone(),
        outcome,
        ..Default::default()
    });
}

async fn start(engine: &SchedulerEngine, req: AcquireRequest) -> AcquireResponse {
    let lease = engine.acquire(req).await.unwrap();
    engine.commit(scheduler_proto::CommitRequest {
        lease_id: lease.lease_id.clone(),
    });
    lease
}

#[tokio::test]
async fn a_returning_session_may_exceed_the_limit_and_new_ones_never_do() {
    for kind in VENDORS {
        let engine = SchedulerEngine::new(EngineOptions::default());
        engine.bootstrap(accounts(kind, 1, 1));
        for sid in ["A", "D"] {
            let lease = start(&engine, ask(kind, sid, sid)).await;
            assert_eq!(lease.selected_node.node_id, "A");
            assert_eq!(running(&engine), [1, 0]);
            finish(&engine, &lease, ReleaseOutcome::Ok);
            assert_eq!(running(&engine), [0, 0]);
        }
        let b = start(&engine, ask(kind, "B", "b")).await;
        assert_eq!(b.selected_node.node_id, "A");
        let a = start(&engine, ask(kind, "A", "a2")).await;
        assert_eq!((a.selected_node.node_id.as_str(), a.stood_in), ("A", false));
        assert_eq!(running(&engine), [2, 0], "{kind:?}");
        let c = start(&engine, ask(kind, "C", "c")).await;
        assert_eq!(c.selected_node.node_id, "B", "{kind:?}");
        // The extra seat is taken, and B is full too.
        assert!(engine.acquire(ask(kind, "D", "d2")).await.is_err());
        finish(&engine, &c, ReleaseOutcome::Aborted);
        // Back at the limit is still full for a new session.
        finish(&engine, &a, ReleaseOutcome::Aborted);
        assert_eq!(running(&engine), [1, 0]);
        let e = start(&engine, ask(kind, "E", "e")).await;
        assert_eq!(e.selected_node.node_id, "B");
        finish(&engine, &b, ReleaseOutcome::Timeout);
        finish(&engine, &e, ReleaseOutcome::Error);
        assert_eq!(running(&engine), [0, 0]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn many_returning_sessions_stay_within_the_extra_seats() {
    for kind in VENDORS {
        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        let mut cfg = accounts(kind, 2, 1);
        cfg.config_snapshot.nodes.remove(1);
        cfg.config_snapshot.pools[0].members.remove(1);
        engine.bootstrap(cfg);
        for i in 0..12 {
            turn(
                &engine,
                ask(kind, &format!("old-{i}"), &format!("seed-{i}")),
                ReleaseOutcome::Ok,
            )
            .await;
        }
        for round in 0..20 {
            let tasks: Vec<_> = (0..24)
                .map(|i| {
                    let engine = engine.clone();
                    let old = i % 2 == 0;
                    let sid = if old {
                        format!("old-{}", i / 2)
                    } else {
                        format!("new-{round}-{i}")
                    };
                    let req = ask(kind, &sid, &format!("{round}-{i}"));
                    tokio::spawn(async move { (old, engine.acquire(req).await.ok()) })
                })
                .collect();
            let mut leases = Vec::new();
            for task in tasks {
                let (old, lease) = task.await.unwrap();
                leases.extend(lease.map(|lease| (old, lease)));
            }
            let new = leases.iter().filter(|(old, _)| !old).count();
            assert!(leases.len() <= 3 && new <= 2, "{} {new}", leases.len());
            assert_eq!(
                engine.live_snapshot().nodes[0].in_flight as usize,
                leases.len()
            );
            for (_, lease) in leases {
                finish(&engine, &lease, ReleaseOutcome::Aborted);
            }
        }
    }
}

#[tokio::test]
async fn restart_keeps_the_home_without_occupying_it() {
    for kind in VENDORS {
        let before = SchedulerEngine::new(EngineOptions::default());
        let mut cfg = accounts(kind, 1, 1);
        before.bootstrap(cfg.clone());
        turn(&before, ask(kind, "old", "seed"), ReleaseOutcome::Ok).await;
        cfg.active_sticky_bindings = before
            .drain_persistence(DrainRequest::default())
            .unwrap()
            .sticky_upserts;
        let engine = SchedulerEngine::new(EngineOptions::default());
        engine.bootstrap(cfg.clone());
        assert_eq!(running(&engine), [0, 0]);
        let new = start(&engine, ask(kind, "new", "new")).await;
        assert_eq!(new.selected_node.node_id, "A");
        let old = start(&engine, ask(kind, "old", "back")).await;
        assert_eq!(old.selected_node.node_id, "A", "{kind:?}");
        assert_eq!(running(&engine), [2, 0]);

        // A home that cannot serve still loses the session.
        let engine = SchedulerEngine::new(EngineOptions::default());
        cfg.config_snapshot.nodes[0].enabled = false;
        engine.bootstrap(cfg);
        let moved = start(&engine, ask(kind, "old", "moved")).await;
        assert_eq!(moved.selected_node.node_id, "B", "{kind:?}");
    }
}

#[tokio::test]
async fn a_queued_returning_session_takes_a_freed_extra_seat_before_new_ones() {
    for kind in VENDORS {
        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        let mut cfg = accounts(kind, 1, 1);
        cfg.config_snapshot.nodes.remove(1);
        let pool = &mut cfg.config_snapshot.pools[0];
        pool.members.remove(1);
        pool.queue_wait_ms = 5_000;
        pool.queue_max = 8;
        engine.bootstrap(cfg);
        for sid in ["x", "y"] {
            turn(&engine, ask(kind, sid, sid), ReleaseOutcome::Ok).await;
        }
        let new = start(&engine, ask(kind, "new", "new")).await;
        let x = start(&engine, ask(kind, "x", "x2")).await;
        let wait = |sid: &str| {
            let mut req = ask(kind, sid, &format!("{sid}-wait"));
            req.no_queue = false;
            let engine = engine.clone();
            tokio::spawn(async move { engine.acquire(req).await })
        };
        let fresh = wait("fresh");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let y = wait("y");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!fresh.is_finished() && !y.is_finished(), "{kind:?}");
        finish(&engine, &x, ReleaseOutcome::Ok);
        let y = tokio::time::timeout(std::time::Duration::from_secs(2), y)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(!fresh.is_finished());
        assert_eq!(engine.live_snapshot().nodes[0].in_flight, 2);
        finish(&engine, &new, ReleaseOutcome::Ok);
        finish(&engine, &y, ReleaseOutcome::Ok);
        fresh.await.unwrap().unwrap();
        assert_eq!(engine.live_snapshot().nodes[0].in_flight, 1);
    }
}

/// The built-in mixed pool carries Anthropic's settings. A request there follows its own vendor.
#[tokio::test]
async fn a_mixed_pool_keeps_the_record_by_the_settings_of_the_request_vendor() {
    for (kind, own, ttl) in [
        (NodeType::CodexVm, "__virtual_codex__", 7_200),
        (NodeType::GeminiEnv, "__virtual_gemini__", 3_600),
    ] {
        for enabled in [true, false] {
            let engine = SchedulerEngine::new(EngineOptions::default());
            let mut cfg = accounts(kind, 1, 1);
            let snap = &mut cfg.config_snapshot;
            let mut vendor = snap.pools[0].clone();
            vendor.id = own.into();
            vendor.session_sticky_enabled = enabled;
            vendor.session_ttl_seconds = ttl;
            let mixed = &mut snap.pools[0];
            mixed.id = "__virtual_all__".into();
            mixed.provider_scope = ProviderScope::Mixed;
            mixed.main_pool = None;
            mixed.session_sticky_enabled = !enabled;
            mixed.session_ttl_seconds = 60;
            snap.pools.push(vendor);
            engine.bootstrap(cfg);
            let ask = |session: &str, request: &str| {
                let mut req = ask(kind, session, request);
                req.origin_pool_id = "__virtual_all__".into();
                req.api_key_scope.allowed_pool_ids = vec!["__virtual_all__".into()];
                req
            };
            turn(&engine, ask("A", "a"), ReleaseOutcome::Ok).await;
            let kept: Vec<_> = engine
                .session_sticks
                .iter()
                .map(|stick| (stick.expires_at_ms - stick.last_seen_ms).div_ceil(1000))
                .collect();
            let expected = if enabled { vec![ttl] } else { vec![] };
            assert_eq!(kept, expected, "{kind:?}");
            let b = start(&engine, ask("B", "b")).await;
            assert_eq!(b.selected_node.node_id, "A");
            let a = start(&engine, ask("A", "a2")).await;
            let home = if enabled { "A" } else { "B" };
            assert_eq!(a.selected_node.node_id, home, "{kind:?}");
        }
    }
}

#[tokio::test]
async fn a_kernel_without_room_reports_the_usable_extra_seats_and_why() {
    use scheduler_proto::{KernelSlots, NodeTelemetryUpdate, StickyOverflowLimit as Limit};
    let engine = SchedulerEngine::new(EngineOptions::default());
    engine.bootstrap(accounts(NodeType::ClaudeVm, 2, 3));
    // Kernel slots now, after a reload, the kernel's own live limit.
    for (running, planned, live, usable, limit) in [
        (5, 5, 5, 3, None),
        (2, 2, 2, 0, Some(Limit::KernelCapacity)),
        (2, 5, 2, 0, Some(Limit::KernelNotReloaded)),
        (4, 4, 4, 2, Some(Limit::KernelCapacity)),
        (5, 5, 3, 1, Some(Limit::KernelPressure)),
    ] {
        engine.update_telemetry_from(
            TelemetrySource::DataPlane,
            TelemetryBatchRequest {
                nodes: vec![NodeTelemetryUpdate {
                    node_key: "claude_vm:A".into(),
                    runtime_max_concurrency: Some(Some(live)),
                    kernel_slots: Some(KernelSlots { running, planned }),
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        let snap = engine.live_snapshot();
        let node = snap.nodes.iter().find(|n| n.node_id == "A").unwrap();
        assert_eq!(
            (
                node.sticky_overflow,
                node.sticky_overflow_usable,
                node.sticky_overflow_limit
            ),
            (3, usable, limit)
        );
    }
}
