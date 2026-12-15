//! Node `net` / `tls` behaviour the probes depend on: the dialer (DNS + TCP connect, the one place
//! a probe leaves the machine), Node's error message texts, and the idle timeout of
//! `socket.setTimeout(ms)`.
//!
//! The texts matter: `_socksProbe` stores `String(e.message)` in the row's `last_error`, which
//! becomes the slot hold message (`proxy_probe_failed:<error>`) and is shown in the panel.

use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::time::Duration;

use async_trait::async_trait;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;

/// A byte stream the probes speak over (TCP, or TLS on top of it).
pub trait Stream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin + ?Sized> Stream for T {}
pub type BoxStream = Box<dyn Stream>;

/// A failed `net.connect` / read / write, with Node's `err.code` and `err.message`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeError {
    pub code: String,
    pub message: String,
}

impl NodeError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for NodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// libuv's name for an OS error (`ECONNREFUSED`, …).
pub fn errno_code(e: &io::Error) -> &'static str {
    use io::ErrorKind as K;
    match e.raw_os_error() {
        Some(libc::ECONNREFUSED) => return "ECONNREFUSED",
        Some(libc::ECONNRESET) => return "ECONNRESET",
        Some(libc::EHOSTUNREACH) => return "EHOSTUNREACH",
        Some(libc::ENETUNREACH) => return "ENETUNREACH",
        Some(libc::ETIMEDOUT) => return "ETIMEDOUT",
        Some(libc::EPIPE) => return "EPIPE",
        Some(libc::EADDRNOTAVAIL) => return "EADDRNOTAVAIL",
        Some(libc::ECONNABORTED) => return "ECONNABORTED",
        Some(libc::EACCES) => return "EACCES",
        Some(libc::EPERM) => return "EPERM",
        Some(libc::ENETDOWN) => return "ENETDOWN",
        _ => {}
    }
    match e.kind() {
        K::ConnectionRefused => "ECONNREFUSED",
        K::ConnectionReset => "ECONNRESET",
        K::ConnectionAborted => "ECONNABORTED",
        K::BrokenPipe => "EPIPE",
        K::TimedOut => "ETIMEDOUT",
        K::AddrNotAvailable => "EADDRNOTAVAIL",
        K::PermissionDenied => "EACCES",
        _ => "EIO",
    }
}

/// `connect ECONNREFUSED 127.0.0.1:1080` (IPv6: `connect ECONNREFUSED ::1:1080`).
pub fn connect_error(e: &io::Error, addr: &SocketAddr) -> NodeError {
    let code = errno_code(e);
    NodeError::new(
        code,
        format!("connect {code} {}:{}", addr.ip(), addr.port()),
    )
}

/// `read ECONNRESET` / `write EPIPE`.
pub fn io_error(op: &str, e: &io::Error) -> NodeError {
    let code = errno_code(e);
    NodeError::new(code, format!("{op} {code}"))
}

/// `getaddrinfo ENOTFOUND <host>`.
pub fn lookup_error(host: &str) -> NodeError {
    NodeError::new("ENOTFOUND", format!("getaddrinfo ENOTFOUND {host}"))
}

/// DNS + TCP connect. Production dials the network; tests inject a loopback-only dialer so no
/// probe can leave the machine.
#[async_trait]
pub trait Dialer: Send + Sync {
    async fn connect(&self, host: &str, port: u16) -> Result<(TcpStream, SocketAddr), NodeError>;
}

/// `net.connect({ host, port })`: an IP literal is dialed as is, a name is resolved first.
/// Node 24 tries the resolved addresses in turn (`autoSelectFamily`); the error is the last
/// address's (a single-address name reports `connect <code> <ip>:<port>`).
pub struct SystemDialer;

#[async_trait]
impl Dialer for SystemDialer {
    async fn connect(&self, host: &str, port: u16) -> Result<(TcpStream, SocketAddr), NodeError> {
        let addrs: Vec<SocketAddr> = match host.parse::<std::net::IpAddr>() {
            Ok(ip) => vec![SocketAddr::new(ip, port)],
            Err(_) => match tokio::net::lookup_host((host, port)).await {
                Ok(it) => it.collect(),
                Err(_) => return Err(lookup_error(host)),
            },
        };
        if addrs.is_empty() {
            return Err(lookup_error(host));
        }
        let mut last = None;
        for a in &addrs {
            match TcpStream::connect(a).await {
                Ok(s) => return Ok((s, *a)),
                Err(e) => last = Some(connect_error(&e, a)),
            }
        }
        Err(last.unwrap_or_else(|| lookup_error(host)))
    }
}

/// Test dialer: refuses anything that is not loopback (`127.0.0.0/8`, `::1`, `localhost`), so a
/// test that forgot a fake cannot reach the network.
pub struct LoopbackDialer;

#[async_trait]
impl Dialer for LoopbackDialer {
    async fn connect(&self, host: &str, port: u16) -> Result<(TcpStream, SocketAddr), NodeError> {
        let ip: std::net::IpAddr = match host {
            "localhost" => std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            h => match h.parse() {
                Ok(ip) => ip,
                Err(_) => return Err(lookup_error(host)),
            },
        };
        if !ip.is_loopback() {
            return Err(NodeError::new(
                "EHOSTUNREACH",
                format!("connect EHOSTUNREACH {ip}:{port}"),
            ));
        }
        let a = SocketAddr::new(ip, port);
        TcpStream::connect(a)
            .await
            .map(|s| (s, a))
            .map_err(|e| connect_error(&e, &a))
    }
}

/// Read with Node's `socket.setTimeout(ms)` idle semantics: the timer restarts on every byte in
/// either direction, so a read that waits longer than `idle` since the last activity times out.
pub async fn read_idle<S: AsyncRead + Unpin + ?Sized>(
    s: &mut S,
    buf: &mut [u8],
    idle: Duration,
) -> ReadOutcome {
    use tokio::io::AsyncReadExt;
    match tokio::time::timeout(idle, s.read(buf)).await {
        Err(_) => ReadOutcome::Timeout,
        Ok(Ok(0)) => ReadOutcome::Closed,
        Ok(Ok(n)) => ReadOutcome::Data(n),
        Ok(Err(e)) => ReadOutcome::Error(io_error("read", &e)),
    }
}

/// One read under an idle timer.
#[derive(Debug)]
pub enum ReadOutcome {
    Data(usize),
    Closed,
    Timeout,
    Error(NodeError),
}

/// `socket.write(bytes)`; a failed write surfaces as Node's `write <code>` error.
pub async fn write_all<S: AsyncWrite + Unpin + ?Sized>(
    s: &mut S,
    bytes: &[u8],
) -> Result<(), NodeError> {
    use tokio::io::AsyncWriteExt;
    s.write_all(bytes)
        .await
        .map_err(|e| io_error("write", &e))?;
    s.flush().await.map_err(|e| io_error("write", &e))
}

/// `Pin<Box<..>>` helper for the trait objects.
pub type BoxFuture<'a, T> = Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

/// `Date.now()` (injected so golden tests can pin every timestamp and elapsed time).
pub type Clock = std::sync::Arc<dyn Fn() -> i64 + Send + Sync>;

/// Wall-clock milliseconds.
pub fn wall_clock() -> Clock {
    std::sync::Arc::new(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    })
}

/// Milliseconds as a `Duration` (Node timers take ms; 0 stays 0).
pub fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}
