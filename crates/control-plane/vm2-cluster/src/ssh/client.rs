//! The russh implementation of [`SshSession`] and `connectSsh` (`ssh-link.mjs:72`).
//!
//! Host keys are pinned: with an expected `SHA256:` digest any other key fails the handshake
//! with 409 `host_key_mismatch` (never auto-accepted, never retried by the link). Without one
//! (probe mode, adding a node) the key is accepted and reported so the operator can pin it.
//! Keepalive 10 s × 6, ready timeout 20 s, auth through [`AuthPlan`].

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use russh::client::{self, AuthResult, DisconnectReason, Handle, KeyboardInteractiveAuthResponse};
use russh::keys::{PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use russh::{ChannelMsg, ChannelOpenFailure};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::watch;

use crate::error::{ClusterError, ClusterResult, SshError};
use crate::ssh::auth::{AuthMethod, AuthPlan, Credentials};
use crate::ssh::backoff::{KEEPALIVE_COUNT_MAX, KEEPALIVE_INTERVAL_MS, READY_TIMEOUT_MS};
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

/// One live russh connection.
pub struct RusshSession {
    handle: Handle<Verifier>,
    id: u64,
    closed_rx: watch::Receiver<bool>,
    sftp: tokio::sync::Mutex<Option<Arc<SftpClient>>>,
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
    let handler = Verifier {
        expected: target.expected_sha256.clone(),
        seen: seen.clone(),
        mismatch: mismatch.clone(),
        closed: closed_tx,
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
    let connected = match target.sock {
        Some(sock) => client::connect_stream(config, sock, handler).await,
        None => client::connect(config, (target.host.as_str(), target.port), handler).await,
    };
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
            handle,
            id: CONN_IDS.fetch_add(1, Ordering::Relaxed),
            closed_rx,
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
                .handle
                .channel_open_session()
                .await
                .map_err(open_error)?;
            ch.exec(true, command.into_bytes())
                .await
                .map_err(open_error)?;
            Ok(pump_exec(ch))
        })
    }

    fn streamlocal(&self, socket_path: &str) -> BoxFut<'_, Result<BoxIo, SshError>> {
        let p = socket_path.to_string();
        Box::pin(async move {
            let ch = self
                .handle
                .channel_open_direct_streamlocal(p)
                .await
                .map_err(open_error)?;
            Ok(Box::new(ch.into_stream()) as BoxIo)
        })
    }

    fn direct_tcpip(&self, host: &str, port: u16) -> BoxFut<'_, Result<BoxIo, SshError>> {
        let h = host.to_string();
        Box::pin(async move {
            let ch = self
                .handle
                .channel_open_direct_tcpip(h, port as u32, "127.0.0.1", 0)
                .await
                .map_err(open_error)?;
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
                .handle
                .channel_open_session()
                .await
                .map_err(open_error)?;
            ch.request_subsystem(true, "sftp")
                .await
                .map_err(open_error)?;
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
        let h = &self.handle;
        let fut = h.disconnect(russh::Disconnect::ByApplication, "", "en");
        // Fire and forget: `client.end()`.
        let _ = futures_now(fut);
    }

    fn shell(
        &self,
        cols: u32,
        rows: u32,
    ) -> BoxFut<'_, Result<crate::ssh::session::ShellChannel, SshError>> {
        Box::pin(async move {
            use crate::ssh::session::{ShellChannel, ShellIn, ShellOut};
            let ch = self
                .handle
                .channel_open_session()
                .await
                .map_err(open_error)?;
            ch.request_pty(true, "xterm-256color", cols, rows, 0, 0, &[])
                .await
                .map_err(open_error)?;
            ch.request_shell(true).await.map_err(open_error)?;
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

/// Poll a future once (used for `disconnect`, which only queues a message).
fn futures_now<F: std::future::Future>(f: F) -> Option<F::Output> {
    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);
    let mut f = std::pin::pin!(f);
    match f.as_mut().poll(&mut cx) {
        std::task::Poll::Ready(v) => Some(v),
        std::task::Poll::Pending => None,
    }
}
