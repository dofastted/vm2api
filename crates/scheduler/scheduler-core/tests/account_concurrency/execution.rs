//! Cross-process grants must follow the same lifecycle as the per-account cap.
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
}
impl ExecutionBoard for Board {
    fn claim<'a>(&'a self, _node: &'a NodeKey, capacity: u32) -> Claim<'a> {
        assert_eq!(capacity, 2);
        self.claims.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {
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
