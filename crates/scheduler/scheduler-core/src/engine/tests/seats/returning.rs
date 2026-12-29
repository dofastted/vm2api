use super::*;
use scheduler_proto::AcquireResponse;
use std::time::{Duration, Instant};

/// Every vendor. OpenAI also with a conversation window as large as the limit, and with
/// one that fills while this many more requests could still run.
const CASES: [(NodeType, Option<u32>); 5] = [
    (NodeType::ClaudeVm, None),
    (NodeType::CodexVm, None),
    (NodeType::CodexVm, Some(0)),
    (NodeType::CodexVm, Some(5)),
    (NodeType::GeminiEnv, None),
];

fn windowed(kind: NodeType, spare: Option<u32>, limit: u32, overflow: u32) -> BootstrapRequest {
    let mut cfg = accounts(kind, limit, overflow);
    if let Some(spare) = spare {
        for node in &mut cfg.config_snapshot.nodes {
            node.capacity.max_sessions = limit;
            node.capacity.max_concurrency = limit + spare;
            node.capacity.max_primary_sessions = None;
        }
    }
    cfg
}

/// The Google host reports the limit its kernel runs with.
fn report_limit(engine: &SchedulerEngine, limit: Option<u32>) {
    engine.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            nodes: ["A", "B"]
                .map(|id| scheduler_proto::NodeTelemetryUpdate {
                    node_key: format!("gemini_env:{id}").into(),
                    runtime_max_concurrency: Some(limit),
                    ..Default::default()
                })
                .into(),
            ..Default::default()
        },
    );
}

/// `bootstrap` with kernels that have room for the extra requests.
fn boot(engine: &SchedulerEngine, cfg: BootstrapRequest) {
    let node = &cfg.config_snapshot.nodes[0];
    let limit = node.capacity.max_concurrency + node.capacity.sticky_overflow;
    let google = node.node_type == NodeType::GeminiEnv;
    engine.bootstrap(cfg);
    if google {
        report_limit(engine, Some(limit));
    }
}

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
    if codex {
        cfg.initial_telemetry
            .push(scheduler_proto::NodeTelemetryUpdate {
                node_key: snap.nodes[0].node_key.clone(),
                quota_reset_7d_at_ms: Some(Some(crate::now_ms() + 3_600_000)),
                ..Default::default()
            });
    } else {
        snap.nodes[0].weight_tier = 10;
        snap.nodes[1].weight_tier = 1;
    }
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
        assert_eq!(node.online_sessions, Some(node.in_flight));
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
    for (kind, window) in CASES {
        let engine = SchedulerEngine::new(EngineOptions::default());
        boot(&engine, windowed(kind, window, 1, 1));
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
        assert_eq!(running(&engine), [2, 0], "{kind:?} {window:?}");
        let c = start(&engine, ask(kind, "C", "c")).await;
        assert_eq!(c.selected_node.node_id, "B", "{kind:?} {window:?}");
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
    for (kind, window) in CASES {
        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        let mut cfg = windowed(kind, window, 2, 1);
        cfg.config_snapshot.nodes.remove(1);
        cfg.config_snapshot.pools[0].members.remove(1);
        boot(&engine, cfg);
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
    for (kind, window) in CASES {
        let before = SchedulerEngine::new(EngineOptions::default());
        let mut cfg = windowed(kind, window, 1, 1);
        boot(&before, cfg.clone());
        turn(&before, ask(kind, "old", "seed"), ReleaseOutcome::Ok).await;
        cfg.active_sticky_bindings = before
            .drain_persistence(DrainRequest::default())
            .unwrap()
            .sticky_upserts;
        let engine = SchedulerEngine::new(EngineOptions::default());
        boot(&engine, cfg.clone());
        assert_eq!(running(&engine), [0, 0]);
        let new = start(&engine, ask(kind, "new", "new")).await;
        assert_eq!(new.selected_node.node_id, "A");
        let old = start(&engine, ask(kind, "old", "back")).await;
        assert_eq!(old.selected_node.node_id, "A", "{kind:?} {window:?}");
        assert_eq!(running(&engine), [2, 0]);

        // A home that cannot serve still loses the session.
        let engine = SchedulerEngine::new(EngineOptions::default());
        cfg.config_snapshot.nodes[0].enabled = false;
        boot(&engine, cfg);
        let moved = start(&engine, ask(kind, "old", "moved")).await;
        assert_eq!(moved.selected_node.node_id, "B", "{kind:?} {window:?}");
    }
}

#[tokio::test]
async fn a_queued_returning_session_takes_a_freed_extra_seat_before_new_ones() {
    for (kind, window) in CASES {
        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        let mut cfg = windowed(kind, window, 1, 1);
        cfg.config_snapshot.nodes.remove(1);
        let pool = &mut cfg.config_snapshot.pools[0];
        pool.members.remove(1);
        pool.queue_wait_ms = 5_000;
        pool.queue_max = 8;
        boot(&engine, cfg);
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
        assert!(
            !fresh.is_finished() && !y.is_finished(),
            "{kind:?} {window:?}"
        );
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
            boot(&engine, cfg);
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

/// An older Google host does not say which limit its kernels run with.
#[tokio::test]
async fn a_google_host_without_a_kernel_limit_only_loses_the_extra_seats() {
    use scheduler_proto::StickyOverflowLimit as Limit;
    let kind = NodeType::GeminiEnv;
    let engine = SchedulerEngine::new(EngineOptions::default());
    engine.bootstrap(accounts(kind, 2, 1));
    let usable = || {
        let live = engine.live_snapshot();
        let node = live.nodes.iter().find(|n| n.node_id == "A").unwrap();
        assert_eq!((node.max_concurrency, node.sticky_overflow), (2, 1));
        (
            node.effective_max_concurrency,
            node.sticky_overflow_usable,
            node.sticky_overflow_limit,
        )
    };
    let old_host = (2, 0, Some(Limit::KernelNotReloaded));
    assert_eq!(usable(), old_host);
    turn(&engine, ask(kind, "A", "seed"), ReleaseOutcome::Ok).await;
    // New sessions still fill the whole limit.
    let mut busy = Vec::new();
    for sid in ["B", "C"] {
        busy.push(start(&engine, ask(kind, sid, sid)).await);
    }
    assert_eq!(running(&engine), [2, 0]);
    let a = start(&engine, ask(kind, "A", "a2")).await;
    assert_eq!(a.selected_node.node_id, "B");
    finish(&engine, &a, ReleaseOutcome::Aborted);

    // The updated host reports, without a restart here.
    report_limit(&engine, Some(3));
    assert_eq!(usable(), (2, 1, None));
    let a = start(&engine, ask(kind, "A", "a3")).await;
    assert_eq!(a.selected_node.node_id, "A");
    assert_eq!(running(&engine), [3, 0]);
    finish(&engine, &a, ReleaseOutcome::Aborted);

    // The kernel still runs with less than the new plan limit.
    report_limit(&engine, Some(1));
    assert_eq!(usable(), (1, 0, Some(Limit::KernelNotReloaded)));
    // The host was rolled back.
    report_limit(&engine, None);
    assert_eq!(usable(), old_host);
}

#[tokio::test]
async fn a_google_limit_at_the_kernel_maximum_is_not_an_outdated_host() {
    use scheduler_proto::StickyOverflowLimit as Limit;
    let engine = SchedulerEngine::new(EngineOptions::default());
    engine.bootstrap(accounts(NodeType::GeminiEnv, 62, 5));
    report_limit(&engine, Some(64));
    let live = engine.live_snapshot();
    let node = live.nodes.iter().find(|n| n.node_id == "A").unwrap();
    assert_eq!(
        (node.sticky_overflow_usable, node.sticky_overflow_limit),
        (2, Some(Limit::KernelCapacity))
    );
}

/// The window fills before the execution limit. Both take the same extra number, once.
#[tokio::test]
async fn a_full_conversation_window_lets_returning_sessions_in_and_new_ones_out() {
    let engine = SchedulerEngine::new(EngineOptions::default());
    let mut cfg = accounts(NodeType::CodexVm, 15, 1);
    for node in &mut cfg.config_snapshot.nodes {
        node.capacity.max_sessions = 8;
    }
    engine.bootstrap(cfg);
    let ask = |session: &str, request: &str| ask(NodeType::CodexVm, session, request);
    for sid in ["P", "Q"] {
        turn(&engine, ask(sid, sid), ReleaseOutcome::Ok).await;
    }
    let mut busy = Vec::new();
    for i in 0..8 {
        busy.push(start(&engine, ask(&format!("n{i}"), &format!("n{i}"))).await);
    }
    assert_eq!(running(&engine), [8, 0]);
    let p = start(&engine, ask("P", "p2")).await;
    assert_eq!(running(&engine), [9, 0]);
    let snap = engine.live_snapshot();
    let node = snap.nodes.iter().find(|n| n.node_id == "A").unwrap();
    assert_eq!((node.active_sessions, node.max_sessions), (9, 8));
    assert_eq!(
        (node.sticky_overflow_usable, node.sticky_overflow_limit),
        (1, None)
    );
    // The one extra place is taken: the next returning session and a new one go elsewhere.
    for sid in ["Q", "new"] {
        let lease = start(&engine, ask(sid, &format!("{sid}-9"))).await;
        assert_eq!(lease.selected_node.node_id, "B", "{sid}");
        finish(&engine, &lease, ReleaseOutcome::Aborted);
    }
    // A child agent of a new conversation has no extra place either.
    let mut child = ask("child", "child");
    child.parent_session_id = Some("root".into());
    let lease = start(&engine, child).await;
    assert_eq!(lease.selected_node.node_id, "B");
    finish(&engine, &lease, ReleaseOutcome::Aborted);
    // At the limit the window is still full for a new session. Below it, it is not.
    finish(&engine, &p, ReleaseOutcome::Ok);
    let lease = start(&engine, ask("late", "late")).await;
    assert_eq!(lease.selected_node.node_id, "B");
    finish(&engine, &busy.pop().unwrap(), ReleaseOutcome::Aborted);
    let lease = start(&engine, ask("later", "later")).await;
    assert_eq!(lease.selected_node.node_id, "A");
    assert_eq!(running(&engine), [8, 1]);
}

#[tokio::test]
async fn a_waking_node_runs_one_request_even_for_returning_sessions() {
    let now = 1_800_000_000_000;
    let clock = Arc::new(crate::ManualClock::new(now));
    let engine = Arc::new(SchedulerEngine::with_clock(
        EngineOptions::default(),
        clock.clone(),
    ));
    let kind = NodeType::ClaudeVm;
    let mut cfg = accounts(kind, 4, 1);
    cfg.config_snapshot.pools[0].queue_wait_ms = 5_000;
    cfg.config_snapshot.nodes.remove(1);
    cfg.config_snapshot.pools[0].members.remove(1);
    boot(&engine, cfg);
    turn(&engine, ask(kind, "old", "seed"), ReleaseOutcome::Ok).await;

    // Idle long enough to be woken with one request at a time.
    clock.advance_ms(crate::risk_guards::COLD_NODE_IDLE_THRESHOLD_MS + 1);
    assert_eq!(engine.arm_cold_node_canaries(clock.current_ms(), 0, 0), 1);
    let limit = || engine.live_snapshot().nodes[0].effective_max_concurrency;
    assert_eq!(limit(), 1);
    let probe = start(&engine, ask(kind, "new", "probe")).await;
    assert!(engine.acquire(ask(kind, "old", "back")).await.is_err());
    // A request that may queue waits for the probe instead of failing.
    let waiter = tokio::spawn({
        let engine = engine.clone();
        let mut req = ask(kind, "next", "queued");
        req.no_queue = false;
        async move { engine.acquire(req).await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!waiter.is_finished());
    finish(&engine, &probe, ReleaseOutcome::Aborted);
    let queued = waiter.await.unwrap().unwrap();
    finish(&engine, &queued, ReleaseOutcome::Aborted);

    clock.advance_ms(crate::risk_guards::COLD_NODE_CANARY_DURATION_MS);
    assert_eq!(limit(), 4);
}

/// The busy wait stacks with the extra seats: within them a returning session does not
/// wait, beyond them it waits for its account and then moves on.
#[tokio::test]
async fn a_returning_session_waits_for_its_account_only_beyond_the_extra_seats() {
    const WAIT: Duration = Duration::from_millis(500);
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let kind = NodeType::ClaudeVm;
    let mut cfg = accounts(kind, 1, 1);
    let pool = &mut cfg.config_snapshot.pools[0];
    pool.session_overflow_policy = scheduler_proto::SessionOverflowPolicy::WaitThenSpill;
    pool.session_busy_wait_ms = WAIT.as_millis() as u64;
    pool.queue_wait_ms = 5_000;
    boot(&engine, cfg);
    for sid in ["o1", "o2", "o3"] {
        turn(&engine, ask(kind, sid, sid), ReleaseOutcome::Ok).await;
    }
    let back = |sid: &str| {
        let mut req = ask(kind, sid, &format!("{sid}-back"));
        req.no_queue = false;
        req
    };
    start(&engine, ask(kind, "new", "new")).await;

    let since = Instant::now();
    let o1 = start(&engine, back("o1")).await;
    assert_eq!(o1.selected_node.node_id, "A");
    assert!(since.elapsed() < WAIT, "{:?}", since.elapsed());

    let waiter = tokio::spawn({
        let (engine, req) = (engine.clone(), back("o2"));
        async move { engine.acquire(req).await }
    });
    tokio::time::sleep(WAIT / 5).await;
    assert!(!waiter.is_finished());
    finish(&engine, &o1, ReleaseOutcome::Aborted);
    let o2 = waiter.await.unwrap().unwrap();
    assert_eq!(o2.selected_node.node_id, "A");

    let since = Instant::now();
    let o3 = start(&engine, back("o3")).await;
    assert_eq!(o3.selected_node.node_id, "B");
    assert!(since.elapsed() >= WAIT, "{:?}", since.elapsed());

    // With every account full, the wait ends in the ordinary queue, not in an error.
    let mut again = back("o1");
    again.request_id = "o1-again".into();
    let waiter = tokio::spawn({
        let engine = engine.clone();
        async move { engine.acquire(again).await }
    });
    tokio::time::sleep(WAIT * 2).await;
    assert!(!waiter.is_finished());
    finish(&engine, &o2, ReleaseOutcome::Aborted);
    assert_eq!(waiter.await.unwrap().unwrap().selected_node.node_id, "A");
}
