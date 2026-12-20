use crate::events::{self, EventSink, StdEvents};
use crate::foreign_load::{
    ForeignLoad, LiveLoad, LoadReader, LoadSink, LoadWriter, NoLoadSink, ReaderTimings, empty_load,
    foreign_load_path,
};
use crate::node_supervisor::NodeSupervisor;
use gateway_store::{
    GatewayAuthStore, GatewayObservabilityStore, LogSink, SchedulerPersistenceStore,
    SidebandObservabilitySink,
};
use parking_lot::Mutex;
use scheduler_core::SchedulerEngine;
use scheduler_proto::{DrainRequest, Role};
use serde::Serialize;
use serde_json::Value;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicUsize, Ordering};
use std::time::Duration;
#[cfg(test)]
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::{Notify, OnceCell};
use tracing::{error, info, warn};

/// Upper bound for waiting on must-finish leader runs during `SIGUSR1` (ported from `vm2d`).
pub const MUST_FINISH_WAIT: Duration = Duration::from_secs(15);
/// `handover-released` is emitted no later than this after `SIGUSR1` (`bg-deploy.sh` waits 20 s).
pub const HANDOVER_RELEASE_DEADLINE: Duration = Duration::from_secs(17);
/// Default path to the blue/green entrypoint sync helper.
pub const DEFAULT_ENTRYPOINT_BIN: &str = "/usr/local/bin/vm2api-entrypoint";

/// Hydrate active sticky bindings, node penalties, reset watermarks, and 7-day daily session
/// creations directly from PostgreSQL into `SchedulerEngine`.
/// Used both at gateway startup and on blue-green `SIGUSR2` standby promotion after
/// acquiring the exclusive data-dir `flock` (guaranteeing the outgoing leader's `SIGUSR1` flush
/// has committed).
pub async fn hydrate_scheduler_state_from_store(
    engine: &SchedulerEngine,
    store: &SchedulerPersistenceStore,
    context: &str,
) -> Result<(usize, usize, usize), gateway_store::StoreError> {
    let now_ms = engine.now_ms();
    let retirements = store.load_retired_sessions(now_ms).await?;
    let admission = store.load_admission_state(now_ms).await?;
    let stickies = match store.load_active_sticky_bindings(now_ms).await {
        Ok(rows) => rows,
        Err(e) => {
            warn!(context, table = "scheduler_sticky_bindings", error = %e, "failed to load scheduler state table from DB");
            return Err(e);
        }
    };
    let snapshot = engine.config_snapshot();
    // A standby may boot long before promotion. It cannot reserve a writer
    // epoch until SIGUSR2 owns the data-dir lock.
    if (engine.role() != Role::Standby || context == "SIGUSR2")
        && snapshot
            .raw
            .nodes
            .iter()
            .any(|node| node.node_type == scheduler_proto::NodeType::CodexVm)
    {
        store.prepare_codex_writer().await?;
    }
    let penalties = match store
        .load_penalties_for_topology(now_ms, |key| snapshot.codex_grant(key))
        .await
    {
        Ok(rows) => rows,
        Err(e) => {
            warn!(context, table = "scheduler_node_penalties", error = %e, "failed to load scheduler state table from DB");
            return Err(e);
        }
    };
    let watermarks = match store.load_reset_watermarks(now_ms).await {
        Ok(rows) => rows,
        Err(e) => {
            warn!(context, table = "settings/reset_watermarks", error = %e, "failed to load scheduler state table from DB");
            return Err(e);
        }
    };
    let daily_since_ms = now_ms.saturating_sub(7 * 24 * 3_600 * 1_000);
    let daily_creations = match store.load_daily_session_creations(daily_since_ms).await {
        Ok(rows) => rows,
        Err(e) => {
            warn!(context, table = "vm_daily_session_creations", error = %e, "failed to load scheduler state table from DB");
            return Err(e);
        }
    };
    let health_states = match store.load_credential_health_states(now_ms).await {
        Ok(rows) => rows,
        Err(e) => {
            warn!(context, table = "credential_health_states", error = %e, "failed to load scheduler state table from DB");
            return Err(e);
        }
    };
    // Read after P/H so a binding that committed during the loads also
    // covers a mixture of pre-bind and post-bind rows.
    let unresolved: Vec<_> = snapshot
        .raw
        .nodes
        .iter()
        .filter(|node| {
            snapshot.codex_grant(&node.node_key).is_some_and(|grant| {
                grant.version.is_some()
                    && scheduler_proto::codex_quota::quota_account(&grant.account_key).is_none()
            })
        })
        .map(|node| node.node_id.to_string())
        .collect();
    for (id, owner) in store.load_codex_bindings(&unresolved).await? {
        engine.restore_codex_binding(&format!("codex_vm:{id}").into(), &owner);
    }
    let (s_cnt, p_cnt) =
        engine.hydrate_with_admission(&stickies, &penalties, &watermarks, &retirements, &admission);
    if !stickies.is_empty() || !penalties.is_empty() || !watermarks.is_empty() {
        info!(
            context,
            sticky_loaded = s_cnt,
            penalties_loaded = p_cnt,
            watermarks_loaded = watermarks.len(),
            "hydrated scheduler persisted state from DB"
        );
    }
    let d_cnt = if !daily_creations.is_empty() {
        let count = engine.hydrate_daily_session_creations(&daily_creations, now_ms);
        info!(
            context,
            daily_creations_loaded = count,
            "hydrated daily session ledger from DB"
        );
        count
    } else {
        0
    };
    if !health_states.is_empty() {
        let h_cnt = engine.hydrate_credential_health_states(&health_states);
        info!(
            context,
            health_states_loaded = h_cnt,
            "hydrated credential health states from DB"
        );
    }
    Ok((s_cnt, p_cnt, d_cnt))
}

fn batch_items(drained: &scheduler_proto::DrainResponse) -> usize {
    drained.sticky_upserts.len()
        + drained.admission.len()
        + drained.sticky_deletes.len()
        + drained.penalty_upserts.len()
        + drained.penalty_deletes.len()
        + drained.sticky_reset_watermarks.len()
        + drained.daily_session_creations.len()
        + drained.credential_health_upserts.len()
        + drained.credential_health_deletes.len()
}

/// Drain pending `DirtyDeltaRing` batches from `SchedulerEngine` and persist them durably
/// into `scheduler_sticky_bindings`, `scheduler_node_penalties`, and
/// `settings['scheduler_sticky_reset_watermarks']` before ACKing each batch.
///
/// Safe to call concurrently from the 1s background flusher and from `SIGUSR1`/`SIGTERM` handover:
/// batches are only ACKed after DB commit succeeds, so transient DB errors leave deltas intact
/// for the next retry without losing sticky bindings or penalties.
pub async fn drain_and_persist_scheduler_state(
    engine: &SchedulerEngine,
    store: Option<&SchedulerPersistenceStore>,
    context: &str,
) -> usize {
    flush_scheduler_deltas(engine, store, context).await.0
}

// A zero write count can mean a concurrent flusher already committed the
// mutation. Panel callers need to distinguish this from a failed batch.
pub(crate) async fn flush_scheduler_deltas(
    engine: &SchedulerEngine,
    store: Option<&SchedulerPersistenceStore>,
    context: &str,
) -> (usize, bool) {
    const MAX_BATCHES_PER_PASS: usize = 64;
    const MAX_ITEMS_PER_BATCH: usize = 512;

    if engine.health().role == Role::Standby {
        return (0, false);
    }

    let mut total_persisted = 0usize;
    for _ in 0..MAX_BATCHES_PER_PASS {
        let drained = match engine.drain_persistence(DrainRequest {
            max_items: MAX_ITEMS_PER_BATCH,
            ack_batch_id: None,
            ack_only: false,
        }) {
            Ok(batch) => batch,
            Err(_) => break,
        };

        let batch_items = batch_items(&drained);
        if batch_items == 0 {
            return (total_persisted, true);
        }

        if let Some(st) = store {
            match st.persist_drain_outcome_at(&drained, engine.now_ms()).await {
                Ok(outcome) => {
                    total_persisted += outcome.written;
                    if outcome.rejected_seats > 0 {
                        error!(
                            context,
                            ?outcome,
                            "scheduler seat generation conflict; retaining unacknowledged batch"
                        );
                        break;
                    }
                    // Retire only a fully accounted transaction. The ring checks
                    // each marker revision, preserving concurrent replacements.
                    if outcome.written + outcome.rejected + outcome.no_op != batch_items {
                        warn!(
                            context,
                            batch_items,
                            ?outcome,
                            "incomplete drain outcome; keeping markers"
                        );
                        break;
                    }
                    if let Some(batch_id) = drained.batch_id
                        && let Err(error) = engine.drain_persistence(DrainRequest {
                            max_items: 0,
                            ack_batch_id: Some(batch_id),
                            ack_only: true,
                        })
                    {
                        warn!(context, %error, ?outcome, "committed drain could not be acknowledged");
                        break;
                    }
                    info!(
                        context,
                        persisted = outcome.written,
                        rejected = outcome.rejected,
                        no_op = outcome.no_op,
                        remaining = drained.remaining,
                        "settled DirtyDeltaRing batch"
                    );
                }
                Err(e) => {
                    warn!(
                        context,
                        error = %e,
                        batch_items,
                        "failed to persist DirtyDeltaRing batch; keeping unacked for retry"
                    );
                    break;
                }
            }
        } else {
            info!(
                context,
                sticky_upserts = drained.sticky_upserts.len(),
                sticky_deletes = drained.sticky_deletes.len(),
                penalty_upserts = drained.penalty_upserts.len(),
                remaining = drained.remaining,
                "DirtyDeltaRing drained without attached SchedulerPersistenceStore"
            );
            break;
        }

        if drained.remaining == 0 {
            return (total_persisted, true);
        }
    }

    (total_persisted, false)
}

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

/// PID 1 Blue-Green Handover Coordinator aligning 1:1 with `scripts/docker-entrypoint.sh`,
/// `deploy/bluegreen/bg-deploy.sh`, and `vm2d` (`FD=9` flock + `SIGUSR1/2/TERM/HUP` +
/// `MUST_FINISH_WAIT` + `LoadWriter`/`LoadReader` + `run_exclusive_pass` + stdout JSON events).
pub struct HandoverCoordinator {
    role: AtomicU8,
    shutting_down: AtomicBool,
    in_flight: AtomicUsize,
    drain_notify: Notify,
    lock_fd: AtomicI32,
    owns_lock_fd: AtomicBool,
    data_dir: PathBuf,
    bluegreen_enabled: bool,
    shutdown_drain_timeout_ms: u64,
    entrypoint_bin: PathBuf,
    auto_sync_wrap: bool,
    events: Arc<dyn EventSink>,
    load_sink: Mutex<Arc<dyn LoadSink>>,
    load_writer: Mutex<Option<LoadWriter>>,
    load_reader: Mutex<Option<LoadReader>>,
    exclusive_pass: OnceCell<()>,
}

fn resolve_entrypoint_bin() -> PathBuf {
    for var in ["VM2D_ENTRYPOINT_BIN", "KIN_ENTRYPOINT_BIN"] {
        if let Ok(v) = std::env::var(var) {
            let t = v.trim();
            if !t.is_empty() {
                return PathBuf::from(t);
            }
        }
    }
    PathBuf::from(DEFAULT_ENTRYPOINT_BIN)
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
        let auto_sync_wrap = std::env::var("KIN_AUTO_SYNC_WRAP").ok().as_deref() == Some("1");
        Self {
            role: AtomicU8::new(initial_role as u8),
            shutting_down: AtomicBool::new(false),
            in_flight: AtomicUsize::new(0),
            drain_notify: Notify::new(),
            lock_fd: AtomicI32::new(fd),
            owns_lock_fd: AtomicBool::new(false),
            data_dir,
            bluegreen_enabled,
            shutdown_drain_timeout_ms,
            entrypoint_bin: resolve_entrypoint_bin(),
            auto_sync_wrap,
            events: Arc::new(StdEvents),
            load_sink: Mutex::new(Arc::new(NoLoadSink)),
            load_writer: Mutex::new(None),
            load_reader: Mutex::new(None),
            exclusive_pass: OnceCell::new(),
        }
    }

    pub fn data_dir(&self) -> &std::path::Path {
        &self.data_dir
    }

    pub fn bluegreen_enabled(&self) -> bool {
        self.bluegreen_enabled
    }

    /// The draining peer's applied load while `LoadReader` runs (`None` otherwise).
    pub fn foreign_load(&self) -> Option<Value> {
        self.load_reader.lock().as_ref().map(LoadReader::snapshot)
    }

    /// Attach a custom `LoadSink` folded by `LoadReader` during blue/green overlap.
    pub fn set_load_sink(&self, sink: Arc<dyn LoadSink>) {
        *self.load_sink.lock() = sink;
    }

    /// Non-blocking exclusive `flock(2)` on `data_dir` for a blue/green leader booted without an
    /// inherited `VM2API_BOOTSTRAP_LOCK_FD`. Returns `Ok(false)` when another leader holds it.
    #[cfg(unix)]
    pub fn try_acquire_leader_lock(&self) -> std::io::Result<bool> {
        let fd = self.ensure_lock_fd()?;
        match Self::flock_retry_eintr(fd, libc::LOCK_EX | libc::LOCK_NB) {
            Ok(()) => Ok(true),
            Err(e) if e.raw_os_error() == Some(libc::EWOULDBLOCK) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Start publishing draining load to `<data_dir>/run/handover-load.json` every 1s (5s heartbeat).
    pub fn start_load_writer(&self, engine: Option<&Arc<SchedulerEngine>>) {
        let read: Arc<dyn Fn() -> Value + Send + Sync> = match engine {
            Some(eng) => {
                let eng = Arc::clone(eng);
                Arc::new(move || LiveLoad::from_scheduler_engine(&eng).to_value())
            }
            None => Arc::new(empty_load),
        };
        let writer = LoadWriter::start(
            foreign_load_path(&self.data_dir),
            read,
            Duration::from_secs(1),
            Duration::from_secs(5),
        );
        if let Some(prev) = self.load_writer.lock().replace(writer) {
            prev.stop(false);
        }
    }

    /// Stop the draining `LoadWriter`, removing `data/run/handover-load.json` when `remove` is true.
    pub fn stop_load_writer(&self, remove: bool) {
        if let Some(w) = self.load_writer.lock().take() {
            w.stop(remove);
        }
    }

    /// Start watching `<data_dir>/run/handover-load.json` from the outgoing draining leader.
    pub fn start_load_reader(&self, on_peer_gone: Option<Box<dyn FnOnce() + Send>>) {
        let sink = Arc::clone(&self.events);
        let load_sink = Arc::clone(&self.load_sink.lock());
        let foreign = Arc::new(ForeignLoad::new(load_sink));
        let on_gone: Option<Box<dyn FnOnce() + Send>> = Some(Box::new(move || {
            sink.stdout(&events::handover_peer_gone());
            if let Some(cb) = on_peer_gone {
                cb();
            }
        }));
        let reader = LoadReader::start(
            foreign_load_path(&self.data_dir),
            foreign,
            ReaderTimings::default(),
            on_gone,
            Arc::clone(&self.events),
        );
        if let Some(prev) = self.load_reader.lock().replace(reader) {
            prev.stop();
        }
    }

    /// Stop `LoadReader` and clear any applied foreign load.
    pub fn stop_load_reader(&self) {
        if let Some(r) = self.load_reader.lock().take() {
            r.stop();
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
        let encoded = serde_json::to_string(event).unwrap_or_else(|_| "\"\"".to_owned());
        if include_ok {
            format!(r#"{{"event":{encoded},"ok":true}}"#)
        } else {
            format!(r#"{{"event":{encoded}}}"#)
        }
    }

    pub fn emit_event(event: &str, include_ok: bool) {
        println!("{}", Self::format_event(event, include_ok));
    }

    pub async fn wait_inflight_drain(&self, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.drain_notify.notified();
            tokio::pin!(notified);
            // Enable waiter registration BEFORE loading `in_flight` so `InflightGuard::drop`'s
            // `notify_waiters()` cannot be lost between the atomic load and `.await`.
            notified.as_mut().enable();
            if self.in_flight.load(Ordering::Acquire) == 0 {
                return true;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return self.in_flight.load(Ordering::Acquire) == 0;
            }
            let _ = tokio::time::timeout(remaining, notified).await;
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
        match self
            .lock_fd
            .compare_exchange(-1, fd, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => {
                self.owns_lock_fd.store(true, Ordering::Release);
                Ok(fd)
            }
            Err(winner) => {
                // Close duplicate OFD so `flock(2)` always targets one canonical descriptor.
                unsafe {
                    let _ = libc::close(fd);
                }
                Ok(winner)
            }
        }
    }

    #[cfg(unix)]
    fn flock_retry_eintr(fd: i32, op: i32) -> std::io::Result<()> {
        loop {
            // SAFETY: `fd` is an open directory/lock descriptor owned by the coordinator or dup'd from it.
            let rc = unsafe { libc::flock(fd, op) };
            if rc == 0 {
                return Ok(());
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
    }

    #[cfg(unix)]
    fn dup_lock_fd_cloexec(fd: i32) -> std::io::Result<i32> {
        // SAFETY: `F_DUPFD_CLOEXEC` duplicates an open fd onto the same open file description (OFD)
        // so `flock(2)` in `spawn_blocking` locks the coordinator's OFD without risking fd reuse on cancel.
        let dup_fd = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
        if dup_fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(dup_fd)
    }

    #[cfg(unix)]
    pub fn unlock_bootstrap_fd(&self) -> std::io::Result<()> {
        let fd = self.lock_fd.load(Ordering::Acquire);
        if fd >= 0 {
            Self::flock_retry_eintr(fd, libc::LOCK_UN)?;
        }
        Ok(())
    }

    #[cfg(unix)]
    pub fn lock_bootstrap_fd_exclusive(&self) -> std::io::Result<()> {
        let fd = self.ensure_lock_fd()?;
        Self::flock_retry_eintr(fd, libc::LOCK_EX)
    }

    /// Blue-green Step 2 (`SIGUSR1`):
    /// 1. Emit `handover-jobs-stopped`;
    /// 2. Forward `SIGUSR1` to Node child and wait for Node's `handover-released`;
    /// 3. Bounded in-flight settle barrier (never exceeds `bg-deploy.sh`'s 20s handover window);
    /// 4. Drain Rust billing write-behind deltas, flush (not close) `LogSink` (incl. Redis `live:inflight`) +
    ///    sideband observability (`credential_lifecycles`, `evidence_files`, `live:recent`);
    /// 5. Durably flush & persist `DirtyDeltaRing` (`scheduler_sticky_bindings` / penalties / watermarks);
    /// 6. Switch role to `Draining`, release `FD=9` `flock`, emit exact `handover-released` JSON.
    pub async fn handle_sigusr1(
        &self,
        node: Option<&NodeSupervisor>,
        log_sink: Option<&Arc<dyn LogSink>>,
        billing_auth: Option<&Arc<GatewayAuthStore>>,
        engine: Option<&Arc<SchedulerEngine>>,
    ) -> bool {
        self.handle_sigusr1_with_persistence(node, log_sink, billing_auth, engine, None, None)
            .await
    }

    pub async fn handle_sigusr1_with_persistence(
        &self,
        node: Option<&NodeSupervisor>,
        log_sink: Option<&Arc<dyn LogSink>>,
        billing_auth: Option<&Arc<GatewayAuthStore>>,
        engine: Option<&Arc<SchedulerEngine>>,
        scheduler_store: Option<&Arc<SchedulerPersistenceStore>>,
        observability: Option<&Arc<GatewayObservabilityStore>>,
    ) -> bool {
        self.handle_sigusr1_bluegreen(
            node,
            log_sink,
            billing_auth,
            engine,
            scheduler_store,
            observability,
            async { (true, Vec::new()) },
            async {},
        )
        .await
    }

    /// Full pure-Rust blue-green `SIGUSR1` handover (`vm2d` `handover_leadership` parity):
    /// - Emits `handover-jobs-stopped`;
    /// - Runs persistence flushes in parallel with bounded `MUST_FINISH_WAIT` (15 s) for in-flight
    ///   must-finish leader jobs, all within `HANDOVER_RELEASE_DEADLINE` (17 s);
    /// - Demotes scheduler engine & control-plane relays/streams;
    /// - Switches role to `Draining`, starts `LoadWriter` (`data/run/handover-load.json`),
    ///   unlocks `FD=9` `flock`, and emits `handover-released`.
    #[allow(clippy::too_many_arguments)]
    pub async fn handle_sigusr1_bluegreen<MFut, DFut>(
        &self,
        node: Option<&NodeSupervisor>,
        log_sink: Option<&Arc<dyn LogSink>>,
        billing_auth: Option<&Arc<GatewayAuthStore>>,
        engine: Option<&Arc<SchedulerEngine>>,
        scheduler_store: Option<&Arc<SchedulerPersistenceStore>>,
        observability: Option<&Arc<GatewayObservabilityStore>>,
        wait_must_finish: MFut,
        demote_control_plane: DFut,
    ) -> bool
    where
        MFut: Future<Output = (bool, Vec<&'static str>)>,
        DFut: Future<Output = ()>,
    {
        if !self.can_accept_sigusr1() {
            warn!(
                bluegreen = self.bluegreen_enabled,
                role = ?self.role(),
                "SIGUSR1 ignored outside active blue-green leader"
            );
            return false;
        }
        let t0 = tokio::time::Instant::now();
        let deadline = t0 + HANDOVER_RELEASE_DEADLINE;
        self.events.stdout(&events::handover_jobs_stopped());

        let flush_deadline = deadline
            .checked_sub(Duration::from_millis(500))
            .unwrap_or(deadline);
        let flush_fut = tokio::time::timeout_at(flush_deadline, async {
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
            // Flush, don't close: after the handover this instance keeps serving in-flight streams
            // (and whatever haproxy still sends before the switch) until SIGTERM's drain, and their
            // usage_logs / request_attempts / request_log_debug rows must still be written.
            if let Some(sink) = log_sink {
                if let Err(e) = sink.flush_pending(Duration::from_secs(5)).await {
                    warn!(error = %e, "LogSink flush error during SIGUSR1 handover");
                }
            }
            if let Some(obs) = observability {
                let _ = tokio::time::timeout(Duration::from_secs(5), obs.flush()).await;
            }
            if let Some(eng) = engine {
                let _ = drain_and_persist_scheduler_state(
                    eng,
                    scheduler_store.map(Arc::as_ref),
                    "SIGUSR1",
                )
                .await;
            }
        });

        let (flushed, (must_finished, still_running)) = tokio::join!(flush_fut, wait_must_finish);
        if flushed.is_err() {
            warn!("[handover] flush did not finish before the release deadline");
        }
        if !must_finished {
            warn!(
                jobs = ?still_running,
                "[handover] must-finish jobs still running after {}s; releasing",
                MUST_FINISH_WAIT.as_secs()
            );
        }

        if tokio::time::timeout_at(deadline, async {
            demote_control_plane.await;
            if let Some(eng) = engine {
                eng.set_role(Role::Standby);
            }
        })
        .await
        .is_err()
        {
            warn!("[handover] demote did not finish before the release deadline");
        }

        if let Some(store) = scheduler_store {
            store.retire_seat_writer();
        }
        self.set_role(GatewayRole::Draining);
        if self.bluegreen_enabled {
            self.start_load_writer(engine);
        }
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
        self.events
            .stdout(&events::handover_released(unlock_ok, inflight));
        unlock_ok
    }

    /// Blue-green Step 3 (`SIGUSR2`): acquire `flock` -> re-hydrate scheduler state & promote
    /// `SchedulerEngine` -> forward `SIGUSR2` to Node -> emit `standby-activated`.
    pub async fn handle_sigusr2(&self, node: Option<&NodeSupervisor>) -> bool {
        self.handle_sigusr2_with_persistence(node, None, None).await
    }

    pub async fn handle_sigusr2_with_persistence(
        &self,
        node: Option<&NodeSupervisor>,
        engine: Option<&Arc<SchedulerEngine>>,
        scheduler_store: Option<&Arc<SchedulerPersistenceStore>>,
    ) -> bool {
        self.handle_sigusr2_bluegreen(node, engine, scheduler_store, &[], None, async {})
            .await
    }

    /// Full pure-Rust blue-green `SIGUSR2` activation (`vm2d` `activate_standby` parity):
    /// acquires `data_dir` `flock`, re-hydrates persisted scheduler state, promotes engine &
    /// control plane, starts `LoadReader` (`handover-peer-gone` hook), and emits
    /// `standby-activate` + `standby-activated` (or stderr `standby-activate-failed`).
    pub async fn handle_sigusr2_bluegreen<PFut>(
        &self,
        node: Option<&NodeSupervisor>,
        engine: Option<&Arc<SchedulerEngine>>,
        scheduler_store: Option<&Arc<SchedulerPersistenceStore>>,
        activation_tasks: &[String],
        on_peer_gone: Option<Box<dyn FnOnce() + Send>>,
        promote_control_plane: PFut,
    ) -> bool
    where
        PFut: Future<Output = ()>,
    {
        if self.role() != GatewayRole::Standby {
            return false;
        }
        #[cfg(unix)]
        {
            let fd = match self.ensure_lock_fd().and_then(Self::dup_lock_fd_cloexec) {
                Ok(fd) => fd,
                Err(e) => {
                    warn!(error = %e, "failed to prepare data_dir lock fd on SIGUSR2");
                    self.events
                        .stderr(&events::standby_activate_failed(&e.to_string()));
                    return false;
                }
            };
            let lock_res = tokio::task::spawn_blocking(move || {
                let res = Self::flock_retry_eintr(fd, libc::LOCK_EX);
                // SAFETY: `fd` was created by `dup_lock_fd_cloexec` above and shares the coordinator's OFD,
                // so closing `fd` keeps the `flock` held on `self.lock_fd` until `unlock_bootstrap_fd`/Drop.
                unsafe {
                    let _ = libc::close(fd);
                }
                res
            })
            .await;
            match lock_res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    warn!(error = %e, "failed to acquire exclusive data_dir flock on SIGUSR2");
                    self.events
                        .stderr(&events::standby_activate_failed(&e.to_string()));
                    return false;
                }
                Err(e) => {
                    warn!(error = %e, "join error acquiring exclusive data_dir flock on SIGUSR2");
                    self.events
                        .stderr(&events::standby_activate_failed(&e.to_string()));
                    return false;
                }
            }
        }
        if let Some(eng) = engine {
            if let Some(store) = scheduler_store {
                if let Err(e) = store.begin_seat_writer_term().await {
                    #[cfg(unix)]
                    let _ = self.unlock_bootstrap_fd();
                    self.events
                        .stderr(&events::standby_activate_failed(&e.to_string()));
                    return false;
                }
                const BACKOFFS_MS: [u64; 2] = [50, 150];
                let mut attempt = 0usize;
                loop {
                    match hydrate_scheduler_state_from_store(eng, store, "SIGUSR2").await {
                        Ok(_) => break,
                        Err(e) if attempt < BACKOFFS_MS.len() => {
                            let delay_ms = BACKOFFS_MS[attempt];
                            attempt += 1;
                            warn!(
                                attempt,
                                delay_ms,
                                error = %e,
                                "SIGUSR2 scheduler state hydration failed; retrying"
                            );
                            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                        }
                        Err(e) => {
                            warn!(
                                error = %e,
                                "failed to hydrate scheduler state from DB on SIGUSR2; aborting standby promotion"
                            );
                            #[cfg(unix)]
                            let _ = self.unlock_bootstrap_fd();
                            self.events
                                .stderr(&events::standby_activate_failed(&e.to_string()));
                            return false;
                        }
                    }
                }
            }
            eng.set_role(Role::Leader);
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
        if self.bluegreen_enabled && node.is_none() {
            self.start_load_reader(on_peer_gone);
            self.events
                .stdout(&events::standby_activate("SIGUSR2", activation_tasks));
        }
        promote_control_plane.await;
        self.events.stdout(&events::standby_activated());
        true
    }

    /// `runCapture('/usr/local/bin/vm2api-entrypoint', ['sync'], { timeoutMs: 120_000 })`
    /// (`vm2d/src/app.rs:539-572`).
    pub async fn entrypoint_sync(&self) -> (bool, bool) {
        let mut cmd = tokio::process::Command::new(&self.entrypoint_bin);
        cmd.arg("sync")
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        match tokio::time::timeout(Duration::from_secs(120), cmd.output()).await {
            Ok(Ok(out)) => {
                let stdout = String::from_utf8_lossy(&out.stdout);
                let wrap_changed = stdout.contains("WRAP_CHANGED=1");
                if !out.status.success() {
                    let err = String::from_utf8_lossy(&out.stderr);
                    let tail: String = err
                        .trim()
                        .chars()
                        .rev()
                        .take(300)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect();
                    error!("[handover] shared sync failed: {tail}");
                }
                (out.status.success(), wrap_changed)
            }
            Ok(Err(e)) => {
                error!("[handover] shared sync failed: {e}");
                (false, false)
            }
            Err(_) => {
                error!("[handover] shared sync failed: timed out after 120000ms");
                (false, false)
            }
        }
    }

    /// `SIGHUP` or `handover-peer-gone`: `run_exclusive_pass()` — runs at most once per process
    /// (`vm2d/src/app.rs:506-536`).
    pub async fn run_exclusive_pass<CFut, MFut>(
        &self,
        deferred_keys: Vec<String>,
        recycle_codex: CFut,
        mark_exclusive: MFut,
        wrap_sync: Option<(bool, Option<String>, Vec<Value>)>,
    ) where
        CFut: Future<Output = Value>,
        MFut: Future<Output = Vec<String>>,
    {
        if self.role() != GatewayRole::Leader && !self.exclusive_pass.initialized() {
            return;
        }
        self.exclusive_pass
            .get_or_init(|| async move {
                self.stop_load_reader();
                let (synced, wrap_changed) = self.entrypoint_sync().await;
                let codex_recycled = recycle_codex.await;
                let done = mark_exclusive.await;
                if wrap_changed && self.auto_sync_wrap {
                    if let Some((ok, err, failed)) = wrap_sync {
                        let failed: Vec<Value> = failed.into_iter().take(20).collect();
                        self.events
                            .stdout(&events::handover_wrap_sync(ok, err.as_deref(), failed));
                    }
                }
                self.events.stdout(&events::handover_exclusive(
                    synced,
                    wrap_changed,
                    codex_recycled,
                    &deferred_keys,
                    &done,
                ));
            })
            .await;
    }

    /// Blue-green Step 6 (`SIGHUP`): forward `SIGHUP` to Node (when hosted) or run the pure-Rust
    /// exclusive pass (`entrypoint_sync` + Codex stale kernel recycle + deferred tasks) and emit
    /// `handover-exclusive`.
    pub async fn handle_sighup(&self, node: Option<&NodeSupervisor>) {
        self.handle_sighup_bluegreen(
            node,
            Vec::new(),
            async { events::empty_codex_recycled() },
            async { Vec::new() },
        )
        .await;
    }

    pub async fn handle_sighup_bluegreen<CFut, MFut>(
        &self,
        node: Option<&NodeSupervisor>,
        deferred_keys: Vec<String>,
        recycle_codex: CFut,
        mark_exclusive: MFut,
    ) where
        CFut: Future<Output = Value>,
        MFut: Future<Output = Vec<String>>,
    {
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
            let codex_recycled = recycle_codex.await;
            self.events.stdout(&events::handover_exclusive(
                true,
                false,
                codex_recycled,
                &[],
                &[],
            ));
            return;
        }
        self.run_exclusive_pass(deferred_keys, recycle_codex, mark_exclusive, None)
            .await;
    }

    /// Post-drain shutdown finalizer called after in-flight streams and background jobs have stopped:
    /// stop `LoadWriter` (removing `handover-load.json`) & `LoadReader` -> drain Billing -> drain
    /// `LogSink` (including Redis `live:inflight`) -> flush observability -> shut down hosted Node
    /// child -> durably persist `DirtyDeltaRing` -> release `FD=9` flock.
    pub async fn finalize_sigterm(
        &self,
        node: Option<NodeSupervisor>,
        log_sink: Option<&Arc<dyn LogSink>>,
        billing_auth: Option<&Arc<GatewayAuthStore>>,
        engine: Option<&Arc<SchedulerEngine>>,
    ) {
        self.finalize_sigterm_with_persistence(node, log_sink, billing_auth, engine, None, None)
            .await;
    }

    pub async fn finalize_sigterm_with_persistence(
        &self,
        node: Option<NodeSupervisor>,
        log_sink: Option<&Arc<dyn LogSink>>,
        billing_auth: Option<&Arc<GatewayAuthStore>>,
        engine: Option<&Arc<SchedulerEngine>>,
        scheduler_store: Option<&Arc<SchedulerPersistenceStore>>,
        observability: Option<&Arc<GatewayObservabilityStore>>,
    ) {
        self.stop_load_writer(true);
        self.stop_load_reader();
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
        if let Some(obs) = observability {
            let _ = tokio::time::timeout(Duration::from_secs(10), obs.flush()).await;
        }
        if let Some(sup) = node {
            sup.shutdown(Duration::from_secs(10)).await;
        }
        if let Some(eng) = engine {
            let _ =
                drain_and_persist_scheduler_state(eng, scheduler_store.map(Arc::as_ref), "SIGTERM")
                    .await;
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

impl Drop for HandoverCoordinator {
    fn drop(&mut self) {
        if let Some(w) = self.load_writer.get_mut().take() {
            w.stop(true);
        }
        if let Some(r) = self.load_reader.get_mut().take() {
            r.stop();
        }
        #[cfg(unix)]
        if self.owns_lock_fd.load(Ordering::Acquire) {
            let fd = self.lock_fd.swap(-1, Ordering::AcqRel);
            if fd >= 0 {
                unsafe {
                    let _ = libc::close(fd);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn gemini_health_only_batches_are_not_empty() {
        let mut batch = scheduler_proto::DrainResponse::default();
        let key = serde_json::json!({
            "node_key":"gemini_env:g1", "node_type":"gemini_env", "node_id":"g1",
            "axis":"credential", "scope_kind":"account", "scope_id":"",
            "channel":"gemini_host", "code":"reauth", "source":"inference", "observed_at_ms":1
        });
        batch
            .credential_health_upserts
            .push(serde_json::from_value(key.clone()).unwrap());
        assert_eq!(super::batch_items(&batch), 1);
        batch.credential_health_upserts.clear();
        batch
            .credential_health_deletes
            .push(serde_json::from_value(key).unwrap());
        assert_eq!(super::batch_items(&batch), 1);
    }

    use super::*;
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    #[tokio::test]
    async fn wait_inflight_drain_never_loses_wakeup_and_respects_timeout() {
        let coord = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));

        // 1. Active guard blocks until timeout when never dropped.
        let held = coord.track_request();
        assert!(!coord.wait_inflight_drain(Duration::from_millis(20)).await);

        // 2. Pin & poll `wait_inflight_drain` once while `in_flight == 1`, drop the last guard
        //    immediately, and confirm wakeup arrives in milliseconds instead of stalling 10s.
        let wait_fut = coord.wait_inflight_drain(Duration::from_secs(10));
        tokio::pin!(wait_fut);
        let noop_waker = Waker::noop();
        let mut cx = Context::from_waker(noop_waker);
        assert!(matches!(wait_fut.as_mut().poll(&mut cx), Poll::Pending));

        drop(held);
        let drained = tokio::time::timeout(Duration::from_millis(500), wait_fut)
            .await
            .expect("wait_inflight_drain missed notify_waiters() wakeup");
        assert!(drained);
        assert_eq!(coord.in_flight_count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn self_opened_lock_fd_locks_unlocks_and_closes_on_drop_without_touching_external_fd() {
        use std::os::unix::ffi::OsStrExt;

        fn fd_dev_ino(fd: i32) -> Option<(libc::dev_t, libc::ino_t)> {
            // SAFETY: zeroed `libc::stat` passed to `fstat` on a candidate fd.
            unsafe {
                let mut st: libc::stat = std::mem::zeroed();
                if libc::fstat(fd, &mut st) == 0 {
                    Some((st.st_dev, st.st_ino))
                } else {
                    None
                }
            }
        }

        let tmp = std::env::temp_dir().join(format!(
            "vm2-handover-fd-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();

        let c_path = std::ffi::CString::new(tmp.as_os_str().as_bytes()).unwrap();
        let probe_fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        assert!(probe_fd >= 0);
        let target_id = fd_dev_ino(probe_fd).expect("fstat probe_fd");

        let opened_fd = {
            let coord = HandoverCoordinator::with_options(
                GatewayRole::Standby,
                None,
                tmp.clone(),
                true,
                1_000,
            );
            coord.lock_bootstrap_fd_exclusive().unwrap();
            let fd1 = coord.bootstrap_lock_fd().expect("self-opened lock_fd");
            let fd2 = coord.ensure_lock_fd().unwrap();
            assert_eq!(fd1, fd2);
            assert_eq!(fd_dev_ino(fd1), Some(target_id));

            // Exclusive flock is held by `coord`'s open file description.
            let contended = unsafe { libc::flock(probe_fd, libc::LOCK_EX | libc::LOCK_NB) };
            assert_eq!(contended, -1);

            coord.unlock_bootstrap_fd().unwrap();
            // Re-lock before Drop (without calling unlock_bootstrap_fd) so only
            // `close(fd)` in `Drop` can release the kernel open-file-description flock.
            coord.lock_bootstrap_fd_exclusive().unwrap();
            fd1
        };

        // Even if another test thread immediately recycles integer `opened_fd`, it can
        // no longer point to `tmp`, and the exclusive flock on `tmp` is released.
        assert_ne!(fd_dev_ino(opened_fd), Some(target_id));
        let acquired = unsafe { libc::flock(probe_fd, libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(acquired, 0);
        unsafe {
            let _ = libc::flock(probe_fd, libc::LOCK_UN);
            let _ = libc::close(probe_fd);
        }

        // Externally supplied `bootstrap_lock_fd` is NOT closed on Drop.
        let ext_fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        assert!(ext_fd >= 0);
        {
            let coord = HandoverCoordinator::with_options(
                GatewayRole::Leader,
                Some(ext_fd),
                tmp.clone(),
                true,
                1_000,
            );
            assert_eq!(coord.bootstrap_lock_fd(), Some(ext_fd));
        }
        assert_eq!(fd_dev_ino(ext_fd), Some(target_id));
        unsafe {
            let _ = libc::close(ext_fd);
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn format_event_escapes_special_chars_while_preserving_exact_wire_format() {
        assert_eq!(
            HandoverCoordinator::format_event("handover-released", true),
            r#"{"event":"handover-released","ok":true}"#
        );
        assert_eq!(
            HandoverCoordinator::format_event("standby-activated", false),
            r#"{"event":"standby-activated"}"#
        );
        let escaped = HandoverCoordinator::format_event("ev\"quote\nline", true);
        let parsed: serde_json::Value = serde_json::from_str(&escaped).expect("must be valid JSON");
        assert_eq!(parsed["event"], "ev\"quote\nline");
        assert_eq!(parsed["ok"], true);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn handle_sigusr2_acquires_contended_flock_without_blocking_tokio_runtime() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let tmp = std::env::temp_dir().join(format!(
            "kin-handover-sigusr2-flock-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let c_path = CString::new(tmp.as_os_str().as_bytes()).unwrap();

        let holder_fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        assert!(holder_fd >= 0);
        assert_eq!(
            unsafe { libc::flock(holder_fd, libc::LOCK_EX | libc::LOCK_NB) },
            0
        );

        let unlocker = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            unsafe {
                let _ = libc::flock(holder_fd, libc::LOCK_UN);
                let _ = libc::close(holder_fd);
            }
        });

        let coord =
            HandoverCoordinator::with_options(GatewayRole::Standby, None, tmp.clone(), true, 1_000);
        let activated = tokio::time::timeout(Duration::from_secs(2), coord.handle_sigusr2(None))
            .await
            .expect("handle_sigusr2 must not block current-thread Tokio timer/unlocker");
        unlocker.await.unwrap();
        assert!(activated);
        assert_eq!(coord.role(), GatewayRole::Leader);

        // Verify exclusive lock remains held on coordinator's OFD after `dup_fd` closed.
        let probe_fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        assert!(probe_fd >= 0);
        assert_ne!(
            unsafe { libc::flock(probe_fd, libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        coord.unlock_bootstrap_fd().unwrap();
        assert_eq!(
            unsafe { libc::flock(probe_fd, libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        unsafe {
            let _ = libc::flock(probe_fd, libc::LOCK_UN);
            let _ = libc::close(probe_fd);
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn sigusr1_demotes_and_sigusr2_promotes_scheduler_engine_role() {
        let tmp = std::env::temp_dir().join(format!(
            "vm2-handover-role-sync-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();

        // 1. Outgoing Leader: SIGUSR1 drains and demotes SchedulerEngine to Standby.
        let engine = Arc::new(SchedulerEngine::new(
            scheduler_core::EngineOptions::default(),
        ));
        assert_eq!(engine.role(), Role::Leader);
        let leader_coord =
            HandoverCoordinator::with_options(GatewayRole::Leader, None, tmp.clone(), true, 100);
        let ok = leader_coord
            .handle_sigusr1_with_persistence(None, None, None, Some(&engine), None, None)
            .await;
        assert!(ok);
        assert_eq!(leader_coord.role(), GatewayRole::Draining);
        assert_eq!(engine.role(), Role::Standby);

        // 2. Incoming Standby: starts in Standby; SIGUSR2 acquires flock and promotes SchedulerEngine to Leader.
        let standby_engine = Arc::new(SchedulerEngine::new(
            scheduler_core::EngineOptions::default(),
        ));
        standby_engine.set_role(Role::Standby);
        assert_eq!(standby_engine.role(), Role::Standby);
        let standby_coord =
            HandoverCoordinator::with_options(GatewayRole::Standby, None, tmp.clone(), true, 100);
        let promoted = standby_coord
            .handle_sigusr2_with_persistence(None, Some(&standby_engine), None)
            .await;
        assert!(promoted);
        assert_eq!(standby_coord.role(), GatewayRole::Leader);
        assert_eq!(standby_engine.role(), Role::Leader);

        let _ = standby_coord.unlock_bootstrap_fd();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    async fn promotion_schema() -> Option<(String, String, String)> {
        use gateway_store::build_pg_pool;
        let base_pg = std::env::var("VM2API_TEST_PG_URL")
            .ok()
            .or_else(|| std::env::var("TEST_PG_URL").ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())?;
        let schema = format!(
            "t_handover_hydrate_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let admin = build_pg_pool(&base_pg, 2).expect("admin pg pool");
        let client = admin.get().await.expect("connect admin pg");
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        // The columns of `scheduler_sticky_bindings` (migration 008): one live Session binding.
        client
            .batch_execute(&format!(
                "CREATE SCHEMA \"{schema}\";
                 SET search_path TO \"{schema}\";
                 CREATE TABLE scheduler_sticky_bindings (
                   scope_kind TEXT NOT NULL, pool_id TEXT NOT NULL, model_family TEXT NOT NULL,
                   identity_id TEXT NOT NULL, node_type TEXT NOT NULL, node_id TEXT NOT NULL,
                   machine_id TEXT, stood_in INTEGER NOT NULL DEFAULT 0, bound_at_ms BIGINT NOT NULL,
                   last_seen_ms BIGINT NOT NULL, expires_at_ms BIGINT NOT NULL,
                   hits BIGINT NOT NULL DEFAULT 0, generation BIGINT NOT NULL DEFAULT 1,
                   PRIMARY KEY (scope_kind, pool_id, model_family, identity_id)
                 );
                 INSERT INTO scheduler_sticky_bindings
                   (scope_kind, pool_id, model_family, identity_id, node_type, node_id,
                    bound_at_ms, last_seen_ms, expires_at_ms, hits, generation)
                 VALUES ('session', 'pool_h', 'claude', 'sess-from-pg', 'claude_vm', 'vm-h1',
                    {now_ms}, {now_ms}, {}, 1, 1);",
                now_ms + 3_600_000
            ))
            .await
            .expect("seed sticky binding in an isolated schema");
        client
            .batch_execute(concat!(
                include_str!("../../../../migrations/050_scheduler_session_seats.sql"),
                include_str!("../../../../migrations/051_scheduler_sticky_callers.sql"),
                include_str!("../../../../migrations/052_scheduler_stand_in.sql"),
                include_str!("../../../../migrations/053_scheduler_seat_retirement.sql"),
                include_str!("../../../../migrations/054_scheduler_seat_generations.sql"),
                include_str!("../../../../migrations/055_codex_drain_order.sql"),
                include_str!("../../../../migrations/056_scheduler_admission.sql"),
            ))
            .await
            .unwrap();
        drop(client);

        let sep = if base_pg.contains('?') { '&' } else { '?' };
        let url = format!("{base_pg}{sep}options=-csearch_path%3D{schema}");
        Some((base_pg, schema, url))
    }

    #[tokio::test]
    async fn sigusr2_fences_a_demoted_leaders_delayed_first_flush() {
        use gateway_store::{StoreDatabase, build_pg_pool};
        use scheduler_proto::{
            BootstrapRequest, CommitRequest, ReleaseOutcome, ReleaseRequest, StickyQuery,
            StickyScopeKind,
        };
        let Some((base_pg, schema, url)) = promotion_schema().await else {
            return;
        };
        let old_pool = build_pg_pool(&url, 2).unwrap();
        let new_pool = build_pg_pool(&url, 2).unwrap();
        let client = new_pool.get().await.unwrap();
        client
            .batch_execute(
                "DELETE FROM scheduler_sticky_bindings;
            CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL, updated_at TEXT)",
            )
            .await
            .unwrap();
        let writer = Arc::new(SchedulerPersistenceStore::new(StoreDatabase::Postgres(
            old_pool.clone(),
        )));
        let next = Arc::new(SchedulerPersistenceStore::new(StoreDatabase::Postgres(
            new_pool.clone(),
        )));
        let dir = std::env::temp_dir().join(&schema);
        std::fs::create_dir_all(&dir).unwrap();
        let coordinator = || {
            HandoverCoordinator::with_options(GatewayRole::Standby, None, dir.clone(), true, 100)
        };
        let start = || {
            let engine = Arc::new(SchedulerEngine::new(
                scheduler_core::EngineOptions::default(),
            ));
            let member = serde_json::json!({"node_key":"claude_vm:A","node_type":"claude_vm","node_id":"A","provider":"anthropic"});
            engine.bootstrap(BootstrapRequest {
                role: Role::Standby, controller_epoch: "fake-ep".into(), config_version: Some(1),
                config_snapshot: serde_json::from_value(serde_json::json!({
                    "config_version":1,"nodes":[member],"pools":[{"id":"p","members":[member],
                    "session_sticky_enabled":true,"session_ttl_seconds":60,"unbound_idle_first_window_seconds":30}]
                })).unwrap(), ..Default::default()
            });
            engine
        };
        let success = async |engine: &SchedulerEngine, id: &str| {
            let lease = engine.acquire(serde_json::from_value(serde_json::json!({
                "request_id":id,"controller_epoch":"fake-ep","origin_pool_id":"p","session_id":"P",
                "model":"claude-sonnet-4-6","model_family":"claude","protocol":"anthropic","no_queue":true,
                "api_key_scope":{"api_key_id":"A","allowed_pool_ids":["p"]}
            })).unwrap()).await.unwrap();
            assert!(
                engine
                    .commit(CommitRequest {
                        lease_id: lease.lease_id.clone()
                    })
                    .committed
            );
            assert!(
                engine
                    .release(ReleaseRequest {
                        lease_id: lease.lease_id,
                        outcome: ReleaseOutcome::Ok,
                        ..Default::default()
                    })
                    .released
            );
        };
        let old = start();
        let new = start();
        let leader = coordinator();
        let standby = coordinator();
        assert!(
            leader
                .handle_sigusr2_with_persistence(None, Some(&old), Some(&writer))
                .await
        );
        let occupied = [old_pool.get().await.unwrap(), old_pool.get().await.unwrap()];
        let mut late = std::pin::pin!(drain_and_persist_scheduler_state(
            &old,
            Some(&writer),
            "late"
        ));
        assert!(
            leader
                .handle_sigusr1_bluegreen(
                    None,
                    None,
                    None,
                    Some(&old),
                    Some(&writer),
                    None,
                    async { (true, vec![]) },
                    async {
                        success(&old, "old").await;
                        tokio::select! {
                            biased;
                            result = &mut late => panic!("old flush was not blocked: {result}"),
                            _ = tokio::task::yield_now() => {}
                        }
                        assert_eq!(old_pool.status().waiting, 1);
                    }
                )
                .await
        );
        assert!(
            standby
                .handle_sigusr2_with_persistence(None, Some(&new), Some(&next))
                .await
        );
        let delete = async |id: &str| {
            success(&new, id).await;
            assert_eq!(
                new.delete_sticky(&StickyQuery {
                    pool_id: Some("p".into()),
                    scope_kind: Some(StickyScopeKind::Session),
                    session_id: Some("P".into()),
                    ..Default::default()
                })
                .deleted,
                1
            );
            assert!(drain_and_persist_scheduler_state(&new, Some(&next), id).await > 0);
        };
        let cold = async || {
            let engine = start();
            let (rows, _, _) = hydrate_scheduler_state_from_store(&engine, &next, "cold")
                .await
                .unwrap();
            let live = engine.live_snapshot();
            let node = &live.nodes[0];
            (
                rows,
                node.online_sessions.unwrap(),
                node.held_sessions.unwrap(),
                node.sessions
                    .iter()
                    .map(|r| r.subagents_running)
                    .sum::<u32>(),
                node.sessions
                    .iter()
                    .map(|r| r.subagents_queued)
                    .sum::<u32>(),
            )
        };
        delete("first").await;
        let first = cold().await;
        drop(occupied);
        late.await;
        let delayed = cold().await;
        delete("second").await;
        let second = cold().await;
        leader.stop_load_writer(true);
        standby.stop_load_reader();
        standby.unlock_bootstrap_fd().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        build_pg_pool(&base_pg, 2)
            .unwrap()
            .get()
            .await
            .unwrap()
            .batch_execute(&format!("DROP SCHEMA \"{schema}\" CASCADE"))
            .await
            .unwrap();
        assert_eq!([first, delayed, second], [(0, 0, 0, 0, 0); 3]);
    }

    #[tokio::test]
    async fn sigusr2_replaces_startup_seats_and_deltas_with_final_pg_state() {
        use gateway_store::{StoreDatabase, build_pg_pool};
        use scheduler_proto::{
            AcquireRequest, ApiKeyScope, BootstrapRequest, CommitRequest, ModelFamily,
            ReleaseOutcome, ReleaseRequest,
        };
        let Some((base_pg, schema, url)) = promotion_schema().await else {
            return;
        };
        let pool = build_pg_pool(&url, 4).unwrap();
        let admin = build_pg_pool(&base_pg, 2).unwrap();
        let client = pool.get().await.unwrap();
        client
            .batch_execute("DELETE FROM scheduler_sticky_bindings")
            .await
            .unwrap();
        let store = || {
            Arc::new(SchedulerPersistenceStore::new(StoreDatabase::Postgres(
                pool.clone(),
            )))
        };
        let start = |window, role| {
            let engine = Arc::new(SchedulerEngine::new(
                scheduler_core::EngineOptions::default(),
            ));
            let member = serde_json::json!({"node_key":"claude_vm:A","node_type":"claude_vm","node_id":"A","provider":"anthropic"});
            engine.bootstrap(BootstrapRequest {
                role, controller_epoch: "test-epoch".into(), config_version: Some(1),
                config_snapshot: serde_json::from_value(serde_json::json!({
                    "config_version": 1, "nodes":[member], "pools":[{"id":"p","members":[member],
                    "session_sticky_enabled":true,"session_ttl_seconds":60,"unbound_idle_first_window_seconds":window}]
                })).unwrap(), ..Default::default()
            });
            engine
        };
        let held = |e: &SchedulerEngine| e.live_snapshot().nodes[0].held_sessions.unwrap();
        let mut results = Vec::new();
        for (window, deleted) in [(30, false), (10, false), (10, true)] {
            client
                .batch_execute("TRUNCATE scheduler_seat_bindings, scheduler_seat_revisions, scheduler_seat_generations")
                .await
                .unwrap();
            let old = start(30, Role::Leader);
            let writer = store();
            let next = store();
            let standby = start(window, Role::Standby);
            for (id, outcome) in [
                ("first", ReleaseOutcome::Ok),
                ("second", ReleaseOutcome::Aborted),
            ] {
                let lease = old
                    .acquire(AcquireRequest {
                        request_id: id.into(),
                        attempt_no: 1,
                        controller_epoch: "test-epoch".into(),
                        origin_pool_id: "p".into(),
                        session_id: "P".into(),
                        model: "claude-sonnet-4-6".into(),
                        model_family: ModelFamily::Claude,
                        protocol: "anthropic".into(),
                        no_queue: true,
                        api_key_scope: ApiKeyScope {
                            api_key_id: "A".into(),
                            allowed_pool_ids: vec!["p".into()],
                            ..Default::default()
                        },
                        ..Default::default()
                    })
                    .await
                    .unwrap();
                if outcome == ReleaseOutcome::Ok {
                    assert!(
                        old.commit(CommitRequest {
                            lease_id: lease.lease_id.clone()
                        })
                        .committed
                    );
                }
                old.release(ReleaseRequest {
                    lease_id: lease.lease_id,
                    outcome,
                    ..Default::default()
                });
                assert!(drain_and_persist_scheduler_state(&old, Some(&writer), id).await > 0);
                if id == "first" {
                    hydrate_scheduler_state_from_store(&standby, &next, "startup")
                        .await
                        .unwrap();
                    assert_eq!(held(&standby), 1);
                }
            }
            assert_eq!(
                next.load_active_sticky_bindings(0).await.unwrap()[0].idle_since_ms,
                Some(0)
            );
            if deleted {
                client
                    .batch_execute("DELETE FROM scheduler_seat_bindings")
                    .await
                    .unwrap();
            }
            let dir = std::env::temp_dir().join(&schema);
            std::fs::create_dir_all(&dir).unwrap();
            let coord = HandoverCoordinator::with_options(
                GatewayRole::Standby,
                None,
                dir.clone(),
                true,
                100,
            );
            assert!(
                coord
                    .handle_sigusr2_with_persistence(None, Some(&standby), Some(&next))
                    .await
            );
            assert_eq!(standby.role(), Role::Leader);
            let flushed =
                drain_and_persist_scheduler_state(&standby, Some(&next), "promoted").await;
            let cold = start(window, Role::Leader);
            let (rows, _, _) = hydrate_scheduler_state_from_store(&cold, &next, "restart")
                .await
                .unwrap();
            results.push((held(&standby), flushed, held(&cold), rows));
            coord.unlock_bootstrap_fd().unwrap();
            std::fs::remove_dir_all(dir).unwrap();
        }
        admin
            .get()
            .await
            .unwrap()
            .batch_execute(&format!("DROP SCHEMA \"{schema}\" CASCADE"))
            .await
            .unwrap();
        assert_eq!(results, [(0, 0, 0, 1), (0, 0, 0, 1), (0, 0, 0, 0)]);
    }

    #[tokio::test]
    async fn sigusr2_rehydrates_sticky_bindings_from_postgres_on_promotion() {
        use compact_str::CompactString;
        use gateway_store::{StoreDatabase, build_pg_pool};
        use scheduler_proto::{ModelFamily, StickyQuery, StickyScopeKind};
        let Some((base_pg, schema, url)) = promotion_schema().await else {
            return;
        };
        let pool = build_pg_pool(&url, 2).expect("isolated pg pool");
        let store = Arc::new(SchedulerPersistenceStore::new(StoreDatabase::Postgres(
            pool,
        )));

        let tmp = std::env::temp_dir().join(format!(
            "vm2-handover-hydrate-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();

        let engine = Arc::new(SchedulerEngine::new(
            scheduler_core::EngineOptions::default(),
        ));
        engine.set_role(Role::Standby);
        let session_bindings = |e: &SchedulerEngine| {
            e.query_sticky(&StickyQuery {
                scope_kind: Some(StickyScopeKind::Session),
                model_family: Some(ModelFamily::Claude),
                ..Default::default()
            })
            .bindings
            .iter()
            .map(|b| b.identity_id.clone())
            .collect::<Vec<CompactString>>()
        };
        // The standby starts without the leader's binding...
        assert!(session_bindings(&engine).is_empty());
        assert_eq!(engine.role(), Role::Standby);

        // ...and holds it once promoted, because the promotion re-reads PostgreSQL after taking the flock.
        let coord =
            HandoverCoordinator::with_options(GatewayRole::Standby, None, tmp.clone(), true, 100);
        assert!(
            coord
                .handle_sigusr2_with_persistence(None, Some(&engine), Some(&store))
                .await
        );
        assert_eq!(engine.role(), Role::Leader);
        assert_eq!(
            session_bindings(&engine),
            vec![CompactString::const_new("sess-from-pg")],
            "promotion must hydrate the bindings the outgoing leader flushed"
        );

        let _ = coord.unlock_bootstrap_fd();
        let _ = std::fs::remove_dir_all(&tmp);
        drop(store);
        if let Ok(admin) = build_pg_pool(&base_pg, 2) {
            if let Ok(c) = admin.get().await {
                let _ = c
                    .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
                    .await;
            }
        }
    }

    #[tokio::test]
    async fn sigusr2_aborts_promotion_when_postgres_hydration_fails() {
        use gateway_store::{StoreDatabase, build_pg_pool};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let port = listener.local_addr().expect("local addr").port();
        drop(listener);

        let url = format!("postgresql://vm2api:testpass@127.0.0.1:{port}/vm2api?connect_timeout=1");
        let pool = build_pg_pool(&url, 1).expect("build pg pool for closed port");
        let store = Arc::new(SchedulerPersistenceStore::new(StoreDatabase::Postgres(
            pool,
        )));

        let tmp = std::env::temp_dir().join(format!(
            "vm2-handover-hydrate-fail-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();

        let engine = Arc::new(SchedulerEngine::new(
            scheduler_core::EngineOptions::default(),
        ));
        engine.set_role(Role::Standby);

        let coord =
            HandoverCoordinator::with_options(GatewayRole::Standby, None, tmp.clone(), true, 100);
        let promoted = coord
            .handle_sigusr2_with_persistence(None, Some(&engine), Some(&store))
            .await;

        assert!(
            !promoted,
            "SIGUSR2 must abort promotion when DB hydration fails"
        );
        assert_eq!(engine.role(), Role::Standby);
        assert_eq!(coord.role(), GatewayRole::Standby);

        #[cfg(unix)]
        {
            let other = HandoverCoordinator::with_options(
                GatewayRole::Standby,
                None,
                tmp.clone(),
                true,
                100,
            );
            let fd = other.ensure_lock_fd().expect("open lock dir fd");
            HandoverCoordinator::flock_retry_eintr(fd, libc::LOCK_EX | libc::LOCK_NB)
                .expect("exclusive data_dir flock must be released on aborted promotion");
            let _ = other.unlock_bootstrap_fd();
        }

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
