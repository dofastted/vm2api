use super::*;
use scheduler_core::execution::{Claim, ExecutionBoard, ExecutionPermit};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::broadcast;

struct Grant(Arc<AtomicUsize>);
impl ExecutionPermit for Grant {
    fn release_unbound(self: Box<Self>) -> scheduler_core::execution::ReleaseAck {
        self.release();
        Box::pin(std::future::ready(Ok(())))
    }

    fn release(self: Box<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

struct Board {
    events: broadcast::Sender<NodeKey>,
    claims: AtomicUsize,
    returns: Arc<AtomicUsize>,
    capacity: u32,
}
impl ExecutionBoard for Board {
    fn claim<'a>(&'a self, _node: &'a NodeKey, capacity: u32) -> Claim<'a> {
        assert_eq!(capacity, self.capacity);
        self.claims.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {
            tokio::task::yield_now().await;
            Ok(Some(
                Box::new(Grant(self.returns.clone())) as Box<dyn ExecutionPermit>
            ))
        })
    }
    fn listen(&self) -> broadcast::Receiver<NodeKey> {
        self.events.subscribe()
    }
}

fn fixture() -> (SchedulerEngine, Arc<Board>, Arc<ManualClock>) {
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    let board = Arc::new(Board {
        events: broadcast::channel(8).0,
        claims: AtomicUsize::new(0),
        returns: Arc::new(AtomicUsize::new(0)),
        capacity: 2,
    });
    engine.install_execution_board(board.clone()).unwrap();
    engine.bootstrap(BootstrapRequest {
        controller_epoch: "ep1".into(),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snapshot(1, true, 2),
        ..Default::default()
    });
    (engine, board, clock)
}

fn five_accounts(family: ModelFamily, sticky: bool, weights: [u32; 5]) -> SchedulerEngine {
    five_accounts_with_strategy(family, sticky, weights, IntraTierStrategy::Balanced)
}

fn five_accounts_with_strategy(
    family: ModelFamily,
    sticky: bool,
    weights: [u32; 5],
    strategy: IntraTierStrategy,
) -> SchedulerEngine {
    let mut cfg = snapshot(0, false, 8);
    let pool = &mut cfg.pools[0];
    pool.intra_tier_strategy = strategy;
    pool.session_sticky_enabled = sticky;
    pool.provider_scope = ProviderScope::Mixed;
    pool.members.clear();
    cfg.nodes.clear();
    let (kind, provider, protocol) = match family {
        ModelFamily::Openai => (NodeType::CodexVm, Provider::Openai, "openai"),
        ModelFamily::Gemini => (NodeType::GeminiEnv, Provider::Google, "google"),
        _ => (NodeType::ClaudeVm, Provider::Anthropic, "anthropic"),
    };
    for (i, weight) in weights.into_iter().enumerate() {
        let id = i.to_string();
        let mut node = codex_node(&id, None, 8);
        node.node_key = format!("{}:{id}", kind.as_str()).into();
        node.node_type = kind;
        node.provider = provider;
        node.protocol = Some(protocol.into());
        node.sub_weight = weight;
        node.capacity.max_sessions = if family == ModelFamily::Openai { 0 } else { 8 };
        let mut entry = member(&id, i as i32);
        entry.node_key = node.node_key.clone();
        entry.node_type = kind;
        pool.members.push(entry);
        cfg.nodes.push(node);
    }
    build_engine(cfg)
}

fn turn(family: ModelFamily, i: usize, repeat: bool) -> AcquireRequest {
    let id = format!("turn-{i}");
    let mut r = req(&id, if repeat { "same" } else { &id });
    r.model_family = family;
    match family {
        ModelFamily::Gemini => {
            r.model = "gemini-2.5-pro".into();
            r.protocol = "gemini".into();
        }
        ModelFamily::Claude => {
            r.model = "claude-sonnet-4".into();
            r.protocol = "anthropic".into();
        }
        _ => r.protocol = "openai_responses".into(),
    }
    r
}

#[tokio::test]
async fn balanced_five_accounts_respect_weights_and_sticky_sessions() {
    for family in [
        ModelFamily::Openai,
        ModelFamily::Gemini,
        ModelFamily::Claude,
    ] {
        for sticky in [false, true] {
            for weights in [[10; 5], [10, 20, 30, 40, 50]] {
                for repeat in [false, true] {
                    let engine = five_accounts(family, sticky, weights);
                    let mut counts = [0; 5];
                    for i in 0..150 {
                        let a = engine.acquire(turn(family, i, repeat)).await.unwrap();
                        counts[a.selected_node.node_id.parse::<usize>().unwrap()] += 1;
                        engine.commit(CommitRequest {
                            lease_id: a.lease_id.clone(),
                        });
                        release(&engine, &a.lease_id, ReleaseOutcome::Ok);
                    }
                    println!("{family:?} sticky={sticky} {weights:?} repeat={repeat} {counts:?}");
                    if sticky && repeat {
                        assert!(counts.contains(&150));
                    } else {
                        assert_eq!(
                            counts,
                            weights.map(|w| w * 150 / weights.iter().sum::<u32>())
                        );
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn balanced_five_codex_accounts_keep_weekly_priority_until_capacity() {
    let engine = five_accounts(ModelFamily::Openai, false, [10; 5]);
    let mut cfg = engine.config_snapshot().raw.clone();
    cfg.config_version += 1;
    for node in &mut cfg.nodes {
        node.weight_tier_mode = WeightTierMode::Auto7dReset;
    }
    assert!(
        engine
            .sync_config(ConfigSyncRequest {
                config_version: cfg.config_version,
                config_snapshot: cfg,
            })
            .ok
    );
    let now = engine.now_ms();
    engine.update_telemetry(TelemetryBatchRequest {
        nodes: engine
            .config_snapshot()
            .raw
            .nodes
            .iter()
            .zip([12, 36, 60, 84, 108])
            .map(|(n, hours)| NodeTelemetryUpdate {
                node_key: n.node_key.clone(),
                quota_reset_7d_at_ms: Some(Some(now + hours * 3_600_000)),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    });
    let mut leases = Vec::new();
    let mut counts = [0; 5];
    for i in 0..10 {
        let a = engine
            .acquire(turn(ModelFamily::Openai, i, false))
            .await
            .unwrap();
        counts[a.selected_node.node_id.parse::<usize>().unwrap()] += 1;
        leases.push(a.lease_id);
    }
    assert_eq!(counts, [8, 2, 0, 0, 0]);
    for lease in leases {
        release(&engine, &lease, ReleaseOutcome::Ok);
    }
}

#[tokio::test]
async fn balanced_five_queued_turns_share_capacity_restored_in_one_batch() {
    for (family, mixed, strategy) in [
        (ModelFamily::Gemini, false, IntraTierStrategy::Balanced),
        (ModelFamily::Openai, false, IntraTierStrategy::Balanced),
        (ModelFamily::Openai, true, IntraTierStrategy::Balanced),
        (ModelFamily::Openai, false, IntraTierStrategy::QuotaBalanced),
        (ModelFamily::Gemini, false, IntraTierStrategy::QuotaBalanced),
    ] {
        let engine = five_accounts_with_strategy(family, false, [10; 5], strategy);
        if mixed {
            let mut cfg = engine.config_snapshot().raw.clone();
            cfg.pools[0].id = "__virtual_codex__".into();
            let mut all = cfg.pools[0].clone();
            all.id = "__virtual_all__".into();
            all.intra_tier_strategy = IntraTierStrategy::Fill;
            cfg.pools.push(all);
            assert!(
                engine
                    .sync_config(ConfigSyncRequest {
                        config_version: 2,
                        config_snapshot: cfg
                    })
                    .applied
            );
        }
        let load = |external| {
            engine.update_telemetry(TelemetryBatchRequest {
                nodes: engine
                    .config_snapshot()
                    .raw
                    .nodes
                    .iter()
                    .map(|n| NodeTelemetryUpdate {
                        node_key: n.node_key.clone(),
                        external_in_flight: Some(external),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            });
        };
        load(8);
        let mut waiting = Vec::new();
        for i in 0..5 {
            let mut r = turn(family, i, false);
            if mixed {
                r.origin_pool_id = "__virtual_all__".into();
                r.api_key_scope.allowed_pool_ids = vec![r.origin_pool_id.clone()];
                r.api_key_scope.default_pool_id = Some(r.origin_pool_id.clone());
            }
            r.no_queue = false;
            let mut pending = Box::pin(engine.acquire(r));
            std::future::poll_fn(|cx| {
                assert!(pending.as_mut().poll(cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            waiting.push(pending);
        }
        load(0);
        let mut counts = [0; 5];
        for pending in waiting {
            let a = pending.await.unwrap();
            counts[a.selected_node.node_id.parse::<usize>().unwrap()] += 1;
            release(&engine, &a.lease_id, ReleaseOutcome::Ok);
        }
        assert_eq!(counts, [1; 5], "{family:?} mixed={mixed}");
    }
}

#[tokio::test]
async fn balanced_five_overlapping_claims_spread_before_board_replies() {
    for (family, strategy) in [
        (ModelFamily::Gemini, IntraTierStrategy::Balanced),
        (ModelFamily::Openai, IntraTierStrategy::Balanced),
        (ModelFamily::Gemini, IntraTierStrategy::QuotaBalanced),
        (ModelFamily::Openai, IntraTierStrategy::QuotaBalanced),
    ] {
        let engine = five_accounts_with_strategy(family, true, [10; 5], strategy);
        let board = Arc::new(Board {
            events: broadcast::channel(8).0,
            claims: AtomicUsize::new(0),
            returns: Arc::new(AtomicUsize::new(0)),
            capacity: 8,
        });
        engine.install_execution_board(board.clone()).unwrap();
        let acquire = |i| engine.acquire(turn(family, i, false));
        let mut cancelled = Box::pin(acquire(99));
        std::future::poll_fn(|cx| {
            assert!(cancelled.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        drop(cancelled);
        let (a, b, c, d, e) =
            tokio::join!(acquire(0), acquire(1), acquire(2), acquire(3), acquire(4));
        let mut counts = [0; 5];
        assert_eq!(a.as_ref().unwrap().selected_node.node_id, "0");
        for result in [a, b, c, d, e] {
            let a = result.unwrap();
            counts[a.selected_node.node_id.parse::<usize>().unwrap()] += 1;
            release(&engine, &a.lease_id, ReleaseOutcome::Ok);
        }
        assert_eq!(board.returns.load(Ordering::SeqCst), 5);
        assert_eq!(counts, [1; 5], "{family:?}");
    }
}

#[tokio::test]
async fn explain_replay_and_duplicate_release_do_not_spend_a_second_permit() {
    let (engine, board, _) = fixture();
    let request = req("first", "first");
    assert!(engine.explain(request.clone()).await.unwrap().ok);
    assert_eq!(board.claims.load(Ordering::SeqCst), 0);
    let first = engine.acquire(request.clone()).await.unwrap();
    assert_eq!(
        engine.acquire(request).await.unwrap().lease_id,
        first.lease_id
    );
    assert_eq!(board.claims.load(Ordering::SeqCst), 1);
    assert_eq!(engine.account_concurrency_in_flight(ACCOUNT), 1);
    assert!(engine.acquire(req("other", "other")).await.is_err());
    assert_eq!(
        board.claims.load(Ordering::SeqCst),
        board.returns.load(Ordering::SeqCst) + 1
    );
    for _ in 0..2 {
        release(&engine, &first.lease_id, ReleaseOutcome::Ok);
    }
    assert_eq!(
        board.claims.load(Ordering::SeqCst),
        board.returns.load(Ordering::SeqCst)
    );
    assert_eq!(engine.account_concurrency_in_flight(ACCOUNT), 0);
}

#[tokio::test]
async fn reaping_local_lease_does_not_authorize_remote_reuse() {
    let (engine, board, clock) = fixture();
    let first = engine.acquire(req("lost", "lost")).await.unwrap();
    clock.advance_ms(EngineOptions::default().lease_ttl_ms + 1);
    assert_eq!(engine.reap_expired(), 1);
    release(&engine, &first.lease_id, ReleaseOutcome::Ok);
    assert_eq!(engine.account_concurrency_in_flight(ACCOUNT), 0);
    assert_eq!(board.claims.load(Ordering::SeqCst), 1);
    assert_eq!(board.returns.load(Ordering::SeqCst), 0);
}
