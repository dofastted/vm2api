//! Streams to Unix sockets on a node (`ssh-link.mjs:162-430`): the SSH `direct-streamlocal`
//! channel first; sshd builds that refuse it fall back to an exec channel bridging the socket
//! with a tool the node has (`docker system dial-stdio` for the Docker socket, else socat,
//! else `nc -N -U`). The working transport is remembered per connection, purpose and path.
//! Exec bridges hold one SSH session each, so they are rationed per connection (sshd's
//! MaxSessions is 10): at most 6 bridges, long-lived ones (relays) at most 5, 6 waiters, 10 s.

use std::collections::{HashMap, VecDeque};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};
use tokio::sync::oneshot;

use crate::error::{ClusterError, ClusterResult};
use crate::ssh::session::{BoxIo, SshSession, exec_collect, shell_quote};

pub const MAX_BRIDGE_SESSIONS: usize = 6;
pub const MAX_LONG_BRIDGE_SESSIONS: usize = MAX_BRIDGE_SESSIONS - 1;
pub const MAX_BRIDGE_WAITERS: usize = 6;
pub const BRIDGE_WAIT_MS: u64 = 10_000;
/// A healthy bridge stays open; a missing tool or refused socket exits within this window.
pub const BRIDGE_READY_MS: u64 = 250;

const BRIDGE_WAIT_CODES: [&str; 4] = [
    "bridge_busy",
    "bridge_wait_timeout",
    "bridge_wait_aborted",
    "bridge_link_closed",
];

/// RFC 4254 §5.1 names (`openFailureReason`).
pub fn open_failure_reason_code(code: u32) -> Option<&'static str> {
    match code {
        1 => Some("ADMINISTRATIVELY_PROHIBITED"),
        2 => Some("CONNECT_FAILED"),
        3 => Some("UNKNOWN_CHANNEL_TYPE"),
        4 => Some("RESOURCE_SHORTAGE"),
        _ => None,
    }
}

/// `openFailureReason(name)` for a reason already given as a name.
pub fn open_failure_reason_name(name: &str) -> Option<&'static str> {
    (1..=4)
        .filter_map(open_failure_reason_code)
        .find(|n| *n == name)
}

/// `forwardOutStreamLocal(client, socketPath)`.
pub async fn forward_out_stream_local(
    s: &dyn SshSession,
    socket_path: &str,
) -> ClusterResult<BoxIo> {
    s.streamlocal(socket_path).await.map_err(|e| {
        ClusterError::new(
            502,
            "streamlocal_failed",
            format!("打开远端 {socket_path} 失败：{}", e.message),
        )
        .with_reason(e.open_failure.and_then(open_failure_reason_code))
    })
}

/// `forwardOut(client, host, port)` (jump hosts).
pub async fn forward_out(s: &dyn SshSession, host: &str, port: u16) -> ClusterResult<BoxIo> {
    s.direct_tcpip(host, port).await.map_err(|e| {
        ClusterError::new(
            502,
            "jump_forward_failed",
            format!("跳板转发失败：{}", e.message),
        )
    })
}

/// Which bridge tool carries a socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    Streamlocal,
    DockerDialStdio,
    Socat,
    Nc,
}

impl Transport {
    pub fn name(self) -> &'static str {
        match self {
            Transport::Streamlocal => "streamlocal",
            Transport::DockerDialStdio => "docker-dial-stdio",
            Transport::Socat => "socat",
            Transport::Nc => "nc",
        }
    }
    /// The exec command of a bridge (`execUnixStream`).
    pub fn command(self, socket_path: &str) -> String {
        let q = shell_quote(socket_path);
        match self {
            Transport::DockerDialStdio => "exec docker system dial-stdio".into(),
            Transport::Socat => format!("exec socat - UNIX-CONNECT:{q}"),
            Transport::Nc | Transport::Streamlocal => format!("exec nc -N -U {q}"),
        }
    }
}

/// `probeBridgeTools` answer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BridgeTools {
    pub docker: bool,
    pub socat: bool,
    pub nc: bool,
}

pub const PROBE_TOOLS_COMMAND: &str = "command -v docker socat nc 2>/dev/null; if command -v nc >/dev/null 2>&1 && nc -h 2>&1 | grep -q -e \" -N\"; then echo nc-N; fi";

/// `has(n)`: a line equal to `n` or ending in `/n`.
pub fn parse_bridge_tools(out: &str) -> BridgeTools {
    let has = |n: &str| {
        out.split('\n')
            .any(|l| l == n || l.ends_with(&format!("/{n}")))
    };
    BridgeTools {
        docker: has("docker"),
        socat: has("socat"),
        nc: has("nc-N"),
    }
}

// ---------------------------------------------------------------------------
// Bridge slots

struct Waiter {
    id: u64,
    long: bool,
    tx: oneshot::Sender<SlotGuard>,
}

#[derive(Default)]
struct SlotState {
    active: usize,
    long: usize,
    waiters: VecDeque<Waiter>,
    closed: bool,
    next_id: u64,
}

impl SlotState {
    fn fits(&self, long: bool) -> bool {
        self.active < MAX_BRIDGE_SESSIONS && (!long || self.long < MAX_LONG_BRIDGE_SESSIONS)
    }
}

/// Per-connection bridge bookkeeping (`bridgeSlots`, `unixTransport`, `bridgeTools`).
/// A new connection gets a new `Bridges` (Node: fresh `Client` per connect).
#[derive(Default)]
pub struct Bridges {
    slots: Arc<Mutex<SlotState>>,
    transports: Mutex<HashMap<String, Transport>>,
    tools: tokio::sync::Mutex<Option<BridgeTools>>,
}

/// A held bridge slot; released on drop (Node: on the channel's `close`).
pub struct SlotGuard {
    slots: Option<Arc<Mutex<SlotState>>>,
    long: bool,
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        if let Some(s) = self.slots.take() {
            release(&s, self.long);
        }
    }
}

fn release(slots: &Arc<Mutex<SlotState>>, long: bool) {
    let mut st = slots.lock();
    st.active -= 1;
    if long {
        st.long -= 1;
    }
    grant_next(slots, &mut st);
}

fn take(slots: &Arc<Mutex<SlotState>>, st: &mut SlotState, long: bool) -> SlotGuard {
    st.active += 1;
    if long {
        st.long += 1;
    }
    SlotGuard {
        slots: Some(slots.clone()),
        long,
    }
}

fn grant_next(slots: &Arc<Mutex<SlotState>>, st: &mut SlotState) {
    let mut i = 0;
    while i < st.waiters.len() {
        if st.fits(st.waiters[i].long) {
            let w = st.waiters.remove(i).expect("index in range");
            let g = take(slots, st, w.long);
            if let Err(mut back) = w.tx.send(g) {
                // The waiter left; undo here (dropping the guard would re-enter the lock).
                back.slots = None;
                st.active -= 1;
                if w.long {
                    st.long -= 1;
                }
            }
            continue;
        }
        i += 1;
    }
}

fn transport_key(socket_path: &str, docker: bool) -> String {
    format!(
        "{}:{socket_path}",
        if docker { "docker" } else { "generic" }
    )
}

impl Bridges {
    pub fn new() -> Self {
        Self::default()
    }

    /// Fail every waiter: the connection is gone (`onClose`).
    pub fn close(&self) {
        let mut st = self.slots.lock();
        st.closed = true;
        st.waiters.clear(); // dropping the senders fails the receivers with `bridge_link_closed`
    }

    /// `(active, long, waiters)` for tests and the health view.
    pub fn usage(&self) -> (usize, usize, usize) {
        let st = self.slots.lock();
        (st.active, st.long, st.waiters.len())
    }

    /// `acquireBridgeSlot(client, { long, deadlineAt })`.
    pub async fn acquire(&self, long: bool, deadline: Instant) -> ClusterResult<SlotGuard> {
        let (id, rx) = {
            let mut st = self.slots.lock();
            if st.closed {
                return Err(link_closed());
            }
            if st.fits(long) {
                return Ok(take(&self.slots, &mut st, long));
            }
            if st.waiters.len() >= MAX_BRIDGE_WAITERS {
                return Err(ClusterError::new(
                    503,
                    "bridge_busy",
                    "节点桥接通道繁忙，请稍后重试",
                ));
            }
            let (tx, rx) = oneshot::channel();
            st.next_id += 1;
            let id = st.next_id;
            st.waiters.push_back(Waiter { id, long, tx });
            (id, rx)
        };
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, rx).await {
            Ok(Ok(g)) => Ok(g),
            Ok(Err(_)) => Err(link_closed()),
            Err(_) => {
                self.slots.lock().waiters.retain(|w| w.id != id);
                Err(ClusterError::new(
                    503,
                    "bridge_wait_timeout",
                    "等待节点桥接通道超时",
                ))
            }
        }
    }

    pub fn transport_of(&self, socket_path: &str, docker: bool) -> Option<Transport> {
        self.transports
            .lock()
            .get(&transport_key(socket_path, docker))
            .copied()
    }

    /// `probeBridgeTools(client)`: one answer per connection; a failed probe is asked again.
    pub async fn probe_tools(&self, s: &dyn SshSession) -> BridgeTools {
        let mut g = self.tools.lock().await;
        if let Some(t) = *g {
            return t;
        }
        match exec_collect(s, PROBE_TOOLS_COMMAND, Duration::from_millis(8000), 1 << 20).await {
            Ok(r) => {
                let t = parse_bridge_tools(&r.stdout);
                *g = Some(t);
                t
            }
            Err(_) => BridgeTools::default(),
        }
    }
}

fn link_closed() -> ClusterError {
    ClusterError::new(503, "bridge_link_closed", "SSH 连接已断开，桥接请求已取消")
}

/// Options of `connectUnixSocket`.
#[derive(Clone, Copy, Debug)]
pub struct UnixOpts {
    pub docker: bool,
    pub long: bool,
    pub wait: Duration,
}

impl Default for UnixOpts {
    fn default() -> Self {
        Self {
            docker: false,
            long: false,
            wait: Duration::from_millis(BRIDGE_WAIT_MS),
        }
    }
}

/// `connectUnixSocket(client, socketPath, { docker, long, waitMs })`.
pub async fn connect_unix_socket(
    s: &dyn SshSession,
    b: &Bridges,
    socket_path: &str,
    opts: UnixOpts,
) -> ClusterResult<BoxIo> {
    let key = transport_key(socket_path, opts.docker);
    let deadline = Instant::now() + opts.wait;
    let cached = b.transports.lock().get(&key).copied();
    if let Some(t) = cached.filter(|t| *t != Transport::Streamlocal) {
        match exec_unix_stream(s, b, t, socket_path, opts.long, deadline).await {
            Ok(io) => return Ok(io),
            Err(e) if BRIDGE_WAIT_CODES.contains(&e.code.as_str()) => return Err(e),
            Err(_) => {
                b.transports.lock().remove(&key);
            }
        }
    }
    let err = match forward_out_stream_local(s, socket_path).await {
        Ok(io) => {
            b.transports.lock().insert(key, Transport::Streamlocal);
            return Ok(io);
        }
        Err(e) => e,
    };
    if err.code != "streamlocal_failed" {
        return Err(err);
    }
    if matches!(
        err.reason.as_deref(),
        Some("CONNECT_FAILED") | Some("RESOURCE_SHORTAGE")
    ) {
        return Err(err);
    }
    let tools = b.probe_tools(s).await;
    let mut order = Vec::new();
    if opts.docker && tools.docker {
        order.push(Transport::DockerDialStdio);
    }
    if tools.socat {
        order.push(Transport::Socat);
    }
    if tools.nc {
        order.push(Transport::Nc);
    }
    for t in order {
        match exec_unix_stream(s, b, t, socket_path, opts.long, deadline).await {
            Ok(io) => {
                b.transports.lock().insert(key, t);
                return Ok(io);
            }
            Err(e) if BRIDGE_WAIT_CODES.contains(&e.code.as_str()) => return Err(e),
            Err(_) => {}
        }
    }
    Err(err)
}

/// An exec bridge's stream; holds the bridge slot until dropped.
struct Bridged {
    io: BoxIo,
    _slot: SlotGuard,
}

impl AsyncRead for Bridged {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}
impl AsyncWrite for Bridged {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        b: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, b)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

async fn exec_unix_stream(
    s: &dyn SshSession,
    b: &Bridges,
    t: Transport,
    socket_path: &str,
    long: bool,
    deadline: Instant,
) -> ClusterResult<BoxIo> {
    let command = t.command(socket_path);
    let slot = b.acquire(long, deadline).await?;
    let ch = s.exec(&command).await.map_err(|e| {
        ClusterError::new(
            502,
            "unix_bridge_failed",
            format!("远端桥接失败：{}", e.message),
        )
    })?;
    let mut exit = ch.exit;
    let mut stderr = ch.stderr;
    tokio::select! {
        r = &mut exit => {
            let msg = match r.ok().flatten() {
                Some(code) => format!("桥接命令提前退出({code})"),
                None => "桥接通道提前关闭".to_string(),
            };
            return Err(ClusterError::new(502, "unix_bridge_failed", msg));
        }
        _ = tokio::time::sleep(Duration::from_millis(BRIDGE_READY_MS)) => {}
    }
    // Keep the channel's stderr drained so its window never stalls the bridge.
    tokio::spawn(async move {
        let mut sink = vec![0u8; 4096];
        while let Ok(n) = stderr.read(&mut sink).await {
            if n == 0 {
                break;
            }
        }
    });
    Ok(Box::new(Bridged {
        io: ch.io,
        _slot: slot,
    }))
}
