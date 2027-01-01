//! Non-blocking bounded queue; full queue drops the event and increments the drop counter.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use gateway_store::vm2_risk_repo::jev_usage::{JevUsageEvent, JevUsageRepo};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout, timeout_at};
use vm2_review::jev::usage::{
    JevUsageEvent as ReviewEvent, JevUsageSink, ProbeAttempt, ProbeFuture, ProbeReceipt,
};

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

const BATCH_WINDOW: Duration = Duration::from_millis(200);
const BATCH_MAX: usize = 4_096;

pub struct StoreUsageSink {
    repo: JevUsageRepo,
    tx: mpsc::Sender<ReviewEvent>,
    dropped: Arc<AtomicU64>,
    failed: Arc<AtomicU64>,
}

pub struct UsageWriter {
    stop: oneshot::Sender<()>,
    handle: JoinHandle<()>,
}

impl UsageWriter {
    pub async fn drain(mut self, limit: Duration) -> bool {
        let _ = self.stop.send(());
        let done = matches!(timeout(limit, &mut self.handle).await, Ok(Ok(())));
        self.handle.abort();
        done
    }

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
    pub fn spawn(repo: JevUsageRepo, capacity: usize) -> (Self, UsageWriter) {
        let (tx, rx) = mpsc::channel::<ReviewEvent>(capacity.max(1));
        let (stop, stopped) = oneshot::channel();
        let failed = Arc::new(AtomicU64::new(0));
        let handle = tokio::spawn(write_batches(repo.clone(), rx, stopped, failed.clone()));
        (
            Self {
                repo,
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
    fn probe_once<'a>(
        &'a self,
        fingerprint: &'a str,
        scope: &'a str,
        since: &'a str,
        attempt: ProbeAttempt<'a>,
    ) -> ProbeFuture<'a> {
        Box::pin(async move {
            let event = self
                .repo
                .probe_once(fingerprint, scope, since, async {
                    attempt.await.as_ref().map(store_event)
                })
                .await
                .map_err(|_| {
                    self.failed.fetch_add(1, Ordering::Relaxed);
                    "JEV probe coordination failed".to_owned()
                })?;
            Ok(event.map(|e| ProbeReceipt {
                created_at: e.created_at,
                duration_ms: e.duration_ms,
                success: e.outcome == "success",
                status: e.http_status,
                request_id: e.request_id,
            }))
        })
    }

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
