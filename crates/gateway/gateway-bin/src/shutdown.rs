//! What the gateway does between its stop signal and its exit.
use crate::{ControlPlaneRuntime, HandoverCoordinator, WiredGatewayRuntime};
use scheduler_core::SchedulerEngine;
use std::sync::Arc;
use std::time::Duration;
#[cfg(unix)]
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tracing::info;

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

/// Runs after the first stop signal. The process can exit when it returns.
pub async fn graceful_shutdown(
    handover: &Arc<HandoverCoordinator>,
    engine: &Arc<SchedulerEngine>,
    control_plane: Option<&Arc<ControlPlaneRuntime>>,
    mut wired: Option<&mut WiredGatewayRuntime>,
    stop_accepting: oneshot::Sender<()>,
    server: JoinHandle<()>,
    _stop: &mut StopSignals,
) {
    let _ = stop_accepting.send(());
    handover.set_shutting_down(true);
    let drained = handover
        .wait_inflight_drain(handover.shutdown_drain_timeout())
        .await;
    info!(
        drained,
        remaining = handover.in_flight_count(),
        "gateway in-flight drain complete"
    );
    if let Some(cp) = control_plane {
        cp.shutdown().await;
    }
    if let Some(w) = wired.as_mut() {
        w.stop_background_jobs_graceful(Duration::from_secs(3))
            .await;
    }
    let wired = wired.as_deref();
    handover
        .finalize_sigterm_with_persistence(
            wired.map(|w| &w.dataplane.log_sink),
            wired.map(|w| &w.store.auth),
            Some(engine),
            wired.map(|w| &w.store.scheduler_store),
            wired.map(|w| &w.store.observability),
        )
        .await;
    let _ = server.await;
}
