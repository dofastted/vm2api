//! The shop's leader-only polling loops (server.mjs:3475-3510) as vm2-jobs tasks, with Node's
//! cadence: activation every 2 s (only while auto-activation is on), order expiry every 60 s
//! (CRAG and Gemini shops), catalog warm-up every 5 minutes (not under `KIN_CRS_MOCK=1`), each
//! first run immediately. One order per tick, single-flight (a tick during a run is dropped, as
//! Node's `processing` / `expiring` flags do), and the activation lease (120 s) bounds a run.
//! The host-subscription expiry refresh (15 s, `refreshExpiredEntitlement`) is registered here
//! too because Node starts it in the same block.

use super::ShopService;
use std::sync::Arc;
use std::time::Duration;
use vm2_jobs::{JobCtx, JobFuture, JobOutcome, JobRunner, JobSpec};

pub const ACTIVATION_EVERY: Duration = Duration::from_secs(2);
pub const EXPIRY_EVERY: Duration = Duration::from_secs(60);
pub const WARM_EVERY: Duration = Duration::from_secs(5 * 60);
pub const SUBSCRIPTION_REFRESH_EVERY: Duration = Duration::from_secs(15);

/// Register the shop loops. `gemini` is the Gemini shop (expiry + warm only).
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
    let shops: Vec<Arc<ShopService>> = std::iter::once(Arc::clone(&crag))
        .chain(gemini.clone())
        .collect();
    {
        let shops = shops.clone();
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
    if !crs_mock {
        runner.register(
            JobSpec::leader("crag_shop_catalog_warm", WARM_EVERY)
                .initial_delay(Duration::ZERO)
                .timeout(Duration::from_secs(60)),
            move |_ctx: JobCtx| -> JobFuture {
                let shops = shops.clone();
                Box::pin(async move {
                    for s in &shops {
                        s.warm_plans().await;
                    }
                    Ok(JobOutcome::Done)
                })
            },
        );
    }
}

/// `setInterval(refresh, 15_000)` of `cragSubscription.refreshExpiredEntitlement()`.
pub fn register_subscription_refresh(
    runner: &Arc<JobRunner>,
    sub: Arc<crate::subscription::HostSubscription>,
) {
    runner.register(
        JobSpec::leader("crag_subscription_expiry_refresh", SUBSCRIPTION_REFRESH_EVERY)
            .initial_delay(Duration::ZERO)
            .timeout(Duration::from_secs(30)),
        move |_ctx: JobCtx| -> JobFuture {
            let sub = Arc::clone(&sub);
            Box::pin(async move {
                if let Err(e) = sub.refresh_expired_entitlement(false).await {
                    tracing::warn!(target: "crag-subscription", code = %e.code, "expired quota refresh deferred");
                    return Err(e.code);
                }
                Ok(JobOutcome::Done)
            })
        },
    );
}
