//! Test-only mock Docker Engine (HTTP over a Unix socket) shared by the kernel and console tests:
//! container inspect, `exec_capture`, detached exec, container restart and the hijacked
//! `REMOTE_AGENT_RELAY` stream.

use crate::host::{DockerHosts, SlotDocker};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrd};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;
use vm2_slot::docker_engine::Engine;

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub(crate) struct DockerExecCall {
    pub(crate) cmd: Vec<String>,
    pub(crate) stdin: String,
    pub(crate) detached: bool,
}

#[allow(dead_code)]
pub(crate) struct MockDockerServer {
    task: tokio::task::JoinHandle<()>,
    pub(crate) socket_path: PathBuf,
    pub(crate) exec_calls: Arc<StdMutex<Vec<DockerExecCall>>>,
    pub(crate) inspect_calls: Arc<AtomicUsize>,
    pub(crate) restart_calls: Arc<AtomicUsize>,
}

impl Drop for MockDockerServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl MockDockerServer {
    pub(crate) fn engine(&self) -> Arc<Engine<vm2_slot::docker_engine::UnixConnector>> {
        Arc::new(Engine::unix(&self.socket_path, "127.0.0.1"))
    }

    pub(crate) fn docker_hosts(&self) -> Arc<dyn DockerHosts> {
        Arc::new(StaticDockerHosts(Ok(SlotDocker::Local(self.engine()))))
    }
}

pub(crate) fn docker_mux_frame(stream_type: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.push(stream_type);
    out.extend_from_slice(&[0, 0, 0]);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

async fn read_http_req(
    stream: &mut tokio::net::UnixStream,
) -> Option<(String, String, HashMap<String, String>, Vec<u8>, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let head_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
    };
    let head_str = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut lines = head_str.split("\r\n");
    let first = lines.next()?;
    let mut parts = first.split_whitespace();
    let method = parts.next()?.to_owned();
    let path = parts.next()?.to_owned();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    let content_len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let body_start = head_end + 4;
    while buf.len() < body_start + content_len {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let body = buf[body_start..(body_start + content_len).min(buf.len())].to_vec();
    let leftover = if buf.len() > body_start + content_len {
        buf[body_start + content_len..].to_vec()
    } else {
        Vec::new()
    };
    Some((method, path, headers, body, leftover))
}

pub(crate) fn start_mock_docker<F>(socket_path: &Path, exec_handler: F) -> MockDockerServer
where
    F: Fn(&[String], &str) -> (i64, String, String) + Send + Sync + 'static,
{
    let _ = std::fs::remove_file(socket_path);
    let listener = UnixListener::bind(socket_path).unwrap();
    let exec_calls = Arc::new(StdMutex::new(Vec::new()));
    let exec_calls_bg = exec_calls.clone();
    let inspect_calls = Arc::new(AtomicUsize::new(0));
    let inspect_bg = inspect_calls.clone();
    let restart_calls = Arc::new(AtomicUsize::new(0));
    let restart_bg = restart_calls.clone();
    type ExecSpecMap = HashMap<String, (Vec<String>, bool)>;
    let exec_specs: Arc<StdMutex<ExecSpecMap>> = Arc::new(StdMutex::new(HashMap::new()));
    let exec_exit: Arc<StdMutex<HashMap<String, i64>>> = Arc::new(StdMutex::new(HashMap::new()));
    let next_id = Arc::new(AtomicUsize::new(1));
    let handler = Arc::new(exec_handler);

    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let exec_calls = exec_calls_bg.clone();
            let inspect = inspect_bg.clone();
            let restart = restart_bg.clone();
            let specs = exec_specs.clone();
            let exits = exec_exit.clone();
            let next_id = next_id.clone();
            let handler = handler.clone();
            tokio::spawn(async move {
                let Some((method, path, headers, body, leftover)) =
                    read_http_req(&mut stream).await
                else {
                    return;
                };
                if method == "GET" && path.starts_with("/containers/") && path.ends_with("/json") {
                    inspect.fetch_add(1, AtomicOrd::SeqCst);
                    let resp = r#"{"Id":"cid-1","Path":"/bin/sleep","Args":["infinity"],"State":{"Running":true}}"#;
                    let wire = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp}",
                        resp.len()
                    );
                    let _ = stream.write_all(wire.as_bytes()).await;
                    return;
                }
                if method == "POST" && path.starts_with("/containers/") && path.contains("/restart")
                {
                    restart.fetch_add(1, AtomicOrd::SeqCst);
                    let _ = stream
                        .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                        .await;
                    return;
                }
                if method == "POST" && path.starts_with("/containers/") && path.ends_with("/exec") {
                    let v: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
                    let cmd: Vec<String> = v
                        .get("Cmd")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    let attach_stdin = v.get("AttachStdin") == Some(&Value::Bool(true));
                    let id = format!("{:064x}", next_id.fetch_add(1, AtomicOrd::SeqCst));
                    specs
                        .lock()
                        .unwrap()
                        .insert(id.clone(), (cmd, attach_stdin));
                    let resp = json!({ "Id": id }).to_string();
                    let wire = format!(
                        "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp}",
                        resp.len()
                    );
                    let _ = stream.write_all(wire.as_bytes()).await;
                    return;
                }
                if method == "POST" && path.starts_with("/exec/") && path.ends_with("/start") {
                    let id = path
                        .trim_start_matches("/exec/")
                        .trim_end_matches("/start")
                        .to_owned();
                    let (cmd, attach_stdin) =
                        specs.lock().unwrap().get(&id).cloned().unwrap_or_default();
                    let start_v: Value =
                        serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
                    let detached = start_v.get("Detach") == Some(&Value::Bool(true));
                    let upgrade = headers
                        .get("upgrade")
                        .is_some_and(|u| u.eq_ignore_ascii_case("tcp"));
                    if upgrade {
                        let _ = stream
                            .write_all(
                                b"HTTP/1.1 101 UPGRADED\r\nContent-Type: application/vnd.docker.raw-stream\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\n",
                            )
                            .await;
                        let mut stdin_bytes = leftover;
                        if attach_stdin {
                            let mut tmp = [0u8; 4096];
                            while let Ok(n) = stream.read(&mut tmp).await {
                                if n == 0 {
                                    break;
                                }
                                stdin_bytes.extend_from_slice(&tmp[..n]);
                            }
                        }
                        let stdin_text = String::from_utf8_lossy(&stdin_bytes).into_owned();
                        exec_calls.lock().unwrap().push(DockerExecCall {
                            cmd: cmd.clone(),
                            stdin: stdin_text.clone(),
                            detached: false,
                        });
                        let (code, stdout, stderr) = handler(&cmd, &stdin_text);
                        exits.lock().unwrap().insert(id, code);
                        let mut frames = Vec::new();
                        if !stdout.is_empty() {
                            frames.extend_from_slice(&docker_mux_frame(1, stdout.as_bytes()));
                        }
                        if !stderr.is_empty() {
                            frames.extend_from_slice(&docker_mux_frame(2, stderr.as_bytes()));
                        }
                        let _ = stream.write_all(&frames).await;
                        let _ = stream.shutdown().await;
                        return;
                    }
                    exec_calls.lock().unwrap().push(DockerExecCall {
                        cmd: cmd.clone(),
                        stdin: String::new(),
                        detached,
                    });
                    let (code, stdout, stderr) = handler(&cmd, "");
                    exits.lock().unwrap().insert(id, code);
                    if detached {
                        let _ = stream
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                    } else {
                        let mut frames = Vec::new();
                        if !stdout.is_empty() {
                            frames.extend_from_slice(&docker_mux_frame(1, stdout.as_bytes()));
                        }
                        if !stderr.is_empty() {
                            frames.extend_from_slice(&docker_mux_frame(2, stderr.as_bytes()));
                        }
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.docker.raw-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            frames.len()
                        );
                        let _ = stream.write_all(head.as_bytes()).await;
                        let _ = stream.write_all(&frames).await;
                    }
                    return;
                }
                if method == "GET" && path.starts_with("/exec/") && path.ends_with("/json") {
                    let id = path
                        .trim_start_matches("/exec/")
                        .trim_end_matches("/json")
                        .to_owned();
                    let code = exits.lock().unwrap().get(&id).copied().unwrap_or(0);
                    let resp = json!({ "Running": false, "ExitCode": code }).to_string();
                    let wire = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp}",
                        resp.len()
                    );
                    let _ = stream.write_all(wire.as_bytes()).await;
                }
            });
        }
    });

    MockDockerServer {
        task,
        socket_path: socket_path.to_path_buf(),
        exec_calls,
        inspect_calls,
        restart_calls,
    }
}

pub(crate) struct StaticDockerHosts(pub(crate) Result<SlotDocker, String>);

impl DockerHosts for StaticDockerHosts {
    fn docker_for<'a>(&'a self, _vm: &'a Value) -> crate::BoxFut<'a, Result<SlotDocker, String>> {
        let res = self.0.clone();
        Box::pin(async move { res })
    }
}
