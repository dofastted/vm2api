use super::*;
use crate::execution::{Claim, ExecutionBoard, ExecutionPermit};
use std::sync::atomic::AtomicUsize;

#[test]
fn busy_tier_retains_unique_ordered_wake_targets_after_spill() {
    let mut budget = crate::engine::SelectionProbeBudget::default();
    let nodes: Vec<NodeKey> = (0..400)
        .map(|i| format!("api_endpoint:{i}").into())
        .collect();
    for key in nodes.iter().chain(nodes.iter().rev()) {
        budget.block(key);
        assert!(budget.is_blocked(key));
    }
    assert_eq!(budget.blocked.as_slice(), nodes.as_slice());
    assert_eq!(budget.used(), 0);
    budget.clear_blocked();
    assert!(nodes.iter().all(|k| !budget.is_blocked(k)));
    budget.block(&nodes[0]);
    assert_eq!(budget.blocked.as_slice(), &nodes[..1]);
}

struct Permit {
    releases: Arc<AtomicUsize>,
    ack: Option<Arc<tokio::sync::Notify>>,
    fail: bool,
}

impl ExecutionPermit for Permit {
    fn release(self: Box<Self>) {
        self.releases.fetch_add(1, Ordering::Relaxed);
    }

    fn release_unbound(self: Box<Self>) -> crate::execution::ReleaseAck {
        Box::pin(async move {
            if let Some(ack) = &self.ack {
                ack.notified().await;
            }
            if self.fail {
                return Err(crate::execution::ExecutionUnavailable);
            }
            self.release();
            Ok(())
        })
    }
}

#[derive(Default)]
struct TestBoard {
    events: Option<broadcast::Sender<NodeKey>>,
    one_slot: bool,
    grants: AtomicUsize,
    hint_checks: parking_lot::Mutex<Vec<NodeKey>>,
    releases: Arc<AtomicUsize>,
    on_first: Option<Box<dyn Fn() + Send + Sync>>,
    hold_first_claim: Option<Arc<tokio::sync::Notify>>,
    hold_second_claim: Option<Arc<tokio::sync::Notify>>,
    ack: Option<Arc<tokio::sync::Notify>>,
    fail: bool,
}

impl ExecutionBoard for TestBoard {
    fn prefer_alternative(&self, node: &NodeKey, _: u32) -> bool {
        self.hint_checks.lock().push(node.clone());
        false
    }

    fn claim<'a>(&'a self, _: &'a NodeKey, _: u32) -> Claim<'a> {
        Box::pin(async move {
            let index = if self.one_slot {
                let returned = self.releases.load(Ordering::Relaxed);
                if self
                    .grants
                    .compare_exchange(returned, returned + 1, Ordering::Relaxed, Ordering::Relaxed)
                    .is_err()
                {
                    return Ok(None);
                }
                returned
            } else {
                self.grants.fetch_add(1, Ordering::Relaxed)
            };
            if index == 0 {
                if let Some(change) = &self.on_first {
                    change();
                }
                if let Some(gate) = &self.hold_first_claim {
                    gate.notified().await;
                }
            } else if index == 1
                && let Some(gate) = &self.hold_second_claim
            {
                gate.notified().await;
            }
            Ok(Some(Box::new(Permit {
                releases: self.releases.clone(),
                ack: self.ack.clone(),
                fail: self.fail,
            }) as Box<dyn ExecutionPermit>))
        })
    }

    fn listen(&self) -> broadcast::Receiver<NodeKey> {
        if let Some(events) = &self.events {
            return events.subscribe();
        }
        broadcast::channel(1).1
    }
}

#[tokio::test]
async fn last_root_waits_for_the_pending_claim_or_its_cancellation() {
    for (cancel, resume) in [(false, false), (true, false), (false, true)] {
        let engine = SchedulerEngine::new(EngineOptions::default());
        let mut cfg = boot(1);
        cfg.config_snapshot.pools[0].queue_wait_ms = 2_000;
        cfg.config_snapshot.pools[0].queue_max = 2;
        engine.bootstrap(cfg);
        if resume {
            let mut seed = request("A", "held", None);
            seed.request_id = "previous-turn".into();
            turn(&engine, seed, ReleaseOutcome::Ok).await;
        }
        let gate = Arc::new(tokio::sync::Notify::new());
        let events = broadcast::channel(8).0;
        let board = Arc::new(TestBoard {
            events: Some(events.clone()),
            hold_first_claim: Some(gate.clone()),
            ..Default::default()
        });
        engine.install_execution_board(board.clone()).unwrap();
        let mut first =
            Box::pin(engine.acquire(request("A", if resume { "held" } else { "first" }, None)));
        let mut next = request("A", "next", None);
        next.no_queue = false;
        let mut second = Box::pin(engine.acquire(next.clone()));
        for (index, fut) in [&mut first, &mut second].into_iter().enumerate() {
            let state = std::future::poll_fn(|cx| {
                std::task::Poll::Ready(std::future::Future::poll(fut.as_mut(), cx))
            })
            .await;
            assert!(
                state.is_pending(),
                "poll {index}, resume={resume}, cancel={cancel}, grants={}, got {state:?}",
                board.grants.load(Ordering::Relaxed)
            );
            assert_eq!(board.grants.load(Ordering::Relaxed), 1);
        }
        if cancel {
            // No Redis owner was published. There will be no release notification.
            drop(first);
        } else {
            gate.notify_one();
            let original = first.await.unwrap();
            assert!(
                std::future::poll_fn(|cx| {
                    std::task::Poll::Ready(
                        std::future::Future::poll(second.as_mut(), cx).is_pending(),
                    )
                })
                .await
            );
            assert_eq!(board.grants.load(Ordering::Relaxed), 1);
            assert!(
                engine
                    .release(ReleaseRequest {
                        lease_id: original.lease_id,
                        outcome: ReleaseOutcome::Ok,
                        ..Default::default()
                    })
                    .released
            );
            events.send(original.selected_node.node_key).unwrap();
        }
        let lease = tokio::time::timeout(std::time::Duration::from_millis(500), second)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(engine.acquire(next).await.unwrap().lease_id, lease.lease_id);
        assert_eq!(board.grants.load(Ordering::Relaxed), 2);
        assert!(
            engine
                .release(ReleaseRequest {
                    lease_id: lease.lease_id,
                    outcome: ReleaseOutcome::Ok,
                    ..Default::default()
                })
                .released
        );
        assert_eq!(
            board.releases.load(Ordering::Relaxed),
            if cancel { 1 } else { 2 }
        );
    }
}

#[tokio::test]
async fn independent_engines_recheck_shared_capacity_after_a_stale_wake() {
    let events = broadcast::channel(8).0;
    let board = Arc::new(TestBoard {
        events: Some(events.clone()),
        one_slot: true,
        ..Default::default()
    });
    let engines = [
        SchedulerEngine::new(EngineOptions::default()),
        SchedulerEngine::new(EngineOptions::default()),
    ];
    for engine in &engines {
        let mut cfg = boot(1);
        cfg.config_snapshot.pools[0].queue_wait_ms = 2_000;
        cfg.config_snapshot.pools[0].queue_max = 1;
        cfg.config_snapshot.nodes[0].capacity.max_concurrency = 1;
        engine.bootstrap(cfg);
        engine.install_execution_board(board.clone()).unwrap();
    }
    let a = engines[0].acquire(request("A", "a", None)).await.unwrap();
    let mut req = request("B", "b", None);
    req.no_queue = false;
    let mut waiter = Box::pin(engines[1].acquire(req.clone()));
    for _ in 0..2 {
        assert!(
            std::future::poll_fn(|cx| {
                std::task::Poll::Ready(std::future::Future::poll(waiter.as_mut(), cx).is_pending())
            })
            .await
        );
        assert_eq!(board.grants.load(Ordering::Relaxed), 1);
        events.send(a.selected_node.node_key.clone()).unwrap();
    }
    assert!(
        engines[0]
            .release(ReleaseRequest {
                lease_id: a.lease_id,
                outcome: ReleaseOutcome::Ok,
                ..Default::default()
            })
            .released
    );
    let b = tokio::time::timeout(std::time::Duration::from_millis(500), waiter)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(engines[1].acquire(req).await.unwrap().lease_id, b.lease_id);
    assert_eq!(board.grants.load(Ordering::Relaxed), 2);
    assert!(
        engines[1]
            .release(ReleaseRequest {
                lease_id: b.lease_id,
                outcome: ReleaseOutcome::Ok,
                ..Default::default()
            })
            .released
    );
    assert_eq!(board.releases.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn deferred_sticky_peer_does_not_contend_on_board_hints() {
    let engine = SchedulerEngine::new(EngineOptions::default());
    let mut cfg = two_vms(true, true);
    cfg.config_snapshot.pools[0].intra_tier_strategy = scheduler_proto::IntraTierStrategy::Fill;
    cfg.config_snapshot.pools[0].members[1].member_order = 2;
    for node in &mut cfg.config_snapshot.nodes {
        node.capacity.max_sessions = 1;
        node.capacity.max_primary_sessions = Some(1);
    }
    engine.bootstrap(cfg);
    let board = Arc::new(TestBoard::default());
    engine.install_execution_board(board.clone()).unwrap();
    let old = turn(&engine, codex_request("old", None), ReleaseOutcome::Ok).await;
    let peer = turn(&engine, codex_request("peer", None), ReleaseOutcome::Ok).await;
    assert_ne!(peer, old);
    // With both seats held, ranking cannot put a free seat first. Neither
    // deferral should read hints. Only the eviction pass checks its winner.
    board.hint_checks.lock().clear();
    let winner = turn(&engine, codex_request("new", None), ReleaseOutcome::Ok).await;
    assert_eq!(&*board.hint_checks.lock(), &[winner]);
    assert_eq!(board.grants.load(Ordering::Relaxed), 3);
}

#[tokio::test]
async fn concurrent_new_roots_use_free_peers_before_another_grant() {
    for cancel in [false, true] {
        let engine = SchedulerEngine::new(EngineOptions::default());
        let mut cfg = two_vms(false, true);
        cfg.config_snapshot.pools[0].intra_tier_strategy = scheduler_proto::IntraTierStrategy::Fill;
        cfg.config_snapshot.pools[0].members[1].member_order = 2;
        for node in &mut cfg.config_snapshot.nodes {
            node.capacity.max_concurrency = 5;
            node.capacity.max_sessions = 1;
            node.capacity.max_primary_sessions = Some(1);
        }
        engine.bootstrap(cfg);
        let gate = Arc::new(tokio::sync::Notify::new());
        let board = Arc::new(TestBoard {
            hold_first_claim: Some(gate.clone()),
            ..Default::default()
        });
        engine.install_execution_board(board.clone()).unwrap();
        let mut first = Box::pin(engine.acquire(request("A", "first", None)));
        assert!(
            std::future::poll_fn(|cx| {
                std::task::Poll::Ready(std::future::Future::poll(first.as_mut(), cx).is_pending())
            })
            .await
        );
        assert_eq!(board.grants.load(Ordering::Relaxed), 1);
        if cancel {
            drop(first);
            let next = turn(&engine, request("A", "next", None), ReleaseOutcome::Ok).await;
            assert_eq!(next.as_str(), "claude_vm:A");
            continue;
        }
        // The second Redis round trip returns first, as in the two-gateway capture.
        let second = engine.acquire(request("A", "second", None)).await.unwrap();
        gate.notify_one();
        let orig = first.await.unwrap();
        assert_ne!(orig.selected_node.node_key, second.selected_node.node_key);
        for lease in [orig, second] {
            engine.release(ReleaseRequest {
                lease_id: lease.lease_id,
                outcome: ReleaseOutcome::Ok,
                ..Default::default()
            });
        }
        assert_eq!(board.grants.load(Ordering::Relaxed), 2);
        assert_eq!(board.releases.load(Ordering::Relaxed), 2);
    }
}

#[tokio::test]
async fn replacement_in_flight_remains_visible_when_idle_seats_expire() {
    let clock = Arc::new(crate::ManualClock::new(1_800_000_000_000));
    let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    let mut cfg = two_vms(false, true);
    cfg.config_snapshot.pools[0].intra_tier_strategy = scheduler_proto::IntraTierStrategy::Fill;
    cfg.config_snapshot.pools[0].members[1].member_order = 2;
    for node in &mut cfg.config_snapshot.nodes {
        node.capacity.max_concurrency = 5;
        node.capacity.max_sessions = 1;
        node.capacity.max_primary_sessions = Some(1);
    }
    engine.bootstrap(cfg);
    for sid in ["held-a", "held-b"] {
        turn(&engine, request("A", sid, None), ReleaseOutcome::Ok).await;
        clock.advance_ms(1);
    }
    let gate = Arc::new(tokio::sync::Notify::new());
    let board = Arc::new(TestBoard {
        hold_first_claim: Some(gate.clone()),
        hold_second_claim: Some(gate.clone()),
        ..Default::default()
    });
    engine.install_execution_board(board.clone()).unwrap();
    let mut replacement = Box::pin(engine.acquire(request("A", "replacement", None)));
    let mut fresh = Box::pin(engine.acquire(request("A", "fresh", None)));
    // Both claims are outstanding. The replacement binds before the free pass
    // returns, even though the idle seats expired between the two claims.
    for (index, fut) in [&mut replacement, &mut fresh].into_iter().enumerate() {
        assert!(
            std::future::poll_fn(|cx| {
                std::task::Poll::Ready(std::future::Future::poll(fut.as_mut(), cx).is_pending())
            })
            .await
        );
        assert_eq!(board.grants.load(Ordering::Relaxed), index + 1);
        if index == 0 {
            clock.advance_ms(120_000);
        }
    }
    gate.notify_waiters();
    let first = replacement.await.unwrap();
    let second = fresh.await.unwrap();
    assert_ne!(first.selected_node.node_key, second.selected_node.node_key);
    for lease in [first, second] {
        engine.release(ReleaseRequest {
            lease_id: lease.lease_id,
            outcome: ReleaseOutcome::Ok,
            ..Default::default()
        });
    }
    assert_eq!(board.grants.load(Ordering::Relaxed), 2);
    assert_eq!(board.releases.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn earlier_idle_peer_cannot_displace_a_grant_on_the_eviction_pass() {
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let mut cfg = two_vms(true, true);
    cfg.config_snapshot.pools[0].intra_tier_strategy = scheduler_proto::IntraTierStrategy::Fill;
    cfg.config_snapshot.pools[0].members[1].member_order = 2;
    for node in &mut cfg.config_snapshot.nodes {
        node.capacity.max_sessions = 1;
        node.capacity.max_primary_sessions = Some(1);
    }
    let second = cfg.config_snapshot.nodes[1].node_key.clone();
    engine.bootstrap(cfg);
    let first = turn(&engine, codex_request("old", None), ReleaseOutcome::Ok).await;
    assert_ne!(first, second);
    let weak = Arc::downgrade(&engine);
    let target = second.clone();
    let board = Arc::new(TestBoard {
        one_slot: true,
        on_first: Some(Box::new(move || {
            let engine = weak.upgrade().unwrap();
            let rt = engine.get_or_ensure_node_state(&target);
            let key = ScopedSessionKey::for_api_key("p", ModelFamily::Openai, "A", "raced");
            let mut state = rt.inner.lock();
            state.upsert_held_seat(key, true, engine.now_ms(), 60_000);
            state.sync_fast(&rt.fast);
        })),
        ..Default::default()
    });
    engine.install_execution_board(board.clone()).unwrap();
    let winner = turn(&engine, codex_request("fresh", None), ReleaseOutcome::Ok).await;
    assert_eq!(winner, second);
    assert_eq!(board.grants.load(Ordering::Relaxed), 1);
    assert_eq!(board.releases.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn idle_seat_appearing_during_claim_reuses_the_free_pass_permit() {
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let mut cfg = two_vms(false, true);
    cfg.config_snapshot.pools[0].members.truncate(1);
    cfg.config_snapshot.nodes[0].capacity.max_sessions = 1;
    cfg.config_snapshot.nodes[0].capacity.max_primary_sessions = Some(1);
    let node = cfg.config_snapshot.nodes[0].node_key.clone();
    engine.bootstrap(cfg);
    let weak = Arc::downgrade(&engine);
    let board = Arc::new(TestBoard {
        one_slot: true,
        on_first: Some(Box::new(move || {
            let engine = weak.upgrade().unwrap();
            let rt = engine.get_or_ensure_node_state(&node);
            let old = ScopedSessionKey::for_api_key("p", ModelFamily::Claude, "A", "old");
            let now = engine.now_ms();
            let mut state = rt.inner.lock();
            state.upsert_held_seat(old, true, now, 60_000);
            state.sync_fast(&rt.fast);
        })),
        ..Default::default()
    });
    engine.install_execution_board(board.clone()).unwrap();
    turn(&engine, request("A", "next", None), ReleaseOutcome::Ok).await;
    assert_eq!(board.grants.load(Ordering::Relaxed), 1);
    assert_eq!(board.releases.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn idle_seat_needs_only_one_grant_for_replacement() {
    for primary_only in [false, true] {
        let engine = SchedulerEngine::new(EngineOptions::default());
        let mut cfg = boot(1);
        if primary_only {
            cfg.config_snapshot.nodes[0].capacity.max_sessions = 0;
        } else {
            cfg.config_snapshot.nodes[0].capacity.max_primary_sessions = None;
        }
        engine.bootstrap(cfg);
        let board = Arc::new(TestBoard::default());
        engine.install_execution_board(board.clone()).unwrap();
        for (i, sid) in ["old", "new", "new", "next"].iter().enumerate() {
            let mut req = request("A", sid, None);
            req.request_id = format!("turn-{i}").into();
            turn(&engine, req, ReleaseOutcome::Ok).await;
            assert_eq!(engine.live_snapshot().nodes[0].held_sessions, Some(0));
            assert_eq!(board.grants.load(Ordering::Relaxed), i + 1);
            assert_eq!(board.releases.load(Ordering::Relaxed), i + 1);
        }
    }
}

#[tokio::test]
async fn replan_fences_a_removed_and_recreated_node_even_with_identical_capacity() {
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let cfg = boot(1);
    let original = cfg.config_snapshot.clone();
    engine.bootstrap(cfg);
    let weak = Arc::downgrade(&engine);
    let board = Arc::new(TestBoard {
        one_slot: true,
        on_first: Some(Box::new(move || {
            for version in [2, 3] {
                let mut next = original.clone();
                next.config_version = version;
                if version == 2 {
                    next.nodes.clear();
                    next.pools[0].members.clear();
                }
                assert!(
                    weak.upgrade()
                        .unwrap()
                        .sync_config(scheduler_proto::ConfigSyncRequest {
                            config_version: version,
                            config_snapshot: next,
                        })
                        .applied
                );
            }
        })),
        ..Default::default()
    });
    engine.install_execution_board(board.clone()).unwrap();
    let mut req = request("A", "new", None);
    req.no_queue = true;
    assert!(engine.acquire(req).await.is_err());
    assert_eq!(board.grants.load(Ordering::Relaxed), 1);
    assert_eq!(board.releases.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn refresh_during_claim_reuses_only_a_still_authorized_seat() {
    for revoked in [false, true] {
        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        let mut cfg = two_vms(false, true);
        cfg.config_snapshot.pools[0].members.truncate(1);
        let mut next = cfg.config_snapshot.clone();
        engine.bootstrap(cfg);
        next.config_version = 2;
        if revoked {
            next.pools[0].members[0].enabled = false;
        }
        let weak = Arc::downgrade(&engine);
        let board = Arc::new(TestBoard {
            one_slot: true,
            on_first: Some(Box::new(move || {
                assert!(
                    weak.upgrade()
                        .unwrap()
                        .sync_config(scheduler_proto::ConfigSyncRequest {
                            config_version: 2,
                            config_snapshot: next.clone(),
                        })
                        .applied
                );
            })),
            ..Default::default()
        });
        engine.install_execution_board(board.clone()).unwrap();
        let mut req = request("A", "new", None);
        req.no_queue = true;
        let result = engine.acquire(req).await;
        if revoked {
            assert!(result.is_err());
        } else {
            let acquired = result.unwrap();
            assert_eq!(acquired.explain.config_version, 2);
            assert_eq!(board.releases.load(Ordering::Relaxed), 0);
            engine.release(ReleaseRequest {
                lease_id: acquired.lease_id,
                outcome: ReleaseOutcome::Ok,
                ..Default::default()
            });
        }
        assert_eq!(board.grants.load(Ordering::Relaxed), 1);
        assert_eq!(board.releases.load(Ordering::Relaxed), 1);
    }
}

#[tokio::test]
async fn config_change_during_claim_replans_before_waiting() {
    check_replan(false, false).await;
}

#[tokio::test]
async fn capacity_shrink_does_not_reuse_a_larger_authorization() {
    check_replan(false, true).await;
}

#[tokio::test]
async fn failed_release_cannot_retry_on_a_fresh_snapshot() {
    check_replan(true, false).await;
    check_replan(true, true).await;
}

async fn check_replan(fail: bool, shrink: bool) {
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let mut cfg = two_vms(false, true);
    let mut next = cfg.config_snapshot.clone();
    cfg.config_snapshot.pools[0].members.truncate(1);
    if shrink {
        cfg.config_snapshot.nodes[0].capacity.max_concurrency = 2;
        next.pools[0].members.truncate(1);
    } else {
        next.pools[0].members.remove(0);
    }
    engine.bootstrap(cfg);
    next.config_version = 2;
    let weak = Arc::downgrade(&engine);
    let ack = Arc::new(tokio::sync::Notify::new());
    let board = Arc::new(TestBoard {
        ack: Some(ack.clone()),
        fail,
        on_first: Some(Box::new(move || {
            weak.upgrade()
                .unwrap()
                .sync_config(scheduler_proto::ConfigSyncRequest {
                    config_version: 2,
                    config_snapshot: next.clone(),
                });
        })),
        ..Default::default()
    });
    engine.install_execution_board(board.clone()).unwrap();
    let mut req = request("A", "new", None);
    req.no_queue = false;
    let mut acquire = Box::pin(engine.acquire(req));
    assert!(
        std::future::poll_fn(|cx| {
            std::task::Poll::Ready(std::future::Future::poll(acquire.as_mut(), cx).is_pending())
        })
        .await
    );
    assert_eq!(board.grants.load(Ordering::Relaxed), 1);
    assert_eq!(board.releases.load(Ordering::Relaxed), 0);
    ack.notify_one();
    let result = tokio::time::timeout(std::time::Duration::from_secs(2), acquire)
        .await
        .unwrap();
    if fail {
        assert!(result.is_err());
        assert_eq!(board.grants.load(Ordering::Relaxed), 1);
        return;
    }
    let acquired = result.expect("fresh snapshot can serve");
    assert_eq!(acquired.explain.config_version, 2);
    assert_eq!(board.grants.load(Ordering::Relaxed), 2);
    assert_eq!(board.releases.load(Ordering::Relaxed), 1);
    engine.release(ReleaseRequest {
        lease_id: acquired.lease_id,
        outcome: ReleaseOutcome::Ok,
        ..Default::default()
    });
    assert_eq!(board.releases.load(Ordering::Relaxed), 2);
}
