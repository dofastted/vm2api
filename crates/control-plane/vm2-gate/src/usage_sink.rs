//! The JEV usage writer the gate's [`JevClient`](vm2_review::jev::client::JevClient) records into:
//! `gateway_store::vm2_risk_repo::jev_usage::JevUsageRepo` (single CTE statement reusing
//! `GatewayStore`'s PG18 pool and preserving upstream `jev_usage_totals(period)` primary key).
//!
//! `record` never blocks the request path: events go to a bounded queue and one background task
//! writes them in order; a full queue drops the row and increments the drop counter.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use gateway_store::vm2_risk_repo::jev_usage::{JevUsageEvent, JevUsageRepo};
use tokio::sync::mpsc;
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

/// Queued writer over [`JevUsageRepo`].
pub struct StoreUsageSink {
    tx: mpsc::Sender<ReviewEvent>,
    dropped: Arc<AtomicU64>,
    failed: Arc<AtomicU64>,
}

impl StoreUsageSink {
    /// Start the writer task on the current runtime.
    pub fn spawn(repo: JevUsageRepo, capacity: usize) -> (Self, tokio::task::JoinHandle<()>) {
        let (tx, mut rx) = mpsc::channel::<ReviewEvent>(capacity.max(1));
        let failed = Arc::new(AtomicU64::new(0));
        let f = failed.clone();
        let handle = tokio::spawn(async move {
            while let Some(e) = rx.recv().await {
                if repo.record(&store_event(&e)).await.is_err() {
                    f.fetch_add(1, Ordering::Relaxed);
                }
            }
        });
        (
            Self {
                tx,
                dropped: Arc::new(AtomicU64::new(0)),
                failed,
            },
            handle,
        )
    }

    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub fn failed(&self) -> u64 {
        self.failed.load(Ordering::Relaxed)
    }
}

impl JevUsageSink for StoreUsageSink {
    fn record(&self, event: ReviewEvent) -> Result<(), String> {
        self.tx.try_send(event).map_err(|e| {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            e.to_string()
        })
    }
}
