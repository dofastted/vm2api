//! `kin-proxy slot-gate`: the node side of the cluster direct link, a port of
//! `worker/internal/slotgate`. One TLS 1.3 listener the control plane dials once per
//! request; each connection names a slot and one of its two sockets, and the gate
//! splices it to `<root>/vms/<vm>/run/<kind>.sock` and nothing else.
//!
//! Preface: `KSG1 <token> <vm> <kernel|worker|ping|codex-continuation>\n`. Only
//! `codex-continuation` appends a 32-byte workspace digest to `OK\n`.
//! Client side: `gateway-upstream/src/cluster_direct.rs`.

mod cert;
mod codex;

use serde::Deserialize;
use sha2::{Digest, Sha256};
use socket2::{Domain, Protocol, SockRef, Socket, TcpKeepalive, Type};
use std::future::Future;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use subtle::ConstantTimeEq;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinSet;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;
use tracing::{error, info, warn};

const MAGIC: &str = "KSG1";
const PREFACE_MAX: usize = 512;
const PREFACE_TIMEOUT: Duration = Duration::from_secs(5);
pub const MAX_CONNS: usize = 512;
const COPY_BUF: usize = 32 * 1024;
/// How long a shutdown waits for clients to take their `close_notify`.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);
const USAGE: &str = "Usage: kin-proxy slot-gate -config PATH";

/// `gate.json`, written by the control plane. No `Debug`: it holds the token.
#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct Config {
    pub listen: String,
    pub root: PathBuf,
    pub token: String,
    /// Holds `key.pem` / `cert.pem`, created on first start.
    pub tls_dir: PathBuf,
}

pub struct SlotGate {
    root: PathBuf,
    token: [u8; 32],
    tls: TlsAcceptor,
}

impl SlotGate {
    pub fn new(cfg: Config) -> Result<Self, String> {
        if cfg.listen.trim().is_empty() {
            return Err("listen required".to_owned());
        }
        if !cfg.root.is_absolute() {
            return Err("root must be absolute".to_owned());
        }
        if cfg.token.len() < 32 || cfg.token.contains([' ', '\t', '\r', '\n']) {
            return Err("token must be at least 32 non-space characters".to_owned());
        }
        if !cfg.tls_dir.is_absolute() {
            return Err("tls_dir must be absolute".to_owned());
        }
        let tls = cert::load_or_create(&cfg.tls_dir).map_err(|e| format!("tls: {e}"))?;
        Ok(Self {
            root: cfg.root,
            token: Sha256::digest(cfg.token.as_bytes()).into(),
            tls: TlsAcceptor::from(Arc::new(tls)),
        })
    }

    /// Accept until `shutdown` resolves, then close the listener and every
    /// connection at once. Nothing is drained and streams have no idle timeout.
    pub async fn serve(
        self,
        listener: TcpListener,
        shutdown: impl Future<Output = ()>,
    ) -> io::Result<()> {
        let gate = Arc::new(self);
        let slots = Arc::new(Semaphore::new(MAX_CONNS));
        let mut conns = JoinSet::new();
        let (stop, stopped) = watch::channel(());
        tokio::pin!(shutdown);
        let result = loop {
            tokio::select! {
                () = &mut shutdown => break Ok(()),
                Some(_) = conns.join_next(), if !conns.is_empty() => {}
                accepted = listener.accept() => match accepted {
                    Ok((tcp, _)) => {
                        // Over the limit: dropping `tcp` closes it.
                        let Ok(slot) = Arc::clone(&slots).try_acquire_owned() else {
                            continue;
                        };
                        tune(&tcp);
                        let gate = Arc::clone(&gate);
                        let stopped = stopped.clone();
                        conns.spawn(async move {
                            let _slot = slot;
                            gate.handle(tcp, stopped).await;
                        });
                    }
                    Err(e) if matches!(
                        e.kind(),
                        io::ErrorKind::ConnectionAborted | io::ErrorKind::Interrupted
                    ) => {}
                    Err(e) => break Err(e),
                },
            }
        };
        drop(listener);
        let _ = stop.send(());
        let _ = tokio::time::timeout(CLOSE_TIMEOUT, async {
            while conns.join_next().await.is_some() {}
        })
        .await;
        conns.shutdown().await;
        result
    }

    async fn handle(&self, tcp: TcpStream, mut stopped: watch::Receiver<()>) {
        // The handshake and preface share one deadline; the splice has none.
        let opened = tokio::select! {
            opened = tokio::time::timeout(PREFACE_TIMEOUT, self.open(tcp)) => opened,
            _ = stopped.changed() => return,
        };
        let Ok(Some((client, mut target, early))) = opened else {
            return;
        };
        let mut client = LaxEof(client);
        let spliced = async {
            target.write_all(&early).await?;
            tokio::io::copy_bidirectional_with_sizes(&mut client, &mut target, COPY_BUF, COPY_BUF)
                .await
        };
        let failed = tokio::select! {
            spliced = spliced => spliced.err(),
            _ = stopped.changed() => None,
        };
        if let Some(e) = &failed {
            warn!(error = %e, "slotgate splice");
        }
        // Whatever ended it, the slot closes first; the client then gets
        // `close_notify`, as from Go's `Close`.
        drop(target);
        let _ = tokio::time::timeout(PREFACE_TIMEOUT, client.shutdown()).await;
    }

    /// TLS handshake, preface and reply. Returns the pair to splice plus the bytes
    /// the client sent behind its preface, or `None` once the connection is done.
    async fn open(&self, tcp: TcpStream) -> Option<(TlsStream<TcpStream>, UnixStream, Vec<u8>)> {
        let mut client = self.tls.accept(tcp).await.ok()?;
        let mut buf = [0u8; PREFACE_MAX];
        let mut len = 0;
        let end = loop {
            if let Some(i) = buf[..len].iter().position(|&b| b == b'\n') {
                break Some(i + 1);
            }
            if len == buf.len() {
                break None;
            }
            match client.read(&mut buf[len..]).await {
                Ok(0) | Err(_) => break None,
                Ok(n) => len += n,
            }
        };
        if let Some(end) = end {
            let (reply, target) = match self.answer(&buf[..end]).await {
                Ok(Some((reply, target))) => (reply, Some(target)),
                Ok(None) => (b"OK\n".to_vec(), None),
                Err(code) => (format!("ERR {code}\n").into_bytes(), None),
            };
            client.write_all(&reply).await.ok()?;
            client.flush().await.ok()?;
            if let Some(target) = target {
                return Some((client, target, buf[end..len].to_vec()));
            }
        }
        let _ = client.shutdown().await;
        None
    }

    /// `Ok(None)` is a ping; `Err` is the code of the `ERR` reply.
    async fn answer(&self, line: &[u8]) -> Result<Option<(Vec<u8>, UnixStream)>, &'static str> {
        let line = String::from_utf8_lossy(line);
        let fields: Vec<&str> = line.split_whitespace().collect();
        let &[MAGIC, token, vm, kind] = fields.as_slice() else {
            return Err("bad_request");
        };
        let sum: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        if !bool::from(sum.ct_eq(&self.token)) {
            return Err("auth");
        }
        let socket = match kind {
            "ping" => return Ok(None),
            "kernel" | "codex-continuation" => "kernel.sock",
            "worker" => "worker.sock",
            _ => return Err("bad_request"),
        };
        if !is_vm_id(vm) {
            return Err("bad_request");
        }
        let slot = self.root.join("vms").join(vm);
        let target = dial_slot_socket(&slot.join("run").join(socket))
            .await
            .map_err(|_| "no_socket")?;
        let mut reply = b"OK\n".to_vec();
        if kind == "codex-continuation" {
            let workspace = codex::workspace(&slot).ok_or("bad_request")?;
            reply.extend_from_slice(&Sha256::digest(workspace.as_bytes()));
        }
        Ok(Some((reply, target)))
    }
}

fn is_vm_id(vm: &str) -> bool {
    (1..=128).contains(&vm.len())
        && vm
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Never follow a planted symlink: the guest can create entries in `run/`, so the
/// final component is opened `O_PATH|O_NOFOLLOW`, checked to be a socket, and
/// connected through its `/proc` fd with no second path lookup.
#[cfg(target_os = "linux")]
async fn dial_slot_socket(path: &Path) -> io::Result<UnixStream> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::FileTypeExt;

    // Not `OpenOptions::custom_flags`: it masks `O_ACCMODE`, which on musl covers
    // `O_PATH`, so the static node binary would silently drop the flag.
    let name = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let flags = libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `name` is NUL-terminated and outlives the call.
    let fd = unsafe { libc::open(name.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `open` just returned this fd and nothing else owns it.
    let pinned = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    if !pinned.metadata()?.file_type().is_socket() {
        return Err(io::Error::other("not a socket"));
    }
    UnixStream::connect(format!("/proc/self/fd/{}", pinned.as_raw_fd())).await
}

/// Nodes are Linux; this keeps the module testable elsewhere (lstat, then dial).
#[cfg(not(target_os = "linux"))]
async fn dial_slot_socket(path: &Path) -> io::Result<UnixStream> {
    use std::os::unix::fs::FileTypeExt;

    if !std::fs::symlink_metadata(path)?.file_type().is_socket() {
        return Err(io::Error::other("not a socket"));
    }
    UnixStream::connect(path).await
}

/// Go reads a TCP FIN without `close_notify` as end of stream. rustls reports it
/// as an error, which would cut the reply to a client that only half-closed TCP.
struct LaxEof(TlsStream<TcpStream>);

impl AsyncRead for LaxEof {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match Pin::new(&mut self.0).poll_read(cx, buf) {
            Poll::Ready(Err(e)) if e.kind() == io::ErrorKind::UnexpectedEof => Poll::Ready(Ok(())),
            other => other,
        }
    }
}

impl AsyncWrite for LaxEof {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

/// What Go's `ListenConfig{KeepAlive: 30s}` sets on an accepted connection.
fn tune(tcp: &TcpStream) {
    let _ = tcp.set_nodelay(true);
    let keepalive = TcpKeepalive::new()
        .with_time(Duration::from_secs(30))
        .with_interval(Duration::from_secs(15))
        .with_retries(9);
    let _ = SockRef::from(tcp).set_tcp_keepalive(&keepalive);
}

/// Listen like Go's `net.Listen("tcp", …)`: an empty or unspecified host, `0.0.0.0`
/// included, is one dual-stack socket.
pub async fn bind(listen: &str) -> io::Result<TcpListener> {
    let invalid = |msg: &str| io::Error::new(io::ErrorKind::InvalidInput, msg.to_owned());
    let addr = match listen.strip_prefix(':') {
        Some(port) => SocketAddr::from((
            Ipv4Addr::UNSPECIFIED,
            port.parse().map_err(|_| invalid("invalid listen port"))?,
        )),
        None => {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host(listen).await?.collect();
            *addrs
                .iter()
                .find(|a| a.is_ipv4())
                .or_else(|| addrs.first())
                .ok_or_else(|| invalid("listen address did not resolve"))?
        }
    };
    if addr.ip().is_unspecified() {
        // Hosts without IPv6 fall back to IPv4.
        let dual = SocketAddr::from((Ipv6Addr::UNSPECIFIED, addr.port()));
        match listen_on(dual) {
            Err(e) if e.raw_os_error() == Some(libc::EAFNOSUPPORT) => {
                listen_on(SocketAddr::from((Ipv4Addr::UNSPECIFIED, addr.port())))
            }
            other => other,
        }
    } else {
        listen_on(addr)
    }
}

fn listen_on(addr: SocketAddr) -> io::Result<TcpListener> {
    let socket = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
    if addr.is_ipv6() {
        socket.set_only_v6(false)?;
    }
    socket.set_reuse_address(true)?;
    socket.bind(&addr.into())?;
    // The kernel caps this at somaxconn, which is what Go asks for.
    socket.listen(65_535)?;
    socket.set_nonblocking(true)?;
    TcpListener::from_std(socket.into())
}

/// Go's runtime raises the soft fd limit to the hard one. Without this a container
/// default of 1024 runs out before `MAX_CONNS` pairs of sockets.
pub fn raise_fd_limit() {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid rlimit for both calls and outlives them.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 && limit.rlim_cur < limit.rlim_max
        {
            limit.rlim_cur = limit.rlim_max;
            let _ = libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
        }
    }
}

/// Entry point of the subcommand; `args` is what follows `slot-gate`.
/// Returns the process exit code.
pub async fn run(args: &[String]) -> i32 {
    let config_path = match parse_args(args) {
        Ok(Some(path)) => path,
        Ok(None) => {
            println!("{USAGE}");
            return 0;
        }
        Err(msg) => {
            eprintln!("kin-proxy slot-gate: {msg}\n{USAGE}");
            return 2;
        }
    };
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .with_target(false)
        .init();
    match start(&config_path).await {
        Ok(()) => 0,
        Err(msg) => {
            error!("{msg}");
            1
        }
    }
}

/// `-config PATH`, `--config PATH` or `=PATH`. `Ok(None)` asks for help.
fn parse_args(args: &[String]) -> Result<Option<String>, String> {
    let mut config = String::new();
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) => (flag, Some(value.to_owned())),
            None => (arg.as_str(), None),
        };
        match flag {
            "-h" | "-help" | "--help" => return Ok(None),
            "-config" | "--config" => {
                config = inline
                    .or_else(|| rest.next().cloned())
                    .ok_or_else(|| format!("missing value for argument '{flag}'"))?;
            }
            _ => return Err(format!("unknown argument {arg:?}")),
        }
    }
    Ok(Some(config))
}

async fn start(config_path: &str) -> Result<(), String> {
    let data = std::fs::read(config_path).map_err(|e| format!("read gate config: {e}"))?;
    // serde's message can quote a value, and a value here can be the token.
    let cfg: Config = serde_json::from_slice(&data).map_err(|e| {
        format!(
            "decode gate config: invalid JSON or field type at line {} column {}",
            e.line(),
            e.column()
        )
    })?;
    let listen = cfg.listen.clone();
    raise_fd_limit();
    let gate = SlotGate::new(cfg).map_err(|e| format!("kin-slot-gate: {e}"))?;
    // Handlers go in before the listener opens: as PID 1 an unhandled SIGTERM is ignored.
    let mut terminate =
        signal(SignalKind::terminate()).map_err(|e| format!("kin-slot-gate signal: {e}"))?;
    let mut interrupt =
        signal(SignalKind::interrupt()).map_err(|e| format!("kin-slot-gate signal: {e}"))?;
    let listener = bind(&listen)
        .await
        .map_err(|e| format!("kin-slot-gate serve: {e}"))?;
    info!("kin-slot-gate listening on {listen}");
    gate.serve(listener, async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
    })
    .await
    .map_err(|e| format!("kin-slot-gate serve: {e}"))
}
