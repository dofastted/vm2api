//! The russh implementation of [`SshSession`] and `connectSsh` (`ssh-link.mjs:72`).
//!
//! Host keys are pinned: with an expected `SHA256:` digest any other key fails the handshake
//! with 409 `host_key_mismatch` (never auto-accepted, never retried by the link). Without one
//! (probe mode, adding a node) the key is accepted and reported so the operator can pin it.
//! Keepalive 10 s × 6, ready timeout 20 s, auth through [`AuthPlan`].

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use parking_lot::Mutex;
use russh::client::{self, AuthResult, DisconnectReason, Handle, KeyboardInteractiveAuthResponse};
use russh::keys::{PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use russh::{ChannelMsg, ChannelOpenFailure};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::sync::watch;

use crate::error::{ClusterError, ClusterResult, SshError};
use crate::ssh::auth::{AuthMethod, AuthPlan, Credentials};
use crate::ssh::backoff::{
    CHANNEL_OPEN_TIMEOUT_MS, DISCONNECT_GRACE_MS, KEEPALIVE_COUNT_MAX, KEEPALIVE_INTERVAL_MS,
    READY_TIMEOUT_MS,
};
use crate::ssh::hostkey::{host_key_algorithm, host_key_digest};
use crate::ssh::session::{BoxFut, BoxIo, ExecChannel, SshSession};
use crate::ssh::sftp::{Sftp, SftpClient};

/// `{ alg, sha256 }` of the server's host key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostKey {
    pub alg: String,
    pub sha256: String,
}

/// `connectSsh` options.
pub struct ConnectTarget {
    pub host: String,
    pub port: u16,
    pub credentials: Credentials,
    /// `None` = probe mode (accept and report the key).
    pub expected_sha256: Option<String>,
    /// A ready stream (jump host `direct-tcpip`) instead of a TCP connect.
    pub sock: Option<BoxIo>,
    pub ready_timeout: Duration,
}

impl ConnectTarget {
    pub fn new(
        host: &str,
        port: u16,
        credentials: Credentials,
        expected_sha256: Option<String>,
    ) -> Self {
        Self {
            host: host.to_string(),
            port,
            credentials,
            expected_sha256,
            sock: None,
            ready_timeout: Duration::from_millis(READY_TIMEOUT_MS),
        }
    }
}

struct Verifier {
    expected: Option<String>,
    seen: Arc<Mutex<Option<HostKey>>>,
    mismatch: Arc<std::sync::atomic::AtomicBool>,
    closed: watch::Sender<bool>,
}

impl client::Handler for Verifier {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let blob = match key {
            PublicKeyOrCertificate::PublicKey { key, .. } => key.to_bytes().unwrap_or_default(),
            PublicKeyOrCertificate::Certificate(c) => c.to_bytes().unwrap_or_default(),
        };
        let hk = HostKey {
            alg: host_key_algorithm(&blob),
            sha256: host_key_digest(&blob),
        };
        let ok = match &self.expected {
            Some(want) if !want.is_empty() => *want == hk.sha256,
            _ => true,
        };
        *self.seen.lock() = Some(hk);
        if !ok {
            self.mismatch.store(true, Ordering::SeqCst);
        }
        Ok(ok)
    }

    async fn disconnected(
        &mut self,
        reason: DisconnectReason<Self::Error>,
    ) -> Result<(), Self::Error> {
        let _ = self.closed.send(true);
        match reason {
            DisconnectReason::ReceivedDisconnect(_) => Ok(()),
            DisconnectReason::Error(e) => Err(e),
        }
    }
}

static CONN_IDS: AtomicU64 = AtomicU64::new(1);

/// Transport wrapper that lets [`RusshSession::close`] or a channel-open timeout tear down the
/// underlying TCP / jump stream deterministically even when russh's internal session loop is
/// wedged (for example during an unanswered rekey or stalled channel table).
struct KillableIo<S> {
    inner: S,
    kill_rx: watch::Receiver<bool>,
    read_kill: Pin<Box<dyn Future<Output = ()> + Send>>,
    write_kill: Pin<Box<dyn Future<Output = ()> + Send>>,
}

async fn wait_killed(mut rx: watch::Receiver<bool>) {
    while !*rx.borrow_and_update() {
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

fn killed_io_error() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::BrokenPipe, "ssh session closed")
}

impl<S> KillableIo<S> {
    fn new(inner: S, kill_rx: watch::Receiver<bool>) -> Self {
        let read_kill = Box::pin(wait_killed(kill_rx.clone()));
        let write_kill = Box::pin(wait_killed(kill_rx.clone()));
        Self {
            inner,
            kill_rx,
            read_kill,
            write_kill,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for KillableIo<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if *this.kill_rx.borrow() {
            return Poll::Ready(Err(killed_io_error()));
        }
        match Pin::new(&mut this.inner).poll_read(cx, buf) {
            Poll::Ready(r) => Poll::Ready(r),
            Poll::Pending => {
                if this.read_kill.as_mut().poll(cx).is_ready() {
                    Poll::Ready(Err(killed_io_error()))
                } else {
                    Poll::Pending
                }
            }
        }
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for KillableIo<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        if *this.kill_rx.borrow() {
            return Poll::Ready(Err(killed_io_error()));
        }
        match Pin::new(&mut this.inner).poll_write(cx, buf) {
            Poll::Ready(r) => Poll::Ready(r),
            Poll::Pending => {
                if this.write_kill.as_mut().poll(cx).is_ready() {
                    Poll::Ready(Err(killed_io_error()))
                } else {
                    Poll::Pending
                }
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if *this.kill_rx.borrow() {
            return Poll::Ready(Err(killed_io_error()));
        }
        match Pin::new(&mut this.inner).poll_flush(cx) {
            Poll::Ready(r) => Poll::Ready(r),
            Poll::Pending => {
                if this.write_kill.as_mut().poll(cx).is_ready() {
                    Poll::Ready(Err(killed_io_error()))
                } else {
                    Poll::Pending
                }
            }
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if *this.kill_rx.borrow() {
            return Poll::Ready(Err(killed_io_error()));
        }
        match Pin::new(&mut this.inner).poll_shutdown(cx) {
            Poll::Ready(r) => Poll::Ready(r),
            Poll::Pending => {
                if this.write_kill.as_mut().poll(cx).is_ready() {
                    Poll::Ready(Err(killed_io_error()))
                } else {
                    Poll::Pending
                }
            }
        }
    }
}

/// One live russh connection.
pub struct RusshSession {
    handle: Arc<Handle<Verifier>>,
    id: u64,
    closed_tx: watch::Sender<bool>,
    closed_rx: watch::Receiver<bool>,
    kill_tx: watch::Sender<bool>,
    sftp: tokio::sync::Mutex<Option<Arc<SftpClient>>>,
}

impl RusshSession {
    fn force_kill(&self) {
        let _ = self.kill_tx.send(true);
        let _ = self.closed_tx.send(true);
    }

    async fn with_open_timeout<T>(
        &self,
        op: &'static str,
        fut: impl Future<Output = Result<T, russh::Error>>,
    ) -> Result<T, SshError> {
        match tokio::time::timeout(Duration::from_millis(CHANNEL_OPEN_TIMEOUT_MS), fut).await {
            Ok(res) => res.map_err(open_error),
            Err(_) => {
                tracing::warn!(
                    conn_id = self.id,
                    op = op,
                    timeout_ms = CHANNEL_OPEN_TIMEOUT_MS,
                    "ssh channel open timed out; force-closing wedged session"
                );
                self.force_kill();
                Err(SshError::new(format!(
                    "{op} timed out after {CHANNEL_OPEN_TIMEOUT_MS}ms"
                )))
            }
        }
    }
}

fn connect_failed(msg: impl std::fmt::Display) -> ClusterError {
    ClusterError::new(502, "ssh_connect_failed", format!("SSH 连接失败：{msg}"))
}

/// `connectSsh(target)` → the session and the host key it presented.
pub async fn connect_ssh(target: ConnectTarget) -> ClusterResult<(Arc<RusshSession>, HostKey)> {
    let host = target.host.clone();
    let port = target.port;
    let timeout = target.ready_timeout;
    match tokio::time::timeout(timeout, connect_inner(target)).await {
        Ok(r) => r,
        Err(_) => Err(ClusterError::new(
            504,
            "ssh_timeout",
            format!("SSH 握手超时（{host}:{port}）"),
        )),
    }
}

async fn connect_inner(target: ConnectTarget) -> ClusterResult<(Arc<RusshSession>, HostKey)> {
    let config = Arc::new(client::Config {
        keepalive_interval: Some(Duration::from_millis(KEEPALIVE_INTERVAL_MS)),
        keepalive_max: KEEPALIVE_COUNT_MAX,
        inactivity_timeout: None,
        nodelay: true,
        ..Default::default()
    });
    let seen = Arc::new(Mutex::new(None));
    let mismatch = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (closed_tx, closed_rx) = watch::channel(false);
    let (kill_tx, kill_rx) = watch::channel(false);
    let handler = Verifier {
        expected: target.expected_sha256.clone(),
        seen: seen.clone(),
        mismatch: mismatch.clone(),
        closed: closed_tx.clone(),
    };
    let mismatch_err = |seen: &Arc<Mutex<Option<HostKey>>>| {
        let actual = seen
            .lock()
            .as_ref()
            .map(|k| k.sha256.clone())
            .unwrap_or_default();
        ClusterError::new(
            409,
            "host_key_mismatch",
            format!(
                "主机指纹不符：期望 {}，实际 {actual}",
                target.expected_sha256.clone().unwrap_or_default()
            ),
        )
    };
    let stream: BoxIo = match target.sock {
        Some(sock) => sock,
        None => {
            let tcp = tokio::net::TcpStream::connect((target.host.as_str(), target.port))
                .await
                .map_err(connect_failed)?;
            let _ = tcp.set_nodelay(true);
            Box::new(tcp)
        }
    };
    let connected = client::connect_stream(config, KillableIo::new(stream, kill_rx), handler).await;
    let mut handle = match connected {
        Ok(h) => h,
        Err(e) => {
            if mismatch.load(Ordering::SeqCst) {
                return Err(mismatch_err(&seen));
            }
            return Err(connect_failed(e));
        }
    };
    let creds = &target.credentials;
    let mut plan = AuthPlan::new(creds);
    let mut left: Option<Vec<String>> = None;
    let mut partial = false;
    let auth_failed = || {
        ClusterError::new(
            422,
            "auth_failed",
            format!("SSH 认证失败（{}@{}）", creds.username, target.host),
        )
    };
    loop {
        let Some(method) = plan.next(left.as_deref(), partial) else {
            return Err(auth_failed());
        };
        let r = match method {
            AuthMethod::PublicKey { key, passphrase } => {
                let k = russh::keys::decode_secret_key(&key, passphrase.as_deref())
                    .map_err(|_| auth_failed())?;
                let hash = handle
                    .best_supported_rsa_hash()
                    .await
                    .ok()
                    .flatten()
                    .flatten();
                handle
                    .authenticate_publickey(
                        &creds.username,
                        PrivateKeyWithHashAlg::new(Arc::new(k), hash),
                    )
                    .await
            }
            AuthMethod::Password(p) => handle.authenticate_password(&creds.username, p).await,
            AuthMethod::KeyboardInteractive(p) => {
                keyboard_interactive(&mut handle, &creds.username, &p).await
            }
        }
        .map_err(connect_failed)?;
        match r {
            AuthResult::Success => break,
            AuthResult::Failure {
                remaining_methods,
                partial_success,
            } => {
                left = Some(
                    remaining_methods
                        .iter()
                        .map(|m| String::from(<&str>::from(m)))
                        .collect(),
                );
                partial = partial_success;
            }
        }
    }
    let hk = seen.lock().clone().unwrap_or(HostKey {
        alg: "unknown".into(),
        sha256: String::new(),
    });
    Ok((
        Arc::new(RusshSession {
            handle: Arc::new(handle),
            id: CONN_IDS.fetch_add(1, Ordering::Relaxed),
            closed_tx,
            closed_rx,
            kill_tx,
            sftp: tokio::sync::Mutex::new(None),
        }),
        hk,
    ))
}

async fn keyboard_interactive(
    handle: &mut Handle<Verifier>,
    user: &str,
    password: &str,
) -> Result<AuthResult, russh::Error> {
    let mut r = handle
        .authenticate_keyboard_interactive_start(user, None::<String>)
        .await?;
    loop {
        match r {
            KeyboardInteractiveAuthResponse::Success => return Ok(AuthResult::Success),
            KeyboardInteractiveAuthResponse::Failure {
                remaining_methods,
                partial_success,
            } => {
                return Ok(AuthResult::Failure {
                    remaining_methods,
                    partial_success,
                });
            }
            KeyboardInteractiveAuthResponse::InfoRequest { prompts, .. } => {
                let answers = prompts.iter().map(|_| password.to_string()).collect();
                r = handle
                    .authenticate_keyboard_interactive_respond(answers)
                    .await?;
            }
        }
    }
}

fn open_error(e: russh::Error) -> SshError {
    match e {
        russh::Error::ChannelOpenFailure(f) => {
            let code = match &f {
                ChannelOpenFailure::AdministrativelyProhibited => 1,
                ChannelOpenFailure::ConnectFailed => 2,
                ChannelOpenFailure::UnknownChannelType => 3,
                ChannelOpenFailure::ResourceShortage => 4,
                ChannelOpenFailure::Other { code, .. } => *code,
            };
            SshError::open_failed(code, format!("open failed ({f:?})"))
        }
        other => SshError::new(other.to_string()),
    }
}

/// Pump an exec channel into an [`ExecChannel`] (stdin/stdout duplex, stderr, exit status).
/// Dropping the local stream closes the channel (Node's `stream.close()`): output nobody reads
/// any more must not wedge the session window, and the remote command gets its hangup.
fn pump_exec(ch: russh::Channel<client::Msg>) -> ExecChannel {
    let (near, far) = tokio::io::duplex(256 * 1024);
    let (err_near, mut err_far) = tokio::io::duplex(256 * 1024);
    let (exit_tx, exit_rx) = tokio::sync::oneshot::channel();
    let (mut rd, wr) = ch.split();
    let wr = Arc::new(wr);
    let (mut far_r, mut far_w) = tokio::io::split(far);
    // Our writes → channel data; our shutdown → EOF.
    let w2 = wr.clone();
    let writer = tokio::spawn(async move {
        let mut buf = vec![0u8; 32 * 1024];
        loop {
            match far_r.read(&mut buf).await {
                Ok(0) | Err(_) => {
                    let _ = w2.eof().await;
                    break;
                }
                Ok(n) => {
                    if w2.data_bytes(buf[..n].to_vec()).await.is_err() {
                        break;
                    }
                }
            }
        }
    });
    tokio::spawn(async move {
        let mut code = None;
        let mut reader_gone = false;
        while let Some(msg) = rd.wait().await {
            match msg {
                ChannelMsg::Data { data } => {
                    if !reader_gone && far_w.write_all(&data).await.is_err() {
                        reader_gone = true;
                        let _ = wr.close().await;
                    }
                }
                ChannelMsg::ExtendedData { data, ext: 1 } => {
                    let _ = err_far.write_all(&data).await;
                }
                ChannelMsg::ExitStatus { exit_status } => code = Some(exit_status as i64),
                ChannelMsg::Eof => {
                    let _ = far_w.shutdown().await;
                }
                ChannelMsg::Close => break,
                _ => {}
            }
        }
        let _ = far_w.shutdown().await;
        let _ = err_far.shutdown().await;
        drop(err_far);
        let _ = exit_tx.send(code);
        writer.abort();
        let _ = wr.close().await;
    });
    ExecChannel {
        io: Box::new(near),
        stderr: Box::new(err_near),
        exit: exit_rx,
    }
}

impl SshSession for RusshSession {
    fn conn_id(&self) -> u64 {
        self.id
    }

    fn exec(&self, command: &str) -> BoxFut<'_, Result<ExecChannel, SshError>> {
        let command = command.to_string();
        Box::pin(async move {
            let ch = self
                .with_open_timeout("channel_open_session", self.handle.channel_open_session())
                .await?;
            self.with_open_timeout("exec", ch.exec(true, command.into_bytes()))
                .await?;
            Ok(pump_exec(ch))
        })
    }

    fn streamlocal(&self, socket_path: &str) -> BoxFut<'_, Result<BoxIo, SshError>> {
        let p = socket_path.to_string();
        Box::pin(async move {
            let ch = self
                .with_open_timeout(
                    "channel_open_direct_streamlocal",
                    self.handle.channel_open_direct_streamlocal(p),
                )
                .await?;
            Ok(Box::new(ch.into_stream()) as BoxIo)
        })
    }

    fn direct_tcpip(&self, host: &str, port: u16) -> BoxFut<'_, Result<BoxIo, SshError>> {
        let h = host.to_string();
        Box::pin(async move {
            let ch = self
                .with_open_timeout(
                    "channel_open_direct_tcpip",
                    self.handle
                        .channel_open_direct_tcpip(h, port as u32, "127.0.0.1", 0),
                )
                .await?;
            Ok(Box::new(ch.into_stream()) as BoxIo)
        })
    }

    fn sftp(&self) -> BoxFut<'_, Result<Arc<dyn Sftp>, SshError>> {
        Box::pin(async move {
            let mut g = self.sftp.lock().await;
            if let Some(s) = g.as_ref().filter(|s| !s.is_closed()) {
                return Ok(s.clone() as Arc<dyn Sftp>);
            }
            let ch = self
                .with_open_timeout("channel_open_session", self.handle.channel_open_session())
                .await?;
            self.with_open_timeout("request_subsystem_sftp", ch.request_subsystem(true, "sftp"))
                .await?;
            let client = Arc::new(SftpClient::start(Box::new(ch.into_stream())).await?);
            *g = Some(client.clone());
            Ok(client as Arc<dyn Sftp>)
        })
    }

    fn is_closed(&self) -> bool {
        *self.closed_rx.borrow() || self.handle.is_closed()
    }

    fn closed(&self) -> BoxFut<'_, ()> {
        let mut rx = self.closed_rx.clone();
        Box::pin(async move {
            while !*rx.borrow() {
                if rx.changed().await.is_err() {
                    return;
                }
            }
        })
    }

    fn close(&self) {
        let _ = self.closed_tx.send(true);
        let h = self.handle.clone();
        let kill_tx = self.kill_tx.clone();
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                let _ = tokio::time::timeout(
                    Duration::from_millis(DISCONNECT_GRACE_MS),
                    h.disconnect(russh::Disconnect::ByApplication, "", "en"),
                )
                .await;
                let _ = kill_tx.send(true);
            });
        } else {
            let _ = kill_tx.send(true);
        }
    }

    fn shell(
        &self,
        cols: u32,
        rows: u32,
    ) -> BoxFut<'_, Result<crate::ssh::session::ShellChannel, SshError>> {
        Box::pin(async move {
            use crate::ssh::session::{ShellChannel, ShellIn, ShellOut};
            let ch = self
                .with_open_timeout("channel_open_session", self.handle.channel_open_session())
                .await?;
            self.with_open_timeout(
                "request_pty",
                ch.request_pty(true, "xterm-256color", cols, rows, 0, 0, &[]),
            )
            .await?;
            self.with_open_timeout("request_shell", ch.request_shell(true))
                .await?;
            let (mut rd, wr) = ch.split();
            let (out_tx, out_rx) = tokio::sync::mpsc::channel::<ShellOut>(64);
            let (in_tx, mut in_rx) = tokio::sync::mpsc::channel::<ShellIn>(256);
            // Input → channel data / window-change; input dropped → close the channel.
            let writer = tokio::spawn(async move {
                while let Some(m) = in_rx.recv().await {
                    let r = match m {
                        ShellIn::Data(d) => wr.data_bytes(d).await,
                        ShellIn::Window { cols, rows } => wr.window_change(cols, rows, 0, 0).await,
                    };
                    if r.is_err() {
                        break;
                    }
                }
                let _ = wr.close().await;
            });
            tokio::spawn(async move {
                let mut code = None;
                while let Some(msg) = rd.wait().await {
                    match msg {
                        ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. } => {
                            if out_tx.send(ShellOut::Data(data.to_vec())).await.is_err() {
                                break;
                            }
                        }
                        ChannelMsg::ExitStatus { exit_status } => code = Some(exit_status as i64),
                        ChannelMsg::Close => break,
                        _ => {}
                    }
                }
                let _ = out_tx.send(ShellOut::Exit(code)).await;
                writer.abort();
            });
            Ok(ShellChannel {
                output: out_rx,
                input: in_tx,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn killable_io_wakes_blocked_read_and_write_on_kill() {
        let (a, _peer) = tokio::io::duplex(4);
        let (kill_tx, kill_rx) = watch::channel(false);
        let io = KillableIo::new(a, kill_rx);
        let (mut rd, mut wr) = tokio::io::split(io);

        let reader = tokio::spawn(async move {
            let mut buf = [0u8; 16];
            rd.read(&mut buf).await
        });
        let writer = tokio::spawn(async move {
            // Fill the 4-byte duplex buffer so write blocks on Pending.
            wr.write_all(&[1u8; 32]).await
        });

        tokio::task::yield_now().await;
        kill_tx.send(true).unwrap();

        let r_err = tokio::time::timeout(Duration::from_secs(1), reader)
            .await
            .expect("reader woke")
            .unwrap()
            .expect_err("read fails once killed");
        assert_eq!(r_err.kind(), std::io::ErrorKind::BrokenPipe);

        let w_err = tokio::time::timeout(Duration::from_secs(1), writer)
            .await
            .expect("writer woke")
            .unwrap()
            .expect_err("write fails once killed");
        assert_eq!(w_err.kind(), std::io::ErrorKind::BrokenPipe);
    }

    #[tokio::test]
    async fn killable_io_passes_data_until_killed_and_ignores_dropped_sender() {
        let (a, mut peer) = tokio::io::duplex(64);
        let (kill_tx, kill_rx) = watch::channel(false);
        let mut io = KillableIo::new(a, kill_rx);
        drop(kill_tx);

        peer.write_all(b"ping").await.unwrap();
        let mut got = [0u8; 4];
        io.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"ping");

        io.write_all(b"pong").await.unwrap();
        let mut back = [0u8; 4];
        peer.read_exact(&mut back).await.unwrap();
        assert_eq!(&back, b"pong");
    }
}
