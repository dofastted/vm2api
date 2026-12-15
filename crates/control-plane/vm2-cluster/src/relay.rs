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

use parking_lot::Mutex;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{UnixListener, UnixStream};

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
                let Ok((local, _)) = listener.accept().await else {
                    break;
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

/// Pipe both directions, forwarding each half-close (`docker exec` half-closes stdin, then reads).
pub async fn splice<A, B>(a: A, b: B)
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    let (mut ar, mut aw) = tokio::io::split(a);
    let (mut br, mut bw) = tokio::io::split(b);
    let up = async {
        let _ = tokio::io::copy(&mut ar, &mut bw).await;
        let _ = tokio::io::AsyncWriteExt::shutdown(&mut bw).await;
    };
    let down = async {
        let _ = tokio::io::copy(&mut br, &mut aw).await;
        let _ = tokio::io::AsyncWriteExt::shutdown(&mut aw).await;
    };
    tokio::join!(up, down);
}
