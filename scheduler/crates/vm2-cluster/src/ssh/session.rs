//! One authenticated SSH connection to a node, as the rest of the crate sees it.
//!
//! [`SshSession`] is implemented by the russh client ([`crate::ssh::client`]) and by the
//! recording fake of the golden tests; everything above it (`execCollect`, the Unix-socket
//! bridges, SFTP writes, relays, the Docker connector) only talks to this trait, so the Node
//! goldens recorded against a fake `ssh2.Client` compare call for call.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};

use crate::error::{ClusterError, ClusterResult, SshError};
use crate::ssh::sftp::Sftp;
use crate::ssh::text::{Utf8Stream, append_prefix, append_tail, utf16_text};

pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A bidirectional byte stream (channel data / Unix socket / TCP).
pub trait Duplex: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin + ?Sized> Duplex for T {}
pub type BoxIo = Box<dyn Duplex>;

/// An `exec` channel: stdin/stdout as one stream, stderr apart, and the exit status that
/// resolves when the channel closes (`None` = closed without `exit-status`, ssh2's `code`
/// staying `null`).
pub struct ExecChannel {
    pub io: BoxIo,
    pub stderr: Box<dyn AsyncRead + Send + Unpin>,
    pub exit: tokio::sync::oneshot::Receiver<Option<i64>>,
}

/// An interactive PTY shell channel (`client.shell({ term, cols, rows })`): output chunks
/// (stdout and stderr in arrival order), the exit status once the channel closes, and the input
/// side (keystrokes / window changes; dropping it closes the channel).
pub struct ShellChannel {
    pub output: tokio::sync::mpsc::Receiver<ShellOut>,
    pub input: tokio::sync::mpsc::Sender<ShellIn>,
}

pub enum ShellOut {
    Data(Vec<u8>),
    /// `exit-status` (`None` = closed without one / killed by a signal).
    Exit(Option<i64>),
}

pub enum ShellIn {
    Data(Vec<u8>),
    /// `setWindow(rows, cols, 0, 0)`.
    Window {
        cols: u32,
        rows: u32,
    },
}

/// The connection.
pub trait SshSession: Send + Sync + 'static {
    /// Unique per connection (Node keys its per-client caches on the ssh2 `Client`).
    fn conn_id(&self) -> u64;
    /// `client.exec(command)`.
    fn exec(&self, command: &str) -> BoxFut<'_, Result<ExecChannel, SshError>>;
    /// `client.openssh_forwardOutStreamLocal(path)` (`direct-streamlocal@openssh.com`).
    fn streamlocal(&self, socket_path: &str) -> BoxFut<'_, Result<BoxIo, SshError>>;
    /// `client.forwardOut('127.0.0.1', 0, host, port)` (`direct-tcpip`).
    fn direct_tcpip(&self, host: &str, port: u16) -> BoxFut<'_, Result<BoxIo, SshError>>;
    /// The SFTP subsystem (one per connection, `openSftp`).
    fn sftp(&self) -> BoxFut<'_, Result<Arc<dyn Sftp>, SshError>>;
    fn is_closed(&self) -> bool;
    /// Resolves once the connection is gone.
    fn closed(&self) -> BoxFut<'_, ()>;
    /// `client.end()`.
    fn close(&self);
    /// `client.shell({ term: 'xterm-256color', cols, rows })` (I2: the panel's node terminal).
    /// Default: unsupported (test fakes that never open a terminal).
    fn shell(&self, cols: u32, rows: u32) -> BoxFut<'_, Result<ShellChannel, SshError>> {
        let _ = (cols, rows);
        Box::pin(async { Err(SshError::new("shell not supported".to_string())) })
    }
}

/// `execCollect` result. `code` is the exit status (`null` when the channel closed without one).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecResult {
    pub code: Option<i64>,
    pub stdout: String,
    pub stderr: String,
}

/// `execCollect(client, command, { timeoutMs = 30_000, maxBytes = 1 << 20 })`: rejects only on
/// channel failure (`exec_failed`) or the deadline (`exec_timeout`, counted from the request);
/// a non-zero exit is data. stdout keeps its first `max_bytes` units, stderr its last.
pub async fn exec_collect(
    s: &dyn SshSession,
    command: &str,
    timeout: Duration,
    max_bytes: usize,
) -> ClusterResult<ExecResult> {
    let run = async {
        let ch = s.exec(command).await.map_err(|e| {
            ClusterError::new(502, "exec_failed", format!("远端执行失败：{}", e.message))
        })?;
        Ok::<_, ClusterError>(collect(ch, max_bytes).await)
    };
    match tokio::time::timeout(timeout, run).await {
        Ok(r) => r,
        Err(_) => Err(ClusterError::new(504, "exec_timeout", "远端执行超时")),
    }
}

async fn collect(ch: ExecChannel, max: usize) -> ExecResult {
    let ExecChannel {
        mut io,
        mut stderr,
        exit,
    } = ch;
    let out = async {
        let mut dec = Utf8Stream::default();
        let mut acc = Vec::new();
        let mut buf = vec![0u8; 32 * 1024];
        loop {
            match io.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => append_prefix(&mut acc, &dec.write(&buf[..n]), max),
            }
        }
        append_prefix(&mut acc, &dec.end(), max);
        acc
    };
    let err = async {
        let mut dec = Utf8Stream::default();
        let mut acc = Vec::new();
        let mut buf = vec![0u8; 32 * 1024];
        loop {
            match stderr.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => append_tail(&mut acc, &dec.write(&buf[..n]), max),
            }
        }
        append_tail(&mut acc, &dec.end(), max);
        acc
    };
    let (o, e) = tokio::join!(out, err);
    let code = exit.await.ok().flatten();
    ExecResult {
        code,
        stdout: utf16_text(&o),
        stderr: utf16_text(&e),
    }
}

/// `shellQuote(s)` (`remote-fs.mjs:20`, same as `ssh-link.mjs`'s `shQuote`).
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}
