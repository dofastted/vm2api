//! Supervised connection to one node (`ssh-link.mjs:480 SshLink`).
//!
//! States: `idle → connecting → ready`; a drop from `ready` goes to `backoff` and retries with
//! capped exponential delay (±20 % jitter). Host-key mismatch and auth failure go to `error` and
//! stay there until an operator reconnects: retrying would keep feeding credentials to a
//! possibly impersonated host or trip sshd lockouts. Each connect asks the resolver for fresh
//! credentials (and a fresh jump stream). A generation counter drops results of superseded
//! attempts. Per-connection state (bridge slots, transports, SFTP) lives with the session, so a
//! reconnect starts clean.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use parking_lot::Mutex;
use tokio::sync::watch;

use crate::error::ClusterError;
use crate::ssh::backoff::backoff_delay_ms;
use crate::ssh::bridge::Bridges;
use crate::ssh::client::HostKey;
use crate::ssh::session::SshSession;

/// Link state (`link.state`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkState {
    Idle,
    Connecting,
    Ready,
    Backoff,
    Error,
}

impl LinkState {
    pub fn as_str(self) -> &'static str {
        match self {
            LinkState::Idle => "idle",
            LinkState::Connecting => "connecting",
            LinkState::Ready => "ready",
            LinkState::Backoff => "backoff",
            LinkState::Error => "error",
        }
    }
}

/// `{ code, message }` of the last failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkError {
    pub code: String,
    pub message: String,
}

/// A live connection plus its per-connection bridge bookkeeping.
#[derive(Clone)]
pub struct Conn {
    pub session: Arc<dyn SshSession>,
    pub bridges: Arc<Bridges>,
    pub host_key: HostKey,
}

impl Conn {
    pub fn new(session: Arc<dyn SshSession>, host_key: HostKey) -> Self {
        Self {
            session,
            bridges: Arc::new(Bridges::new()),
            host_key,
        }
    }
}

pub type ConnectFut = Pin<Box<dyn Future<Output = Result<Conn, ClusterError>> + Send>>;
/// `resolveTarget()` + `connectSsh(target)` in one: a fresh attempt each call.
pub type Connector = Arc<dyn Fn() -> ConnectFut + Send + Sync>;

/// Time source and jitter (tests pin them).
pub trait LinkClock: Send + Sync {
    fn now_ms(&self) -> i64;
    fn random(&self) -> f64;
}

pub struct SystemLinkClock;

impl LinkClock for SystemLinkClock {
    fn now_ms(&self) -> i64 {
        vm2_slot::util::Clock::now_ms(&vm2_slot::util::SystemClock)
    }
    fn random(&self) -> f64 {
        let b = vm2_slot::util::random_bytes(8).unwrap_or_else(|_| vec![0; 8]);
        let n = u64::from_le_bytes(b.try_into().unwrap_or([0; 8])) >> 11;
        n as f64 / (1u64 << 53) as f64
    }
}

struct Inner {
    state: LinkState,
    conn: Option<Conn>,
    error: Option<LinkError>,
    attempt: i64,
    connected_at: Option<i64>,
    next_retry_at: Option<i64>,
    host_key: Option<HostKey>,
    generation: u64,
    timer: Option<tokio::task::JoinHandle<()>>,
    watcher: Option<tokio::task::JoinHandle<()>>,
}

/// `snapshot()`.
#[derive(Clone, Debug, PartialEq)]
pub struct LinkSnapshot {
    pub state: LinkState,
    pub error: Option<LinkError>,
    pub attempt: i64,
    pub connected_at: Option<i64>,
    pub next_retry_at: Option<i64>,
}

pub struct SshLink {
    pub id: String,
    connector: Connector,
    clock: Arc<dyn LinkClock>,
    inner: Mutex<Inner>,
    state_tx: watch::Sender<LinkState>,
}

const FATAL_CODES: [&str; 2] = ["host_key_mismatch", "auth_failed"];

impl SshLink {
    pub fn new(id: &str, connector: Connector, clock: Arc<dyn LinkClock>) -> Arc<Self> {
        let (state_tx, _) = watch::channel(LinkState::Idle);
        Arc::new(Self {
            id: id.to_string(),
            connector,
            clock,
            inner: Mutex::new(Inner {
                state: LinkState::Idle,
                conn: None,
                error: None,
                attempt: 0,
                connected_at: None,
                next_retry_at: None,
                host_key: None,
                generation: 0,
                timer: None,
                watcher: None,
            }),
            state_tx,
        })
    }

    pub fn state(&self) -> LinkState {
        self.inner.lock().state
    }

    /// The live connection while `ready`.
    pub fn conn(&self) -> Option<Conn> {
        let g = self.inner.lock();
        if g.state == LinkState::Ready {
            g.conn.clone()
        } else {
            None
        }
    }

    pub fn host_key(&self) -> Option<HostKey> {
        self.inner.lock().host_key.clone()
    }

    pub fn error(&self) -> Option<LinkError> {
        self.inner.lock().error.clone()
    }

    pub fn generation(&self) -> u64 {
        self.inner.lock().generation
    }

    pub fn subscribe(&self) -> watch::Receiver<LinkState> {
        self.state_tx.subscribe()
    }

    pub fn snapshot(&self) -> LinkSnapshot {
        let g = self.inner.lock();
        LinkSnapshot {
            state: g.state,
            error: g.error.clone(),
            attempt: g.attempt,
            connected_at: g.connected_at,
            next_retry_at: g.next_retry_at,
        }
    }

    fn set_state(&self, g: &mut Inner, s: LinkState) {
        if g.state == s {
            return;
        }
        g.state = s;
        let _ = self.state_tx.send(s);
    }

    pub fn start(self: &Arc<Self>) {
        if self.state() != LinkState::Idle {
            return;
        }
        self.connect();
    }

    /// Operator-triggered: clears fatal errors and backoff, reconnects now.
    pub fn reconnect(self: &Arc<Self>) {
        {
            let mut g = self.inner.lock();
            Self::teardown(&mut g);
            g.attempt = 0;
            g.error = None;
        }
        self.connect();
    }

    pub fn stop(&self) {
        let mut g = self.inner.lock();
        Self::teardown(&mut g);
        self.set_state(&mut g, LinkState::Idle);
    }

    /// Take over an already verified connection (node edit), keeping this link object.
    pub fn adopt(self: &Arc<Self>, conn: Conn, expected_generation: u64) -> bool {
        let gen_no = {
            let mut g = self.inner.lock();
            if g.generation != expected_generation {
                return false;
            }
            Self::teardown(&mut g);
            self.set_state(&mut g, LinkState::Connecting);
            g.generation
        };
        self.accept(conn, gen_no);
        true
    }

    fn teardown(g: &mut Inner) {
        g.generation += 1;
        if let Some(t) = g.timer.take() {
            t.abort();
        }
        if let Some(w) = g.watcher.take() {
            w.abort();
        }
        g.next_retry_at = None;
        g.connected_at = None;
        if let Some(c) = g.conn.take() {
            c.bridges.close();
            c.session.close();
        }
    }

    fn connect(self: &Arc<Self>) {
        let gen_no = {
            let mut g = self.inner.lock();
            g.generation += 1;
            self.set_state(&mut g, LinkState::Connecting);
            g.generation
        };
        let this = self.clone();
        let fut = (self.connector)();
        tokio::spawn(async move {
            let r = fut.await;
            match r {
                Ok(conn) => {
                    if this.generation() != gen_no {
                        conn.session.close();
                        return;
                    }
                    this.accept(conn, gen_no);
                }
                Err(e) => {
                    let mut g = this.inner.lock();
                    if g.generation != gen_no {
                        return;
                    }
                    g.error = Some(LinkError {
                        code: e.code.clone(),
                        message: e.message.clone(),
                    });
                    if FATAL_CODES.contains(&e.code.as_str()) {
                        this.set_state(&mut g, LinkState::Error);
                        return;
                    }
                    drop(g);
                    this.schedule_retry(gen_no);
                }
            }
        });
    }

    fn accept(self: &Arc<Self>, conn: Conn, gen_no: u64) {
        let session = conn.session.clone();
        let bridges = conn.bridges.clone();
        let mut g = self.inner.lock();
        g.host_key = Some(conn.host_key.clone());
        g.conn = Some(conn);
        g.error = None;
        g.attempt = 0;
        g.connected_at = Some(self.clock.now_ms());
        let this = self.clone();
        g.watcher = Some(tokio::spawn(async move {
            session.closed().await;
            bridges.close();
            let mut g = this.inner.lock();
            if g.generation != gen_no {
                return;
            }
            g.conn = None;
            g.connected_at = None;
            if g.error.is_none() {
                g.error = Some(LinkError {
                    code: "ssh_closed".into(),
                    message: "SSH 连接已断开".into(),
                });
            }
            g.watcher = None;
            drop(g);
            this.schedule_retry(gen_no);
        }));
        self.set_state(&mut g, LinkState::Ready);
    }

    fn schedule_retry(self: &Arc<Self>, gen_no: u64) {
        let mut g = self.inner.lock();
        if g.generation != gen_no {
            return;
        }
        let delay = backoff_delay_ms(g.attempt, self.clock.random());
        g.attempt += 1;
        g.next_retry_at = Some(self.clock.now_ms() + delay);
        self.set_state(&mut g, LinkState::Backoff);
        let this = self.clone();
        g.timer = Some(tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(delay.max(0) as u64)).await;
            {
                let mut g = this.inner.lock();
                g.timer = None;
                if g.generation != gen_no {
                    return;
                }
                g.next_retry_at = None;
            }
            this.connect();
        }));
    }

    /// Wait until the state satisfies `pred` or the timeout passes.
    pub async fn wait_for(&self, timeout: std::time::Duration, pred: impl Fn(LinkState) -> bool) {
        let mut rx = self.subscribe();
        let _ = tokio::time::timeout(timeout, async {
            loop {
                if pred(*rx.borrow_and_update()) {
                    return;
                }
                if rx.changed().await.is_err() {
                    return;
                }
            }
        })
        .await;
    }
}
