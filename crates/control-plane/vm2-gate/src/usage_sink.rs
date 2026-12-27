//! The JEV usage writer the gate's [`JevClient`](vm2_review::jev::client::JevClient) records into:
//! `gateway_store::vm2_risk_repo::jev_usage::JevUsageRepo` (single CTE statement reusing
//! `GatewayStore`'s PG18 pool and preserving upstream `jev_usage_totals(period)` primary key).
//!
//! `record` never blocks the request path: events go to a bounded queue and one background task
//! writes them in batches; a full queue drops the row and increments the drop counter.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use gateway_store::vm2_risk_repo::jev_usage::{JevUsageEvent, JevUsageRepo};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout, timeout_at};
use vm2_review::jev::usage::{JevUsageEvent as ReviewEvent, JevUsageSink};

/// `vm2-review` event -> `gateway-store` row (same 16 columns).
pub fn store_event(e: &ReviewEvent) -> JevUsageEvent {
    JevUsageEvent {
        id: e.id.clone(),
        created_at: e.created_at.clone(),
        request_id: e.request_id.clone(),
        provider: e.provider.clone(),
        model: e.model.clone(),
        key_fingerprint: e.key_fingerprint.clone(),
        phase: e.phase.clone(),
        http_status: e.http_status,
        outcome: e.outcome.clone(),
        duration_ms: e.duration_ms,
        input_tokens: e.input_tokens,
        output_tokens: e.output_tokens,
        estimated_cost_nano_usd: e.estimated_cost_nano_usd,
        input_nano_usd_per_token: e.input_nano_usd_per_token,
        output_nano_usd_per_token: e.output_nano_usd_per_token,
        pricing_basis: e.pricing_basis.clone(),
    }
}

/// How long a batch collects after its first event.
const BATCH_WINDOW: Duration = Duration::from_millis(200);
/// 10,000 events/s fill 2,000 per window. Twice that keeps up while a write takes as long as the
/// window itself.
const BATCH_MAX: usize = 4_096;

/// Queued writer over [`JevUsageRepo`].
pub struct StoreUsageSink {
    tx: mpsc::Sender<ReviewEvent>,
    dropped: Arc<AtomicU64>,
    failed: Arc<AtomicU64>,
}

/// The background task behind a [`StoreUsageSink`].
pub struct UsageWriter {
    stop: oneshot::Sender<()>,
    handle: JoinHandle<()>,
}

impl UsageWriter {
    /// Refuse new events, write the queued ones and wait for that up to `limit`. `false`: the
    /// writer did not get through the queue.
    pub async fn drain(mut self, limit: Duration) -> bool {
        let _ = self.stop.send(());
        let done = matches!(timeout(limit, &mut self.handle).await, Ok(Ok(())));
        self.handle.abort();
        done
    }

    /// Stop now; queued events are lost.
    pub fn abort(self) {
        self.handle.abort();
    }
}

async fn write_batches(
    repo: JevUsageRepo,
    mut rx: mpsc::Receiver<ReviewEvent>,
    mut stop: oneshot::Receiver<()>,
    failed: Arc<AtomicU64>,
) {
    let mut open = true;
    let mut batch = Vec::new();
    loop {
        // A closed queue still hands out what it holds, then answers 0.
        tokio::select! {
            biased;
            _ = &mut stop, if open => {
                open = false;
                rx.close();
                continue;
            }
            n = rx.recv_many(&mut batch, BATCH_MAX) => {
                if n == 0 {
                    return;
                }
            }
        }
        let deadline = Instant::now() + BATCH_WINDOW;
        while open && batch.len() < BATCH_MAX {
            let room = BATCH_MAX - batch.len();
            tokio::select! {
                biased;
                _ = &mut stop => {
                    open = false;
                    rx.close();
                }
                n = timeout_at(deadline, rx.recv_many(&mut batch, room)) => {
                    if !matches!(n, Ok(1..)) {
                        break;
                    }
                }
            }
        }
        let rows: Vec<JevUsageEvent> = batch.drain(..).map(|e| store_event(&e)).collect();
        let lost = repo.record_batch(&rows).await;
        failed.fetch_add(lost as u64, Ordering::Relaxed);
    }
}

impl StoreUsageSink {
    /// Start the writer task on the current runtime.
    pub fn spawn(repo: JevUsageRepo, capacity: usize) -> (Self, UsageWriter) {
        let (tx, rx) = mpsc::channel::<ReviewEvent>(capacity.max(1));
        let (stop, stopped) = oneshot::channel();
        let failed = Arc::new(AtomicU64::new(0));
        let handle = tokio::spawn(write_batches(repo, rx, stopped, failed.clone()));
        (
            Self {
                tx,
                dropped: Arc::new(AtomicU64::new(0)),
                failed,
            },
            UsageWriter { stop, handle },
        )
    }

    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

impl JevUsageSink for StoreUsageSink {
    fn record(&self, event: ReviewEvent) -> Result<(), String> {
        self.tx.try_send(event).map_err(|e| {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            e.to_string()
        })
    }

    fn failed(&self) -> u64 {
        self.failed.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gateway_store::vm2_risk_repo::Vm2RiskStore;
    use gateway_store::{GatewayCache, GatewayCacheConfig, StoreDatabase, build_pg_pool};
    use vm2_review::jev::alert::FailureWatch;
    use vm2_review::jev::usage::{AttemptUsage, UsageRecorder};

    fn event(id: usize) -> ReviewEvent {
        ReviewEvent {
            id: id.to_string(),
            created_at: "2026-12-27T00:00:00.000Z".into(),
            request_id: String::new(),
            provider: "custom".into(),
            model: "judge".into(),
            key_fingerprint: String::new(),
            phase: "primary".into(),
            http_status: Some(200),
            outcome: "success".into(),
            duration_ms: 1,
            input_tokens: None,
            output_tokens: None,
            estimated_cost_nano_usd: None,
            input_nano_usd_per_token: None,
            output_nano_usd_per_token: None,
            pricing_basis: "unknown".into(),
        }
    }

    fn attempt() -> AttemptUsage {
        AttemptUsage {
            created_at: "2026-12-27T00:00:00.000Z".into(),
            request_id: None,
            provider: "jev".into(),
            model: vm2_jscompat::string::w("judge"),
            key_fingerprint: String::new(),
            phase: "primary",
            official_typesafe: false,
            http_status: Some(200.0),
            outcome: "success",
            duration_ms: 1.0,
            usage: None,
            response_model: None,
        }
    }

    /// With no database behind it every event the writer takes counts as failed, which shows how
    /// many it took. The panel's error count has to include them, and each refused event once.
    #[tokio::test]
    async fn drain_empties_the_queue_and_refuses_later_events() {
        let pool = build_pg_pool("postgresql://vm2api:test@127.0.0.1:1/vm2api", 2).unwrap();
        let store = Vm2RiskStore::new(
            StoreDatabase::Postgres(pool),
            Arc::new(GatewayCache::new(GatewayCacheConfig::default())),
        );
        let queued = BATCH_MAX * 2 + 1;
        let (sink, writer) = StoreUsageSink::spawn(store.jev_usage(), queued);
        let sink = Arc::new(sink);
        let recorder = UsageRecorder::new(sink.clone(), FailureWatch::new());
        for id in 0..queued {
            sink.record(event(id)).unwrap();
        }
        recorder.record(&attempt(), 0);
        assert_eq!(recorder.storage_errors(), 1, "a full queue drops");
        assert!(writer.drain(Duration::from_secs(20)).await);
        assert_eq!(sink.failed(), queued as u64);
        recorder.record(&attempt(), 0);
        assert_eq!(sink.dropped(), 2);
        assert_eq!(recorder.storage_errors(), queued as u64 + 2);
    }
}
