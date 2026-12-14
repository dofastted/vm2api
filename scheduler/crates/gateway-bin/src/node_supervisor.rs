use crate::config::{DataplanePlatforms, GatewayConfig};
use gateway_proto::SpecRegistry;
use serde_json::Value;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::{Notify, broadcast};
use tracing::{info, warn};

const INITIAL_RESTART_BACKOFF_MS: u64 = 250;
const MAX_RESTART_BACKOFF_MS: u64 = 5_000;
const HEALTHY_UPTIME_RESET_THRESHOLD: Duration = Duration::from_secs(10);
const STDOUT_DRAIN_GRACE: Duration = Duration::from_millis(200);
const SIGKILL_REAP_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_STDOUT_LINE_BYTES: usize = 256 * 1024;
#[derive(Clone, Debug)]
pub struct NodeEvent {
    pub name: String,
    pub raw: Value,
}

/// Manages the hosted Node control-plane child (`src/server.mjs` bound to `127.0.0.1:8788`).
///
/// Safety invariants:
/// - Injects `KIN_GATEWAY_EMBEDDED=1`, `KIN_SCHEDULER_TOPOLOGY_OWNER=<node|rust>`,
///   `HOST=127.0.0.1`, `PORT=<node_port>`, the gateway's own
///   outer endpoint as `KIN_GATEWAY_LISTEN_HOST` / `KIN_GATEWAY_LISTEN_PORT` (so Node advertises
///   and dials the gateway port, not its internal one), and parent scheduler UDS/token env vars.
/// - Explicitly strips `VM2API_BOOTSTRAP_LOCK_FD` and `VM2API_BOOTSTRAP_WRAP_CHANGED` so
///   the Node child NEVER contends for PID 1's exclusive `FD=9` flock.
/// - Parses stdout JSON `{"event":"..."}` lines and broadcasts them to `HandoverCoordinator`.
pub struct NodeSupervisor {
    child_pid: Arc<AtomicI32>,
    stopping: Arc<AtomicBool>,
    stop_notify: Arc<Notify>,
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

/// Format `DataplanePlatforms` into the canonical `KIN_RUST_DATAPLANE_PLATFORMS` env value
/// consumed by hosted Node (`scheduler-runtime.mjs`, `graceful-shutdown.mjs`, `evidence-store.mjs`).
pub fn format_dataplane_platforms_env(platforms: DataplanePlatforms) -> String {
    if platforms.all_enabled() {
        return "all".to_owned();
    }
    if !platforms.any_enabled() {
        return "off".to_owned();
    }
    let mut parts = Vec::with_capacity(4);
    if platforms.anthropic {
        parts.push("anthropic");
    }
    if platforms.codex {
        parts.push("codex");
    }
    if platforms.gemini {
        parts.push("gemini");
    }
    if platforms.api {
        parts.push("api");
    }
    parts.join(",")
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
        let stop_notify = Arc::new(Notify::new());
        let (events_tx, _) = broadcast::channel::<NodeEvent>(64);

        let pid_slot = Arc::clone(&child_pid);
        let stop_flag = Arc::clone(&stopping);
        let stop_wake = Arc::clone(&stop_notify);
        let tx = events_tx.clone();

        let task_handle = tokio::spawn(async move {
            let mut backoff_ms = INITIAL_RESTART_BACKOFF_MS;
            let platforms_env = format_dataplane_platforms_env(cfg.dataplane_platforms);
            while !stop_flag.load(Ordering::Acquire) {
                let mut cmd = Command::new(&cfg.node_bin);
                cmd.arg(&cfg.node_script)
                    .current_dir(&cfg.project_root)
                    .kill_on_drop(true)
                    .env("KIN_GATEWAY_EMBEDDED", "1")
                    .env("KIN_GATEWAY_LISTEN_HOST", &cfg.listen_host)
                    .env("KIN_GATEWAY_LISTEN_PORT", cfg.listen_port.to_string())
                    .env("KIN_DATA_DIR", &cfg.data_dir)
                    .env("HOST", &cfg.node_host)
                    .env("PORT", cfg.node_port.to_string())
                    .env("KIN_SCHEDULER_SOCK", &cfg.scheduler_socket)
                    .env("KIN_SCHEDULER_TOKEN", &cfg.internal_token)
                    .env("KIN_SCHEDULER_TOKEN_FILE", &cfg.scheduler_token_file)
                    .env("KIN_SCHEDULER_CAP_FILE", &cfg.scheduler_cap_file)
                    .env("KIN_RUST_DATAPLANE_MODE", cfg.dataplane_mode.as_str())
                    .env("KIN_RUST_DATAPLANE_PLATFORMS", &platforms_env)
                    // Node `SchedulerRuntime` backs off (no bootstrap / config sync / 2s telemetry
                    // / drain) exactly when the gateway owns the topology; always set so an
                    // inherited operator value can never disagree with the gateway's own owner.
                    .env("KIN_SCHEDULER_TOPOLOGY_OWNER", cfg.topology_owner.as_str())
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
                        let spawned_at = Instant::now();
                        let pid = child.id().unwrap_or(0) as i32;
                        pid_slot.store(pid, Ordering::Release);
                        // Close the race where `shutdown()` set `stopping = true` before `pid_slot` was published.
                        if stop_flag.load(Ordering::Acquire) {
                            #[cfg(unix)]
                            if pid > 0 {
                                unsafe {
                                    let _ = libc::kill(pid, libc::SIGTERM);
                                }
                            }
                        }
                        info!(
                            pid,
                            port = cfg.node_port,
                            "hosted Node control-plane child started"
                        );

                        let stdout_task = child.stdout.take().map(|stdout| {
                            let ev_tx = tx.clone();
                            tokio::spawn(async move {
                                let mut reader = BufReader::new(stdout);
                                let mut scratch = Vec::with_capacity(1024);
                                while let Ok(Some((line, truncated))) = read_bounded_lossy_line(
                                    &mut reader,
                                    &mut scratch,
                                    MAX_STDOUT_LINE_BYTES,
                                )
                                .await
                                {
                                    if !truncated {
                                        if let Some(ev) = parse_node_json_event(&line) {
                                            let _ = ev_tx.send(ev);
                                            continue;
                                        }
                                    }
                                    if !line.is_empty() {
                                        eprintln!("[node] {line}");
                                    }
                                }
                            })
                        });

                        let status = child.wait().await;
                        pid_slot.store(0, Ordering::Release);
                        if let Some(mut h) = stdout_task {
                            if tokio::time::timeout(STDOUT_DRAIN_GRACE, &mut h)
                                .await
                                .is_err()
                            {
                                h.abort();
                            }
                        }
                        if stop_flag.load(Ordering::Acquire) {
                            info!(?status, "hosted Node control-plane exited during shutdown");
                            break;
                        }
                        if spawned_at.elapsed() >= HEALTHY_UPTIME_RESET_THRESHOLD {
                            backoff_ms = INITIAL_RESTART_BACKOFF_MS;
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

                let notified = stop_wake.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if stop_flag.load(Ordering::Acquire) {
                    break;
                }
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
                    _ = notified => break,
                }
                backoff_ms = (backoff_ms * 2).min(MAX_RESTART_BACKOFF_MS);
            }
        });

        Self {
            child_pid,
            stopping,
            stop_notify,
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
        self.stop_notify.notify_waiters();
        #[cfg(unix)]
        {
            let _ = self.send_signal(libc::SIGTERM);
        }
        if let Some(mut handle) = self.task_handle.take() {
            if tokio::time::timeout(timeout, &mut handle).await.is_err() {
                #[cfg(unix)]
                {
                    let _ = self.send_signal(libc::SIGKILL);
                }
                if tokio::time::timeout(SIGKILL_REAP_TIMEOUT, &mut handle)
                    .await
                    .is_err()
                {
                    handle.abort();
                }
                self.child_pid.store(0, Ordering::Release);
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

async fn read_bounded_lossy_line<R>(
    reader: &mut R,
    scratch: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<Option<(String, bool)>>
where
    R: AsyncBufRead + Unpin,
{
    scratch.clear();
    let mut truncated = false;
    loop {
        let buf = reader.fill_buf().await?;
        if buf.is_empty() {
            if scratch.is_empty() && !truncated {
                return Ok(None);
            }
            break;
        }
        if let Some(nl_pos) = buf.iter().position(|&b| b == b'\n') {
            if !truncated {
                let remaining = max_bytes.saturating_sub(scratch.len());
                let take = nl_pos.min(remaining);
                scratch.extend_from_slice(&buf[..take]);
                if nl_pos > remaining {
                    truncated = true;
                }
            }
            reader.consume(nl_pos + 1);
            break;
        }
        let len = buf.len();
        if !truncated {
            let remaining = max_bytes.saturating_sub(scratch.len());
            let take = len.min(remaining);
            scratch.extend_from_slice(&buf[..take]);
            if len > remaining {
                truncated = true;
            }
        }
        reader.consume(len);
    }
    if !truncated && scratch.last() == Some(&b'\r') {
        scratch.pop();
    }
    Ok(Some((
        String::from_utf8_lossy(scratch).into_owned(),
        truncated,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DataplaneMode;

    #[test]
    fn formats_dataplane_platforms_env_for_node_control_plane() {
        assert_eq!(
            format_dataplane_platforms_env(DataplanePlatforms::off()),
            "off"
        );
        assert_eq!(
            format_dataplane_platforms_env(DataplanePlatforms::all()),
            "all"
        );
        assert_eq!(
            format_dataplane_platforms_env(DataplanePlatforms::anthropic_default()),
            "anthropic,api"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn supervisor_propagates_env_reaps_sigkilled_child_and_wakes_backoff_on_shutdown() {
        // Spawn `/bin/sh <script>` ignoring SIGTERM so `shutdown()` exercises the SIGKILL + reap path.
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let script_path =
            std::env::temp_dir().join(format!("kin-sup-test-{}-{unique}.sh", std::process::id()));
        std::fs::write(
            &script_path,
            "#!/bin/sh\ntrap '' TERM\nprintf '{\"event\":\"ready\",\"platforms\":\"%s\",\"listen_host\":\"%s\",\"listen_port\":\"%s\"}\\n' \"$KIN_RUST_DATAPLANE_PLATFORMS\" \"$KIN_GATEWAY_LISTEN_HOST\" \"$KIN_GATEWAY_LISTEN_PORT\"\nsleep 30\n",
        )
        .unwrap();
        let cfg = GatewayConfig {
            project_root: std::env::temp_dir(),
            data_dir: std::env::temp_dir().join("kin-sup-test-data"),
            listen_host: "0.0.0.0".to_owned(),
            listen_port: 8787,
            dataplane_mode: DataplaneMode::Anthropic,
            dataplane_platforms: DataplanePlatforms {
                anthropic: true,
                codex: false,
                gemini: true,
                api: false,
            },
            node_bin: "/bin/sh".to_owned(),
            node_script: script_path.clone(),
            ..Default::default()
        };
        let sup = NodeSupervisor::spawn(cfg);
        let ev = sup
            .wait_for_event("ready", Duration::from_secs(3))
            .await
            .expect("expected ready event from child");
        assert_eq!(
            ev.raw.get("platforms").and_then(Value::as_str),
            Some("anthropic,gemini")
        );
        // The hosted Node must learn the outer gateway endpoint, not only its own internal PORT.
        assert_eq!(
            ev.raw.get("listen_host").and_then(Value::as_str),
            Some("0.0.0.0")
        );
        assert_eq!(
            ev.raw.get("listen_port").and_then(Value::as_str),
            Some("8787")
        );
        let pid = sup.pid().expect("child pid should be recorded");

        // Child ignores SIGTERM -> `shutdown` escalates to SIGKILL and awaits reap before returning.
        sup.shutdown(Duration::from_millis(80)).await;
        let _ = std::fs::remove_file(&script_path);
        let alive = unsafe { libc::kill(pid, 0) == 0 };
        assert!(
            !alive,
            "SIGKILLed child process must be reaped before shutdown returns"
        );
    }

    #[tokio::test]
    async fn bounded_stdout_reader_survives_non_utf8_and_caps_oversized_lines() {
        let mut payload = Vec::new();
        payload.extend_from_slice(b"bad \xff\xfe bytes\r\n");
        payload.extend_from_slice(&[b'x'; 200]);
        payload.push(b'\n');
        payload.extend_from_slice(b"{\"event\":\"handover-released\",\"ok\":true}\n");

        let mut reader = BufReader::with_capacity(32, payload.as_slice());
        let mut scratch = Vec::new();

        let (l1, t1) = read_bounded_lossy_line(&mut reader, &mut scratch, 64)
            .await
            .unwrap()
            .unwrap();
        assert!(!t1);
        assert!(l1.starts_with("bad "));
        assert!(l1.ends_with(" bytes"));

        let (l2, t2) = read_bounded_lossy_line(&mut reader, &mut scratch, 64)
            .await
            .unwrap()
            .unwrap();
        assert!(t2);
        assert_eq!(l2.len(), 64);

        let (l3, t3) = read_bounded_lossy_line(&mut reader, &mut scratch, 64)
            .await
            .unwrap()
            .unwrap();
        assert!(!t3);
        let ev =
            parse_node_json_event(&l3).expect("JSON event after non-UTF-8 and overflow must parse");
        assert_eq!(ev.name, "handover-released");

        assert!(
            read_bounded_lossy_line(&mut reader, &mut scratch, 64)
                .await
                .unwrap()
                .is_none()
        );
    }
}
