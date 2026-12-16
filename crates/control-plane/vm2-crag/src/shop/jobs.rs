//! The shop's leader-only polling loops (server.mjs:3475-3510) as vm2-jobs tasks, with Node's
//! cadence: activation every 2 s (only while auto-activation is on) and order expiry every 60 s
//! (CRAG and Gemini shops), each first run immediately. One order per tick, single-flight (a tick
//! during a run is dropped, as Node's `processing` / `expiring` flags do), and the activation
//! lease (120 s) bounds a run. Catalog warm-up and the host-subscription expiry refresh are no
//! longer scheduled automatically.

use super::ShopService;
use std::sync::Arc;
use std::time::Duration;
use vm2_jobs::{JobCtx, JobFuture, JobOutcome, JobRunner, JobSpec};

pub const ACTIVATION_EVERY: Duration = Duration::from_secs(2);
pub const EXPIRY_EVERY: Duration = Duration::from_secs(60);

/// Register the shop loops. `gemini` is the Gemini shop (order expiry only).
pub fn register(
    runner: &Arc<JobRunner>,
    crag: Arc<ShopService>,
    gemini: Option<Arc<ShopService>>,
    crs_mock: bool,
) {
    if crag.config().activation_enabled && !crs_mock {
        let shop = Arc::clone(&crag);
        runner.register(
            JobSpec::leader("crag_shop_activation", ACTIVATION_EVERY)
                .initial_delay(Duration::ZERO)
                .timeout(Duration::from_secs(super::ACTIVATION_LEASE as u64 + 30)),
            move |_ctx: JobCtx| -> JobFuture {
                let shop = Arc::clone(&shop);
                Box::pin(async move {
                    shop.poll_activation().await.map_err(|e| {
                        tracing::warn!(target: "crag-shop", code = %e.code, "activation polling deferred");
                        e.code
                    })?;
                    Ok(JobOutcome::Done)
                })
            },
        );
    }
    let shops: Vec<Arc<ShopService>> = std::iter::once(crag).chain(gemini).collect();
    runner.register(
        JobSpec::leader("crag_shop_order_expiry", EXPIRY_EVERY)
            .initial_delay(Duration::ZERO)
            .timeout(Duration::from_secs(55)),
        move |_ctx: JobCtx| -> JobFuture {
            let shops = shops.clone();
            Box::pin(async move {
                // Both shops each tick; one failing does not skip the other (Node fires both).
                let mut failed = None;
                for s in &shops {
                    if let Err(e) = s.poll_order_expiry().await {
                        tracing::warn!(target: "crag-shop", code = %e.code, "order expiry deferred");
                        failed = Some(e.code);
                    }
                }
                match failed {
                    Some(c) => Err(c),
                    None => Ok(JobOutcome::Done),
                }
            })
        },
    );
}
