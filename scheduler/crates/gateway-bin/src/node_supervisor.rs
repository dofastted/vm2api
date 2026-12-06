use crate::config::GatewayConfig;
use gateway_proto::SpecRegistry;
use serde_json::Value;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::broadcast;
use tracing::{info, warn};

#[derive(Clone, Debug)]
pub struct NodeEvent {
    pub name: String,
    pub raw: Value,
}

/// Manages the hosted Node control-plane child (`src/server.mjs` bound to `127.0.0.1:8788`).
///
/// Safety invariants:
/// - Injects `KIN_GATEWAY_EMBEDDED=1`, `HOST=127.0.0.1`, `PORT=<node_port>`, and parent
///   scheduler UDS/token env vars.
/// - Explicitly strips `VM2API_BOOTSTRAP_LOCK_FD` and `VM2API_BOOTSTRAP_WRAP_CHANGED` so
///   the Node child NEVER contends for PID 1's exclusive `FD=9` flock.
/// - Parses stdout JSON `{"event":"..."}` lines and broadcasts them to `HandoverCoordinator`.
pub struct NodeSupervisor {
    child_pid: Arc<AtomicI32>,
    stopping: Arc<AtomicBool>,
    events_tx: broadcast::Sender<NodeEvent>,
    task_handle: Option<tokio::task::JoinHandle<()>>,
}

/// Resolve the effective `CRAG_PROTOCOL_SPEC_PATH` to propagate to the hosted Node child
/// (file-backed spec path from `SpecRegistry` when present, falling back to `cfg.crag_protocol_spec_path`).
pub fn resolve_effective_crag_spec_path(
    cfg: &GatewayConfig,
    spec_registry: Option<&SpecRegistry>,
) -> Option<PathBuf> {
    spec_registry
        .and_then(SpecRegistry::effective_path)
        .or_else(|| cfg.crag_protocol_spec_path.clone())
}

impl NodeSupervisor {
    pub fn spawn(cfg: GatewayConfig) -> Self {
        Self::spawn_with_spec_registry(cfg, None)
    }

    pub fn spawn_with_spec_registry(
        cfg: GatewayConfig,
        spec_registry: Option<Arc<SpecRegistry>>,
    ) -> Self {
        let child_pid = Arc::new(AtomicI32::new(0));
        let stopping = Arc::new(AtomicBool::new(false));
        let (events_tx, _) = broadcast::channel::<NodeEvent>(64);

        let pid_slot = Arc::clone(&child_pid);
        let stop_flag = Arc::clone(&stopping);
        let tx = events_tx.clone();

        let task_handle = tokio::spawn(async move {
            let mut backoff_ms = 250u64;
            while !stop_flag.load(Ordering::Acquire) {
                let mut cmd = Command::new(&cfg.node_bin);
                cmd.arg(&cfg.node_script)
                    .current_dir(&cfg.project_root)
                    .env("KIN_GATEWAY_EMBEDDED", "1")
                    .env("HOST", &cfg.node_host)
                    .env("PORT", cfg.node_port.to_string())
                    .env("KIN_SCHEDULER_SOCK", &cfg.scheduler_socket)
                    .env("KIN_SCHEDULER_TOKEN", &cfg.internal_token)
                    .env("KIN_SCHEDULER_TOKEN_FILE", &cfg.scheduler_token_file)
                    .env("KIN_SCHEDULER_CAP_FILE", &cfg.scheduler_cap_file)
                    .env("KIN_RUST_DATAPLANE_MODE", cfg.dataplane_mode.as_str())
                    .env_remove("VM2API_BOOTSTRAP_LOCK_FD")
                    .env_remove("VM2API_BOOTSTRAP_WRAP_CHANGED")
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::inherit());
                if let Some(spec_path) =
                    resolve_effective_crag_spec_path(&cfg, spec_registry.as_deref())
                {
                    cmd.env("CRAG_PROTOCOL_SPEC_PATH", spec_path);
                }

                match cmd.spawn() {
                    Ok(mut child) => {
                        let pid = child.id().unwrap_or(0) as i32;
                        pid_slot.store(pid, Ordering::Release);
                        info!(
                            pid,
                            port = cfg.node_port,
                            "hosted Node control-plane child started"
                        );
                        backoff_ms = 250;

                        let stdout_task = child.stdout.take().map(|stdout| {
                            let ev_tx = tx.clone();
                            tokio::spawn(async move {
                                let mut lines = BufReader::new(stdout).lines();
                                while let Ok(Some(line)) = lines.next_line().await {
                                    if let Some(ev) = parse_node_json_event(&line) {
                                        let _ = ev_tx.send(ev);
                                    } else if !line.is_empty() {
                                        eprintln!("[node] {line}");
                                    }
                                }
                            })
                        });

                        let status = child.wait().await;
                        pid_slot.store(0, Ordering::Release);
                        if let Some(h) = stdout_task {
                            let _ = h.await;
                        }
                        if stop_flag.load(Ordering::Acquire) {
                            info!(?status, "hosted Node control-plane exited during shutdown");
                            break;
                        }
                        warn!(
                            ?status,
                            backoff_ms, "hosted Node control-plane exited unexpectedly; restarting"
                        );
                    }
                    Err(e) => {
                        warn!(
                            error = %e,
                            backoff_ms, "failed to spawn hosted Node control-plane; retrying"
                        );
                    }
                }
                tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                backoff_ms = (backoff_ms * 2).min(5_000);
            }
        });

        Self {
            child_pid,
            stopping,
            events_tx,
            task_handle: Some(task_handle),
        }
    }

    pub fn pid(&self) -> Option<i32> {
        let p = self.child_pid.load(Ordering::Acquire);
        if p > 0 { Some(p) } else { None }
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<NodeEvent> {
        self.events_tx.subscribe()
    }

    #[cfg(unix)]
    pub fn send_signal(&self, sig: libc::c_int) -> bool {
        let Some(pid) = self.pid() else {
            return false;
        };
        // SAFETY: `pid` is the live positive PID of our direct child process.
        unsafe { libc::kill(pid, sig) == 0 }
    }

    #[cfg(not(unix))]
    pub fn send_signal(&self, _sig: i32) -> bool {
        false
    }

    pub async fn wait_for_event(&self, event_name: &str, timeout: Duration) -> Option<NodeEvent> {
        let mut rx = self.subscribe_events();
        Self::wait_for_event_on(&mut rx, event_name, timeout).await
    }

    /// Wait for `event_name` on an already-subscribed receiver (call `subscribe_events()` BEFORE
    /// sending a signal to avoid missing fast child responses).
    pub async fn wait_for_event_on(
        rx: &mut broadcast::Receiver<NodeEvent>,
        event_name: &str,
        timeout: Duration,
    ) -> Option<NodeEvent> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return None;
            }
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Ok(ev)) if ev.name == event_name => return Some(ev),
                Ok(Ok(_)) => continue,
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(broadcast::error::RecvError::Closed)) | Err(_) => return None,
            }
        }
    }

    pub async fn shutdown(mut self, timeout: Duration) {
        self.stopping.store(true, Ordering::Release);
        #[cfg(unix)]
        {
            let _ = self.send_signal(libc::SIGTERM);
        }
        if let Some(handle) = self.task_handle.take() {
            if tokio::time::timeout(timeout, handle).await.is_err() {
                #[cfg(unix)]
                {
                    let _ = self.send_signal(libc::SIGKILL);
                }
            }
        }
    }
}

pub fn parse_node_json_event(line: &str) -> Option<NodeEvent> {
    let trimmed = line.trim();
    if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
        return None;
    }
    let val: Value = serde_json::from_str(trimmed).ok()?;
    let name = val.get("event")?.as_str()?.to_owned();
    Some(NodeEvent { name, raw: val })
}
