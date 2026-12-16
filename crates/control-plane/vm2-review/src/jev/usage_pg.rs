//! PostgreSQL persistence of judge usage: one transaction per event (insert into
//! `jev_usage_events` with `phase` + `'all'` and Asia/Shanghai day rollups merged into
//! `jev_usage_totals` on its upstream `(period)` primary key) and, at most once a minute,
//! the two bounded prunes.
//!
//! [`PgUsageSink`] implements [`JevUsageSink`] without blocking the request path: rows go to a
//! bounded channel and one task writes them in order. A full channel drops the row and counts a
//! storage error.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use tokio::sync::mpsc;
use tokio_postgres::GenericClient;
use vm2_jscompat::time::iso_millis;

use super::usage::{JevUsageEvent, JevUsageSink, UsageTotals, shanghai_usage_day};

/// `INSERT INTO jev_usage_events (${FIELDS}) VALUES (?…)` after sql-compat.
pub const INSERT_EVENT_SQL: &str = "INSERT INTO jev_usage_events (id,created_at,request_id,provider,model,key_fingerprint,phase,http_status,outcome,duration_ms,input_tokens,output_tokens,estimated_cost_nano_usd,input_nano_usd_per_token,output_nano_usd_per_token,pricing_basis) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16)";

/// Upsert totals strictly keyed by upstream `jev_usage_totals(period)` PK (user decision A2).
pub const UPSERT_TOTALS_SQL: &str = "INSERT INTO jev_usage_totals (period,requests,successful,input_tokens,output_tokens,unknown_usage_requests,estimated_cost_nano_usd,unknown_cost_requests) VALUES ($1,$2,$3,$4,$5,$6,$7,$8)\n      ON CONFLICT (period) DO UPDATE SET requests=jev_usage_totals.requests+excluded.requests,successful=jev_usage_totals.successful+excluded.successful,input_tokens=jev_usage_totals.input_tokens+excluded.input_tokens,output_tokens=jev_usage_totals.output_tokens+excluded.output_tokens,unknown_usage_requests=jev_usage_totals.unknown_usage_requests+excluded.unknown_usage_requests,estimated_cost_nano_usd=jev_usage_totals.estimated_cost_nano_usd+excluded.estimated_cost_nano_usd,unknown_cost_requests=jev_usage_totals.unknown_cost_requests+excluded.unknown_cost_requests";

pub const PRUNE_EVENTS_SQL: &str = "DELETE FROM jev_usage_events WHERE id IN (SELECT id FROM jev_usage_events WHERE created_at < $1 ORDER BY created_at,id LIMIT 500)";

pub const PRUNE_TOTALS_SQL: &str = "DELETE FROM jev_usage_totals WHERE period IN (SELECT period FROM jev_usage_totals WHERE period <> 'all' AND period < $1 LIMIT 32)";

const PRUNE_EVERY_MS: i64 = 60_000;

fn totals_params(t: &UsageTotals) -> [i64; 7] {
    [
        t.requests,
        t.successful,
        t.input_tokens,
        t.output_tokens,
        t.unknown_usage_requests,
        t.estimated_cost_nano_usd,
        t.unknown_cost_requests,
    ]
}

async fn upsert<C: GenericClient>(
    c: &C,
    period: &str,
    t: &UsageTotals,
) -> Result<(), tokio_postgres::Error> {
    let a = totals_params(t);
    c.execute(
        UPSERT_TOTALS_SQL,
        &[&period, &a[0], &a[1], &a[2], &a[3], &a[4], &a[5], &a[6]],
    )
    .await
    .map(|_| ())
}

/// One `record(event)` transaction: the event row and both totals rows (`'all'` and the
/// Asia/Shanghai day of `created_at`, which `normalize_jev_usage` always makes a valid ISO time).
pub async fn record_event(
    client: &mut tokio_postgres::Client,
    e: &JevUsageEvent,
) -> Result<(), tokio_postgres::Error> {
    let amounts = UsageTotals::of_event(e);
    let day = shanghai_usage_day(&e.created_at).unwrap_or_default();
    let tx = client.transaction().await?;
    tx.execute(
        INSERT_EVENT_SQL,
        &[
            &e.id,
            &e.created_at,
            &e.request_id,
            &e.provider,
            &e.model,
            &e.key_fingerprint,
            &e.phase,
            &e.http_status,
            &e.outcome,
            &e.duration_ms,
            &e.input_tokens,
            &e.output_tokens,
            &e.estimated_cost_nano_usd,
            &e.input_nano_usd_per_token,
            &e.output_nano_usd_per_token,
            &e.pricing_basis,
        ],
    )
    .await?;
    upsert(&tx, "all", &amounts).await?;
    if !day.is_empty() && day != "all" {
        upsert(&tx, &day, &amounts).await?;
    }
    tx.commit().await
}

/// The two bounded deletes (events older than 30 days, day rows older than 90 days).
pub async fn prune<C: GenericClient>(
    c: &C,
    now_ms: i64,
) -> Result<(u64, u64), tokio_postgres::Error> {
    let cutoff = iso_millis((now_ms - 30 * 86_400_000) as f64).unwrap_or_default();
    let a = c.execute(PRUNE_EVENTS_SQL, &[&cutoff]).await?;
    let day =
        shanghai_usage_day(&iso_millis((now_ms - 90 * 86_400_000) as f64).unwrap_or_default())
            .unwrap_or_default();
    let b = c.execute(PRUNE_TOTALS_SQL, &[&day]).await?;
    Ok((a, b))
}

/// Opens a connection for the writer (the store's log pool in vm2d).
pub type Connect = Arc<
    dyn Fn() -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<tokio_postgres::Client, String>> + Send>,
        > + Send
        + Sync,
>;

/// Writes rows through one background task, in order.
pub struct PgUsageSink {
    tx: mpsc::Sender<JevUsageEvent>,
    dropped: Arc<AtomicU64>,
    failed: Arc<AtomicU64>,
}

impl PgUsageSink {
    /// Start the writer. `now_ms` is the prune clock; `capacity` bounds the queue.
    pub fn spawn(
        connect: Connect,
        now_ms: Arc<dyn Fn() -> i64 + Send + Sync>,
        capacity: usize,
    ) -> (Self, tokio::task::JoinHandle<()>) {
        let (tx, mut rx) = mpsc::channel::<JevUsageEvent>(capacity.max(1));
        let failed = Arc::new(AtomicU64::new(0));
        let failed_w = failed.clone();
        let handle = tokio::spawn(async move {
            let mut client: Option<tokio_postgres::Client> = None;
            let mut next_prune_at: i64 = 0;
            while let Some(event) = rx.recv().await {
                if client
                    .as_ref()
                    .is_none_or(tokio_postgres::Client::is_closed)
                {
                    client = connect().await.ok();
                }
                let Some(c) = client.as_mut() else {
                    failed_w.fetch_add(1, Ordering::Relaxed);
                    continue;
                };
                if record_event(c, &event).await.is_err() {
                    failed_w.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                let now = now_ms();
                if now >= next_prune_at {
                    next_prune_at = now + PRUNE_EVERY_MS;
                    if prune(&*c, now).await.is_err() {
                        failed_w.fetch_add(1, Ordering::Relaxed);
                    }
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

    /// Rows dropped because the queue was full.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Rows whose write failed.
    pub fn failed(&self) -> u64 {
        self.failed.load(Ordering::Relaxed)
    }
}

impl JevUsageSink for PgUsageSink {
    fn record(&self, event: JevUsageEvent) -> Result<(), String> {
        self.tx.try_send(event).map_err(|e| {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            e.to_string()
        })
    }
}
