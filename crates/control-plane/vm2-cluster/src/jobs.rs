//! Background loops of the cluster manager on vm2-jobs (Node: `setInterval` in
//! `ClusterManager.start()`): node health every 30 s and the KSG1 direct-link probe every 5 s.
//! Both run on every role (Node's manager runs them wherever it is started; the standby only
//! prewarms links): health only reads, the probe only pings the gate.

use std::sync::Arc;
use std::time::Duration;

use vm2_jobs::{JobCtx, JobFuture, JobOutcome, JobRunner, JobSpec};

use crate::manager::{
    ClusterManager, DIRECT_PROBE_INTERVAL_MS, HEALTH_DEADLINE_MS, HEALTH_INTERVAL_MS,
};

pub fn register(runner: &Arc<JobRunner>, mgr: Arc<ClusterManager>) {
    let m = mgr.clone();
    runner.register(
        JobSpec::any_role(
            "cluster_node_health",
            Duration::from_millis(HEALTH_INTERVAL_MS),
        )
        .timeout(Duration::from_millis(HEALTH_DEADLINE_MS + 5_000)),
        move |_ctx: JobCtx| -> JobFuture {
            let m = m.clone();
            Box::pin(async move {
                m.health_tick().await;
                Ok(JobOutcome::Done)
            })
        },
    );
    runner.register(
        JobSpec::any_role(
            "cluster_direct_probe",
            Duration::from_millis(DIRECT_PROBE_INTERVAL_MS),
        )
        .initial_delay(Duration::ZERO)
        .timeout(Duration::from_millis(DIRECT_PROBE_INTERVAL_MS)),
        move |_ctx: JobCtx| -> JobFuture {
            let m = mgr.clone();
            Box::pin(async move {
                m.direct_tick().await;
                Ok(JobOutcome::Done)
            })
        },
    );
}
