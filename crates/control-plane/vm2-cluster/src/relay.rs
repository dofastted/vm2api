//! Local Unix sockets relayed to Unix sockets on a node (`cluster/socket-relay.mjs`).
//!
//! Two users: the node's Docker bridge (`<socketDir>/<node>/docker.sock` → the node's
//! `/var/run/docker.sock`, for anything that dials a Docker socket path) and per-slot relays
//! (`<socketDir>/<node>/slots/<vm>/{kernel,worker}.sock` → the slot's `run/` sockets), so the
//! unchanged Unix-socket transports reach a remote kernel. Unix socket + 0600 only, never TCP.
//! A slot relay first tries the node's KSG1 direct link ([`crate::direct`]) and falls back to
//! an SSH channel when the gate is not usable (nothing was sent yet).

use std::future::Future;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Notify;

use crate::error::{ClusterError, ClusterResult};
use crate::ssh::bridge::{UnixOpts, connect_unix_socket};
use crate::ssh::link::Conn;
use crate::ssh::session::BoxIo;

pub type BoxFut<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// The SSH connection to relay through (`getClient()`, `None` while the link is down).
pub type ConnSource = Arc<dyn Fn() -> Option<Conn> + Send + Sync>;
/// The remote socket path (slot relays resolve `$HOME` lazily).
pub type RemotePath = Arc<dyn Fn() -> BoxFut<ClusterResult<String>> + Send + Sync>;
/// A ready direct-link stream (the KSG1 `OK` already consumed), or `None` for SSH.
pub type DialDirect = Arc<dyn Fn() -> BoxFut<Option<BoxIo>> + Send + Sync>;

/// `snapshot()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelaySnapshot {
    pub socket_path: String,
    pub listening: bool,
    pub alive: bool,
    pub error: Option<String>,
    pub active: usize,
}

struct State {
    task: Option<tokio::task::JoinHandle<()>>,
    listening: bool,
    error: Option<String>,
    bound_ino: Option<u64>,
}

pub struct SocketRelay {
    pub socket_path: PathBuf,
    remote: RemotePath,
    conn: ConnSource,
    docker: bool,
    dial_direct: Option<DialDirect>,
    state: Mutex<State>,
    active: Arc<AtomicUsize>,
}

impl SocketRelay {
    pub fn new(
        socket_path: PathBuf,
        remote: RemotePath,
        conn: ConnSource,
        docker: bool,
        dial_direct: Option<DialDirect>,
    ) -> Arc<Self> {
        Arc::new(Self {
            socket_path,
            remote,
            conn,
            docker,
            dial_direct,
            state: Mutex::new(State {
                task: None,
                listening: false,
                error: None,
                bound_ino: None,
            }),
            active: Arc::new(AtomicUsize::new(0)),
        })
    }

    pub fn fixed_remote(path: &str) -> RemotePath {
        let p = path.to_string();
        Arc::new(move || {
            let p = p.clone();
            Box::pin(async move { Ok(p) })
        })
    }

    /// Listening and our own bound socket inode is still at `socket_path`.
    pub fn alive(&self) -> bool {
        let st = self.state.lock();
        if !st.listening {
            return false;
        }
        match std::fs::symlink_metadata(&self.socket_path) {
            Ok(m) => {
                use std::os::unix::fs::FileTypeExt;
                m.file_type().is_socket() && st.bound_ino.is_none_or(|i| i == m.ino())
            }
            Err(_) => false,
        }
    }

    pub fn snapshot(&self) -> RelaySnapshot {
        let alive = self.alive();
        let st = self.state.lock();
        RelaySnapshot {
            socket_path: self.socket_path.display().to_string(),
            listening: st.listening,
            alive,
            error: st.error.clone(),
            active: self.active.load(Ordering::Relaxed),
        }
    }

    pub async fn restart(self: &Arc<Self>) -> ClusterResult<()> {
        self.stop(true);
        self.state.lock().error = None;
        self.start()
    }

    pub fn start(self: &Arc<Self>) -> ClusterResult<()> {
        if self.state.lock().task.is_some() {
            return Ok(());
        }
        match self.listen() {
            Ok(()) => Ok(()),
            Err(e) => {
                self.state.lock().error = Some(e.message.clone());
                Err(e)
            }
        }
    }

    fn listen(self: &Arc<Self>) -> ClusterResult<()> {
        let io = |e: std::io::Error| ClusterError::new(502, "relay_listen_failed", e.to_string());
        let dir = self.socket_path.parent().unwrap_or(Path::new("/"));
        std::fs::create_dir_all(dir).map_err(io)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).map_err(io)?;
        let _ = std::fs::remove_file(&self.socket_path);
        // umask 077 while binding, then 0600 (no window where the socket is group/world usable).
        // SAFETY: umask only swaps the process file-mode mask.
        let prev = unsafe { libc::umask(0o077) };
        let bound = UnixListener::bind(&self.socket_path);
        // SAFETY: restores the previous mask.
        unsafe { libc::umask(prev) };
        let listener = bound.map_err(io)?;
        std::fs::set_permissions(&self.socket_path, std::fs::Permissions::from_mode(0o600))
            .map_err(io)?;
        let ino = std::fs::symlink_metadata(&self.socket_path)
            .ok()
            .map(|m| m.ino());
        let this = self.clone();
        let task = tokio::spawn(async move {
            loop {
                let local = match listener.accept().await {
                    Ok((local, _)) => local,
                    Err(e) => {
                        // fd 耗尽之类的错误会过去；退出循环则这个槽位要重启进程才能恢复。
                        tracing::warn!(error = %e, "relay accept failed; retrying");
                        tokio::time::sleep(ACCEPT_RETRY).await;
                        continue;
                    }
                };
                let me = this.clone();
                tokio::spawn(async move { me.relay(local).await });
            }
        });
        let mut st = self.state.lock();
        st.task = Some(task);
        st.listening = true;
        st.bound_ino = ino;
        Ok(())
    }

    async fn relay(self: Arc<Self>, local: UnixStream) {
        self.active.fetch_add(1, Ordering::Relaxed);
        let _count = Count(self.active.clone());
        if let Some(dial) = &self.dial_direct {
            if let Some(sock) = dial().await {
                splice(local, sock).await;
                return;
            }
        }
        let Some(conn) = (self.conn)() else { return };
        let Ok(target) = (self.remote)().await else {
            return;
        };
        let opts = UnixOpts {
            docker: self.docker,
            long: true,
            ..Default::default()
        };
        let Ok(remote) = connect_unix_socket(&*conn.session, &conn.bridges, &target, opts).await
        else {
            // A missing remote socket (kernel restarting) reads as a reset, like a local ECONNREFUSED.
            return;
        };
        splice(local, remote).await;
    }

    /// `unlink: false` leaves the path to a successor (handover).
    pub fn stop(&self, unlink: bool) {
        let mut st = self.state.lock();
        if let Some(t) = st.task.take() {
            t.abort();
        }
        st.listening = false;
        let bound = st.bound_ino.take();
        if !unlink {
            return;
        }
        if let Ok(m) = std::fs::symlink_metadata(&self.socket_path) {
            if bound.is_none_or(|i| i == m.ino()) {
                let _ = std::fs::remove_file(&self.socket_path);
            }
        }
    }
}

struct Count(Arc<AtomicUsize>);
impl Drop for Count {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Pause after a failed `accept` so a persistent error (EMFILE) does not spin.
pub(crate) const ACCEPT_RETRY: Duration = Duration::from_millis(200);
/// Once one side has closed, how long the other may stay silent before both are dropped.
const HALF_CLOSE_IDLE: Duration = Duration::from_secs(600);

/// Pipe both directions, forwarding each half-close (`docker exec` half-closes stdin, then reads).
///
/// A peer that never answers the half-close (kernel or SSH channel keeping it open) would hold the
/// local fd forever, so after the first side ends the remaining one is bounded by an idle timeout.
/// An EOF cannot be told apart from a full close without writing, hence idle time, not total time.
pub async fn splice<A, B>(a: A, b: B)
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    splice_with_idle(a, b, HALF_CLOSE_IDLE).await;
}

async fn splice_with_idle<A, B>(a: A, b: B, idle: Duration)
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    let (ar, aw) = tokio::io::split(a);
    let (br, bw) = tokio::io::split(b);
    let moved = AtomicUsize::new(0);
    let closed = Notify::new();
    let up = async {
        pump(ar, bw, &moved).await;
        closed.notify_one();
    };
    let down = async {
        pump(br, aw, &moved).await;
        closed.notify_one();
    };
    let idle_after_close = async {
        closed.notified().await;
        loop {
            let before = moved.load(Ordering::Relaxed);
            tokio::time::sleep(idle).await;
            if moved.load(Ordering::Relaxed) == before {
                break;
            }
        }
    };
    tokio::select! {
        _ = async { tokio::join!(up, down) } => {}
        _ = idle_after_close => {}
    }
}

/// Copy `r` into `w` until EOF or an error, then half-close `w`.
async fn pump<R, W>(mut r: R, mut w: W, moved: &AtomicUsize)
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buf = vec![0u8; 8 * 1024];
    while let Ok(n @ 1..) = r.read(&mut buf).await {
        if w.write_all(&buf[..n]).await.is_err() || w.flush().await.is_err() {
            break;
        }
        moved.fetch_add(n, Ordering::Relaxed);
    }
    let _ = w.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn splice_drops_a_peer_that_ignores_the_half_close() {
        let (client, a) = tokio::io::duplex(64);
        let (b, _silent_remote) = tokio::io::duplex(64);
        drop(client);
        tokio::time::timeout(
            Duration::from_secs(60),
            splice_with_idle(a, b, Duration::from_secs(5)),
        )
        .await
        .expect("splice must end once the idle window passes");
    }

    #[tokio::test(start_paused = true)]
    async fn splice_keeps_streaming_after_a_half_close() {
        let (mut client, a) = tokio::io::duplex(64);
        let (b, mut remote) = tokio::io::duplex(64);
        let task = tokio::spawn(splice_with_idle(a, b, Duration::from_secs(5)));
        client.shutdown().await.unwrap();
        for _ in 0..5 {
            tokio::time::sleep(Duration::from_secs(3)).await;
            remote.write_all(b"x").await.unwrap();
            let mut got = [0u8; 1];
            client.read_exact(&mut got).await.unwrap();
        }
        drop(remote);
        task.await.unwrap();
    }
}
