use crate::clock::Clock;
use crate::dialer::TunnelStream;
use crate::error::ProxyError;
use bytes::Bytes;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use socket2::SockRef;
use std::io::{self, ErrorKind};
use std::net::Shutdown;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::Notify;

const MAX_READ_BURST_PER_CHECKOUT: usize = 4;

/// Bounded reusable byte-buffer pool for readiness-driven L4 forwarding.
/// Idle connections hold **zero** relay buffers (`readable().await` checks out a
/// buffer only when data is ready and returns it immediately on `WouldBlock`/EOF).
pub struct BufferPool {
    buf_size: usize,
    max_pooled: usize,
    free: Mutex<Vec<Vec<u8>>>,
    in_use: AtomicUsize,
    pooled: AtomicUsize,
    allocations: AtomicU64,
    reuses: AtomicU64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BufferPoolStats {
    pub buf_size: usize,
    pub max_pooled: usize,
    pub in_use: usize,
    pub pooled: usize,
    pub allocations: u64,
    pub reuses: u64,
}

impl BufferPool {
    pub fn new(buf_size: usize, max_pooled: usize) -> Arc<Self> {
        let buf_size = buf_size.clamp(1024, 64 * 1024);
        Arc::new(Self {
            buf_size,
            max_pooled,
            free: Mutex::new(Vec::with_capacity(max_pooled.min(256))),
            in_use: AtomicUsize::new(0),
            pooled: AtomicUsize::new(0),
            allocations: AtomicU64::new(0),
            reuses: AtomicU64::new(0),
        })
    }

    pub fn checkout(self: &Arc<Self>) -> PooledBuf {
        let maybe = {
            let mut free = self.free.lock();
            free.pop()
        };
        let buf = match maybe {
            Some(mut v) => {
                self.pooled.fetch_sub(1, Ordering::Relaxed);
                self.reuses.fetch_add(1, Ordering::Relaxed);
                v.resize(self.buf_size, 0);
                v
            }
            None => {
                self.allocations.fetch_add(1, Ordering::Relaxed);
                vec![0u8; self.buf_size]
            }
        };
        self.in_use.fetch_add(1, Ordering::Relaxed);
        PooledBuf {
            pool: Arc::clone(self),
            buf: Some(buf),
        }
    }

    pub fn stats(&self) -> BufferPoolStats {
        BufferPoolStats {
            buf_size: self.buf_size,
            max_pooled: self.max_pooled,
            in_use: self.in_use.load(Ordering::Relaxed),
            pooled: self.pooled.load(Ordering::Relaxed),
            allocations: self.allocations.load(Ordering::Relaxed),
            reuses: self.reuses.load(Ordering::Relaxed),
        }
    }
}

/// RAII checked-out buffer; automatically returned to `BufferPool` on drop.
pub struct PooledBuf {
    pool: Arc<BufferPool>,
    buf: Option<Vec<u8>>,
}

impl Deref for PooledBuf {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        self.buf.as_deref().unwrap_or(&[])
    }
}

impl DerefMut for PooledBuf {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.buf.as_deref_mut().unwrap_or(&mut [])
    }
}

impl Drop for PooledBuf {
    fn drop(&mut self) {
        self.pool.in_use.fetch_sub(1, Ordering::Relaxed);
        if let Some(buf) = self.buf.take() {
            if buf.capacity() == self.pool.buf_size && self.pool.max_pooled > 0 {
                let mut free = self.pool.free.lock();
                if free.len() < self.pool.max_pooled {
                    free.push(buf);
                    self.pool.pooled.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }
}

/// RAII tracker for graceful connection draining on `SIGTERM`/`SIGINT`.
#[derive(Debug, Default)]
pub struct InflightTracker {
    active: AtomicUsize,
    zero_notify: Notify,
}

impl InflightTracker {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn enter(self: &Arc<Self>) -> InflightGuard {
        self.active.fetch_add(1, Ordering::AcqRel);
        InflightGuard {
            tracker: Arc::clone(self),
        }
    }

    pub fn active(&self) -> usize {
        self.active.load(Ordering::Acquire)
    }

    /// Wait until all `InflightGuard`s drop or `timeout` elapses.
    /// Returns remaining active count (`0` means clean drain).
    pub async fn drain(&self, timeout: Duration) -> usize {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.zero_notify.notified();
            let count = self.active.load(Ordering::Acquire);
            if count == 0 {
                return 0;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return self.active.load(Ordering::Acquire);
            }
        }
    }
}

pub struct InflightGuard {
    tracker: Arc<InflightTracker>,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        if self.tracker.active.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.tracker.zero_notify.notify_waiters();
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct RelayStats {
    pub client_to_upstream: u64,
    pub upstream_to_client: u64,
}

/// Bidirectional readiness-driven pooled TCP relay.
///
/// - **Zero idle buffer footprint**: buffers are checked out from `pool` only after
///   `readable().await` returns and released immediately on `WouldBlock`, EOF, or
///   after a small fairness burst (`MAX_READ_BURST_PER_CHECKOUT`).
/// - **Idle close only** (`idle_close`, default 7m): sliding window reset on bytes
///   in either direction; **intentionally NO total stream duration cap**.
pub async fn relay_tcp_bidirectional(
    client: TunnelStream,
    upstream: TunnelStream,
    dest: &str,
    pool: &Arc<BufferPool>,
    idle_close: Duration,
    clock: &Arc<dyn Clock>,
) -> Result<RelayStats, ProxyError> {
    let (client_tcp, client_prefix) = client.into_parts();
    let (up_tcp, up_prefix) = upstream.into_parts();
    let client_arc = Arc::new(client_tcp);
    let up_arc = Arc::new(up_tcp);

    let last_activity = Arc::new(AtomicU64::new(clock.now_ms()));
    let c2u_bytes = Arc::new(AtomicU64::new(0));
    let u2c_bytes = Arc::new(AtomicU64::new(0));

    let c2u = copy_one_direction(
        Arc::clone(&client_arc),
        client_prefix,
        Arc::clone(&up_arc),
        Arc::clone(pool),
        Arc::clone(&last_activity),
        Arc::clone(&c2u_bytes),
        Arc::clone(clock),
    );
    let u2c = copy_one_direction(
        Arc::clone(&up_arc),
        up_prefix,
        Arc::clone(&client_arc),
        Arc::clone(pool),
        Arc::clone(&last_activity),
        Arc::clone(&u2c_bytes),
        Arc::clone(clock),
    );

    let idle_ms = u64::try_from(idle_close.as_millis()).unwrap_or(u64::MAX);
    let watchdog = async {
        if idle_close.is_zero() {
            std::future::pending::<()>().await;
            return;
        }
        loop {
            let last = last_activity.load(Ordering::Acquire);
            let now = clock.now_ms();
            let elapsed = now.saturating_sub(last);
            if elapsed >= idle_ms {
                shutdown_both(&client_arc);
                shutdown_both(&up_arc);
                return;
            }
            tokio::time::sleep(Duration::from_millis(idle_ms - elapsed)).await;
        }
    };

    let outcome = tokio::select! {
        (res_a, res_b) = async { tokio::join!(c2u, u2c) } => {
            classify_relay(dest, res_a, res_b, RelayStats {
                client_to_upstream: c2u_bytes.load(Ordering::Relaxed),
                upstream_to_client: u2c_bytes.load(Ordering::Relaxed),
            })
        }
        () = watchdog => {
            Err(ProxyError::IdleClose {
                dest: dest.to_owned(),
            })
        }
    };

    shutdown_both(&client_arc);
    shutdown_both(&up_arc);
    outcome
}

async fn copy_one_direction(
    src: Arc<TcpStream>,
    prefix: Bytes,
    dst: Arc<TcpStream>,
    pool: Arc<BufferPool>,
    last_activity: Arc<AtomicU64>,
    counter: Arc<AtomicU64>,
    clock: Arc<dyn Clock>,
) -> io::Result<()> {
    if !prefix.is_empty() {
        write_all_ready(&dst, &prefix).await?;
        counter.fetch_add(prefix.len() as u64, Ordering::Relaxed);
        last_activity.store(clock.now_ms(), Ordering::Release);
    }

    loop {
        // Hold ZERO buffer while awaiting socket readiness.
        src.readable().await?;

        let mut buf = pool.checkout();
        let mut hit_eof = false;
        for _ in 0..MAX_READ_BURST_PER_CHECKOUT {
            match src.try_read(&mut buf) {
                Ok(0) => {
                    hit_eof = true;
                    break;
                }
                Ok(n) => {
                    last_activity.store(clock.now_ms(), Ordering::Release);
                    write_all_ready(&dst, &buf[..n]).await?;
                    counter.fetch_add(n as u64, Ordering::Relaxed);
                    last_activity.store(clock.now_ms(), Ordering::Release);
                }
                Err(ref e) if e.kind() == ErrorKind::WouldBlock => {
                    break;
                }
                Err(e) => {
                    drop(buf);
                    shutdown_write(&dst);
                    return Err(e);
                }
            }
        }
        drop(buf);

        if hit_eof {
            shutdown_write(&dst);
            return Ok(());
        }
    }
}

async fn write_all_ready(dst: &TcpStream, data: &[u8]) -> io::Result<()> {
    let mut off = 0usize;
    while off < data.len() {
        match dst.try_write(&data[off..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::WriteZero,
                    "write zero bytes to peer",
                ));
            }
            Ok(n) => off += n,
            Err(ref e) if e.kind() == ErrorKind::WouldBlock => {
                dst.writable().await?;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn shutdown_write(stream: &TcpStream) {
    let _ = SockRef::from(stream).shutdown(Shutdown::Write);
}

fn shutdown_both(stream: &TcpStream) {
    let _ = SockRef::from(stream).shutdown(Shutdown::Both);
}

fn is_benign_end(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        ErrorKind::UnexpectedEof
            | ErrorKind::BrokenPipe
            | ErrorKind::NotConnected
            | ErrorKind::ConnectionAborted
    )
}

fn classify_relay(
    dest: &str,
    a: io::Result<()>,
    b: io::Result<()>,
    stats: RelayStats,
) -> Result<RelayStats, ProxyError> {
    for res in [a, b] {
        if let Err(e) = res {
            if !is_benign_end(&e) {
                return Err(ProxyError::SpliceReset {
                    dest: dest.to_owned(),
                    message: e.to_string(),
                });
            }
        }
    }
    Ok(stats)
}
