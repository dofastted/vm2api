//! What the gateway does between its stop signal and its exit.
use crate::image_transport::disconnect_clients;
use crate::{ControlPlaneRuntime, HandoverCoordinator, WiredGatewayRuntime};
use scheduler_core::SchedulerEngine;
use std::sync::Arc;
use std::time::Duration;
#[cfg(unix)]
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout, timeout_at};
use tracing::{info, warn};

/// `SIGTERM` and `SIGINT`, or Ctrl-C where those do not exist.
pub struct StopSignals {
    #[cfg(unix)]
    term: Signal,
    #[cfg(unix)]
    int: Signal,
}

impl StopSignals {
    pub fn listen() -> std::io::Result<Self> {
        Ok(Self {
            #[cfg(unix)]
            term: signal(SignalKind::terminate())?,
            #[cfg(unix)]
            int: signal(SignalKind::interrupt())?,
        })
    }

    pub async fn recv(&mut self) {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = self.term.recv() => {}
                _ = self.int.recv() => {}
            }
        }
        #[cfg(not(unix))]
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// From the end of the wait for requests to the exit of the process. The default wait plus this
/// must stay below the 45s after which an already installed compose file kills the container.
pub const FINISH_BUDGET: Duration = Duration::from_secs(12);
/// The part of it for tasks which still block a thread.
pub const RUNTIME_STOP: Duration = Duration::from_secs(1);
/// For requests cut off at the end of the wait. Codex may report its final usage for 5s.
const SETTLE_WAIT: Duration = Duration::from_secs(6);
/// Unused waiting time which the later steps may use, mostly to stop the Codex kernels.
const MAX_SPARE: Duration = Duration::from_secs(30);

/// Runs after the first stop signal and returns in time for the process to exit. Requests get
/// `shutdown_drain_timeout` to finish; another signal ends that wait. What is still running then
/// is settled as if its client had left. Bills go first, since the later steps can use up the time.
pub async fn graceful_shutdown(
    handover: &Arc<HandoverCoordinator>,
    engine: &Arc<SchedulerEngine>,
    control_plane: Option<&Arc<ControlPlaneRuntime>>,
    mut wired: Option<&mut WiredGatewayRuntime>,
    stop_accepting: oneshot::Sender<()>,
    server: JoinHandle<()>,
    stop: &mut StopSignals,
) {
    let wait_until = Instant::now() + handover.shutdown_drain_timeout();
    let _ = stop_accepting.send(());
    handover.set_shutting_down(true);
    let mut hurry = false;
    let drained = tokio::select! {
        drained = handover.wait_inflight_drain(handover.shutdown_drain_timeout()) => drained,
        () = stop.recv() => {
            info!("another stop signal, not waiting for requests any longer");
            hurry = true;
            handover.in_flight_count() == 0
        }
    };
    info!(
        drained,
        remaining = handover.in_flight_count(),
        "gateway in-flight drain complete"
    );
    let now = Instant::now();
    let mut deadline = now + FINISH_BUDGET - RUNTIME_STOP;
    if drained && !hurry {
        deadline += wait_until.saturating_duration_since(now).min(MAX_SPARE);
    }
    if !drained {
        let connections = disconnect_clients();
        let settled = handover.wait_inflight_drain(SETTLE_WAIT).await;
        info!(
            connections,
            settled,
            remaining = handover.in_flight_count(),
            "ended unfinished requests"
        );
    }
    // Time for one step, which leaves `rest` seconds to those after it.
    let within = |most: u64, rest: u64| {
        deadline
            .saturating_duration_since(Instant::now())
            .saturating_sub(Duration::from_secs(rest))
            .min(Duration::from_secs(most))
    };

    if let Some(w) = wired.as_deref() {
        let auth = &w.store.auth;
        if let Err(e) = auth.drain_billing_with_timeout(within(10, 3)).await {
            warn!(error = %e, "billing drain error during stop");
        }
        match timeout(within(3, 2), auth.refund_unbilled_holds()).await {
            Ok(Ok(refunded)) => info!(refunded, "returned the units of unbilled requests"),
            Ok(Err(e)) => warn!(error = %e, "unbilled requests keep their units"),
            Err(_) => warn!("unbilled requests keep their units: PostgreSQL is too slow"),
        }
        // The rows of the requests which just ended.
        if let Err(e) = w.dataplane.log_sink.flush_pending(within(10, 1)).await {
            warn!(error = %e, "log flush error during stop");
        }
    }
    if let Some(cp) = control_plane
        && timeout(within(60, 3), cp.shutdown()).await.is_err()
    {
        warn!("control plane did not stop in time");
    }
    if let Some(w) = wired.as_mut() {
        w.stop_background_jobs_graceful(within(3, 1)).await;
    }
    let wired = wired.as_deref();
    let last = handover.finalize_sigterm_with_persistence(
        wired.map(|w| &w.dataplane.log_sink),
        wired.map(|w| &w.store.auth),
        Some(engine),
        wired.map(|w| &w.store.scheduler_store),
        wired.map(|w| &w.store.observability),
    );
    if timeout_at(deadline, last).await.is_err() {
        warn!("final persistence did not finish in time");
    }
    if timeout_at(deadline, server).await.is_err() {
        warn!("client connections were still open at exit");
    }
}
