use crate::events::{self, EventSink, StdEvents};
use crate::foreign_load::{
    ForeignLoad, LiveLoad, LoadReader, LoadSink, LoadWriter, NoLoadSink, ReaderTimings, empty_load,
    foreign_load_path,
};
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
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;
use tracing::{error, info, warn};

pub mod maintenance;

pub const MUST_FINISH_WAIT: Duration = Duration::from_secs(15);
/// `bg-deploy.sh` waits 20s for `handover-released` after `SIGUSR1`.
pub const HANDOVER_RELEASE_DEADLINE: Duration = Duration::from_secs(17);
pub const DEFAULT_ENTRYPOINT_BIN: &str = "/usr/local/bin/vm2api-entrypoint";

fn report_log_flush(
    signal: &str,
    result: Result<gateway_store::DrainStats, gateway_store::StoreError>,
) {
    match result {
        Ok(stats) if stats.timed_out || stats.errors > 0 => {
            warn!(signal, ?stats, "LogSink flush reported errors or timeout");
        }
        Err(e) => warn!(signal, error = %e, "LogSink flush failed"),
        Ok(_) => {}
    }
}

pub async fn hydrate_scheduler_state_from_store(
    engine: &SchedulerEngine,
    store: &SchedulerPersistenceStore,
    context: &str,
) -> Result<(usize, usize, usize), gateway_store::StoreError> {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let stickies = match store.load_active_sticky_bindings(now_ms).await {
        Ok(rows) => rows,
        Err(e) => {
            warn!(context, table = "scheduler_sticky_bindings", error = %e, "failed to load scheduler state table from DB");
            return Err(e);
        }
    };
    let snapshot = engine.config_snapshot();
    // Standby cannot reserve a writer epoch until SIGUSR2 owns the data-dir lock.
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
    // Read after P/H so a binding committed mid-load covers both pre- and post-bind rows.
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
    let (s_cnt, p_cnt) = if !stickies.is_empty() || !penalties.is_empty() || !watermarks.is_empty()
    {
        let counts = engine.hydrate_persisted_state(&stickies, &penalties, &watermarks);
        info!(
            context,
            sticky_loaded = counts.0,
            penalties_loaded = counts.1,
            watermarks_loaded = watermarks.len(),
            "hydrated scheduler persisted state from DB"
        );
        counts
    } else {
        (0, 0)
    };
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
    let h_cnt = engine.hydrate_credential_health_states(&health_states);
    if h_cnt > 0 {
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
        + drained.sticky_deletes.len()
        + drained.penalty_upserts.len()
        + drained.penalty_deletes.len()
        + drained.sticky_reset_watermarks.len()
        + drained.daily_session_creations.len()
        + drained.credential_health_upserts.len()
        + drained.credential_health_deletes.len()
}

pub async fn drain_and_persist_scheduler_state(
    engine: &SchedulerEngine,
    store: Option<&SchedulerPersistenceStore>,
    context: &str,
) -> usize {
    flush_scheduler_deltas(engine, store, context).await.0
}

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
            match st.persist_drain_outcome(&drained).await {
                Ok(outcome) => {
                    total_persisted += outcome.written;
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

pub struct InflightGuard {
    counter: Arc<InflightCounter>,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        let prev = self.counter.in_flight.fetch_sub(1, Ordering::AcqRel);
        if prev <= 1 {
            self.counter.drain_notify.notify_waiters();
        }
    }
}

#[derive(Default)]
struct InflightCounter {
    in_flight: AtomicUsize,
    drain_notify: Notify,
}

impl InflightCounter {
    fn track(self: &Arc<Self>) -> InflightGuard {
        self.in_flight.fetch_add(1, Ordering::AcqRel);
        InflightGuard {
            counter: Arc::clone(self),
        }
    }

    fn count(&self) -> usize {
        self.in_flight.load(Ordering::Acquire)
    }
}

pub struct HandoverCoordinator {
    role: AtomicU8,
    shutting_down: AtomicBool,
    requests: Arc<InflightCounter>,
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
    codex_takeover_started: Mutex<Option<tokio::time::Instant>>,
    exclusive_pass: tokio::sync::Mutex<ExclusivePass>,
}

enum ExclusivePass {
    Pending,
    RetryCodex,
    Complete,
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
            // Ensure child processes never inherit PID 1's exclusive FD=9 lock.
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
            requests: Arc::default(),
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
            codex_takeover_started: Mutex::new(None),
            exclusive_pass: tokio::sync::Mutex::new(ExclusivePass::Pending),
        }
    }

    pub fn data_dir(&self) -> &std::path::Path {
        &self.data_dir
    }

    pub(crate) fn codex_takeover_pending(&self) -> bool {
        self.role() == GatewayRole::Leader
            && self.codex_takeover_started.lock().is_some_and(|start| {
                start.elapsed() < self.shutdown_drain_timeout() + Duration::from_secs(15)
            })
    }

    pub fn bluegreen_enabled(&self) -> bool {
        self.bluegreen_enabled
    }

    pub fn foreign_load(&self) -> Option<Value> {
        self.load_reader.lock().as_ref().map(LoadReader::snapshot)
    }

    #[cfg(unix)]
    pub fn try_acquire_leader_lock(&self) -> std::io::Result<bool> {
        let fd = self.ensure_lock_fd()?;
        match Self::flock_retry_eintr(fd, libc::LOCK_EX | libc::LOCK_NB) {
            Ok(()) => Ok(true),
            Err(e) if e.raw_os_error() == Some(libc::EWOULDBLOCK) => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub(crate) fn peer_may_be_draining(&self) -> bool {
        if !self.bluegreen_enabled {
            return false;
        }
        let raw = match std::fs::read(foreign_load_path(&self.data_dir)) {
            Ok(raw) => raw,
            Err(e) => return e.kind() != std::io::ErrorKind::NotFound,
        };
        let written_at = serde_json::from_slice::<Value>(&raw)
            .ok()
            .and_then(|doc| doc["at"].as_f64());
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0, |d| d.as_millis() as f64);
        written_at.is_none_or(|at| now - at <= ReaderTimings::default().gone.as_millis() as f64)
    }

    pub(crate) async fn wait_peer_gone(&self, timings: ReaderTimings) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let reader = LoadReader::start(
            foreign_load_path(&self.data_dir),
            Arc::new(ForeignLoad::new(Arc::new(NoLoadSink))),
            timings,
            Some(Box::new(move || {
                let _ = tx.send(());
            })),
            Arc::clone(&self.events),
        );
        let _ = rx.await;
        reader.stop();
    }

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

    pub fn stop_load_writer(&self, remove: bool) {
        if let Some(w) = self.load_writer.lock().take() {
            w.stop(remove);
        }
    }

    pub fn start_load_reader(
        &self,
        on_peer_gone: Option<Box<dyn FnOnce() + Send>>,
        engine: Option<&Arc<SchedulerEngine>>,
    ) {
        let sink = Arc::clone(&self.events);
        let load_sink = Arc::clone(&self.load_sink.lock());
        let foreign = Arc::new(ForeignLoad::new(load_sink).with_scheduler(engine));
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
        self.requests.count()
    }

    pub fn track_request(self: &Arc<Self>) -> InflightGuard {
        self.requests.track()
    }

    pub fn bootstrap_lock_fd(&self) -> Option<i32> {
        let fd = self.lock_fd.load(Ordering::Acquire);
        if fd >= 0 { Some(fd) } else { None }
    }

    pub fn shutdown_drain_timeout(&self) -> Duration {
        Duration::from_millis(self.shutdown_drain_timeout_ms)
    }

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
        self.requests.wait(timeout).await
    }
}

impl InflightCounter {
    async fn wait(&self, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.drain_notify.notified();
            tokio::pin!(notified);
            // Enable waiter before loading in_flight so Drop::notify_waiters cannot race between load and await.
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
}

impl HandoverCoordinator {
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

    #[cfg(test)]
    #[cfg(unix)]
    pub fn lock_bootstrap_fd_exclusive(&self) -> std::io::Result<()> {
        let fd = self.ensure_lock_fd()?;
        Self::flock_retry_eintr(fd, libc::LOCK_EX)
    }

    #[cfg(test)]
    pub async fn handle_sigusr1_with_persistence(
        &self,
        log_sink: Option<&Arc<dyn LogSink>>,
        billing_auth: Option<&Arc<GatewayAuthStore>>,
        engine: Option<&Arc<SchedulerEngine>>,
        scheduler_store: Option<&Arc<SchedulerPersistenceStore>>,
        observability: Option<&Arc<GatewayObservabilityStore>>,
    ) -> bool {
        self.handle_sigusr1_bluegreen(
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

    #[allow(clippy::too_many_arguments)]
    pub async fn handle_sigusr1_bluegreen<MFut, DFut>(
        &self,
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
            // Flush, don't close: draining streams keep writing usage/request logs until SIGTERM.
            if let Some(sink) = log_sink {
                report_log_flush("SIGUSR1", sink.flush_pending(Duration::from_secs(5)).await);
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
            // Keep bootstrap lock on demotion timeout so the peer cannot mutate gates while old ops finish.
            warn!("[handover] demotion timed out; retaining bootstrap lock");
            self.events
                .stdout(&events::handover_released(false, self.in_flight_count()));
            return false;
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

    #[cfg(test)]
    pub async fn handle_sigusr2(&self) -> bool {
        self.handle_sigusr2_with_persistence(None, None).await
    }

    pub async fn handle_sigusr2_with_persistence(
        &self,
        engine: Option<&Arc<SchedulerEngine>>,
        scheduler_store: Option<&Arc<SchedulerPersistenceStore>>,
    ) -> bool {
        self.handle_sigusr2_bluegreen(engine, scheduler_store, &[], None, async { Ok(()) })
            .await
    }

    pub async fn handle_sigusr2_bluegreen<PFut>(
        &self,
        engine: Option<&Arc<SchedulerEngine>>,
        scheduler_store: Option<&Arc<SchedulerPersistenceStore>>,
        activation_tasks: &[String],
        on_peer_gone: Option<Box<dyn FnOnce() + Send>>,
        promote_control_plane: PFut,
    ) -> bool
    where
        PFut: Future<Output = Result<(), String>>,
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
        if self.bluegreen_enabled {
            *self.codex_takeover_started.lock() = Some(tokio::time::Instant::now());
        }
        self.set_role(GatewayRole::Leader);
        if self.bluegreen_enabled {
            self.events
                .stdout(&events::standby_activate("SIGUSR2", activation_tasks));
        }
        if let Err(err) = promote_control_plane.await {
            warn!(error = %err, "control-plane promotion failed on SIGUSR2; aborting standby activation");
            self.set_role(GatewayRole::Standby);
            *self.codex_takeover_started.lock() = None;
            if let Some(eng) = engine {
                eng.set_role(Role::Standby);
            }
            #[cfg(unix)]
            let _ = self.unlock_bootstrap_fd();
            self.events.stderr(&events::standby_activate_failed(&err));
            return false;
        }
        if self.bluegreen_enabled {
            self.start_load_reader(on_peer_gone, engine);
        }
        self.events.stdout(&events::standby_activated());
        true
    }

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
        // Serialize SIGHUP and peer-gone retries so a late failure cannot rearm a verified recovery.
        let mut pass = self.exclusive_pass.lock().await;
        if self.role() != GatewayRole::Leader || matches!(*pass, ExclusivePass::Complete) {
            return;
        }
        let initial = matches!(*pass, ExclusivePass::Pending);
        let (synced, wrap_changed) = if initial {
            self.stop_load_reader();
            self.entrypoint_sync().await
        } else {
            (true, false)
        };
        let codex_recycled = recycle_codex.await;
        let done = if initial {
            let done = mark_exclusive.await;
            *self.codex_takeover_started.lock() = None;
            done
        } else {
            Vec::new()
        };
        let is_codex_verified = |v: &Value| -> bool {
            if let Some(verified) = v.get("verified").and_then(Value::as_bool) {
                return verified;
            }
            let failed_empty = v
                .get("failed")
                .and_then(Value::as_array)
                .is_none_or(Vec::is_empty);
            let deferred_empty = v
                .get("deferred")
                .and_then(Value::as_array)
                .is_none_or(Vec::is_empty);
            let no_skip = v
                .get("skipped_reason")
                .is_none_or(|s| s.is_null() || s.as_str().is_some_and(|x| x.is_empty()));
            failed_empty && deferred_empty && no_skip
        };
        *pass = if is_codex_verified(&codex_recycled) {
            ExclusivePass::Complete
        } else {
            ExclusivePass::RetryCodex
        };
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
    }

    pub async fn handle_sighup_bluegreen<CFut, MFut>(
        &self,
        deferred_keys: Vec<String>,
        recycle_codex: CFut,
        mark_exclusive: MFut,
    ) where
        CFut: Future<Output = Value>,
        MFut: Future<Output = Vec<String>>,
    {
        self.run_exclusive_pass(deferred_keys, recycle_codex, mark_exclusive, None)
            .await;
    }

    pub async fn finalize_sigterm_with_persistence(
        &self,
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
            report_log_flush("SIGTERM", sink.drain(Duration::from_secs(10)).await);
        }
        let usage = async {
            if let Some(obs) = observability {
                let _ = tokio::time::timeout(Duration::from_secs(10), obs.flush()).await;
            }
        };
        let scheduler = async {
            if let Some(eng) = engine {
                let store = scheduler_store.map(Arc::as_ref);
                let _ = drain_and_persist_scheduler_state(eng, store, "SIGTERM").await;
            }
        };
        tokio::join!(usage, scheduler);
        #[cfg(unix)]
        if let Err(e) = self.unlock_bootstrap_fd() {
            warn!(error = %e, "unlock_bootstrap_fd failed during SIGTERM");
        }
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

    fn maintenance_fixture(dir: &std::path::Path) -> maintenance::Maintenance {
        maintenance::Maintenance::open(
            dir,
            Arc::new(SchedulerEngine::new(Default::default())),
            Arc::new(crate::RouteOwnership::embedded_default()),
            false,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn maintenance_corrupt_record_does_not_prevent_startup() {
        use vm2_panel::handlers::release::UpgradeMaintenance;
        let dir = std::env::temp_dir().join(format!("corrupt-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        for bytes in ["", "{", "{}"] {
            std::fs::write(dir.join("panel-upgrade.json"), bytes).unwrap();
            let gate = maintenance_fixture(&dir);
            assert!(gate.admit().is_err());
            assert_eq!(gate.status()["lease_expired"], true);
            gate.command("force_resume", &serde_json::json!({"force_confirm":true}))
                .await
                .unwrap();
            assert!(gate.admit().is_ok());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn maintenance_force_requires_confirmation_and_finished_helper_or_expiry() {
        use serde_json::json;
        use vm2_panel::handlers::release::UpgradeMaintenance;
        let dir = std::env::temp_dir().join(format!("force-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let task = json!({"owner":"one", "previous":"v1.0.0", "target":"v1.0.1", "baseline":"[]"});
        for helper in ["failed", "succeeded", "unknown"] {
            maintenance_fixture(&dir)
                .command("drain", &task)
                .await
                .unwrap();
            let gate = maintenance_fixture(&dir);
            let force =
                |helper, confirmed| json!({"helper_state":helper, "force_confirm":confirmed});
            assert!(
                gate.command("force_resume", &force(helper, false))
                    .await
                    .is_err()
            );
            assert!(
                gate.command("force_resume", &force("running", true))
                    .await
                    .is_err()
            );
            assert!(
                gate.command("force_resume", &force("unknown", true))
                    .await
                    .is_err()
            );
            if helper == "unknown" {
                tokio::time::advance(Duration::from_secs(1801)).await;
                assert!(
                    gate.command("force_resume", &force("running", true))
                        .await
                        .is_err()
                );
            }
            assert!(gate.admit().is_err());
            gate.command("force_resume", &force(helper, true))
                .await
                .unwrap();
            assert!(!dir.join("panel-upgrade.json").exists());
            assert!(gate.admit().is_ok());
            assert!(maintenance_fixture(&dir).admit().is_ok());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn maintenance_cancels_on_timeout_persists_only_the_cutover_and_expires() {
        use serde_json::json;
        use vm2_panel::handlers::release::UpgradeMaintenance;
        let dir = std::env::temp_dir().join(format!("upgrade-gate-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let open = |bg| {
            maintenance::Maintenance::open(
                &dir,
                Arc::new(SchedulerEngine::new(Default::default())),
                Arc::new(crate::RouteOwnership::embedded_default()),
                bg,
            )
            .unwrap()
        };
        let gate = open(false);
        let task = json!({"owner":"one", "previous":"v1.0.0", "target":"v1.0.1", "baseline":"[]"});
        let hold = gate.admit().unwrap();
        assert!(gate.command("drain", &task).await.is_err());
        assert_eq!(gate.status()["timed_out"], true);
        assert_eq!(gate.status()["mode"], "off");
        assert!(gate.admit().is_ok());
        drop(hold);
        gate.command("enable", &json!({"message":"等待更新"}))
            .await
            .unwrap();
        assert!(open(false).admit().is_ok());
        tokio::time::advance(Duration::from_secs(601)).await;
        assert!(gate.admit().is_ok());
        gate.command("drain", &task).await.unwrap();
        let restarted = Arc::new(open(false));
        assert_eq!(restarted.status()["message"], "等待更新");
        assert!(restarted.admit().is_err());
        assert!(open(true).admit().is_ok());
        assert!(open(true).command("drain", &task).await.is_err());
        assert!(restarted.command("disable", &Value::Null).await.is_err());
        assert!(
            restarted
                .command("resume", &json!({"owner":"two"}))
                .await
                .is_err()
        );
        assert!(restarted.admit().is_err());
        restarted.command("resume", &task).await.unwrap();
        assert!(open(false).admit().is_ok());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let env = vm2_slot::env::SlotEnv::empty()
            .with("PORT", &listener.local_addr().unwrap().port().to_string())
            .with("KIN_RATE_REFILL", "1000");
        let panel = axum::Router::new()
            .route("/health", axum::routing::get(|| async { "ok" }))
            .route(
                "/api/panel/version",
                axum::routing::get(|| async { axum::Json(json!({"current_tag":"v1.0.0"})) }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, panel).await.unwrap() });
        restarted.start_recovery(env.clone());
        restarted.command("drain", &task).await.unwrap();
        assert!(restarted.admit().is_err());
        tokio::time::advance(Duration::from_secs(1801)).await;
        tokio::time::resume();
        let wait_for_release = |gate: Arc<maintenance::Maintenance>| async move {
            tokio::time::timeout(Duration::from_secs(2), async {
                while gate.admit().is_err() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
        };
        wait_for_release(restarted.clone()).await;
        assert!(restarted.admit().is_ok());
        assert!(
            !dir.join("panel-upgrade.json").exists(),
            "expired record still on disk"
        );
        assert!(open(false).admit().is_ok());
        let file = dir.join("panel-upgrade.json");
        std::fs::write(&file, json!({"owner":"stale", "previous":"v1.0.0", "target":"v1.0.1", "baseline":"[]", "message":"", "expires":0}).to_string()).unwrap();
        let expired = Arc::new(open(false));
        assert!(expired.admit().is_err());
        expired.start_recovery(env);
        wait_for_release(expired).await;
        assert!(!file.exists());
        server.abort();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn maintenance_on_one_http2_connection_drains_sse_and_rejects_only_new_turns() {
        use axum::body::{Body, Bytes};
        use axum::http::Request;
        use axum::routing::post;
        use http_body_util::BodyExt;
        use hyper_util::rt::{TokioExecutor, TokioIo};
        use tower::ServiceExt;
        use vm2_panel::handlers::release::UpgradeMaintenance;

        let gate = Arc::new(
            maintenance::Maintenance::open(
                &std::env::temp_dir().join(uuid::Uuid::new_v4().to_string()),
                Arc::new(SchedulerEngine::new(Default::default())),
                Arc::new(crate::RouteOwnership::embedded_default()),
                false,
            )
            .unwrap(),
        );
        let eof = Arc::new(Notify::new());
        let hold = eof.clone();
        let calls = Arc::new(AtomicUsize::new(0));
        let upstream = calls.clone();
        let app = crate::build_gateway_router(crate::GatewayHttpState::new(
            Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
            None,
        ))
        .route(
            "/v1/messages",
            post(move || async move {
                if upstream.fetch_add(1, Ordering::Relaxed) != 0 {
                    return ([("content-type", "text/plain")], Body::from("ok"));
                }
                let stream = Body::from_stream(futures_util::stream::unfold(0, move |n| {
                    let hold = hold.clone();
                    async move {
                        if n == 2 {
                            return None;
                        }
                        let data = if n == 0 {
                            "data: start\n\n"
                        } else {
                            hold.notified().await;
                            "data: [DONE]\n\n"
                        };
                        Some((Ok::<_, std::convert::Infallible>(Bytes::from(data)), n + 1))
                    }
                }));
                ([("content-type", "text/event-stream")], stream)
            }),
        );
        let app = gate.clone().wrap(app);
        let (client, server) = tokio::io::duplex(65536);
        tokio::spawn(async move {
            hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                .serve_connection(
                    TokioIo::new(server),
                    hyper::service::service_fn(move |req| app.clone().oneshot(req.map(Body::new))),
                )
                .await
                .unwrap();
        });
        let (mut tx, conn) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(client))
                .await
                .unwrap();
        tokio::spawn(conn);
        let turn = || {
            Request::post("http://localhost/v1/messages")
                .body(Body::empty())
                .unwrap()
        };
        let first = tx.send_request(turn()).await.unwrap();
        assert_eq!(first.status(), 200);
        assert_eq!(first.headers()["content-type"], "text/event-stream");
        let mut first = first.into_body();
        assert_eq!(
            first.frame().await.unwrap().unwrap().into_data().unwrap(),
            "data: start\n\n"
        );
        gate.command("enable", &serde_json::json!({"message":"升级中"}))
            .await
            .unwrap();
        assert_eq!(gate.status()["in_flight"], 1);
        let rejected = tokio::time::timeout(Duration::from_secs(1), tx.send_request(turn()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rejected.status(), 503);
        assert_eq!(rejected.headers()["retry-after"], "600");
        let body: Value =
            serde_json::from_slice(&rejected.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(body["error"]["message"], "升级中");
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        eof.notify_one();
        assert_eq!(
            first.collect().await.unwrap().to_bytes(),
            "data: [DONE]\n\n"
        );
        assert_eq!(gate.status()["in_flight"], 0);
        gate.command("disable", &Value::Null).await.unwrap();
        let next = tx.send_request(turn()).await.unwrap();
        assert_eq!(next.status(), 200);
        assert_eq!(next.into_body().collect().await.unwrap().to_bytes(), "ok");
        assert_eq!(calls.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn wait_inflight_drain_never_loses_wakeup_and_respects_timeout() {
        let coord = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));

        let held = coord.track_request();
        assert!(!coord.wait_inflight_drain(Duration::from_millis(20)).await);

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

            let contended = unsafe { libc::flock(probe_fd, libc::LOCK_EX | libc::LOCK_NB) };
            assert_eq!(contended, -1);

            coord.unlock_bootstrap_fd().unwrap();
            coord.lock_bootstrap_fd_exclusive().unwrap();
            fd1
        };

        assert_ne!(fd_dev_ino(opened_fd), Some(target_id));
        let acquired = unsafe { libc::flock(probe_fd, libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(acquired, 0);
        unsafe {
            let _ = libc::flock(probe_fd, libc::LOCK_UN);
            let _ = libc::close(probe_fd);
        }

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
        let activated = tokio::time::timeout(Duration::from_secs(2), coord.handle_sigusr2())
            .await
            .expect("handle_sigusr2 must not block current-thread Tokio timer/unlocker");
        unlocker.await.unwrap();
        assert!(activated);
        assert_eq!(coord.role(), GatewayRole::Leader);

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

        let engine = Arc::new(SchedulerEngine::new(
            scheduler_core::EngineOptions::default(),
        ));
        assert_eq!(engine.role(), Role::Leader);
        let leader_coord =
            HandoverCoordinator::with_options(GatewayRole::Leader, None, tmp.clone(), true, 100);
        let ok = leader_coord
            .handle_sigusr1_with_persistence(None, None, Some(&engine), None, None)
            .await;
        assert!(ok);
        assert_eq!(leader_coord.role(), GatewayRole::Draining);
        assert_eq!(engine.role(), Role::Standby);

        let standby_engine = Arc::new(SchedulerEngine::new(
            scheduler_core::EngineOptions::default(),
        ));
        standby_engine.set_role(Role::Standby);
        assert_eq!(standby_engine.role(), Role::Standby);
        let standby_coord =
            HandoverCoordinator::with_options(GatewayRole::Standby, None, tmp.clone(), true, 100);
        let promoted = standby_coord
            .handle_sigusr2_with_persistence(Some(&standby_engine), None)
            .await;
        assert!(promoted);
        assert_eq!(standby_coord.role(), GatewayRole::Leader);
        assert_eq!(standby_engine.role(), Role::Leader);
        assert!(standby_coord.codex_takeover_pending());
        standby_coord
            .run_exclusive_pass(vec![], async { Value::Null }, async { vec![] }, None)
            .await;
        assert!(!standby_coord.codex_takeover_pending());

        let _ = standby_coord.unlock_bootstrap_fd();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn sigusr2_rehydrates_sticky_bindings_from_postgres_on_promotion() {
        use compact_str::CompactString;
        use gateway_store::{StoreDatabase, build_pg_pool};
        use scheduler_proto::{ModelFamily, StickyQuery, StickyScopeKind};

        let Some(base_pg) = gateway_store::test_pg_url() else {
            return;
        };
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
        drop(client);

        let sep = if base_pg.contains('?') { '&' } else { '?' };
        let url = format!("{base_pg}{sep}options=-csearch_path%3D{schema}");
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
        assert!(session_bindings(&engine).is_empty());
        assert_eq!(engine.role(), Role::Standby);

        let coord =
            HandoverCoordinator::with_options(GatewayRole::Standby, None, tmp.clone(), true, 100);
        assert!(
            coord
                .handle_sigusr2_with_persistence(Some(&engine), Some(&store))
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
            .handle_sigusr2_with_persistence(Some(&engine), Some(&store))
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

    #[tokio::test]
    async fn p1_9_sighup_retries_failed_codex_recovery_without_rerunning_once_only_exclusive() {
        use serde_json::json;

        let tmp = std::env::temp_dir().join(format!(
            "vm2-handover-codex-retry-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();

        let coord =
            HandoverCoordinator::with_options(GatewayRole::Leader, None, tmp.clone(), false, 100);
        let mark_calls = Arc::new(AtomicUsize::new(0));
        let codex_calls = Arc::new(AtomicUsize::new(0));

        let mc1 = Arc::clone(&mark_calls);
        let cc1 = Arc::clone(&codex_calls);
        coord
            .run_exclusive_pass(
                vec!["deferred-a".into()],
                async move {
                    cc1.fetch_add(1, Ordering::AcqRel);
                    json!({ "recycled_shared": false, "failed": ["shared"] })
                },
                async move {
                    mc1.fetch_add(1, Ordering::AcqRel);
                    vec!["deferred-a".into()]
                },
                None,
            )
            .await;
        assert_eq!(mark_calls.load(Ordering::Acquire), 1);
        assert_eq!(codex_calls.load(Ordering::Acquire), 1);

        let mc2 = Arc::clone(&mark_calls);
        let cc2 = Arc::clone(&codex_calls);
        coord
            .run_exclusive_pass(
                vec!["deferred-a".into()],
                async move {
                    cc2.fetch_add(1, Ordering::AcqRel);
                    json!({ "recycled_shared": true, "failed": [] })
                },
                async move {
                    mc2.fetch_add(1, Ordering::AcqRel);
                    vec!["deferred-a".into()]
                },
                None,
            )
            .await;
        assert_eq!(
            mark_calls.load(Ordering::Acquire),
            1,
            "once-per-process mark_exclusive must run only once"
        );
        assert_eq!(
            codex_calls.load(Ordering::Acquire),
            2,
            "failed Codex recovery must retry on subsequent SIGHUP"
        );

        let mc3 = Arc::clone(&mark_calls);
        let cc3 = Arc::clone(&codex_calls);
        coord
            .run_exclusive_pass(
                vec![],
                async move {
                    cc3.fetch_add(1, Ordering::AcqRel);
                    json!({ "recycled_shared": false, "failed": [] })
                },
                async move {
                    mc3.fetch_add(1, Ordering::AcqRel);
                    vec![]
                },
                None,
            )
            .await;
        assert_eq!(mark_calls.load(Ordering::Acquire), 1);
        assert_eq!(codex_calls.load(Ordering::Acquire), 2);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn p1_h_sighup_keeps_retry_armed_on_missing_binary_and_deferred_until_verified() {
        use serde_json::json;

        let tmp = std::env::temp_dir().join(format!(
            "vm2-handover-p1h-{}-{}",
            std::process::id(),
            vm2_jscompat::time::now_millis()
        ));
        let _ = std::fs::create_dir_all(&tmp);
        let coord =
            HandoverCoordinator::with_options(GatewayRole::Leader, None, tmp.clone(), false, 100);
        let codex_calls = Arc::new(AtomicUsize::new(0));

        let c1 = Arc::clone(&codex_calls);
        coord
            .run_exclusive_pass(
                vec![],
                async move {
                    c1.fetch_add(1, Ordering::AcqRel);
                    json!({
                        "recycled": [],
                        "deferred": [],
                        "failed": [],
                        "checked": false,
                        "skipped_reason": "binary_missing",
                        "verified": false
                    })
                },
                async { vec![] },
                None,
            )
            .await;
        assert_eq!(codex_calls.load(Ordering::Acquire), 1);

        let c2 = Arc::clone(&codex_calls);
        coord
            .run_exclusive_pass(
                vec![],
                async move {
                    c2.fetch_add(1, Ordering::AcqRel);
                    json!({
                        "recycled": [],
                        "deferred": ["shared"],
                        "failed": [],
                        "checked": false,
                        "skipped_reason": "inflight_busy",
                        "verified": false
                    })
                },
                async { vec![] },
                None,
            )
            .await;
        assert_eq!(codex_calls.load(Ordering::Acquire), 2);

        let c3 = Arc::clone(&codex_calls);
        coord
            .run_exclusive_pass(
                vec![],
                async move {
                    c3.fetch_add(1, Ordering::AcqRel);
                    json!({
                        "recycled": ["shared"],
                        "deferred": [],
                        "failed": [],
                        "checked": true,
                        "skipped_reason": null,
                        "verified": true
                    })
                },
                async { vec![] },
                None,
            )
            .await;
        assert_eq!(codex_calls.load(Ordering::Acquire), 3);

        let c4 = Arc::clone(&codex_calls);
        coord
            .run_exclusive_pass(
                vec![],
                async move {
                    c4.fetch_add(1, Ordering::AcqRel);
                    json!({ "verified": true })
                },
                async { vec![] },
                None,
            )
            .await;
        assert_eq!(codex_calls.load(Ordering::Acquire), 3);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn p1_2_sigusr2_control_plane_promotion_failure_aborts_and_unlocks() {
        let tmp = std::env::temp_dir().join(format!(
            "vm2-handover-p12-fail-{}-{}",
            std::process::id(),
            vm2_jscompat::time::now_millis()
        ));
        let _ = std::fs::create_dir_all(&tmp);
        let engine = Arc::new(SchedulerEngine::new(
            scheduler_core::EngineOptions::default(),
        ));
        engine.set_role(Role::Standby);
        let coord =
            HandoverCoordinator::with_options(GatewayRole::Standby, None, tmp.clone(), true, 100);
        let promoted = coord
            .handle_sigusr2_bluegreen(Some(&engine), None, &["cluster".to_owned()], None, async {
                Err("cluster promotion failed: simulated pg error".to_owned())
            })
            .await;
        assert!(
            !promoted,
            "SIGUSR2 must abort and never emit standby-activated when control-plane promotion fails"
        );
        assert_eq!(coord.role(), GatewayRole::Standby);
        assert_eq!(engine.role(), Role::Standby);

        #[cfg(unix)]
        {
            let other = HandoverCoordinator::with_options(
                GatewayRole::Standby,
                None,
                tmp.clone(),
                true,
                100,
            );
            assert!(
                other.try_acquire_leader_lock().unwrap(),
                "failed control-plane promotion must release bootstrap flock"
            );
            let _ = other.unlock_bootstrap_fd();
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
