use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};

use crate::error::{ClusterError, ClusterResult, SshError};
use crate::ssh::sftp::Sftp;
use crate::ssh::text::{Utf8Stream, append_prefix, append_tail, utf16_text};

pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait Duplex: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin + ?Sized> Duplex for T {}
pub type BoxIo = Box<dyn Duplex>;

pub struct ExecChannel {
    pub io: BoxIo,
    pub stderr: Box<dyn AsyncRead + Send + Unpin>,
    pub exit: tokio::sync::oneshot::Receiver<Option<i64>>,
}

pub struct ShellChannel {
    pub output: tokio::sync::mpsc::Receiver<ShellOut>,
    pub input: tokio::sync::mpsc::Sender<ShellIn>,
}

pub enum ShellOut {
    Data(Vec<u8>),
    Exit(Option<i64>),
}

pub enum ShellIn {
    Data(Vec<u8>),
    /// PTY window size change (`cols`, `rows`).
    Window {
        cols: u32,
        rows: u32,
    },
}

pub trait SshSession: Send + Sync + 'static {
    fn conn_id(&self) -> u64;
    fn exec(&self, command: &str) -> BoxFut<'_, Result<ExecChannel, SshError>>;
    fn streamlocal(&self, socket_path: &str) -> BoxFut<'_, Result<BoxIo, SshError>>;
    fn direct_tcpip(&self, host: &str, port: u16) -> BoxFut<'_, Result<BoxIo, SshError>>;
    fn sftp(&self) -> BoxFut<'_, Result<Arc<dyn Sftp>, SshError>>;
    fn is_closed(&self) -> bool;
    fn closed(&self) -> BoxFut<'_, ()>;
    fn close(&self);
    fn shell(&self, cols: u32, rows: u32) -> BoxFut<'_, Result<ShellChannel, SshError>> {
        let _ = (cols, rows);
        Box::pin(async { Err(SshError::new("shell not supported".to_string())) })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecResult {
    pub code: Option<i64>,
    pub stdout: String,
    pub stderr: String,
}

/// Rejects only on channel failure or deadline; non-zero exit is returned as data.
/// Captures stdout prefix and stderr tail up to `max_bytes`.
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

pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}
