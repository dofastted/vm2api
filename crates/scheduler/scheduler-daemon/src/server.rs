use crate::config::DaemonConfig;
use crate::router::build_router;
use scheduler_core::SchedulerEngine;
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tracing::{info, warn};

static CAP_TMP_SEQ: AtomicU64 = AtomicU64::new(0);
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CapabilityFile {
    pub transport: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub socket_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub addr: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    pub token: String,
    pub pid: u32,
}

#[derive(Clone, Debug)]
pub enum BoundEndpoint {
    #[cfg(unix)]
    Unix(PathBuf),
    Tcp(SocketAddr),
}

pub struct RunningServer {
    pub endpoint: BoundEndpoint,
    pub shutdown_tx: oneshot::Sender<()>,
    pub join_handle: tokio::task::JoinHandle<Result<(), String>>,
}

pub async fn start_server(
    cfg: DaemonConfig,
    engine: Arc<SchedulerEngine>,
) -> Result<RunningServer, String> {
    let token = Arc::new(cfg.token.clone());
    let app = build_router(Arc::clone(&engine), token);

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let reap_interval = Duration::from_millis(cfg.reap_interval_ms.max(50));

    #[cfg(unix)]
    if let Some(sock_path) = cfg.socket_path.clone() {
        if let Some(parent) = sock_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create socket dir '{}': {e}", parent.display()))?;
        }
        let _ = fs::remove_file(&sock_path);

        let listener = tokio::net::UnixListener::bind(&sock_path)
            .map_err(|e| format!("failed to bind unix socket '{}': {e}", sock_path.display()))?;

        if let Err(err) = set_mode_0600(&sock_path) {
            drop(listener);
            let _ = fs::remove_file(&sock_path);
            return Err(err);
        }
        let bound_inode = file_identity(&sock_path);
        let my_pid = std::process::id();

        let mut bound_cap_id = None;
        if let Some(cap_path) = &cfg.cap_file {
            if let Err(err) = write_cap_file(
                cap_path,
                &CapabilityFile {
                    transport: "unix".to_owned(),
                    socket_path: Some(sock_path.display().to_string()),
                    addr: None,
                    host: None,
                    port: None,
                    token: cfg.token.clone(),
                    pid: my_pid,
                },
            ) {
                drop(listener);
                remove_socket_if_same_inode(&sock_path, bound_inode);
                return Err(err);
            }
            bound_cap_id = cap_file_identity(cap_path);
        }

        let (reap_stop_tx, reaper_handle) = spawn_reaper(Arc::clone(&engine), reap_interval);
        info!(socket = %sock_path.display(), "kin-scheduler listening on UDS");
        let cleanup_path = sock_path.clone();
        let cleanup_cap = cfg.cap_file.clone();
        let cleanup_token = cfg.token.clone();
        let join_handle = tokio::spawn(async move {
            let res = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.await;
                })
                .await
                .map_err(|e| format!("unix server error: {e}"));
            let _ = reap_stop_tx.send(());
            let _ = reaper_handle.await;
            remove_socket_if_same_inode(&cleanup_path, bound_inode);
            if let Some(cap_path) = cleanup_cap.as_deref() {
                remove_cap_file_if_owned(cap_path, my_pid, &cleanup_token, bound_cap_id);
            }
            res
        });

        return Ok(RunningServer {
            endpoint: BoundEndpoint::Unix(sock_path),
            shutdown_tx,
            join_handle,
        });
    }

    let bind_addr = cfg
        .listen_addr
        .clone()
        .unwrap_or_else(|| "127.0.0.1:0".to_owned());
    let listener = TcpListener::bind(&bind_addr)
        .await
        .map_err(|e| format!("failed to bind tcp '{bind_addr}': {e}"))?;
    let local_addr = listener
        .local_addr()
        .map_err(|e| format!("failed to read local_addr: {e}"))?;
    let my_pid = std::process::id();

    let mut bound_cap_id = None;
    if let Some(cap_path) = &cfg.cap_file {
        write_cap_file(
            cap_path,
            &CapabilityFile {
                transport: "tcp".to_owned(),
                socket_path: None,
                addr: Some(local_addr.to_string()),
                host: Some(local_addr.ip().to_string()),
                port: Some(local_addr.port()),
                token: cfg.token.clone(),
                pid: my_pid,
            },
        )?;
        bound_cap_id = cap_file_identity(cap_path);
    }

    let (reap_stop_tx, reaper_handle) = spawn_reaper(Arc::clone(&engine), reap_interval);
    info!(addr = %local_addr, "kin-scheduler listening on TCP");
    let cleanup_cap = cfg.cap_file.clone();
    let cleanup_token = cfg.token.clone();
    let join_handle = tokio::spawn(async move {
        let res = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await
            .map_err(|e| format!("tcp server error: {e}"));
        let _ = reap_stop_tx.send(());
        let _ = reaper_handle.await;
        if let Some(cap_path) = cleanup_cap.as_deref() {
            remove_cap_file_if_owned(cap_path, my_pid, &cleanup_token, bound_cap_id);
        }
        res
    });

    Ok(RunningServer {
        endpoint: BoundEndpoint::Tcp(local_addr),
        shutdown_tx,
        join_handle,
    })
}

fn spawn_reaper(
    reaper_engine: Arc<SchedulerEngine>,
    reap_interval: Duration,
) -> (oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
    let (reap_stop_tx, mut reap_stop_rx) = oneshot::channel::<()>();
    let handle = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(reap_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    let _ = reaper_engine.reap_expired();
                }
                _ = &mut reap_stop_rx => {
                    break;
                }
            }
        }
    });
    (reap_stop_tx, handle)
}

fn write_private_bytes(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(path)
        .map_err(|e| format!("failed to open cap-file '{}': {e}", path.display()))?;
    #[cfg(unix)]
    set_mode_0600(path)?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|e| format!("failed to write cap-file '{}': {e}", path.display()))
}

fn write_cap_file(path: &Path, cap: &CapabilityFile) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create cap-file dir '{}': {e}", parent.display()))?;
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("scheduler.cap.json");
    let seq = CAP_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = path.with_file_name(format!(".{file_name}.{}.{seq}.tmp", std::process::id()));
    let json =
        serde_json::to_vec_pretty(cap).map_err(|e| format!("failed to serialize cap-file: {e}"))?;
    if let Err(err) = write_private_bytes(&tmp_path, &json) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(e) = fs::rename(&tmp_path, path) {
        warn!(error = %e, "atomic cap-file rename failed; falling back to direct write");
        let write_res = write_private_bytes(path, &json);
        let _ = fs::remove_file(&tmp_path);
        write_res?;
    }
    Ok(())
}

fn cap_file_identity(path: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        file_identity(path)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

fn remove_cap_file_if_owned(
    path: &Path,
    expected_pid: u32,
    expected_token: &str,
    expected_inode: Option<(u64, u64)>,
) {
    if let Some(exp_ino) = expected_inode {
        if cap_file_identity(path) != Some(exp_ino) {
            return;
        }
    }
    let Ok(raw) = fs::read_to_string(path) else {
        return;
    };
    if let Ok(parsed) = serde_json::from_str::<CapabilityFile>(&raw) {
        if parsed.pid == expected_pid && parsed.token == expected_token {
            let _ = fs::remove_file(path);
        }
    }
}

#[cfg(unix)]
fn file_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    fs::symlink_metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

#[cfg(unix)]
fn remove_socket_if_same_inode(path: &Path, expected: Option<(u64, u64)>) {
    if let Some(exp) = expected {
        if file_identity(path) == Some(exp) {
            let _ = fs::remove_file(path);
        }
    }
}

#[cfg(unix)]
fn set_mode_0600(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let perms = fs::Permissions::from_mode(0o600);
    fs::set_permissions(path, perms)
        .map_err(|e| format!("failed to chmod 0600 '{}': {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use scheduler_core::EngineOptions;

    #[cfg(unix)]
    #[tokio::test]
    async fn uds_server_clamps_zero_reap_interval_creates_0600_cap_and_preserves_rebound_socket() {
        use std::os::unix::fs::PermissionsExt;

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let mut dir = std::env::temp_dir().join(format!("ksd-{}-{unique}", std::process::id()));
        if dir.as_os_str().len() >= 80 {
            dir = PathBuf::from("/tmp").join(format!(
                "ksd-{}-{}",
                std::process::id(),
                unique % 1_000_000
            ));
        }
        fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("s.sock");
        let cap_path = dir.join("scheduler.cap.json");

        let engine_a = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        // `reap_interval_ms: 0` previously panicked `tokio::time::interval`.
        let srv_a = start_server(
            DaemonConfig {
                socket_path: Some(sock_path.clone()),
                listen_addr: None,
                token: "tok_secret_a".to_owned(),
                cap_file: Some(cap_path.clone()),
                lease_ttl_ms: 5_000,
                reap_interval_ms: 0,
            },
            engine_a,
        )
        .await
        .unwrap();

        let cap_mode = fs::metadata(&cap_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            cap_mode, 0o600,
            "capability file containing bearer token must be 0600"
        );
        let sock_mode = fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(sock_mode, 0o600, "UDS socket must be 0600");

        // Simulate a blue-green successor rebinding `sock_path` and writing a new PID to `cap_path`
        // BEFORE `srv_a` finishes graceful shutdown.
        let _ = fs::remove_file(&sock_path);
        let successor_listener = tokio::net::UnixListener::bind(&sock_path).unwrap();
        let successor_inode = file_identity(&sock_path);
        write_cap_file(
            &cap_path,
            &CapabilityFile {
                transport: "unix".to_owned(),
                socket_path: Some(sock_path.display().to_string()),
                addr: None,
                host: None,
                port: None,
                token: "tok_secret_b".to_owned(),
                pid: std::process::id().wrapping_add(99_999),
            },
        )
        .unwrap();

        let _ = srv_a.shutdown_tx.send(());
        srv_a.join_handle.await.unwrap().unwrap();

        // Successor's rebound socket inode and capability file MUST NOT be unlinked by `srv_a`!
        assert_eq!(file_identity(&sock_path), successor_inode);
        let surviving_cap: CapabilityFile =
            serde_json::from_str(&fs::read_to_string(&cap_path).unwrap()).unwrap();
        assert_eq!(surviving_cap.token, "tok_secret_b");

        drop(successor_listener);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_write_cap_file_uses_distinct_tmp_paths_and_leaves_no_tmp_files() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ksd-cap-{}-{unique}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let cap_path = dir.join("scheduler.cap.json");

        std::thread::scope(|scope| {
            for i in 0..8u32 {
                let p = cap_path.clone();
                scope.spawn(move || {
                    write_cap_file(
                        &p,
                        &CapabilityFile {
                            transport: "tcp".to_owned(),
                            socket_path: None,
                            addr: Some(format!("127.0.0.1:{}", 18000 + i)),
                            host: Some("127.0.0.1".to_owned()),
                            port: Some((18000 + i) as u16),
                            token: format!("tok-{i}"),
                            pid: std::process::id(),
                        },
                    )
                    .unwrap();
                });
            }
        });

        let parsed: CapabilityFile =
            serde_json::from_str(&fs::read_to_string(&cap_path).unwrap()).unwrap();
        assert!(parsed.token.starts_with("tok-"));
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "leftover .tmp files: {leftovers:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn in_process_restart_preserves_same_pid_successor_cap_file() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ksd-inproc-{}-{unique}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let cap_path = dir.join("scheduler.cap.json");

        let srv_a = start_server(
            DaemonConfig {
                socket_path: None,
                listen_addr: Some("127.0.0.1:0".to_owned()),
                token: "tok_inproc_a".to_owned(),
                cap_file: Some(cap_path.clone()),
                lease_ttl_ms: 5_000,
                reap_interval_ms: 100,
            },
            Arc::new(SchedulerEngine::new(EngineOptions::default())),
        )
        .await
        .unwrap();

        // Start a second server instance in the SAME process (`same pid`) writing `cap_path`
        // before `srv_a` shuts down.
        let srv_b = start_server(
            DaemonConfig {
                socket_path: None,
                listen_addr: Some("127.0.0.1:0".to_owned()),
                token: "tok_inproc_b".to_owned(),
                cap_file: Some(cap_path.clone()),
                lease_ttl_ms: 5_000,
                reap_interval_ms: 100,
            },
            Arc::new(SchedulerEngine::new(EngineOptions::default())),
        )
        .await
        .unwrap();

        let _ = srv_a.shutdown_tx.send(());
        srv_a.join_handle.await.unwrap().unwrap();

        let surviving: CapabilityFile =
            serde_json::from_str(&fs::read_to_string(&cap_path).unwrap()).unwrap();
        assert_eq!(surviving.token, "tok_inproc_b");

        let _ = srv_b.shutdown_tx.send(());
        srv_b.join_handle.await.unwrap().unwrap();
        assert!(!cap_path.exists(), "srv_b must clean up its own cap-file");
        let _ = fs::remove_dir_all(&dir);
    }
}
