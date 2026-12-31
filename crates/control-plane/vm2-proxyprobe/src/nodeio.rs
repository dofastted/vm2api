use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::time::Duration;

use async_trait::async_trait;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;

pub trait Stream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin + ?Sized> Stream for T {}
pub type BoxStream = Box<dyn Stream>;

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

pub fn connect_error(e: &io::Error, addr: &SocketAddr) -> NodeError {
    let code = errno_code(e);
    NodeError::new(
        code,
        format!("connect {code} {}:{}", addr.ip(), addr.port()),
    )
}

pub fn io_error(op: &str, e: &io::Error) -> NodeError {
    let code = errno_code(e);
    NodeError::new(code, format!("{op} {code}"))
}

pub fn lookup_error(host: &str) -> NodeError {
    NodeError::new("ENOTFOUND", format!("getaddrinfo ENOTFOUND {host}"))
}

#[async_trait]
pub trait Dialer: Send + Sync {
    async fn connect(&self, host: &str, port: u16) -> Result<(TcpStream, SocketAddr), NodeError>;
}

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

#[derive(Debug)]
pub enum ReadOutcome {
    Data(usize),
    Closed,
    Timeout,
    Error(NodeError),
}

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

pub type BoxFuture<'a, T> = Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

pub type Clock = std::sync::Arc<dyn Fn() -> i64 + Send + Sync>;

pub fn wall_clock() -> Clock {
    std::sync::Arc::new(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    })
}

pub fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}
