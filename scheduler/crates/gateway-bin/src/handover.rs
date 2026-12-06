use crate::node_supervisor::NodeSupervisor;
use gateway_store::{GatewayAuthStore, LogSink};
use scheduler_core::SchedulerEngine;
use scheduler_proto::DrainRequest;
use serde::Serialize;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::Notify;
use tracing::{info, warn};

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GatewayRole {
    Leader = 0,
    Standby = 1,
    Draining = 2,
}

impl GatewayRole {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Standby,
            2 => Self::Draining,
            _ => Self::Leader,
        }
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct GatewayHealthPayload {
    pub ok: bool,
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<&'static str>,
}

/// RAII guard tracking active in-flight gateway requests for graceful shutdown drain.
pub struct InflightGuard {
    coordinator: Arc<HandoverCoordinator>,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        let prev = self.coordinator.in_flight.fetch_sub(1, Ordering::AcqRel);
        if prev <= 1 {
            self.coordinator.drain_notify.notify_waiters();
        }
    }
}

/// PID 1 Blue-Green Handover Coordinator aligning 1:1 with `scripts/docker-entrypoint.sh`
/// and `deploy/bluegreen/bg-deploy.sh` (`FD=9` flock + `SIGUSR1/2/TERM/HUP` + stdout JSON events).
pub struct HandoverCoordinator {
    role: AtomicU8,
    shutting_down: AtomicBool,
    in_flight: AtomicUsize,
    drain_notify: Notify,
    lock_fd: AtomicI32,
    data_dir: PathBuf,
    bluegreen_enabled: bool,
    shutdown_drain_timeout_ms: u64,
}

impl HandoverCoordinator {
    pub fn new(initial_role: GatewayRole, bootstrap_lock_fd: Option<i32>) -> Self {
        Self::with_options(
            initial_role,
            bootstrap_lock_fd,
            PathBuf::from("data"),
            false,
            30_000,
        )
    }

    pub fn with_options(
        initial_role: GatewayRole,
        bootstrap_lock_fd: Option<i32>,
        data_dir: PathBuf,
        bluegreen_enabled: bool,
        shutdown_drain_timeout_ms: u64,
    ) -> Self {
        let fd = bootstrap_lock_fd.unwrap_or(-1);
        #[cfg(unix)]
        if fd >= 0 {
            // Ensure hosted Node child processes NEVER inherit PID 1's exclusive FD=9 lock.
            unsafe {
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags >= 0 {
                    let _ = libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
                }
            }
        }
        Self {
            role: AtomicU8::new(initial_role as u8),
            shutting_down: AtomicBool::new(false),
            in_flight: AtomicUsize::new(0),
            drain_notify: Notify::new(),
            lock_fd: AtomicI32::new(fd),
            data_dir,
            bluegreen_enabled,
            shutdown_drain_timeout_ms,
        }
    }

    pub fn role(&self) -> GatewayRole {
        GatewayRole::from_u8(self.role.load(Ordering::Acquire))
    }

    pub fn set_role(&self, role: GatewayRole) {
        self.role.store(role as u8, Ordering::Release);
    }

    pub fn can_accept_sigusr1(&self) -> bool {
        self.bluegreen_enabled && self.role() == GatewayRole::Leader
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }

    pub fn set_shutting_down(&self, val: bool) {
        self.shutting_down.store(val, Ordering::Release);
    }

    pub fn in_flight_count(&self) -> usize {
        self.in_flight.load(Ordering::Acquire)
    }

    pub fn track_request(self: &Arc<Self>) -> InflightGuard {
        self.in_flight.fetch_add(1, Ordering::AcqRel);
        InflightGuard {
            coordinator: Arc::clone(self),
        }
    }

    pub fn bootstrap_lock_fd(&self) -> Option<i32> {
        let fd = self.lock_fd.load(Ordering::Acquire);
        if fd >= 0 { Some(fd) } else { None }
    }

    pub fn shutdown_drain_timeout(&self) -> Duration {
        Duration::from_millis(self.shutdown_drain_timeout_ms)
    }

    /// Health payload matching both `bg-deploy.sh` (`role()` regex) and `src/server.mjs`.
    pub fn health_payload(&self) -> GatewayHealthPayload {
        if self.is_shutting_down() {
            return GatewayHealthPayload {
                ok: false,
                status: "shutting_down",
                role: None,
            };
        }
        match self.role() {
            GatewayRole::Leader => GatewayHealthPayload {
                ok: true,
                status: "ok",
                role: None,
            },
            GatewayRole::Standby => GatewayHealthPayload {
                ok: true,
                status: "ok",
                role: Some("standby"),
            },
            GatewayRole::Draining => GatewayHealthPayload {
                ok: true,
                status: "ok",
                role: Some("draining"),
            },
        }
    }

    /// Format exact stdout JSON lines watched by `deploy/bluegreen/bg-deploy.sh`.
    pub fn format_event(event: &str, include_ok: bool) -> String {
        if include_ok {
            format!(r#"{{"event":"{event}","ok":true}}"#)
        } else {
            format!(r#"{{"event":"{event}"}}"#)
        }
    }

    pub fn emit_event(event: &str, include_ok: bool) {
        println!("{}", Self::format_event(event, include_ok));
    }

    pub async fn wait_inflight_drain(&self, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if self.in_flight.load(Ordering::Acquire) == 0 {
                return true;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let _ = tokio::time::timeout(remaining, self.drain_notify.notified()).await;
        }
    }

    #[cfg(unix)]
    fn ensure_lock_fd(&self) -> std::io::Result<i32> {
        let existing = self.lock_fd.load(Ordering::Acquire);
        if existing >= 0 {
            return Ok(existing);
        }
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let _ = std::fs::create_dir_all(&self.data_dir);
        let c_path = CString::new(self.data_dir.as_os_str().as_bytes())
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid path"))?;
        // SAFETY: valid NUL-terminated path, O_RDONLY | O_DIRECTORY | O_CLOEXEC.
        let fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        self.lock_fd.store(fd, Ordering::Release);
        Ok(fd)
    }

    #[cfg(unix)]
    pub fn unlock_bootstrap_fd(&self) -> std::io::Result<()> {
        let fd = self.lock_fd.load(Ordering::Acquire);
        if fd >= 0 {
            // SAFETY: `fd` is owned by PID 1 (`VM2API_BOOTSTRAP_LOCK_FD` or opened `data_dir`).
            let rc = unsafe { libc::flock(fd, libc::LOCK_UN) };
            if rc != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    pub fn lock_bootstrap_fd_exclusive(&self) -> std::io::Result<()> {
        let fd = self.ensure_lock_fd()?;
        // SAFETY: `fd` is an open directory fd on `data_dir`.
        let rc = unsafe { libc::flock(fd, libc::LOCK_EX) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    /// Blue-green Step 2 (`SIGUSR1`):
    /// 1. Emit `handover-jobs-stopped`;
    /// 2. Forward `SIGUSR1` to Node child and wait for Node's `handover-released`;
    /// 3. Bounded in-flight settle barrier (never exceeds `bg-deploy.sh`'s 20s handover window);
    /// 4. Drain Rust billing write-behind deltas + `LogSink` (flushing Redis `live:inflight`);
    /// 5. Flush `DirtyDeltaRing` when standalone (or any leftover deltas);
    /// 6. Switch role to `Draining`, release `FD=9` `flock`, emit exact `handover-released` JSON.
    pub async fn handle_sigusr1(
        &self,
        node: Option<&NodeSupervisor>,
        log_sink: Option<&Arc<dyn LogSink>>,
        billing_auth: Option<&Arc<GatewayAuthStore>>,
        engine: Option<&Arc<SchedulerEngine>>,
    ) -> bool {
        if !self.can_accept_sigusr1() {
            warn!(
                bluegreen = self.bluegreen_enabled,
                role = ?self.role(),
                "SIGUSR1 ignored outside active blue-green leader"
            );
            return false;
        }
        Self::emit_event("handover-jobs-stopped", false);

        if let Some(sup) = node {
            let mut rx = sup.subscribe_events();
            #[cfg(unix)]
            {
                let _ = sup.send_signal(libc::SIGUSR1);
            }
            if NodeSupervisor::wait_for_event_on(
                &mut rx,
                "handover-released",
                Duration::from_secs(10),
            )
            .await
            .is_none()
            {
                warn!("timed out waiting for hosted Node handover-released after SIGUSR1");
            }
        }

        // Give short in-flight HTTP/SSE requests a bounded settle window before flushing
        // billing/logs, without risking bg-deploy.sh's 20s handover timeout on long streams.
        let settle_budget = Duration::from_secs(2).min(self.shutdown_drain_timeout());
        let settled = self.wait_inflight_drain(settle_budget).await;
        info!(
            settled,
            inflight = self.in_flight_count(),
            "SIGUSR1 in-flight settle barrier finished"
        );

        if let Some(auth) = billing_auth {
            if let Err(e) = auth
                .drain_billing_with_timeout(Duration::from_secs(5))
                .await
            {
                warn!(error = %e, "billing drain error during SIGUSR1 handover");
            }
        }
        if let Some(sink) = log_sink {
            if let Err(e) = sink.drain(Duration::from_secs(5)).await {
                warn!(error = %e, "LogSink drain error during SIGUSR1 handover");
            }
        }
        if let Some(eng) = engine {
            if let Ok(drained) = eng.drain_persistence(DrainRequest::default()) {
                if node.is_none()
                    || !drained.sticky_upserts.is_empty()
                    || !drained.sticky_deletes.is_empty()
                    || !drained.penalty_upserts.is_empty()
                    || drained.remaining > 0
                {
                    info!(
                        sticky_upserts = drained.sticky_upserts.len(),
                        sticky_deletes = drained.sticky_deletes.len(),
                        penalty_upserts = drained.penalty_upserts.len(),
                        remaining = drained.remaining,
                        "DirtyDeltaRing drained during SIGUSR1 handover"
                    );
                }
            }
        }

        self.set_role(GatewayRole::Draining);
        #[cfg(unix)]
        let unlock_ok = match self.unlock_bootstrap_fd() {
            Ok(()) => true,
            Err(e) => {
                warn!(error = %e, "unlock_bootstrap_fd failed during SIGUSR1");
                false
            }
        };
        #[cfg(not(unix))]
        let unlock_ok = true;

        let inflight = self.in_flight_count();
        println!(r#"{{"event":"handover-released","ok":{unlock_ok},"inflight":{inflight}}}"#);
        unlock_ok
    }

    /// Blue-green Step 3 (`SIGUSR2`): acquire `flock` -> forward `SIGUSR2` to Node -> emit `standby-activated`.
    pub async fn handle_sigusr2(&self, node: Option<&NodeSupervisor>) -> bool {
        if self.role() != GatewayRole::Standby {
            return false;
        }
        #[cfg(unix)]
        {
            if let Err(e) = self.lock_bootstrap_fd_exclusive() {
                warn!(error = %e, "failed to acquire exclusive data_dir flock on SIGUSR2");
                return false;
            }
        }
        if let Some(sup) = node {
            let mut rx = sup.subscribe_events();
            #[cfg(unix)]
            {
                let _ = sup.send_signal(libc::SIGUSR2);
            }
            if NodeSupervisor::wait_for_event_on(
                &mut rx,
                "standby-activated",
                Duration::from_secs(30),
            )
            .await
            .is_none()
            {
                warn!("timed out waiting for hosted Node standby-activated after SIGUSR2");
            }
        }
        self.set_role(GatewayRole::Leader);
        Self::emit_event("standby-activated", false);
        true
    }

    /// Blue-green Step 6 (`SIGHUP`): forward `SIGHUP` to Node and emit `handover-exclusive`.
    pub async fn handle_sighup(&self, node: Option<&NodeSupervisor>) {
        if let Some(sup) = node {
            let mut rx = sup.subscribe_events();
            #[cfg(unix)]
            {
                let _ = sup.send_signal(libc::SIGHUP);
            }
            let _ = NodeSupervisor::wait_for_event_on(
                &mut rx,
                "handover-exclusive",
                Duration::from_secs(15),
            )
            .await;
        }
        Self::emit_event("handover-exclusive", false);
    }

    /// Post-drain shutdown finalizer called after in-flight streams and background jobs have stopped:
    /// drain Billing -> drain `LogSink` (including Redis `live:inflight`) -> flush `DirtyDeltaRing`
    /// -> shut down hosted Node child -> release `FD=9` flock.
    pub async fn finalize_sigterm(
        &self,
        node: Option<NodeSupervisor>,
        log_sink: Option<&Arc<dyn LogSink>>,
        billing_auth: Option<&Arc<GatewayAuthStore>>,
        engine: Option<&Arc<SchedulerEngine>>,
    ) {
        if let Some(auth) = billing_auth {
            if let Err(e) = auth
                .drain_billing_with_timeout(Duration::from_secs(10))
                .await
            {
                warn!(error = %e, "billing drain error during SIGTERM");
            }
        }
        if let Some(sink) = log_sink {
            if let Err(e) = sink.drain(Duration::from_secs(10)).await {
                warn!(error = %e, "LogSink drain error during SIGTERM");
            }
        }
        if let Some(sup) = node {
            sup.shutdown(Duration::from_secs(10)).await;
        }
        if let Some(eng) = engine {
            if let Ok(drained) = eng.drain_persistence(DrainRequest::default()) {
                if !drained.sticky_upserts.is_empty()
                    || !drained.sticky_deletes.is_empty()
                    || !drained.penalty_upserts.is_empty()
                    || drained.remaining > 0
                {
                    info!(
                        sticky_upserts = drained.sticky_upserts.len(),
                        sticky_deletes = drained.sticky_deletes.len(),
                        penalty_upserts = drained.penalty_upserts.len(),
                        remaining = drained.remaining,
                        "DirtyDeltaRing drained during SIGTERM"
                    );
                }
            }
        }
        #[cfg(unix)]
        if let Err(e) = self.unlock_bootstrap_fd() {
            warn!(error = %e, "unlock_bootstrap_fd failed during SIGTERM");
        }
    }

    /// Blue-green Step 5 / Shutdown (`SIGTERM`): drain in-flight Rust streams -> drain Billing &
    /// `LogSink` -> stop Node -> flush `DirtyDeltaRing` -> unlock `FD=9`.
    pub async fn handle_sigterm(
        &self,
        node: Option<NodeSupervisor>,
        log_sink: Option<&Arc<dyn LogSink>>,
        billing_auth: Option<&Arc<GatewayAuthStore>>,
    ) {
        self.set_shutting_down(true);
        let drained = self
            .wait_inflight_drain(self.shutdown_drain_timeout())
            .await;
        info!(
            drained,
            remaining = self.in_flight_count(),
            "gateway in-flight drain complete"
        );
        self.finalize_sigterm(node, log_sink, billing_auth, None)
            .await;
    }
}
