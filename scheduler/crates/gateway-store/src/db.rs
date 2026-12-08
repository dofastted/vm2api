use crate::config::{
    DEFAULT_PG_CONNECT_TIMEOUT_MS, DEFAULT_PG_POOL_MAX, DbBackend, MAX_PG_POOL_MAX,
    MIN_PG_POOL_MAX, StoreConfig,
};
use crate::error::StoreError;
use deadpool_postgres::{
    Manager, ManagerConfig, Pool as PgPool, RecyclingMethod, Runtime, Timeouts,
};
use parking_lot::Mutex;
use rusqlite::{Connection, OpenFlags};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

const DEFAULT_SQLITE_READ_CONNS: usize = 4;
const DEFAULT_SQLITE_BATCH_INTERVAL_MS: u64 = 50;
const DEFAULT_SQLITE_BATCH_MAX: usize = 256;
const DEFAULT_PG_WAIT_TIMEOUT_MS: u64 = 10_000;
const DEFAULT_PG_RECYCLE_TIMEOUT_MS: u64 = 5_000;
const DEFAULT_PG_KEEPALIVE_IDLE_SECS: u64 = 30;
const DEFAULT_PG_APPLICATION_NAME: &str = "vm2api-gateway";

type WriteFn = Box<dyn FnOnce(&Connection) -> Result<(), StoreError> + Send + 'static>;

enum WriterCmd {
    /// Execute a single closure immediately (in its own transaction or auto-commit) and return result.
    Immediate(Box<dyn FnOnce(&mut Connection) + Send + 'static>),
    /// Queue a write closure for the 50ms micro-batch transaction actor.
    Batched {
        op: WriteFn,
        on_done: Option<oneshot::Sender<Result<(), StoreError>>>,
    },
    /// Force-flush all queued batched operations immediately and signal completion.
    Flush(oneshot::Sender<()>),
    /// Flush remaining operations and terminate the writer thread cleanly.
    Shutdown(oneshot::Sender<()>),
}

/// SQLite WAL database handle combining:
/// 1. A dedicated single-writer OS thread actor (`busy_timeout=10000`, 50ms batch commit,
///    zero `SQLITE_BUSY` under high concurrency), and
/// 2. A separate read-only connection pool (`query_only=ON`, `busy_timeout=10000`) executed
///    off the Tokio runtime via `spawn_blocking`.
pub struct SqliteStore {
    db_path: PathBuf,
    writer_tx: mpsc::Sender<WriterCmd>,
    writer_thread: Mutex<Option<JoinHandle<()>>>,
    read_conns: Vec<Arc<Mutex<Connection>>>,
    read_cursor: AtomicUsize,
    closed: AtomicBool,
}

impl SqliteStore {
    pub fn open(db_path: impl Into<PathBuf>) -> Result<Arc<Self>, StoreError> {
        Self::open_with_options(
            db_path,
            DEFAULT_SQLITE_READ_CONNS,
            Duration::from_millis(DEFAULT_SQLITE_BATCH_INTERVAL_MS),
            DEFAULT_SQLITE_BATCH_MAX,
        )
    }

    pub fn open_with_options(
        db_path: impl Into<PathBuf>,
        read_pool_size: usize,
        batch_interval: Duration,
        batch_max: usize,
    ) -> Result<Arc<Self>, StoreError> {
        let db_path = db_path.into();
        if let Some(parent) = db_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }

        // Open writer connection first so WAL journal mode is initialized on disk
        // before opening read-only connections.
        let writer_conn = open_sqlite_writer(&db_path)?;

        let read_count = read_pool_size.max(1);
        let mut read_conns = Vec::with_capacity(read_count);
        for _ in 0..read_count {
            let conn = open_sqlite_reader(&db_path)?;
            read_conns.push(Arc::new(Mutex::new(conn)));
        }

        let (writer_tx, writer_rx) = mpsc::channel::<WriterCmd>();
        let effective_interval = batch_interval.max(Duration::from_millis(5));
        let effective_max = batch_max.max(1);

        let handle = thread::Builder::new()
            .name("gateway-sqlite-writer".to_string())
            .spawn(move || {
                run_sqlite_writer_loop(writer_conn, writer_rx, effective_interval, effective_max);
            })
            .map_err(|e| StoreError::Database(format!("failed to spawn sqlite writer: {e}")))?;

        Ok(Arc::new(Self {
            db_path,
            writer_tx,
            writer_thread: Mutex::new(Some(handle)),
            read_conns,
            read_cursor: AtomicUsize::new(0),
            closed: AtomicBool::new(false),
        }))
    }

    pub fn path(&self) -> &Path {
        &self.db_path
    }

    /// Execute a read-only query on the dedicated SQLite read pool using `spawn_blocking`.
    pub async fn read<T, F>(&self, f: F) -> Result<T, StoreError>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T, StoreError> + Send + 'static,
    {
        let idx = self.read_cursor.fetch_add(1, Ordering::Relaxed) % self.read_conns.len();
        let conn = Arc::clone(&self.read_conns[idx]);
        tokio::task::spawn_blocking(move || {
            let guard = conn.lock();
            f(&guard)
        })
        .await
        .map_err(|e| StoreError::Database(format!("sqlite read task join error: {e}")))?
    }

    /// Execute an immediate write closure on the single-writer actor and await its return value.
    pub async fn write<T, F>(&self, f: F) -> Result<T, StoreError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T, StoreError> + Send + 'static,
    {
        let (tx, rx) = oneshot::channel();
        let cmd = WriterCmd::Immediate(Box::new(move |conn: &mut Connection| {
            let _ = tx.send(f(conn));
        }));
        self.writer_tx
            .send(cmd)
            .map_err(|_| StoreError::Database("sqlite writer actor closed".to_string()))?;
        rx.await
            .map_err(|_| StoreError::Database("sqlite writer dropped response".to_string()))?
    }

    /// Enqueue a write closure into the 50ms micro-batch commit window (fire-and-forget).
    pub fn enqueue_batched<F>(&self, op: F) -> Result<(), StoreError>
    where
        F: FnOnce(&Connection) -> Result<(), StoreError> + Send + 'static,
    {
        self.writer_tx
            .send(WriterCmd::Batched {
                op: Box::new(op),
                on_done: None,
            })
            .map_err(|_| StoreError::Database("sqlite writer actor closed".to_string()))
    }

    /// Enqueue a write closure into the 50ms micro-batch commit window and await commit completion.
    pub async fn write_batched<F>(&self, op: F) -> Result<(), StoreError>
    where
        F: FnOnce(&Connection) -> Result<(), StoreError> + Send + 'static,
    {
        let (tx, rx) = oneshot::channel();
        self.writer_tx
            .send(WriterCmd::Batched {
                op: Box::new(op),
                on_done: Some(tx),
            })
            .map_err(|_| StoreError::Database("sqlite writer actor closed".to_string()))?;
        rx.await
            .map_err(|_| StoreError::Database("sqlite writer dropped batch response".to_string()))?
    }

    /// Flush all pending micro-batched writes immediately.
    pub async fn flush(&self) -> Result<(), StoreError> {
        let (tx, rx) = oneshot::channel();
        self.writer_tx
            .send(WriterCmd::Flush(tx))
            .map_err(|_| StoreError::Database("sqlite writer actor closed".to_string()))?;
        rx.await
            .map_err(|_| StoreError::Database("sqlite writer dropped flush ack".to_string()))
    }

    /// Flush and gracefully stop the single-writer actor thread.
    pub async fn shutdown(&self) -> Result<(), StoreError> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let (tx, rx) = oneshot::channel();
        let _ = self.writer_tx.send(WriterCmd::Shutdown(tx));
        let _ = rx.await;
        let handle = self.writer_thread.lock().take();
        if let Some(handle) = handle {
            let _ = tokio::task::spawn_blocking(move || handle.join()).await;
        }
        Ok(())
    }
}

impl Drop for SqliteStore {
    fn drop(&mut self) {
        if !self.closed.swap(true, Ordering::SeqCst) {
            let (tx, _rx) = oneshot::channel();
            let _ = self.writer_tx.send(WriterCmd::Shutdown(tx));
        }
        if let Some(handle) = self.writer_thread.lock().take() {
            let _ = handle.join();
        }
    }
}

fn open_sqlite_writer(path: &Path) -> Result<Connection, StoreError> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| StoreError::Database(format!("sqlite open writer failed: {e}")))?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA busy_timeout = 10000;
         PRAGMA foreign_keys = ON;",
    )
    .map_err(|e| StoreError::Database(format!("sqlite writer pragma failed: {e}")))?;
    Ok(conn)
}

fn open_sqlite_reader(path: &Path) -> Result<Connection, StoreError> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| StoreError::Database(format!("sqlite open reader failed: {e}")))?;
    conn.execute_batch(
        "PRAGMA query_only = ON;
         PRAGMA busy_timeout = 10000;",
    )
    .map_err(|e| StoreError::Database(format!("sqlite reader pragma failed: {e}")))?;
    Ok(conn)
}

struct PendingBatchItem {
    op: WriteFn,
    on_done: Option<oneshot::Sender<Result<(), StoreError>>>,
}

fn flush_sqlite_batch(conn: &mut Connection, batch: &mut Vec<PendingBatchItem>) {
    if batch.is_empty() {
        return;
    }
    let items = std::mem::take(batch);
    if let Err(err) = conn.execute_batch("BEGIN IMMEDIATE") {
        let msg = format!("sqlite BEGIN IMMEDIATE failed: {err}");
        for item in items {
            if let Some(tx) = item.on_done {
                let _ = tx.send(Err(StoreError::Database(msg.clone())));
            }
        }
        return;
    }

    let mut results = Vec::with_capacity(items.len());
    for (idx, item) in items.into_iter().enumerate() {
        let sp = format!("sp_b_{idx}");
        let sp_ok = conn.execute_batch(&format!("SAVEPOINT {sp}")).is_ok();
        let res = (item.op)(conn);
        if sp_ok {
            if res.is_ok() {
                let _ = conn.execute_batch(&format!("RELEASE SAVEPOINT {sp}"));
            } else {
                let _ = conn.execute_batch(&format!(
                    "ROLLBACK TO SAVEPOINT {sp}; RELEASE SAVEPOINT {sp}"
                ));
            }
        }
        results.push((item.on_done, res));
    }

    if let Err(commit_err) = conn.execute_batch("COMMIT") {
        let _ = conn.execute_batch("ROLLBACK");
        let msg = format!("sqlite COMMIT failed: {commit_err}");
        for (tx, _) in results {
            if let Some(tx) = tx {
                let _ = tx.send(Err(StoreError::Database(msg.clone())));
            }
        }
        return;
    }

    for (tx, res) in results {
        if let Some(tx) = tx {
            let _ = tx.send(res);
        }
    }
}

fn run_sqlite_writer_loop(
    mut conn: Connection,
    rx: mpsc::Receiver<WriterCmd>,
    batch_interval: Duration,
    batch_max: usize,
) {
    let mut pending: Vec<PendingBatchItem> = Vec::with_capacity(batch_max.min(256));
    let mut deadline: Option<Instant> = None;

    loop {
        let cmd = if let Some(dl) = deadline {
            let wait = dl.saturating_duration_since(Instant::now());
            match rx.recv_timeout(wait) {
                Ok(c) => Some(c),
                Err(RecvTimeoutError::Timeout) => {
                    flush_sqlite_batch(&mut conn, &mut pending);
                    deadline = None;
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => None,
            }
        } else {
            rx.recv().ok()
        };

        let Some(cmd) = cmd else {
            flush_sqlite_batch(&mut conn, &mut pending);
            break;
        };

        match cmd {
            WriterCmd::Batched { op, on_done } => {
                if pending.is_empty() {
                    deadline = Some(Instant::now() + batch_interval);
                }
                pending.push(PendingBatchItem { op, on_done });
                if pending.len() >= batch_max {
                    flush_sqlite_batch(&mut conn, &mut pending);
                    deadline = None;
                }
            }
            WriterCmd::Immediate(f) => {
                // Drain pending batched writes before immediate read-modify-write so
                // immediate writes always observe prior enqueued mutations.
                if !pending.is_empty() {
                    flush_sqlite_batch(&mut conn, &mut pending);
                    deadline = None;
                }
                f(&mut conn);
            }
            WriterCmd::Flush(ack) => {
                flush_sqlite_batch(&mut conn, &mut pending);
                deadline = None;
                let _ = ack.send(());
            }
            WriterCmd::Shutdown(ack) => {
                flush_sqlite_batch(&mut conn, &mut pending);
                let _ = ack.send(());
                break;
            }
        }
    }
}

/// Production PostgreSQL 18 pool and TCP keepalive tuning options.
#[derive(Clone, Debug)]
pub struct PgPoolOptions {
    pub max_size: usize,
    pub connect_timeout: Duration,
    pub wait_timeout: Duration,
    pub create_timeout: Duration,
    pub recycle_timeout: Duration,
    pub keepalives: bool,
    pub keepalives_idle: Duration,
    pub application_name: String,
}

impl Default for PgPoolOptions {
    fn default() -> Self {
        Self {
            max_size: DEFAULT_PG_POOL_MAX,
            connect_timeout: Duration::from_millis(DEFAULT_PG_CONNECT_TIMEOUT_MS),
            wait_timeout: Duration::from_millis(DEFAULT_PG_WAIT_TIMEOUT_MS),
            create_timeout: Duration::from_millis(DEFAULT_PG_CONNECT_TIMEOUT_MS),
            recycle_timeout: Duration::from_millis(DEFAULT_PG_RECYCLE_TIMEOUT_MS),
            keepalives: true,
            keepalives_idle: Duration::from_secs(DEFAULT_PG_KEEPALIVE_IDLE_SECS),
            application_name: DEFAULT_PG_APPLICATION_NAME.to_string(),
        }
    }
}

impl PgPoolOptions {
    pub fn from_store_config(config: &StoreConfig) -> Self {
        let connect_timeout =
            Duration::from_millis(config.pg_connect_timeout_ms.clamp(1_000, 120_000));
        Self {
            max_size: config.pg_pool_max.clamp(MIN_PG_POOL_MAX, MAX_PG_POOL_MAX),
            connect_timeout,
            create_timeout: connect_timeout,
            ..Self::default()
        }
    }
}

/// Parse a PostgreSQL URL into a `tokio_postgres::Config` hardened with connect timeout,
/// TCP keepalive, and `application_name`.
pub fn configure_pg_client_config(
    database_url: &str,
    opts: &PgPoolOptions,
) -> Result<tokio_postgres::Config, StoreError> {
    let mut pg_cfg: tokio_postgres::Config = database_url
        .parse()
        .map_err(|e| StoreError::Config(format!("invalid postgres database_url: {e}")))?;
    pg_cfg.connect_timeout(opts.connect_timeout);
    pg_cfg.keepalives(opts.keepalives);
    pg_cfg.keepalives_idle(opts.keepalives_idle);
    if !opts.application_name.is_empty() {
        pg_cfg.application_name(&opts.application_name);
    }
    Ok(pg_cfg)
}

/// Build a production-hardened `deadpool-postgres` connection pool with connect/wait/create/recycle
/// timeouts, TCP keepalives, `application_name`, and `RecyclingMethod::Fast`.
pub fn build_pg_pool_with_options(
    database_url: &str,
    opts: &PgPoolOptions,
) -> Result<PgPool, StoreError> {
    let pg_cfg = configure_pg_client_config(database_url, opts)?;
    let mgr_cfg = ManagerConfig {
        recycling_method: RecyclingMethod::Fast,
    };
    let mgr = Manager::from_config(pg_cfg, tokio_postgres::NoTls, mgr_cfg);
    PgPool::builder(mgr)
        .max_size(opts.max_size.clamp(2, MAX_PG_POOL_MAX))
        .timeouts(Timeouts {
            wait: Some(opts.wait_timeout),
            create: Some(opts.create_timeout),
            recycle: Some(opts.recycle_timeout),
        })
        .runtime(Runtime::Tokio1)
        .build()
        .map_err(|e| StoreError::Database(format!("failed to create postgres pool: {e}")))
}

/// Build a `deadpool-postgres` connection pool from a PostgreSQL connection URL.
pub fn build_pg_pool(database_url: &str, max_size: usize) -> Result<PgPool, StoreError> {
    let opts = PgPoolOptions {
        max_size: max_size.max(2),
        ..PgPoolOptions::default()
    };
    build_pg_pool_with_options(database_url, &opts)
}

/// Unified database backend handle shared by `AuthStore`, `LogSink`, `RuntimeViewStore`, and `RiskSnapshotStore`.
#[derive(Clone)]
pub enum StoreDatabase {
    Sqlite(Arc<SqliteStore>),
    Postgres(PgPool),
}

impl StoreDatabase {
    pub fn open(config: &StoreConfig) -> Result<Self, StoreError> {
        match config.db_driver {
            DbBackend::Sqlite => {
                let db_path = config.data_dir.join("kin.db");
                Ok(Self::Sqlite(SqliteStore::open(db_path)?))
            }
            DbBackend::Postgres => {
                let url = config.database_url.as_deref().ok_or_else(|| {
                    StoreError::Config(
                        "StoreConfig.db_driver=postgres requires database_url".to_string(),
                    )
                })?;
                let opts = PgPoolOptions::from_store_config(config);
                Ok(Self::Postgres(build_pg_pool_with_options(url, &opts)?))
            }
        }
    }

    pub fn backend(&self) -> DbBackend {
        match self {
            Self::Sqlite(_) => DbBackend::Sqlite,
            Self::Postgres(_) => DbBackend::Postgres,
        }
    }

    pub fn pg_pool_status(&self) -> Option<(usize, usize)> {
        match self {
            Self::Postgres(pool) => {
                let st = pool.status();
                Some((st.size, st.available))
            }
            Self::Sqlite(_) => None,
        }
    }

    pub fn as_sqlite(&self) -> Option<&Arc<SqliteStore>> {
        match self {
            Self::Sqlite(s) => Some(s),
            Self::Postgres(_) => None,
        }
    }

    pub fn as_postgres(&self) -> Option<&PgPool> {
        match self {
            Self::Postgres(p) => Some(p),
            Self::Sqlite(_) => None,
        }
    }
}
