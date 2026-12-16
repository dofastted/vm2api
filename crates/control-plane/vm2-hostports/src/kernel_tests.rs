use super::*;
use crate::crag::HostGuestTransport;
use crate::host::{DockerHosts, SlotDocker};
use crate::node_boot::{NodeKvmLicensePublisher, NodeLicensePublishing};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrd};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;
use vm2_crag::CragResult;
use vm2_crag::kvm::{GuestFiles, GuestScripts, GuestTransport, KvmProjection};
use vm2_slot::docker_engine::Engine;
use vm2_slot::jscompat_local::json::JsObject;
use vm2_slot::slot_agent::{AgentReply, REMOTE_AGENT_RELAY, node_base64_decode};

const TEST_TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const TEST_MACHINE_ID: &str = "0123456789abcdef0123456789abcdef";

fn sha256_hex(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

static TMP_SEQ: AtomicUsize = AtomicUsize::new(1);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(_tag: &str) -> Self {
        let seq = TMP_SEQ.fetch_add(1, AtomicOrd::SeqCst);
        let dir = std::env::temp_dir().join(format!("h5-{}-{seq}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write_file(path: &Path, data: &[u8]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, data).unwrap();
}

fn write_token(root: &Path, vm_id: &str, token: &str) {
    write_file(
        &root
            .join("vms")
            .join(vm_id)
            .join("kvm")
            .join(".agent-token"),
        format!("{token}\n").as_bytes(),
    );
}

fn default_kernel_json() -> &'static [u8] {
    br#"{"dataplane":"crag","crag_kernel_version":"v2","slots_per_worker":2}"#
}

fn custom_vm(id: &str, run_dir: &Path, sock: &Path, node_id: Option<&str>) -> Value {
    let mut vm = json!({
        "id": id,
        "kernel": "crag-debian13",
        "fingerprint": { "guest_machine_id": TEST_MACHINE_ID },
        "runtime": {
            "type": "kvm",
            "accel": "kvm",
            "container": format!("kin-{id}"),
            "worker_run_dir": run_dir,
            "kernel_socket": sock,
        }
    });
    if let Some(n) = node_id {
        vm["node_id"] = json!(n);
    }
    vm
}

fn setup_slot_dirs(root: &Path, vm_id: &str) -> (PathBuf, PathBuf, PathBuf) {
    let slot_dir = root.join("vms").join(vm_id);
    let run_dir = slot_dir.join("run");
    let home_dir = slot_dir.join("cli-home");
    std::fs::create_dir_all(&run_dir).unwrap();
    std::fs::create_dir_all(&home_dir).unwrap();
    write_file(&run_dir.join("kernel.json"), default_kernel_json());
    let sock = run_dir.join("kernel.sock");
    (run_dir, home_dir, sock)
}

fn dummy_docker_hosts(root: &Path) -> Arc<dyn DockerHosts> {
    let engine = Engine::unix(&root.join("unused-docker.sock"), "127.0.0.1");
    Arc::new(StaticDockerHosts(Ok(SlotDocker::Local(Arc::new(engine)))))
}

// ---------------------------------------------------------------------------
// Mock Health HTTP-over-Unix server

struct MockHealthServer {
    task: tokio::task::JoinHandle<()>,
    hits: Arc<AtomicUsize>,
}

impl Drop for MockHealthServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn start_health_server<F>(socket_path: &Path, handler: F) -> MockHealthServer
where
    F: Fn(usize) -> (u16, String, u64) + Send + Sync + 'static,
{
    let _ = std::fs::remove_file(socket_path);
    let listener = UnixListener::bind(socket_path).unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = hits.clone();
    let handler = Arc::new(handler);
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let hit = hits_bg.fetch_add(1, AtomicOrd::SeqCst);
            let h = handler.clone();
            tokio::spawn(async move {
                let mut req = [0u8; 2048];
                let _ = stream.read(&mut req).await;
                let (status, body, delay_ms) = h(hit);
                if delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
                let reason = if status == 200 { "OK" } else { "ERROR" };
                let head = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(body.as_bytes()).await;
            });
        }
    });
    MockHealthServer { task, hits }
}

fn start_ready_health(socket_path: &Path) -> MockHealthServer {
    start_health_server(socket_path, |_| {
        (
            200,
            r#"{"ok":true,"ready":true,"healthy":true,"cli_pid":1234}"#.into(),
            0,
        )
    })
}

// ---------------------------------------------------------------------------
// Mock Local Agent NDJSON Unix socket server

#[derive(Clone, Debug)]
struct RecordedAgentReq {
    op: String,
    token: String,
    params: Value,
}

struct MockAgentUnixServer {
    task: tokio::task::JoinHandle<()>,
    reqs: Arc<StdMutex<Vec<RecordedAgentReq>>>,
    connections: Arc<AtomicUsize>,
}

impl Drop for MockAgentUnixServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn start_agent_unix_server<F>(socket_path: &Path, handler: F) -> MockAgentUnixServer
where
    F: Fn(&Value) -> Value + Send + Sync + 'static,
{
    if let Some(parent) = socket_path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let _ = std::fs::remove_file(socket_path);
    let listener = UnixListener::bind(socket_path).unwrap();
    let reqs = Arc::new(StdMutex::new(Vec::new()));
    let reqs_bg = reqs.clone();
    let connections = Arc::new(AtomicUsize::new(0));
    let conn_bg = connections.clone();
    let handler = Arc::new(handler);
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            conn_bg.fetch_add(1, AtomicOrd::SeqCst);
            let reqs_c = reqs_bg.clone();
            let h = handler.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                while let Ok(n) = stream.read(&mut tmp).await {
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.contains(&b'\n') {
                        break;
                    }
                }
                let line = String::from_utf8_lossy(&buf);
                let first = line.lines().next().unwrap_or("");
                let parsed: Value = serde_json::from_str(first).unwrap_or_else(|_| json!({}));
                reqs_c.lock().unwrap().push(RecordedAgentReq {
                    op: parsed
                        .get("op")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    token: parsed
                        .get("token")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    params: parsed.get("params").cloned().unwrap_or_else(|| json!({})),
                });
                let mut reply = h(&parsed);
                if reply.get("id").is_none() {
                    reply["id"] = parsed.get("id").cloned().unwrap_or(Value::Null);
                }
                let wire = format!("{}\n", serde_json::to_string(&reply).unwrap());
                let _ = stream.write_all(wire.as_bytes()).await;
            });
        }
    });
    MockAgentUnixServer {
        task,
        reqs,
        connections,
    }
}

// ---------------------------------------------------------------------------
// Mock Docker Engine HTTP-over-Unix server (supports inspect, exec_capture,
// exec_detached, container restart, and REMOTE_AGENT_RELAY)

#[allow(dead_code)]
#[derive(Clone, Debug)]
struct DockerExecCall {
    cmd: Vec<String>,
    stdin: String,
    detached: bool,
}

#[allow(dead_code)]
struct MockDockerServer {
    task: tokio::task::JoinHandle<()>,
    socket_path: PathBuf,
    exec_calls: Arc<StdMutex<Vec<DockerExecCall>>>,
    inspect_calls: Arc<AtomicUsize>,
    restart_calls: Arc<AtomicUsize>,
}

impl Drop for MockDockerServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl MockDockerServer {
    fn engine(&self) -> Arc<Engine<vm2_slot::docker_engine::UnixConnector>> {
        Arc::new(Engine::unix(&self.socket_path, "127.0.0.1"))
    }

    fn docker_hosts(&self) -> Arc<dyn DockerHosts> {
        Arc::new(StaticDockerHosts(Ok(SlotDocker::Local(self.engine()))))
    }
}

fn docker_mux_frame(stream_type: u8, payload: &[u8]) -> Vec<u8> {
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

fn start_mock_docker<F>(socket_path: &Path, exec_handler: F) -> MockDockerServer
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

struct StaticDockerHosts(Result<SlotDocker, String>);

impl DockerHosts for StaticDockerHosts {
    fn docker_for<'a>(&'a self, _vm: &'a Value) -> crate::BoxFut<'a, Result<SlotDocker, String>> {
        let res = self.0.clone();
        Box::pin(async move { res })
    }
}

// ---------------------------------------------------------------------------
// Configurable KernelHooks & AgentRpc for deterministic unit tests

type PublishFn = Arc<dyn Fn(&Value, usize) -> Result<bool, (String, String, bool)> + Send + Sync>;
type ClearFn = Arc<dyn Fn(&Value) -> Result<(), (String, String)> + Send + Sync>;
type SyncRunFn = Arc<dyn Fn(&Value) -> Result<(), String> + Send + Sync>;

struct FlexHooks {
    check_license_res: StdMutex<Value>,
    sync_run_fn: SyncRunFn,
    publish_fn: PublishFn,
    clear_fn: ClearFn,
    apparmor: Option<String>,
    after_start_actions: Vec<String>,
    publish_calls: AtomicUsize,
    publish_timestamps: StdMutex<Vec<Instant>>,
    clear_calls: AtomicUsize,
    reconcile_calls: AtomicUsize,
    sync_run_calls: AtomicUsize,
    events: Arc<StdMutex<Vec<String>>>,
}

impl Default for FlexHooks {
    fn default() -> Self {
        Self {
            check_license_res: StdMutex::new(json!({ "ok": true, "license": { "type": "crag" } })),
            sync_run_fn: Arc::new(|_| Ok(())),
            publish_fn: Arc::new(|_, _| Ok(true)),
            clear_fn: Arc::new(|_| Ok(())),
            apparmor: None,
            after_start_actions: Vec::new(),
            publish_calls: AtomicUsize::new(0),
            publish_timestamps: StdMutex::new(Vec::new()),
            clear_calls: AtomicUsize::new(0),
            reconcile_calls: AtomicUsize::new(0),
            sync_run_calls: AtomicUsize::new(0),
            events: Arc::new(StdMutex::new(Vec::new())),
        }
    }
}

impl KernelHooks for FlexHooks {
    fn sync_run<'a>(&'a self, vm: &'a Value) -> crate::BoxFut<'a, Result<(), String>> {
        self.sync_run_calls.fetch_add(1, AtomicOrd::SeqCst);
        let res = (self.sync_run_fn)(vm);
        Box::pin(async move { res })
    }

    fn publish_kvm_license<'a>(
        &'a self,
        vm: &'a Value,
    ) -> crate::BoxFut<'a, Result<bool, (String, String, bool)>> {
        let attempt = self.publish_calls.fetch_add(1, AtomicOrd::SeqCst);
        self.publish_timestamps.lock().unwrap().push(Instant::now());
        self.events
            .lock()
            .unwrap()
            .push(format!("publish_license:{attempt}"));
        let res = (self.publish_fn)(vm, attempt);
        Box::pin(async move { res })
    }

    fn clear_kvm_subscription<'a>(
        &'a self,
        vm: &'a Value,
    ) -> crate::BoxFut<'a, Result<(), (String, String)>> {
        self.clear_calls.fetch_add(1, AtomicOrd::SeqCst);
        self.events
            .lock()
            .unwrap()
            .push("clear_subscription".into());
        let res = (self.clear_fn)(vm);
        Box::pin(async move { res })
    }

    fn check_license(&self, _vm: &Value, _dataplane: &str) -> Value {
        self.check_license_res.lock().unwrap().clone()
    }

    fn kernel_cpu_script(&self) -> Option<String> {
        None
    }

    fn apparmor_script(&self) -> Option<String> {
        self.apparmor.clone()
    }

    fn after_start<'a>(&'a self, _vm: &'a Value) -> crate::BoxFut<'a, Vec<String>> {
        self.reconcile_calls.fetch_add(1, AtomicOrd::SeqCst);
        self.events.lock().unwrap().push("after_start".into());
        let actions = self.after_start_actions.clone();
        Box::pin(async move { actions })
    }

    fn now_ms(&self) -> i64 {
        0
    }
}

fn reply_ok(id: &str, result: JsObject) -> AgentReply {
    AgentReply(
        JsObject::new()
            .with("id", id)
            .with("ok", true)
            .with("result", result),
    )
}

fn reply_err(id: &str, error: &str, message: &str) -> AgentReply {
    AgentReply(
        JsObject::new()
            .with("id", id)
            .with("ok", false)
            .with("error", error)
            .with("message", message),
    )
}

type ScriptedRpcHandler =
    Arc<dyn Fn(&str, &JsObject, &str, u64, usize) -> (AgentReply, u64) + Send + Sync>;
type ScriptedRpcCall = (String, Option<String>, Option<String>, Option<String>);

#[derive(Clone)]
struct ScriptedRpc {
    handler: ScriptedRpcHandler,
    calls: Arc<StdMutex<Vec<ScriptedRpcCall>>>,
    timestamps: Arc<StdMutex<Vec<(String, Instant)>>>,
    events: Arc<StdMutex<Vec<String>>>,
}

impl ScriptedRpc {
    fn new<F>(events: Arc<StdMutex<Vec<String>>>, handler: F) -> Self
    where
        F: Fn(&str, &JsObject, &str, u64, usize) -> (AgentReply, u64) + Send + Sync + 'static,
    {
        Self {
            handler: Arc::new(handler),
            calls: Arc::new(StdMutex::new(Vec::new())),
            timestamps: Arc::new(StdMutex::new(Vec::new())),
            events,
        }
    }

    fn ops(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|(op, _, _, _)| op.clone())
            .collect()
    }
}

impl AgentRpc for ScriptedRpc {
    async fn call(&self, op: &str, params: &JsObject, id: &str, timeout_ms: u64) -> AgentReply {
        let idx = {
            let mut c = self.calls.lock().unwrap();
            let idx = c.len();
            let target = params.get("target").map(|v| v.to_js_string());
            let name = params.get("name").map(|v| v.to_js_string());
            let content_b64 = params.get("content_b64").map(|v| v.to_js_string());
            c.push((op.to_owned(), target.clone(), name, content_b64));
            let label = match target {
                Some(t) if op == "sync_file" => format!("sync_file:{t}"),
                _ => op.to_owned(),
            };
            self.events.lock().unwrap().push(label);
            idx
        };
        self.timestamps
            .lock()
            .unwrap()
            .push((op.to_owned(), Instant::now()));
        let (reply, delay_ms) = (self.handler)(op, params, id, timeout_ms, idx);
        if delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
        reply
    }
}

struct StaticGuestFiles(Option<Value>);

impl GuestFiles for StaticGuestFiles {
    fn subscription_files(&self, _vm: &Value) -> CragResult<Option<Value>> {
        Ok(self.0.clone())
    }
    fn kvm_license(&self, _vm: &Value) -> CragResult<Option<Value>> {
        Ok(self.0.clone())
    }
}

fn s1_license_files(vm_id: &str) -> Value {
    let device = json!({
        "vm_id": vm_id,
        "machine_id_hash": sha256_hex(TEST_MACHINE_ID),
    })
    .to_string();
    json!({
        "device": device,
        "permit": "CRAGS1.test-permit",
        "hostId": "host-test-1",
        "entitlement": "ENT1.test-entitlement",
    })
}

fn u1_license_files() -> Value {
    json!({ "permit": "CRAGU1.test-universal" })
}

struct ProjectionHooks {
    projection: Arc<KvmProjection>,
    node_kvm: Option<Arc<NodeKvmLicensePublisher>>,
    crag_license: bool,
    events: Arc<StdMutex<Vec<String>>>,
    reconciled: AtomicUsize,
}

impl KernelHooks for ProjectionHooks {
    fn sync_run<'a>(&'a self, _vm: &'a Value) -> crate::BoxFut<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    fn publish_kvm_license<'a>(
        &'a self,
        vm: &'a Value,
    ) -> crate::BoxFut<'a, Result<bool, (String, String, bool)>> {
        Box::pin(async move {
            self.events
                .lock()
                .unwrap()
                .push("publish_kvm_license".into());
            let res = if let Some(nk) = &self.node_kvm {
                nk.publish(vm, true).await
            } else {
                self.projection.publish_license(vm, true).await
            };
            res.map_err(|e| (e.code, e.message, e.retryable.unwrap_or(false)))
        })
    }

    fn clear_kvm_subscription<'a>(
        &'a self,
        vm: &'a Value,
    ) -> crate::BoxFut<'a, Result<(), (String, String)>> {
        Box::pin(async move {
            self.events
                .lock()
                .unwrap()
                .push("clear_kvm_subscription".into());
            self.projection
                .clear(vm)
                .await
                .map(|_| ())
                .map_err(|e| (e.code, e.message))
        })
    }

    fn check_license(&self, _vm: &Value, _dataplane: &str) -> Value {
        if self.crag_license {
            json!({ "ok": true, "license": { "type": "crag" } })
        } else {
            json!({ "ok": true, "license": null })
        }
    }

    fn kernel_cpu_script(&self) -> Option<String> {
        None
    }

    fn apparmor_script(&self) -> Option<String> {
        None
    }

    fn after_start<'a>(&'a self, _vm: &'a Value) -> crate::BoxFut<'a, Vec<String>> {
        self.reconciled.fetch_add(1, AtomicOrd::SeqCst);
        Box::pin(async { Vec::new() })
    }

    fn now_ms(&self) -> i64 {
        0
    }
}

fn is_relay_exec(cmd: &[String]) -> bool {
    cmd.len() >= 3 && cmd[0] == "python3" && cmd[1] == "-c" && cmd[2] == REMOTE_AGENT_RELAY
}

// ===========================================================================
// 正常启动与路由 (Spec examples 1–10)
// ===========================================================================

#[tokio::test]
async fn spec_01_local_crag_cold_start() {
    let tmp = TempDirGuard::new("s01");
    let vm_id = "vm-s01";
    let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
    write_token(tmp.path(), vm_id, TEST_TOKEN);
    let _health = start_ready_health(&sock);
    let agent_sock = tmp
        .path()
        .join("vms")
        .join(vm_id)
        .join("kvm")
        .join("agent.sock");
    let agent = start_agent_unix_server(&agent_sock, |req| match req["op"].as_str() {
        Some("status") => json!({ "ok": true, "result": { "crag_running": false } }),
        Some("sync_file") => json!({ "ok": true, "result": {} }),
        other => panic!("unexpected op on cold start: {other:?}"),
    });
    let docker = start_mock_docker(&tmp.path().join("docker.sock"), |cmd, _| {
        panic!("custom-erofs local cold start must not run docker exec: {cmd:?}");
    });
    let hooks = Arc::new(FlexHooks::default());
    let sup = KernelSupervisor::new(
        tmp.path().to_path_buf(),
        SlotEnv::default(),
        docker.docker_hosts(),
        hooks.clone(),
    );
    let vm = custom_vm(vm_id, &run_dir, &sock, None);
    let res = sup
        .start(
            &vm,
            &LaunchOpts {
                timeout_ms: 2000,
                force: false,
                ..Default::default()
            },
        )
        .await;
    assert_eq!(res["ok"], true);
    assert_eq!(res["reason"], "started_in_vm");
    assert_eq!(res["reconcile"]["ok"], true);
    assert_eq!(hooks.publish_calls.load(AtomicOrd::SeqCst), 1);
    assert_eq!(hooks.reconcile_calls.load(AtomicOrd::SeqCst), 1);
    let reqs = agent.reqs.lock().unwrap();
    let ops: Vec<&str> = reqs.iter().map(|r| r.op.as_str()).collect();
    assert_eq!(ops, vec!["status", "sync_file"]);
    assert_eq!(reqs[1].params["target"], "kernel_config");
    assert!(docker.exec_calls.lock().unwrap().is_empty());
    assert_eq!(docker.restart_calls.load(AtomicOrd::SeqCst), 0);
}

#[tokio::test]
async fn spec_02_local_crag_force_restart_not_signaled() {
    let tmp = TempDirGuard::new("s02");
    let vm_id = "vm-s02";
    let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
    let _health = start_ready_health(&sock);
    let hooks = Arc::new(FlexHooks::default());
    let rpc = ScriptedRpc::new(hooks.events.clone(), |op, _params, id, _, _| match op {
        "status" => (reply_ok(id, JsObject::new().with("crag_running", false)), 0),
        "sync_file" => (reply_ok(id, JsObject::new()), 0),
        "restart_crag" => (reply_ok(id, JsObject::new().with("signaled", false)), 0),
        other => panic!("unexpected op: {other}"),
    });
    let sup = KernelSupervisor::new(
        tmp.path().to_path_buf(),
        SlotEnv::default(),
        dummy_docker_hosts(tmp.path()),
        hooks.clone(),
    );
    let vm = custom_vm(vm_id, &run_dir, &sock, None);
    let docker = sup.docker.docker_for(&vm).await.unwrap();
    let client = AgentClient::new(rpc.clone(), None);
    let res = sup
        .launch_custom_kvm(
            &docker,
            &vm,
            &LaunchOpts {
                timeout_ms: 2000,
                force: true,
                ..Default::default()
            },
            true,
            &AtomicBool::new(false),
            &client,
        )
        .await;
    assert_eq!(res["ok"], true);
    assert_eq!(rpc.ops(), vec!["status", "sync_file", "restart_crag"]);
    assert_eq!(hooks.publish_calls.load(AtomicOrd::SeqCst), 1);
    assert_eq!(hooks.reconcile_calls.load(AtomicOrd::SeqCst), 1);
}

#[tokio::test]
async fn spec_03_running_crag_non_force_still_restarts() {
    for (label, status_result) in [
        (
            "crag_running_flag",
            JsObject::new().with("crag_running", true),
        ),
        (
            "positive_crag_pid",
            JsObject::new()
                .with("crag_running", false)
                .with("crag_pid", 4242),
        ),
    ] {
        let tmp = TempDirGuard::new(label);
        let vm_id = format!("vm-s03-{label}");
        let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), &vm_id);
        let _health = start_ready_health(&sock);
        let hooks = Arc::new(FlexHooks::default());
        let status_obj = status_result.clone();
        let rpc = ScriptedRpc::new(hooks.events.clone(), move |op, _, id, _, _| match op {
            "status" => (reply_ok(id, status_obj.clone()), 0),
            "sync_file" => (reply_ok(id, JsObject::new()), 0),
            "restart_crag" => (reply_ok(id, JsObject::new().with("signaled", false)), 0),
            other => panic!("unexpected op: {other}"),
        });
        let sup = KernelSupervisor::new(
            tmp.path().to_path_buf(),
            SlotEnv::default(),
            dummy_docker_hosts(tmp.path()),
            hooks.clone(),
        );
        let vm = custom_vm(&vm_id, &run_dir, &sock, None);
        let docker = sup.docker.docker_for(&vm).await.unwrap();
        let client = AgentClient::new(rpc.clone(), None);
        let res = sup
            .launch_custom_kvm(
                &docker,
                &vm,
                &LaunchOpts {
                    timeout_ms: 2000,
                    force: false,
                    ..Default::default()
                },
                true,
                &AtomicBool::new(false),
                &client,
            )
            .await;
        assert_eq!(res["ok"], true, "case {label}");
        assert_eq!(
            rpc.ops(),
            vec!["status", "sync_file", "restart_crag"],
            "case {label}"
        );
    }
}

#[tokio::test]
async fn spec_04_local_agent_uses_local_socket_and_token() {
    let tmp = TempDirGuard::new("s04");
    let vm_id = "vm-s04";
    let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
    write_token(tmp.path(), vm_id, TEST_TOKEN);
    let _health = start_ready_health(&sock);
    let agent_sock = tmp
        .path()
        .join("vms")
        .join(vm_id)
        .join("kvm")
        .join("agent.sock");
    let agent = start_agent_unix_server(&agent_sock, |req| match req["op"].as_str() {
        Some("status") => json!({ "ok": true, "result": { "crag_running": false } }),
        Some("sync_file") => json!({ "ok": true, "result": {} }),
        _ => json!({ "ok": true, "result": {} }),
    });
    let docker = start_mock_docker(&tmp.path().join("docker.sock"), |cmd, _| {
        panic!("local slot must not attempt node relay: {cmd:?}");
    });
    let hooks = Arc::new(FlexHooks::default());
    let sup = KernelSupervisor::new(
        tmp.path().to_path_buf(),
        SlotEnv::default(),
        docker.docker_hosts(),
        hooks,
    );
    let vm = custom_vm(vm_id, &run_dir, &sock, None);
    let res = sup
        .start(
            &vm,
            &LaunchOpts {
                timeout_ms: 2000,
                force: false,
                ..Default::default()
            },
        )
        .await;
    assert_eq!(res["ok"], true);
    let reqs = agent.reqs.lock().unwrap();
    assert!(!reqs.is_empty());
    assert!(reqs.iter().all(|r| r.token == TEST_TOKEN));
    assert!(docker.exec_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn spec_05_node_agent_uses_relay_and_ignores_local_socket() {
    let tmp = TempDirGuard::new("s05");
    let vm_id = "vm-s05";
    let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
    // Decoy local token & socket must NEVER be touched for a node slot.
    write_token(tmp.path(), vm_id, TEST_TOKEN);
    let decoy_sock = tmp
        .path()
        .join("vms")
        .join(vm_id)
        .join("kvm")
        .join("agent.sock");
    let decoy = start_agent_unix_server(
        &decoy_sock,
        |_| json!({ "ok": false, "error": "wrong_local_socket" }),
    );
    let _health = start_ready_health(&sock);
    let relay_ops = Arc::new(StdMutex::new(Vec::<String>::new()));
    let relay_ops_bg = relay_ops.clone();
    let restarted = Arc::new(AtomicBool::new(false));
    let restarted_bg = restarted.clone();
    let docker = start_mock_docker(&tmp.path().join("docker.sock"), move |cmd, stdin| {
        if is_relay_exec(cmd) {
            let req: Value = serde_json::from_str(stdin).unwrap();
            let op = req["op"].as_str().unwrap().to_owned();
            let id = req["id"].as_str().unwrap();
            relay_ops_bg.lock().unwrap().push(op.clone());
            let reply = match op.as_str() {
                "status" => {
                    let pid = if restarted_bg.load(AtomicOrd::SeqCst) {
                        5151
                    } else {
                        4242
                    };
                    json!({ "id": id, "ok": true, "result": { "crag_pid": pid } })
                }
                "sync_file" => json!({ "id": id, "ok": true, "result": {} }),
                "restart_crag" => {
                    restarted_bg.store(true, AtomicOrd::SeqCst);
                    json!({ "id": id, "ok": true, "result": { "signaled": true, "pid": 4242 } })
                }
                other => panic!("unexpected relay op: {other}"),
            };
            return (0, reply.to_string(), String::new());
        }
        (0, String::new(), String::new())
    });
    let hooks = Arc::new(FlexHooks::default());
    let sup = KernelSupervisor::new(
        tmp.path().to_path_buf(),
        SlotEnv::default(),
        docker.docker_hosts(),
        hooks.clone(),
    );
    let vm = custom_vm(vm_id, &run_dir, &sock, Some("node-1"));
    let res = sup
        .start(
            &vm,
            &LaunchOpts {
                timeout_ms: 2000,
                force: true,
                ..Default::default()
            },
        )
        .await;
    assert_eq!(res["ok"], true);
    assert_eq!(res["reason"], "started_in_vm");
    assert_eq!(decoy.connections.load(AtomicOrd::SeqCst), 0);
    assert_eq!(
        *relay_ops.lock().unwrap(),
        vec!["status", "sync_file", "restart_crag", "status"]
    );
    assert_eq!(hooks.reconcile_calls.load(AtomicOrd::SeqCst), 1);
}

#[tokio::test]
async fn spec_06_sync_existing_optional_slot_files_verbatim() {
    let tmp = TempDirGuard::new("s06");
    let vm_id = "vm-s06";
    let (run_dir, home_dir, sock) = setup_slot_dirs(tmp.path(), vm_id);
    let slot_dir = tmp.path().join("vms").join(vm_id);
    let kernel_bytes = br#"{"dataplane":"crag","v":1}"#.to_vec();
    let worker_bytes = br#"{"egress_mode":"transparent"}"#.to_vec();
    let cred_bytes = br#"{"claudeAiOauth":{"accessToken":"secret-tok"}}"#.to_vec();
    let preset_bytes = br#"{"env":{"CLAUDE_CODE_DISABLE_AUTO_MEMORY":"1"}}"#.to_vec();
    write_file(&run_dir.join("kernel.json"), &kernel_bytes);
    write_file(&run_dir.join("worker.json"), &worker_bytes);
    write_file(
        &home_dir.join(".claude").join("credentials.json"),
        &cred_bytes,
    );
    write_file(
        &slot_dir.join("kvm/fingerprint/system/etc/claude-code/managed-settings.d/10-preset.json"),
        &preset_bytes,
    );
    let _health = start_ready_health(&sock);
    let hooks = Arc::new(FlexHooks::default());
    let rpc = ScriptedRpc::new(hooks.events.clone(), |op, _, id, _, _| match op {
        "status" => (reply_ok(id, JsObject::new().with("crag_running", false)), 0),
        "sync_file" => (reply_ok(id, JsObject::new()), 0),
        other => panic!("unexpected op: {other}"),
    });
    let sup = KernelSupervisor::new(
        tmp.path().to_path_buf(),
        SlotEnv::default(),
        dummy_docker_hosts(tmp.path()),
        hooks,
    );
    let vm = custom_vm(vm_id, &run_dir, &sock, None);
    let docker = sup.docker.docker_for(&vm).await.unwrap();
    let client = AgentClient::new(rpc.clone(), None);
    let res = sup
        .launch_custom_kvm(
            &docker,
            &vm,
            &LaunchOpts {
                timeout_ms: 2000,
                force: false,
                ..Default::default()
            },
            true,
            &AtomicBool::new(false),
            &client,
        )
        .await;
    assert_eq!(res["ok"], true);
    let calls = rpc.calls.lock().unwrap();
    let synced: Vec<(String, Option<String>, Vec<u8>)> = calls
        .iter()
        .filter(|(op, _, _, _)| op == "sync_file")
        .map(|(_, target, name, b64)| {
            (
                target.clone().unwrap(),
                name.clone(),
                node_base64_decode(b64.as_deref().unwrap()),
            )
        })
        .collect();
    assert_eq!(
        synced,
        vec![
            ("kernel_config".into(), None, kernel_bytes),
            ("worker_config".into(), None, worker_bytes),
            ("credentials".into(), None, cred_bytes),
            (
                "managed_preset".into(),
                Some("10-preset.json".into()),
                preset_bytes
            ),
        ]
    );
}

#[tokio::test]
async fn spec_07_local_license_projected_via_agent_before_sync() {
    let tmp = TempDirGuard::new("s07");
    let vm_id = "vm-s07";
    let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
    write_token(tmp.path(), vm_id, TEST_TOKEN);
    let _health = start_ready_health(&sock);
    let agent_sock = tmp
        .path()
        .join("vms")
        .join(vm_id)
        .join("kvm")
        .join("agent.sock");
    let agent = start_agent_unix_server(&agent_sock, |req| match req["op"].as_str() {
        Some("status") => json!({
            "ok": true,
            "result": {
                "crag_running": false,
                "tmpfs_ok": true,
                "machine_id": TEST_MACHINE_ID,
            }
        }),
        Some("block") | Some("publish") | Some("sync_file") => json!({ "ok": true, "result": {} }),
        other => panic!("unexpected op: {other:?}"),
    });
    let docker = start_mock_docker(&tmp.path().join("docker.sock"), |cmd, _| {
        panic!("local custom-erofs license projection must not run docker exec: {cmd:?}");
    });
    let transport: Arc<dyn GuestTransport> = Arc::new(HostGuestTransport {
        docker: docker.docker_hosts(),
        project_root: tmp.path().to_path_buf(),
    });
    let mut projection = KvmProjection::new(
        tmp.path(),
        transport,
        Arc::new(StaticGuestFiles(Some(s1_license_files(vm_id)))),
        GuestScripts {
            subscription: String::new(),
            license: String::new(),
        },
    );
    projection.linux = true;
    projection.is_custom = Arc::new(|_| true);
    let hooks = Arc::new(ProjectionHooks {
        projection: Arc::new(projection),
        node_kvm: None,
        crag_license: true,
        events: Arc::new(StdMutex::new(Vec::new())),
        reconciled: AtomicUsize::new(0),
    });
    let sup = KernelSupervisor::new(
        tmp.path().to_path_buf(),
        SlotEnv::default(),
        docker.docker_hosts(),
        hooks.clone(),
    );
    let vm = custom_vm(vm_id, &run_dir, &sock, None);
    let res = sup
        .start(
            &vm,
            &LaunchOpts {
                timeout_ms: 2000,
                force: false,
                ..Default::default()
            },
        )
        .await;
    assert_eq!(res["ok"], true);
    let ops: Vec<String> = agent
        .reqs
        .lock()
        .unwrap()
        .iter()
        .map(|r| r.op.clone())
        .collect();
    let first_status = ops.iter().position(|o| o == "status").unwrap();
    let publish_pos = ops.iter().position(|o| o == "publish").unwrap();
    let sync_pos = ops.iter().position(|o| o == "sync_file").unwrap();
    assert!(first_status < publish_pos);
    assert!(publish_pos < sync_pos);
    assert!(docker.exec_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn spec_08_node_license_projected_via_remote_agent_publish_and_universal() {
    for (case_name, files, expected_op) in [
        ("s1_subscription", s1_license_files("vm-s08-s1"), "publish"),
        ("u1_universal", u1_license_files(), "publish_universal"),
    ] {
        let tmp = TempDirGuard::new(case_name);
        let vm_id = if case_name == "s1_subscription" {
            "vm-s08-s1"
        } else {
            "vm-s08-u1"
        };
        let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
        write_token(tmp.path(), vm_id, TEST_TOKEN);
        let decoy_sock = tmp
            .path()
            .join("vms")
            .join(vm_id)
            .join("kvm")
            .join("agent.sock");
        let decoy = start_agent_unix_server(
            &decoy_sock,
            |_| json!({ "ok": false, "error": "local_socket_must_not_be_used" }),
        );
        let _health = start_ready_health(&sock);
        let relay_ops = Arc::new(StdMutex::new(Vec::<String>::new()));
        let relay_ops_bg = relay_ops.clone();
        let docker = start_mock_docker(&tmp.path().join("docker.sock"), move |cmd, stdin| {
            if is_relay_exec(cmd) {
                let req: Value = serde_json::from_str(stdin).unwrap();
                let op = req["op"].as_str().unwrap().to_owned();
                let id = req["id"].as_str().unwrap();
                relay_ops_bg.lock().unwrap().push(op.clone());
                let reply = match op.as_str() {
                    "status" => json!({
                        "id": id,
                        "ok": true,
                        "result": {
                            "crag_running": false,
                            "tmpfs_ok": true,
                            "machine_id": TEST_MACHINE_ID,
                        }
                    }),
                    "block" | "clear" | "publish" | "publish_universal" | "sync_file" => {
                        json!({ "id": id, "ok": true, "result": {} })
                    }
                    other => panic!("unexpected relay op in {case_name}: {other}"),
                };
                return (0, reply.to_string(), String::new());
            }
            (0, String::new(), String::new())
        });
        let transport: Arc<dyn GuestTransport> = Arc::new(HostGuestTransport {
            docker: docker.docker_hosts(),
            project_root: tmp.path().to_path_buf(),
        });
        let files_arc: Arc<dyn GuestFiles> = Arc::new(StaticGuestFiles(Some(files)));
        let mut projection = KvmProjection::new(
            tmp.path(),
            transport.clone(),
            files_arc.clone(),
            GuestScripts {
                subscription: String::new(),
                license: String::new(),
            },
        );
        projection.linux = true;
        projection.is_custom = Arc::new(|_| true);
        let proj = Arc::new(projection);
        let node_kvm = Arc::new(NodeKvmLicensePublisher {
            project_root: tmp.path().to_path_buf(),
            projection: proj.clone(),
            license: files_arc,
            guest: transport,
            state: Arc::new(NodeLicensePublishing::default()),
        });
        let hooks = Arc::new(ProjectionHooks {
            projection: proj,
            node_kvm: Some(node_kvm),
            crag_license: true,
            events: Arc::new(StdMutex::new(Vec::new())),
            reconciled: AtomicUsize::new(0),
        });
        let sup = KernelSupervisor::new(
            tmp.path().to_path_buf(),
            SlotEnv::default(),
            docker.docker_hosts(),
            hooks,
        );
        let vm = custom_vm(vm_id, &run_dir, &sock, Some("node-1"));
        let res = sup
            .start(
                &vm,
                &LaunchOpts {
                    timeout_ms: 2000,
                    force: false,
                    ..Default::default()
                },
            )
            .await;
        assert_eq!(res["ok"], true, "case {case_name}: {res}");
        assert_ne!(res["reason"], "kvm_crag_license_custom_node_unsupported");
        assert_eq!(decoy.connections.load(AtomicOrd::SeqCst), 0);
        let ops = relay_ops.lock().unwrap();
        let pub_pos = ops
            .iter()
            .position(|o| o == expected_op)
            .unwrap_or_else(|| {
                panic!("expected {expected_op} in relay ops for {case_name}, got {ops:?}")
            });
        let sync_pos = ops.iter().position(|o| o == "sync_file").unwrap();
        assert!(pub_pos < sync_pos, "case {case_name}: {ops:?}");
    }
}

#[tokio::test]
async fn spec_09_no_crag_license_clears_subscription_and_starts() {
    for node_opt in [None, Some("node-1")] {
        let tmp = TempDirGuard::new("s09");
        let vm_id = if node_opt.is_some() {
            "vm-s09-node"
        } else {
            "vm-s09-local"
        };
        let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
        let _health = start_ready_health(&sock);
        let docker = start_mock_docker(&tmp.path().join("docker.sock"), |_, _| {
            (0, String::new(), String::new())
        });
        let transport: Arc<dyn GuestTransport> = Arc::new(HostGuestTransport {
            docker: docker.docker_hosts(),
            project_root: tmp.path().to_path_buf(),
        });
        if node_opt.is_none() {
            write_token(tmp.path(), vm_id, TEST_TOKEN);
        }
        let agent_sock = tmp
            .path()
            .join("vms")
            .join(vm_id)
            .join("kvm")
            .join("agent.sock");
        let _local_agent = if node_opt.is_none() {
            Some(start_agent_unix_server(
                &agent_sock,
                |req| match req["op"].as_str() {
                    Some("clear") => json!({ "ok": true, "result": {} }),
                    _ => json!({ "ok": true, "result": {} }),
                },
            ))
        } else {
            None
        };
        let mut projection = KvmProjection::new(
            tmp.path(),
            transport,
            Arc::new(StaticGuestFiles(None)),
            GuestScripts {
                subscription: String::new(),
                license: String::new(),
            },
        );
        projection.linux = true;
        projection.is_custom = Arc::new(|_| true);
        let events = Arc::new(StdMutex::new(Vec::new()));
        let hooks = Arc::new(ProjectionHooks {
            projection: Arc::new(projection),
            node_kvm: None,
            crag_license: false,
            events: events.clone(),
            reconciled: AtomicUsize::new(0),
        });
        let rpc = ScriptedRpc::new(events.clone(), |op, _, id, _, _| match op {
            "status" => (reply_ok(id, JsObject::new().with("crag_running", false)), 0),
            "sync_file" => (reply_ok(id, JsObject::new()), 0),
            other => panic!("unexpected op: {other}"),
        });
        let sup = KernelSupervisor::new(
            tmp.path().to_path_buf(),
            SlotEnv::default(),
            docker.docker_hosts(),
            hooks.clone(),
        );
        let vm = custom_vm(vm_id, &run_dir, &sock, node_opt);
        let slot_docker = sup.docker.docker_for(&vm).await.unwrap();
        let client = AgentClient::new(rpc.clone(), None);
        let res = sup
            .launch_custom_kvm(
                &slot_docker,
                &vm,
                &LaunchOpts {
                    timeout_ms: 2000,
                    force: false,
                    ..Default::default()
                },
                false,
                &AtomicBool::new(false),
                &client,
            )
            .await;
        assert_eq!(res["ok"], true, "node={node_opt:?}: {res}");
        let ev = events.lock().unwrap();
        assert!(ev.iter().any(|e| e == "clear_kvm_subscription"));
        assert!(!ev.iter().any(|e| e == "publish_kvm_license"));
        assert_eq!(rpc.ops(), vec!["status", "sync_file"]);
    }
}

#[tokio::test]
async fn spec_10_reconcile_after_healthy_start_skips_legacy_ops() {
    let tmp = TempDirGuard::new("s10");
    let vm_id = "vm-s10";
    let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
    let _health = start_ready_health(&sock);
    let docker = start_mock_docker(&tmp.path().join("docker.sock"), |cmd, _| {
        panic!(
            "custom-erofs reconcile must not run docker exec (no AppArmor/zombie-reap): {cmd:?}"
        );
    });
    let hooks = Arc::new(FlexHooks {
        apparmor: Some("echo should-not-run".into()),
        after_start_actions: vec!["status_running".into()],
        ..Default::default()
    });
    let rpc = ScriptedRpc::new(hooks.events.clone(), |op, _, id, _, _| match op {
        "status" => (reply_ok(id, JsObject::new().with("crag_running", false)), 0),
        "sync_file" => (reply_ok(id, JsObject::new()), 0),
        other => panic!("unexpected op: {other}"),
    });
    let sup = KernelSupervisor::new(
        tmp.path().to_path_buf(),
        SlotEnv::default(),
        docker.docker_hosts(),
        hooks.clone(),
    );
    let vm = custom_vm(vm_id, &run_dir, &sock, None);
    let slot_docker = sup.docker.docker_for(&vm).await.unwrap();
    let client = AgentClient::new(rpc, None);
    let res = sup
        .launch_custom_kvm(
            &slot_docker,
            &vm,
            &LaunchOpts {
                timeout_ms: 2000,
                force: false,
                ..Default::default()
            },
            true,
            &AtomicBool::new(false),
            &client,
        )
        .await;
    assert_eq!(res["ok"], true);
    assert_eq!(res["reconcile"]["ok"], true);
    assert_eq!(res["reconcile"]["actions"], json!(["status_running"]));
    assert_eq!(hooks.reconcile_calls.load(AtomicOrd::SeqCst), 1);
    assert!(docker.exec_calls.lock().unwrap().is_empty());
}

// ===========================================================================
// 重试、预算与取消 (Spec examples 11–23)
// ===========================================================================

#[tokio::test(start_paused = true)]
async fn spec_11_agent_transient_errors_retry_at_150ms_and_recover() {
    let tmp = TempDirGuard::new("s11");
    let vm_id = "vm-s11";
    let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
    let _health = start_ready_health(&sock);
    let hooks = Arc::new(FlexHooks::default());
    let rpc = ScriptedRpc::new(hooks.events.clone(), |op, _, id, _, idx| match op {
        "status" => match idx {
            0 => (reply_err(id, "agent_unreachable", "connect ENOENT"), 0),
            1 => (reply_err(id, "agent_timeout", "timed out"), 0),
            2 => (reply_err(id, "agent_eof", "eof"), 0),
            3 => (reply_err(id, "agent_transport_error", "reset"), 0),
            _ => (reply_ok(id, JsObject::new().with("crag_running", false)), 0),
        },
        "sync_file" => (reply_ok(id, JsObject::new()), 0),
        other => panic!("unexpected op: {other}"),
    });
    let sup = KernelSupervisor::new(
        tmp.path().to_path_buf(),
        SlotEnv::default(),
        dummy_docker_hosts(tmp.path()),
        hooks,
    );
    let vm = custom_vm(vm_id, &run_dir, &sock, None);
    let docker = sup.docker.docker_for(&vm).await.unwrap();
    let client = AgentClient::new(rpc.clone(), None);
    let res = sup
        .launch_custom_kvm(
            &docker,
            &vm,
            &LaunchOpts {
                timeout_ms: 2000,
                force: false,
                ..Default::default()
            },
            true,
            &AtomicBool::new(false),
            &client,
        )
        .await;
    assert_eq!(res["ok"], true);
    let ts: Vec<Instant> = rpc
        .timestamps
        .lock()
        .unwrap()
        .iter()
        .filter(|(op, _)| op == "status")
        .map(|(_, t)| *t)
        .collect();
    assert_eq!(ts.len(), 5);
    for w in ts.windows(2) {
        let gap = w[1].duration_since(w[0]);
        assert!(
            gap >= Duration::from_millis(145) && gap <= Duration::from_millis(200),
            "expected ~150ms retry interval, got {gap:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn spec_12_agent_unreachable_until_deadline_fails_without_side_effects() {
    let tmp = TempDirGuard::new("s12");
    let vm_id = "vm-s12";
    let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
    let health = start_ready_health(&sock);
    let hooks = Arc::new(FlexHooks::default());
    let rpc = ScriptedRpc::new(hooks.events.clone(), |op, _, id, _, _| {
        assert_eq!(op, "status");
        (reply_err(id, "agent_eof", "last eof before deadline"), 2500)
    });
    let sup = KernelSupervisor::new(
        tmp.path().to_path_buf(),
        SlotEnv::default(),
        dummy_docker_hosts(tmp.path()),
        hooks.clone(),
    );
    let vm = custom_vm(vm_id, &run_dir, &sock, None);
    let docker = sup.docker.docker_for(&vm).await.unwrap();
    let client = AgentClient::new(rpc.clone(), None);
    let res = sup
        .launch_custom_kvm(
            &docker,
            &vm,
            &LaunchOpts {
                timeout_ms: 2000,
                force: true,
                ..Default::default()
            },
            true,
            &AtomicBool::new(false),
            &client,
        )
        .await;
    assert_eq!(res["ok"], false);
    assert_eq!(res["reason"], "agent_eof");
    assert_eq!(res["error"], "last eof before deadline");
    assert_eq!(hooks.publish_calls.load(AtomicOrd::SeqCst), 0);
    assert_eq!(hooks.reconcile_calls.load(AtomicOrd::SeqCst), 0);
    assert_eq!(health.hits.load(AtomicOrd::SeqCst), 0);
    assert!(rpc.ops().iter().all(|o| o == "status"));
}

#[tokio::test]
async fn spec_13_agent_non_retryable_error_fails_immediately() {
    let tmp = TempDirGuard::new("s13");
    let vm_id = "vm-s13";
    let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
    let health = start_ready_health(&sock);
    let hooks = Arc::new(FlexHooks::default());
    let rpc = ScriptedRpc::new(hooks.events.clone(), |op, _, id, _, _| {
        assert_eq!(op, "status");
        (reply_err(id, "invalid_token", "token rejected"), 0)
    });
    let sup = KernelSupervisor::new(
        tmp.path().to_path_buf(),
        SlotEnv::default(),
        dummy_docker_hosts(tmp.path()),
        hooks.clone(),
    );
    let vm = custom_vm(vm_id, &run_dir, &sock, None);
    let docker = sup.docker.docker_for(&vm).await.unwrap();
    let client = AgentClient::new(rpc.clone(), None);
    let res = sup
        .launch_custom_kvm(
            &docker,
            &vm,
            &LaunchOpts {
                timeout_ms: 2000,
                force: true,
                ..Default::default()
            },
            true,
            &AtomicBool::new(false),
            &client,
        )
        .await;
    assert_eq!(res["ok"], false);
    assert_eq!(res["reason"], "invalid_token");
    assert_eq!(res["error"], "token rejected");
    assert_eq!(rpc.ops().len(), 1);
    assert_eq!(hooks.publish_calls.load(AtomicOrd::SeqCst), 0);
    assert_eq!(health.hits.load(AtomicOrd::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn spec_14_kvm_boot_budget_minimum_120s_and_larger_override() {
    let tmp = TempDirGuard::new("s14");
    let vm_id = "vm-s14";
    let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
    let vm = custom_vm(vm_id, &run_dir, &sock, None);
    assert_eq!(kvm_boot_budget(&vm, 5_000), 120_000);
    assert_eq!(kvm_boot_budget(&vm, 180_000), 180_000);

    // Verify small timeout_ms still gets >= 120s for agent deadline.
    let hooks = Arc::new(FlexHooks::default());
    let rpc = ScriptedRpc::new(hooks.events.clone(), |_, _, id, _, _| {
        (reply_err(id, "agent_timeout", "still booting"), 2500)
    });
    let sup = KernelSupervisor::new(
        tmp.path().to_path_buf(),
        SlotEnv::default(),
        dummy_docker_hosts(tmp.path()),
        hooks,
    );
    let docker = sup.docker.docker_for(&vm).await.unwrap();
    let t0 = Instant::now();
    let res = sup
        .launch_custom_kvm(
            &docker,
            &vm,
            &LaunchOpts {
                timeout_ms: 5_000,
                force: false,
                ..Default::default()
            },
            true,
            &AtomicBool::new(false),
            &AgentClient::new(rpc, None),
        )
        .await;
    assert_eq!(res["reason"], "agent_timeout");
    assert!(t0.elapsed() >= Duration::from_millis(120_000));

    // Verify larger timeout_ms (180s) governs the deadline and health budget.
    let _not_ready_health = start_health_server(&sock, |_| {
        (
            200,
            r#"{"ok":false,"ready":false,"reason":"booting"}"#.into(),
            300,
        )
    });
    let hooks2 = Arc::new(FlexHooks::default());
    let rpc2 = ScriptedRpc::new(hooks2.events.clone(), |op, _, id, _, _| match op {
        "status" => (reply_ok(id, JsObject::new().with("crag_running", false)), 0),
        "sync_file" => (reply_ok(id, JsObject::new()), 0),
        other => panic!("unexpected op: {other}"),
    });
    let sup2 = KernelSupervisor::new(
        tmp.path().to_path_buf(),
        SlotEnv::default(),
        dummy_docker_hosts(tmp.path()),
        hooks2,
    );
    let t1 = Instant::now();
    let res2 = sup2
        .launch_custom_kvm(
            &docker,
            &vm,
            &LaunchOpts {
                timeout_ms: 180_000,
                force: false,
                ..Default::default()
            },
            true,
            &AtomicBool::new(false),
            &AgentClient::new(rpc2, None),
        )
        .await;
    assert_eq!(res2["reason"], "health_timeout");
    assert!(t1.elapsed() >= Duration::from_millis(180_000));
}

#[tokio::test(start_paused = true)]
async fn spec_15_license_retryable_failure_retries_every_250ms() {
    let tmp = TempDirGuard::new("s15");
    let vm_id = "vm-s15";
    let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
    let _health = start_ready_health(&sock);
    let hooks = Arc::new(FlexHooks {
        publish_fn: Arc::new(|_, attempt| {
            if attempt < 2 {
                Err(("projection_failed".into(), "guest busy".into(), true))
            } else {
                Ok(true)
            }
        }),
        ..Default::default()
    });
    let rpc = ScriptedRpc::new(hooks.events.clone(), |op, _, id, _, _| match op {
        "status" => (reply_ok(id, JsObject::new().with("crag_running", false)), 0),
        "sync_file" => (reply_ok(id, JsObject::new()), 0),
        other => panic!("unexpected op: {other}"),
    });
    let sup = KernelSupervisor::new(
        tmp.path().to_path_buf(),
        SlotEnv::default(),
        dummy_docker_hosts(tmp.path()),
        hooks.clone(),
    );
    let vm = custom_vm(vm_id, &run_dir, &sock, None);
    let docker = sup.docker.docker_for(&vm).await.unwrap();
    let res = sup
        .launch_custom_kvm(
            &docker,
            &vm,
            &LaunchOpts {
                timeout_ms: 2000,
                force: false,
                ..Default::default()
            },
            true,
            &AtomicBool::new(false),
            &AgentClient::new(rpc.clone(), None),
        )
        .await;
    assert_eq!(res["ok"], true);
    let ts = hooks.publish_timestamps.lock().unwrap();
    assert_eq!(ts.len(), 3);
    for w in ts.windows(2) {
        let gap = w[1].duration_since(w[0]);
        assert!(
            gap >= Duration::from_millis(245) && gap <= Duration::from_millis(300),
            "expected ~250ms license retry interval, got {gap:?}"
        );
    }
    assert_eq!(rpc.ops(), vec!["status", "sync_file"]);
}

#[tokio::test]
async fn spec_16_license_non_retryable_failure_fails_immediately() {
    for (code, expected_reason) in [
        ("license_denied", "license_denied"),
        ("", "crag_guest_license_sync_failed"),
    ] {
        let tmp = TempDirGuard::new("s16");
        let vm_id = "vm-s16";
        let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
        let health = start_ready_health(&sock);
        let code_owned = code.to_owned();
        let hooks = Arc::new(FlexHooks {
            publish_fn: Arc::new(move |_, _| {
                Err((code_owned.clone(), "license rejected".into(), false))
            }),
            ..Default::default()
        });
        let rpc = ScriptedRpc::new(hooks.events.clone(), |op, _, id, _, _| match op {
            "status" => (reply_ok(id, JsObject::new().with("crag_running", false)), 0),
            other => panic!("must not call {other} after non-retryable license failure"),
        });
        let sup = KernelSupervisor::new(
            tmp.path().to_path_buf(),
            SlotEnv::default(),
            dummy_docker_hosts(tmp.path()),
            hooks.clone(),
        );
        let vm = custom_vm(vm_id, &run_dir, &sock, None);
        let docker = sup.docker.docker_for(&vm).await.unwrap();
        let res = sup
            .launch_custom_kvm(
                &docker,
                &vm,
                &LaunchOpts {
                    timeout_ms: 2000,
                    force: true,
                    ..Default::default()
                },
                true,
                &AtomicBool::new(false),
                &AgentClient::new(rpc.clone(), None),
            )
            .await;
        assert_eq!(res["ok"], false);
        assert_eq!(res["reason"], expected_reason, "input code={code:?}");
        assert_eq!(res["error"], "license rejected");
        assert_eq!(hooks.publish_calls.load(AtomicOrd::SeqCst), 1);
        assert_eq!(rpc.ops(), vec!["status"]);
        assert_eq!(health.hits.load(AtomicOrd::SeqCst), 0);
    }
}

#[tokio::test(start_paused = true)]
async fn spec_17_license_retryable_exhausted_at_deadline() {
    let tmp = TempDirGuard::new("s17");
    let vm_id = "vm-s17";
    let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
    let health = start_ready_health(&sock);
    let hooks = Arc::new(FlexHooks {
        publish_fn: Arc::new(|_, attempt| {
            Err((
                "projection_busy".into(),
                format!("retryable failure #{attempt}"),
                true,
            ))
        }),
        ..Default::default()
    });
    let rpc = ScriptedRpc::new(hooks.events.clone(), |op, _, id, _, _| match op {
        "status" => (reply_ok(id, JsObject::new().with("crag_running", false)), 0),
        other => panic!("must not call {other} after license deadline exhaustion"),
    });
    let sup = KernelSupervisor::new(
        tmp.path().to_path_buf(),
        SlotEnv::default(),
        dummy_docker_hosts(tmp.path()),
        hooks.clone(),
    );
    let vm = custom_vm(vm_id, &run_dir, &sock, None);
    let docker = sup.docker.docker_for(&vm).await.unwrap();
    let res = sup
        .launch_custom_kvm(
            &docker,
            &vm,
            &LaunchOpts {
                timeout_ms: 2000,
                force: true,
                ..Default::default()
            },
            true,
            &AtomicBool::new(false),
            &AgentClient::new(rpc.clone(), None),
        )
        .await;
    let attempts = hooks.publish_calls.load(AtomicOrd::SeqCst);
    assert!(attempts > 1);
    assert_eq!(res["ok"], false);
    assert_eq!(res["reason"], "projection_busy");
    assert_eq!(res["error"], format!("retryable failure #{}", attempts - 1));
    assert_eq!(rpc.ops(), vec!["status"]);
    assert_eq!(health.hits.load(AtomicOrd::SeqCst), 0);
}

#[tokio::test]
async fn spec_18_license_guest_not_running_returns_sync_failed() {
    let tmp = TempDirGuard::new("s18");
    let vm_id = "vm-s18";
    let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
    let health = start_ready_health(&sock);
    let hooks = Arc::new(FlexHooks {
        publish_fn: Arc::new(|_, _| Ok(false)),
        ..Default::default()
    });
    let rpc = ScriptedRpc::new(hooks.events.clone(), |op, _, id, _, _| match op {
        "status" => (reply_ok(id, JsObject::new().with("crag_running", false)), 0),
        other => panic!("must not call {other} when guest not running"),
    });
    let sup = KernelSupervisor::new(
        tmp.path().to_path_buf(),
        SlotEnv::default(),
        dummy_docker_hosts(tmp.path()),
        hooks.clone(),
    );
    let vm = custom_vm(vm_id, &run_dir, &sock, None);
    let docker = sup.docker.docker_for(&vm).await.unwrap();
    let res = sup
        .launch_custom_kvm(
            &docker,
            &vm,
            &LaunchOpts {
                timeout_ms: 2000,
                force: true,
                ..Default::default()
            },
            true,
            &AtomicBool::new(false),
            &AgentClient::new(rpc.clone(), None),
        )
        .await;
    assert_eq!(res["ok"], false);
    assert_eq!(res["reason"], "crag_guest_license_sync_failed");
    assert!(
        res["error"]
            .as_str()
            .unwrap_or("")
            .to_lowercase()
            .contains("not running")
    );
    assert_eq!(rpc.ops(), vec!["status"]);
    assert_eq!(health.hits.load(AtomicOrd::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn spec_19_cancel_during_agent_status_wait() {
    let tmp = TempDirGuard::new("s19");
    let vm_id = "vm-s19";
    let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
    let health = start_ready_health(&sock);
    let hooks = Arc::new(FlexHooks::default());
    let rpc = ScriptedRpc::new(hooks.events.clone(), |op, _, id, _, _| match op {
        "status" => (reply_err(id, "agent_unreachable", "booting"), 50),
        other => panic!("must not call {other} after cancel"),
    });
    let sup = KernelSupervisor::new(
        tmp.path().to_path_buf(),
        SlotEnv::default(),
        dummy_docker_hosts(tmp.path()),
        hooks.clone(),
    );
    let vm = custom_vm(vm_id, &run_dir, &sock, None);
    let docker = sup.docker.docker_for(&vm).await.unwrap();
    let cancelled = AtomicBool::new(false);
    let client = AgentClient::new(rpc.clone(), None);
    let opts = LaunchOpts {
        timeout_ms: 2000,
        force: true,
        ..Default::default()
    };
    let (res, ()) = tokio::join!(
        sup.launch_custom_kvm(&docker, &vm, &opts, true, &cancelled, &client),
        async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            cancelled.store(true, AtomicOrd::SeqCst);
        }
    );
    assert_eq!(res["ok"], false);
    assert_eq!(res["reason"], "start_cancelled");
    assert_eq!(hooks.publish_calls.load(AtomicOrd::SeqCst), 0);
    assert_eq!(rpc.ops(), vec!["status"]);
    assert_eq!(health.hits.load(AtomicOrd::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn spec_20_cancel_during_license_retry_wait() {
    let tmp = TempDirGuard::new("s20");
    let vm_id = "vm-s20";
    let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
    let health = start_ready_health(&sock);
    let hooks = Arc::new(FlexHooks {
        publish_fn: Arc::new(|_, _| Err(("projection_busy".into(), "retry later".into(), true))),
        ..Default::default()
    });
    let rpc = ScriptedRpc::new(hooks.events.clone(), |op, _, id, _, _| match op {
        "status" => (reply_ok(id, JsObject::new().with("crag_running", false)), 0),
        other => panic!("must not call {other} after cancel in license retry"),
    });
    let sup = KernelSupervisor::new(
        tmp.path().to_path_buf(),
        SlotEnv::default(),
        dummy_docker_hosts(tmp.path()),
        hooks.clone(),
    );
    let vm = custom_vm(vm_id, &run_dir, &sock, None);
    let docker = sup.docker.docker_for(&vm).await.unwrap();
    let cancelled = AtomicBool::new(false);
    let client = AgentClient::new(rpc.clone(), None);
    let opts = LaunchOpts {
        timeout_ms: 2000,
        force: true,
        ..Default::default()
    };
    let (res, ()) = tokio::join!(
        sup.launch_custom_kvm(&docker, &vm, &opts, true, &cancelled, &client),
        async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            cancelled.store(true, AtomicOrd::SeqCst);
        }
    );
    assert_eq!(res["ok"], false);
    assert_eq!(res["reason"], "start_cancelled");
    assert_eq!(rpc.ops(), vec!["status"]);
    assert_eq!(health.hits.load(AtomicOrd::SeqCst), 0);
}

#[tokio::test]
async fn spec_21_cancel_after_file_sync() {
    let tmp = TempDirGuard::new("s21");
    let vm_id = "vm-s21";
    let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
    let health = start_ready_health(&sock);
    let hooks = Arc::new(FlexHooks::default());
    let cancelled = Arc::new(AtomicBool::new(false));
    let c_bg = cancelled.clone();
    let rpc = ScriptedRpc::new(hooks.events.clone(), move |op, _, id, _, _| match op {
        "status" => (reply_ok(id, JsObject::new().with("crag_running", true)), 0),
        "sync_file" => {
            c_bg.store(true, AtomicOrd::SeqCst);
            (reply_ok(id, JsObject::new()), 0)
        }
        other => panic!("must not call {other} after cancel on sync_file"),
    });
    let sup = KernelSupervisor::new(
        tmp.path().to_path_buf(),
        SlotEnv::default(),
        dummy_docker_hosts(tmp.path()),
        hooks,
    );
    let vm = custom_vm(vm_id, &run_dir, &sock, None);
    let docker = sup.docker.docker_for(&vm).await.unwrap();
    let res = sup
        .launch_custom_kvm(
            &docker,
            &vm,
            &LaunchOpts {
                timeout_ms: 2000,
                force: true,
                ..Default::default()
            },
            true,
            &cancelled,
            &AgentClient::new(rpc.clone(), None),
        )
        .await;
    assert_eq!(res["ok"], false);
    assert_eq!(res["reason"], "start_cancelled");
    assert_eq!(rpc.ops(), vec!["status", "sync_file"]);
    assert_eq!(health.hits.load(AtomicOrd::SeqCst), 0);
}

#[tokio::test]
async fn spec_22_cancel_after_restart_crag() {
    let tmp = TempDirGuard::new("s22");
    let vm_id = "vm-s22";
    let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
    let health = start_ready_health(&sock);
    let hooks = Arc::new(FlexHooks::default());
    let cancelled = Arc::new(AtomicBool::new(false));
    let c_bg = cancelled.clone();
    let rpc = ScriptedRpc::new(hooks.events.clone(), move |op, _, id, _, _| match op {
        "status" => (reply_ok(id, JsObject::new().with("crag_pid", 4242)), 0),
        "sync_file" => (reply_ok(id, JsObject::new()), 0),
        "restart_crag" => {
            c_bg.store(true, AtomicOrd::SeqCst);
            (
                reply_ok(id, JsObject::new().with("signaled", true).with("pid", 4242)),
                0,
            )
        }
        other => panic!("unexpected op: {other}"),
    });
    let sup = KernelSupervisor::new(
        tmp.path().to_path_buf(),
        SlotEnv::default(),
        dummy_docker_hosts(tmp.path()),
        hooks,
    );
    let vm = custom_vm(vm_id, &run_dir, &sock, None);
    let docker = sup.docker.docker_for(&vm).await.unwrap();
    let res = sup
        .launch_custom_kvm(
            &docker,
            &vm,
            &LaunchOpts {
                timeout_ms: 2000,
                force: true,
                ..Default::default()
            },
            true,
            &cancelled,
            &AgentClient::new(rpc.clone(), None),
        )
        .await;
    assert_eq!(res["ok"], false);
    assert_eq!(res["reason"], "start_cancelled");
    assert_eq!(rpc.ops(), vec!["status", "sync_file", "restart_crag"]);
    assert_eq!(health.hits.load(AtomicOrd::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn spec_23_cancel_during_pid_transition_wait() {
    let tmp = TempDirGuard::new("s23");
    let vm_id = "vm-s23";
    let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
    let health = start_ready_health(&sock);
    let hooks = Arc::new(FlexHooks::default());
    let cancelled = Arc::new(AtomicBool::new(false));
    let c_bg = cancelled.clone();
    let post_restart = Arc::new(AtomicBool::new(false));
    let pr_bg = post_restart.clone();
    let rpc = ScriptedRpc::new(hooks.events.clone(), move |op, _, id, _, _| match op {
        "status" => {
            if pr_bg.load(AtomicOrd::SeqCst) {
                c_bg.store(true, AtomicOrd::SeqCst);
            }
            (reply_ok(id, JsObject::new().with("crag_pid", 4242)), 0)
        }
        "sync_file" => (reply_ok(id, JsObject::new()), 0),
        "restart_crag" => {
            pr_bg.store(true, AtomicOrd::SeqCst);
            (
                reply_ok(id, JsObject::new().with("signaled", true).with("pid", 4242)),
                0,
            )
        }
        other => panic!("unexpected op: {other}"),
    });
    let sup = KernelSupervisor::new(
        tmp.path().to_path_buf(),
        SlotEnv::default(),
        dummy_docker_hosts(tmp.path()),
        hooks,
    );
    let vm = custom_vm(vm_id, &run_dir, &sock, None);
    let docker = sup.docker.docker_for(&vm).await.unwrap();
    let res = sup
        .launch_custom_kvm(
            &docker,
            &vm,
            &LaunchOpts {
                timeout_ms: 2000,
                force: true,
                ..Default::default()
            },
            true,
            &cancelled,
            &AgentClient::new(rpc.clone(), None),
        )
        .await;
    assert_eq!(res["ok"], false);
    assert_eq!(res["reason"], "start_cancelled");
    assert_eq!(
        rpc.ops(),
        vec!["status", "sync_file", "restart_crag", "status"]
    );
    assert_eq!(health.hits.load(AtomicOrd::SeqCst), 0);
}

// ===========================================================================
// 文件同步失败 (Spec examples 24–29)
// ===========================================================================

#[tokio::test]
async fn spec_24_local_missing_or_invalid_agent_token() {
    for (case_name, token_opt) in [("missing", None), ("malformed", Some("not-a-64-hex-token"))] {
        let tmp = TempDirGuard::new(case_name);
        let vm_id = format!("vm-s24-{case_name}");
        let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), &vm_id);
        if let Some(tok) = token_opt {
            write_token(tmp.path(), &vm_id, tok);
        }
        let agent_sock = tmp
            .path()
            .join("vms")
            .join(&vm_id)
            .join("kvm")
            .join("agent.sock");
        let agent = start_agent_unix_server(&agent_sock, |_| json!({ "ok": true, "result": {} }));
        let hooks = Arc::new(FlexHooks::default());
        let sup = KernelSupervisor::new(
            tmp.path().to_path_buf(),
            SlotEnv::default(),
            dummy_docker_hosts(tmp.path()),
            hooks.clone(),
        );
        let vm = custom_vm(&vm_id, &run_dir, &sock, None);
        let res = sup
            .start(
                &vm,
                &LaunchOpts {
                    timeout_ms: 2000,
                    force: true,
                    ..Default::default()
                },
            )
            .await;
        assert_eq!(res["ok"], false, "case {case_name}");
        assert_eq!(res["reason"], "agent_token_missing", "case {case_name}");
        assert_eq!(agent.connections.load(AtomicOrd::SeqCst), 0);
        assert_eq!(hooks.publish_calls.load(AtomicOrd::SeqCst), 0);
    }
}

#[tokio::test]
async fn spec_25_missing_agent_socket_path() {
    let tmp = TempDirGuard::new("s25");
    let run_dir = tmp.path().join("run");
    std::fs::create_dir_all(&run_dir).unwrap();
    write_file(&run_dir.join("kernel.json"), default_kernel_json());
    let sock = run_dir.join("kernel.sock");
    let hooks = Arc::new(FlexHooks::default());
    // Empty project_root makes resolve_slot_agent_connection produce an empty socket_path.
    let sup = KernelSupervisor::new(
        PathBuf::new(),
        SlotEnv::default(),
        dummy_docker_hosts(tmp.path()),
        hooks.clone(),
    );
    let vm = custom_vm("vm-s25", &run_dir, &sock, None);
    let res = sup
        .start(
            &vm,
            &LaunchOpts {
                timeout_ms: 2000,
                force: true,
                ..Default::default()
            },
        )
        .await;
    assert_eq!(res["ok"], false);
    assert_eq!(res["reason"], "agent_socket_missing");
    assert_eq!(hooks.publish_calls.load(AtomicOrd::SeqCst), 0);
}

#[tokio::test]
async fn spec_26_required_kernel_json_missing_non_file_or_empty() {
    for mode in ["empty", "missing", "directory"] {
        let tmp = TempDirGuard::new(mode);
        let vm_id = format!("vm-s26-{mode}");
        let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), &vm_id);
        let kpath = run_dir.join("kernel.json");
        match mode {
            "empty" => std::fs::write(&kpath, b"").unwrap(),
            "missing" => std::fs::remove_file(&kpath).unwrap(),
            "directory" => {
                std::fs::remove_file(&kpath).unwrap();
                std::fs::create_dir(&kpath).unwrap();
            }
            _ => unreachable!(),
        }
        let health = start_ready_health(&sock);
        let hooks = Arc::new(FlexHooks::default());
        let rpc = ScriptedRpc::new(hooks.events.clone(), move |op, _, id, _, _| match op {
            "status" => (reply_ok(id, JsObject::new().with("crag_running", false)), 0),
            other => panic!("must not call {other} for {mode} kernel.json"),
        });
        let sup = KernelSupervisor::new(
            tmp.path().to_path_buf(),
            SlotEnv::default(),
            dummy_docker_hosts(tmp.path()),
            hooks,
        );
        let vm = custom_vm(&vm_id, &run_dir, &sock, None);
        let docker = sup.docker.docker_for(&vm).await.unwrap();
        let res = sup
            .launch_custom_kvm(
                &docker,
                &vm,
                &LaunchOpts {
                    timeout_ms: 2000,
                    force: true,
                    ..Default::default()
                },
                true,
                &AtomicBool::new(false),
                &AgentClient::new(rpc, None),
            )
            .await;
        assert_eq!(res["ok"], false, "mode={mode}");
        assert_eq!(res["reason"], "kernel_config_missing", "mode={mode}");
        assert!(
            res["error"].as_str().unwrap_or("").contains("kernel.json"),
            "mode={mode}: {res}"
        );
        assert_eq!(health.hits.load(AtomicOrd::SeqCst), 0);
    }
}

#[tokio::test]
async fn spec_27_optional_files_missing_are_skipped() {
    let tmp = TempDirGuard::new("s27");
    let vm_id = "vm-s27";
    let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
    let _health = start_ready_health(&sock);
    let hooks = Arc::new(FlexHooks::default());
    let rpc = ScriptedRpc::new(hooks.events.clone(), |op, _, id, _, _| match op {
        "status" => (reply_ok(id, JsObject::new().with("crag_running", false)), 0),
        "sync_file" => (reply_ok(id, JsObject::new()), 0),
        other => panic!("unexpected op: {other}"),
    });
    let sup = KernelSupervisor::new(
        tmp.path().to_path_buf(),
        SlotEnv::default(),
        dummy_docker_hosts(tmp.path()),
        hooks,
    );
    let vm = custom_vm(vm_id, &run_dir, &sock, None);
    let docker = sup.docker.docker_for(&vm).await.unwrap();
    let res = sup
        .launch_custom_kvm(
            &docker,
            &vm,
            &LaunchOpts {
                timeout_ms: 2000,
                force: false,
                ..Default::default()
            },
            true,
            &AtomicBool::new(false),
            &AgentClient::new(rpc.clone(), None),
        )
        .await;
    assert_eq!(res["ok"], true);
    let targets: Vec<String> = rpc
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(op, _, _, _)| op == "sync_file")
        .filter_map(|(_, t, _, _)| t.clone())
        .collect();
    assert_eq!(targets, vec!["kernel_config"]);
}

#[tokio::test]
async fn spec_28_sync_file_rpc_rejection_reports_synced_targets() {
    let tmp = TempDirGuard::new("s28");
    let vm_id = "vm-s28";
    let (run_dir, home_dir, sock) = setup_slot_dirs(tmp.path(), vm_id);
    write_file(
        &run_dir.join("worker.json"),
        br#"{"egress_mode":"transparent"}"#,
    );
    write_file(
        &home_dir.join(".claude").join("credentials.json"),
        br#"{"claudeAiOauth":{"accessToken":"t"}}"#,
    );
    let health = start_ready_health(&sock);
    let hooks = Arc::new(FlexHooks::default());
    let rpc = ScriptedRpc::new(hooks.events.clone(), |op, params, id, _, _| match op {
        "status" => (reply_ok(id, JsObject::new().with("crag_running", false)), 0),
        "sync_file" => {
            let target = params
                .get("target")
                .map(|v| v.to_js_string())
                .unwrap_or_default();
            if target == "worker_config" {
                (reply_err(id, "sync_failed", "disk full"), 0)
            } else {
                (reply_ok(id, JsObject::new()), 0)
            }
        }
        other => panic!("must not call {other} after sync_file rejection"),
    });
    let sup = KernelSupervisor::new(
        tmp.path().to_path_buf(),
        SlotEnv::default(),
        dummy_docker_hosts(tmp.path()),
        hooks,
    );
    let vm = custom_vm(vm_id, &run_dir, &sock, None);
    let docker = sup.docker.docker_for(&vm).await.unwrap();
    let res = sup
        .launch_custom_kvm(
            &docker,
            &vm,
            &LaunchOpts {
                timeout_ms: 2000,
                force: true,
                ..Default::default()
            },
            true,
            &AtomicBool::new(false),
            &AgentClient::new(rpc.clone(), None),
        )
        .await;
    assert_eq!(res["ok"], false);
    assert_eq!(res["reason"], "sync_failed");
    assert_eq!(res["error"], "disk full");
    assert_eq!(res["synced"], json!(["kernel_config"]));
    let synced_calls: Vec<String> = rpc
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(op, _, _, _)| op == "sync_file")
        .filter_map(|(_, t, _, _)| t.clone())
        .collect();
    assert_eq!(synced_calls, vec!["kernel_config", "worker_config"]);
    assert_eq!(health.hits.load(AtomicOrd::SeqCst), 0);
}

#[tokio::test]
async fn spec_29_kernel_json_disappears_after_admission_before_sync() {
    let tmp = TempDirGuard::new("s29");
    let vm_id = "vm-s29";
    let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
    write_token(tmp.path(), vm_id, TEST_TOKEN);
    let health = start_ready_health(&sock);
    let agent_sock = tmp
        .path()
        .join("vms")
        .join(vm_id)
        .join("kvm")
        .join("agent.sock");
    let agent = start_agent_unix_server(&agent_sock, |req| match req["op"].as_str() {
        Some("status") => json!({ "ok": true, "result": { "crag_running": true } }),
        other => panic!("unexpected op after kernel.json vanished: {other:?}"),
    });
    let kpath = run_dir.join("kernel.json");
    let hooks = Arc::new(FlexHooks {
        publish_fn: Arc::new(move |_, _| {
            std::fs::remove_file(&kpath).unwrap();
            Ok(true)
        }),
        ..Default::default()
    });
    let sup = KernelSupervisor::new(
        tmp.path().to_path_buf(),
        SlotEnv::default(),
        dummy_docker_hosts(tmp.path()),
        hooks,
    );
    let vm = custom_vm(vm_id, &run_dir, &sock, None);
    let res = sup
        .start(
            &vm,
            &LaunchOpts {
                timeout_ms: 2000,
                force: true,
                ..Default::default()
            },
        )
        .await;
    assert_eq!(res["ok"], false);
    assert_eq!(res["reason"], "kernel_config_missing");
    let ops: Vec<String> = agent
        .reqs
        .lock()
        .unwrap()
        .iter()
        .map(|r| r.op.clone())
        .collect();
    assert_eq!(ops, vec!["status"]);
    assert_eq!(health.hits.load(AtomicOrd::SeqCst), 0);
}

// ===========================================================================
// CRAG restart 与旧 pid 过渡 (Spec examples 30–37)
// ===========================================================================

#[tokio::test]
async fn spec_30_old_pid_exits_without_respawn() {
    for next_pid in [JsValue::Null, JsValue::from(0)] {
        let tmp = TempDirGuard::new("s30");
        let vm_id = "vm-s30";
        let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
        let _health = start_ready_health(&sock);
        let hooks = Arc::new(FlexHooks::default());
        let restarted = Arc::new(AtomicBool::new(false));
        let r_bg = restarted.clone();
        let rpc = ScriptedRpc::new(hooks.events.clone(), move |op, _, id, _, _| match op {
            "status" => {
                let mut obj = JsObject::new();
                if r_bg.load(AtomicOrd::SeqCst) {
                    obj.set("crag_pid", next_pid.clone());
                } else {
                    obj.set("crag_pid", 4242);
                }
                (reply_ok(id, obj), 0)
            }
            "sync_file" => (reply_ok(id, JsObject::new()), 0),
            "restart_crag" => {
                r_bg.store(true, AtomicOrd::SeqCst);
                (
                    reply_ok(id, JsObject::new().with("signaled", true).with("pid", 4242)),
                    0,
                )
            }
            other => panic!("unexpected op: {other}"),
        });
        let sup = KernelSupervisor::new(
            tmp.path().to_path_buf(),
            SlotEnv::default(),
            dummy_docker_hosts(tmp.path()),
            hooks,
        );
        let vm = custom_vm(vm_id, &run_dir, &sock, None);
        let docker = sup.docker.docker_for(&vm).await.unwrap();
        let res = sup
            .launch_custom_kvm(
                &docker,
                &vm,
                &LaunchOpts {
                    timeout_ms: 2000,
                    force: true,
                    ..Default::default()
                },
                true,
                &AtomicBool::new(false),
                &AgentClient::new(rpc.clone(), None),
            )
            .await;
        assert_eq!(res["ok"], true);
        assert_eq!(
            rpc.ops(),
            vec!["status", "sync_file", "restart_crag", "status"]
        );
    }
}

#[tokio::test(start_paused = true)]
async fn spec_31_old_pid_replaced_by_new_pid() {
    let tmp = TempDirGuard::new("s31");
    let vm_id = "vm-s31";
    let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
    let _health = start_ready_health(&sock);
    let hooks = Arc::new(FlexHooks::default());
    let restarted = Arc::new(AtomicBool::new(false));
    let r_bg = restarted.clone();
    let post_polls = Arc::new(AtomicUsize::new(0));
    let pp_bg = post_polls.clone();
    let rpc = ScriptedRpc::new(hooks.events.clone(), move |op, _, id, _, _| match op {
        "status" => {
            let pid = if !r_bg.load(AtomicOrd::SeqCst) || pp_bg.fetch_add(1, AtomicOrd::SeqCst) == 0
            {
                4242
            } else {
                5151
            };
            (reply_ok(id, JsObject::new().with("crag_pid", pid)), 0)
        }
        "sync_file" => (reply_ok(id, JsObject::new()), 0),
        "restart_crag" => {
            r_bg.store(true, AtomicOrd::SeqCst);
            (
                reply_ok(id, JsObject::new().with("signaled", true).with("pid", 4242)),
                0,
            )
        }
        other => panic!("unexpected op: {other}"),
    });
    let sup = KernelSupervisor::new(
        tmp.path().to_path_buf(),
        SlotEnv::default(),
        dummy_docker_hosts(tmp.path()),
        hooks,
    );
    let vm = custom_vm(vm_id, &run_dir, &sock, None);
    let docker = sup.docker.docker_for(&vm).await.unwrap();
    let res = sup
        .launch_custom_kvm(
            &docker,
            &vm,
            &LaunchOpts {
                timeout_ms: 2000,
                force: true,
                ..Default::default()
            },
            true,
            &AtomicBool::new(false),
            &AgentClient::new(rpc.clone(), None),
        )
        .await;
    assert_eq!(res["ok"], true);
    assert_eq!(
        rpc.ops(),
        vec!["status", "sync_file", "restart_crag", "status", "status"]
    );
}

#[tokio::test]
async fn spec_32_restart_not_signaled_or_invalid_pid_skips_transition_wait() {
    for (label, restart_result) in [
        (
            "signaled_false",
            JsObject::new().with("signaled", false).with("pid", 4242),
        ),
        (
            "non_positive_pid",
            JsObject::new().with("signaled", true).with("pid", 0),
        ),
    ] {
        let tmp = TempDirGuard::new(label);
        let vm_id = format!("vm-s32-{label}");
        let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), &vm_id);
        let _health = start_ready_health(&sock);
        let hooks = Arc::new(FlexHooks::default());
        let rr = restart_result.clone();
        let rpc = ScriptedRpc::new(hooks.events.clone(), move |op, _, id, _, _| match op {
            "status" => (reply_ok(id, JsObject::new().with("crag_pid", 4242)), 0),
            "sync_file" => (reply_ok(id, JsObject::new()), 0),
            "restart_crag" => (reply_ok(id, rr.clone()), 0),
            other => panic!("unexpected op: {other}"),
        });
        let sup = KernelSupervisor::new(
            tmp.path().to_path_buf(),
            SlotEnv::default(),
            dummy_docker_hosts(tmp.path()),
            hooks,
        );
        let vm = custom_vm(&vm_id, &run_dir, &sock, None);
        let docker = sup.docker.docker_for(&vm).await.unwrap();
        let res = sup
            .launch_custom_kvm(
                &docker,
                &vm,
                &LaunchOpts {
                    timeout_ms: 2000,
                    force: true,
                    ..Default::default()
                },
                true,
                &AtomicBool::new(false),
                &AgentClient::new(rpc.clone(), None),
            )
            .await;
        assert_eq!(res["ok"], true, "case {label}");
        assert_eq!(
            rpc.ops(),
            vec!["status", "sync_file", "restart_crag"],
            "case {label}"
        );
    }
}

#[tokio::test]
async fn spec_33_restart_rpc_failure_preserves_code_or_falls_back() {
    for (err_code, err_msg, expected_reason) in [
        (
            "sigterm_denied",
            "operation not permitted",
            "sigterm_denied",
        ),
        ("", "", "crag_restart_failed"),
    ] {
        let tmp = TempDirGuard::new("s33");
        let vm_id = "vm-s33";
        let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
        let health = start_ready_health(&sock);
        let hooks = Arc::new(FlexHooks::default());
        let ec = err_code.to_owned();
        let em = err_msg.to_owned();
        let rpc = ScriptedRpc::new(hooks.events.clone(), move |op, _, id, _, _| match op {
            "status" => (reply_ok(id, JsObject::new().with("crag_pid", 4242)), 0),
            "sync_file" => (reply_ok(id, JsObject::new()), 0),
            "restart_crag" => (reply_err(id, &ec, &em), 0),
            other => panic!("unexpected op: {other}"),
        });
        let sup = KernelSupervisor::new(
            tmp.path().to_path_buf(),
            SlotEnv::default(),
            dummy_docker_hosts(tmp.path()),
            hooks,
        );
        let vm = custom_vm(vm_id, &run_dir, &sock, None);
        let docker = sup.docker.docker_for(&vm).await.unwrap();
        let res = sup
            .launch_custom_kvm(
                &docker,
                &vm,
                &LaunchOpts {
                    timeout_ms: 2000,
                    force: true,
                    ..Default::default()
                },
                true,
                &AtomicBool::new(false),
                &AgentClient::new(rpc.clone(), None),
            )
            .await;
        assert_eq!(res["ok"], false);
        assert_eq!(res["reason"], expected_reason);
        if !err_msg.is_empty() {
            assert_eq!(res["error"], err_msg);
        } else {
            assert!(!res["error"].as_str().unwrap_or("").is_empty());
        }
        assert_eq!(rpc.ops(), vec!["status", "sync_file", "restart_crag"]);
        assert_eq!(health.hits.load(AtomicOrd::SeqCst), 0);
    }
}

#[tokio::test(start_paused = true)]
async fn spec_34_old_pid_stuck_times_out_within_capped_5s_budget() {
    let tmp = TempDirGuard::new("s34");
    let vm_id = "vm-s34";
    let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
    let health = start_ready_health(&sock);
    let hooks = Arc::new(FlexHooks::default());
    let rpc = ScriptedRpc::new(hooks.events.clone(), |op, _, id, _, _| match op {
        "status" => (reply_ok(id, JsObject::new().with("crag_pid", 4242)), 0),
        "sync_file" => (reply_ok(id, JsObject::new()), 0),
        "restart_crag" => (
            reply_ok(id, JsObject::new().with("signaled", true).with("pid", 4242)),
            0,
        ),
        other => panic!("unexpected op: {other}"),
    });
    let sup = KernelSupervisor::new(
        tmp.path().to_path_buf(),
        SlotEnv::default(),
        dummy_docker_hosts(tmp.path()),
        hooks,
    );
    let vm = custom_vm(vm_id, &run_dir, &sock, None);
    let docker = sup.docker.docker_for(&vm).await.unwrap();
    let t0 = Instant::now();
    let res = sup
        .launch_custom_kvm(
            &docker,
            &vm,
            &LaunchOpts {
                timeout_ms: 120_000,
                force: true,
                ..Default::default()
            },
            true,
            &AtomicBool::new(false),
            &AgentClient::new(rpc, None),
        )
        .await;
    let elapsed = t0.elapsed();
    assert_eq!(res["ok"], false);
    assert_eq!(res["reason"], "crag_restart_timeout");
    assert!(res["error"].as_str().unwrap_or("").contains("4242"));
    assert!(
        elapsed >= Duration::from_secs(5) && elapsed < Duration::from_secs(7),
        "expected ~5s capped transition wait, got {elapsed:?}"
    );
    assert_eq!(health.hits.load(AtomicOrd::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn spec_35_transition_poll_retries_transient_agent_errors() {
    let tmp = TempDirGuard::new("s35");
    let vm_id = "vm-s35";
    let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
    let _health = start_ready_health(&sock);
    let hooks = Arc::new(FlexHooks::default());
    let restarted = Arc::new(AtomicBool::new(false));
    let r_bg = restarted.clone();
    let post_polls = Arc::new(AtomicUsize::new(0));
    let pp_bg = post_polls.clone();
    let rpc = ScriptedRpc::new(hooks.events.clone(), move |op, _, id, _, _| match op {
        "status" => {
            if !r_bg.load(AtomicOrd::SeqCst) {
                return (reply_ok(id, JsObject::new().with("crag_pid", 4242)), 0);
            }
            match pp_bg.fetch_add(1, AtomicOrd::SeqCst) {
                0 => (reply_err(id, "agent_unreachable", "restarting"), 0),
                1 => (reply_err(id, "agent_timeout", "slow"), 0),
                2 => (reply_err(id, "agent_eof", "eof"), 0),
                3 => (reply_err(id, "agent_transport_error", "reset"), 0),
                _ => (reply_ok(id, JsObject::new().with("crag_pid", 5151)), 0),
            }
        }
        "sync_file" => (reply_ok(id, JsObject::new()), 0),
        "restart_crag" => {
            r_bg.store(true, AtomicOrd::SeqCst);
            (
                reply_ok(id, JsObject::new().with("signaled", true).with("pid", 4242)),
                0,
            )
        }
        other => panic!("unexpected op: {other}"),
    });
    let sup = KernelSupervisor::new(
        tmp.path().to_path_buf(),
        SlotEnv::default(),
        dummy_docker_hosts(tmp.path()),
        hooks,
    );
    let vm = custom_vm(vm_id, &run_dir, &sock, None);
    let docker = sup.docker.docker_for(&vm).await.unwrap();
    let res = sup
        .launch_custom_kvm(
            &docker,
            &vm,
            &LaunchOpts {
                timeout_ms: 2000,
                force: true,
                ..Default::default()
            },
            true,
            &AtomicBool::new(false),
            &AgentClient::new(rpc, None),
        )
        .await;
    assert_eq!(res["ok"], true);
    assert_eq!(post_polls.load(AtomicOrd::SeqCst), 5);
}

#[tokio::test]
async fn spec_36_transition_poll_non_retryable_error_fails_immediately() {
    for (err_code, err_msg, expected_reason) in [
        ("invalid_token", "bad auth", "invalid_token"),
        ("", "", "crag_restart_failed"),
    ] {
        let tmp = TempDirGuard::new("s36");
        let vm_id = "vm-s36";
        let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
        let health = start_ready_health(&sock);
        let hooks = Arc::new(FlexHooks::default());
        let restarted = Arc::new(AtomicBool::new(false));
        let r_bg = restarted.clone();
        let ec = err_code.to_owned();
        let em = err_msg.to_owned();
        let rpc = ScriptedRpc::new(hooks.events.clone(), move |op, _, id, _, _| match op {
            "status" => {
                if !r_bg.load(AtomicOrd::SeqCst) {
                    (reply_ok(id, JsObject::new().with("crag_pid", 4242)), 0)
                } else {
                    (reply_err(id, &ec, &em), 0)
                }
            }
            "sync_file" => (reply_ok(id, JsObject::new()), 0),
            "restart_crag" => {
                r_bg.store(true, AtomicOrd::SeqCst);
                (
                    reply_ok(id, JsObject::new().with("signaled", true).with("pid", 4242)),
                    0,
                )
            }
            other => panic!("unexpected op: {other}"),
        });
        let sup = KernelSupervisor::new(
            tmp.path().to_path_buf(),
            SlotEnv::default(),
            dummy_docker_hosts(tmp.path()),
            hooks,
        );
        let vm = custom_vm(vm_id, &run_dir, &sock, None);
        let docker = sup.docker.docker_for(&vm).await.unwrap();
        let res = sup
            .launch_custom_kvm(
                &docker,
                &vm,
                &LaunchOpts {
                    timeout_ms: 2000,
                    force: true,
                    ..Default::default()
                },
                true,
                &AtomicBool::new(false),
                &AgentClient::new(rpc.clone(), None),
            )
            .await;
        assert_eq!(res["ok"], false);
        assert_eq!(res["reason"], expected_reason);
        assert_eq!(
            rpc.ops(),
            vec!["status", "sync_file", "restart_crag", "status"]
        );
        assert_eq!(health.hits.load(AtomicOrd::SeqCst), 0);
    }
}

#[tokio::test(start_paused = true)]
async fn spec_37_transition_minimum_200ms_budget_even_past_deadline() {
    let events = Arc::new(StdMutex::new(Vec::new()));
    let rpc = ScriptedRpc::new(events, |op, _, id, _, _| {
        assert_eq!(op, "status");
        (reply_ok(id, JsObject::new().with("crag_pid", 4242)), 0)
    });
    let client = AgentClient::new(rpc.clone(), Some(1000));
    let t0 = Instant::now();
    // Deadline is already exhausted at Instant::now().
    let err = wait_crag_restart(&client, 4242.0, t0, &AtomicBool::new(false))
        .await
        .unwrap_err();
    let elapsed = t0.elapsed();
    assert_eq!(err["ok"], false);
    assert_eq!(err["reason"], "crag_restart_timeout");
    assert!(
        elapsed >= Duration::from_millis(200) && elapsed <= Duration::from_millis(350),
        "expected >=200ms minimum transition wait, got {elapsed:?}"
    );
    assert!(rpc.ops().len() >= 2);
}

// ===========================================================================
// 健康与准入错误 (Spec examples 38–48)
// ===========================================================================

#[tokio::test]
async fn spec_38_license_admission_denied_passthrough() {
    let tmp = TempDirGuard::new("s38");
    let vm_id = "vm-s38";
    let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
    write_token(tmp.path(), vm_id, TEST_TOKEN);
    let agent_sock = tmp
        .path()
        .join("vms")
        .join(vm_id)
        .join("kvm")
        .join("agent.sock");
    let agent = start_agent_unix_server(&agent_sock, |_| json!({ "ok": true, "result": {} }));
    let hooks = Arc::new(FlexHooks {
        check_license_res: StdMutex::new(json!({
            "ok": false,
            "code": "license_expired",
            "error": "CRAG seat expired",
            "seat": 7,
        })),
        ..Default::default()
    });
    let sup = KernelSupervisor::new(
        tmp.path().to_path_buf(),
        SlotEnv::default(),
        dummy_docker_hosts(tmp.path()),
        hooks.clone(),
    );
    let vm = custom_vm(vm_id, &run_dir, &sock, None);
    let res = sup
        .start(
            &vm,
            &LaunchOpts {
                timeout_ms: 2000,
                force: true,
                ..Default::default()
            },
        )
        .await;
    assert_eq!(res["ok"], false);
    assert_eq!(res["code"], "license_expired");
    assert_eq!(res["reason"], "license_expired");
    assert_eq!(res["error"], "CRAG seat expired");
    assert_eq!(res["seat"], 7);
    assert_eq!(agent.connections.load(AtomicOrd::SeqCst), 0);
    assert_eq!(hooks.publish_calls.load(AtomicOrd::SeqCst), 0);
}

#[tokio::test]
async fn spec_39_kernel_socket_path_missing() {
    let tmp = TempDirGuard::new("s39");
    let hooks = Arc::new(FlexHooks::default());
    // No project_root, no worker_run_dir, no kernel_socket => paths.socket_path is None.
    let sup = KernelSupervisor::new(
        PathBuf::new(),
        SlotEnv::default(),
        dummy_docker_hosts(tmp.path()),
        hooks.clone(),
    );
    let vm = json!({
        "id": "",
        "kernel": "crag-debian13",
        "runtime": {
            "type": "kvm",
            "accel": "kvm",
            "container": "kin-s39",
        }
    });
    let res = sup
        .start(
            &vm,
            &LaunchOpts {
                timeout_ms: 2000,
                force: true,
                ..Default::default()
            },
        )
        .await;
    assert_eq!(res["ok"], false);
    assert_eq!(res["reason"], "socket_missing");
    assert_eq!(hooks.publish_calls.load(AtomicOrd::SeqCst), 0);
}

#[tokio::test]
async fn spec_40_host_kernel_config_missing_or_not_file() {
    for mode in ["missing", "directory"] {
        let tmp = TempDirGuard::new(mode);
        let vm_id = format!("vm-s40-{mode}");
        let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), &vm_id);
        let kpath = run_dir.join("kernel.json");
        std::fs::remove_file(&kpath).unwrap();
        if mode == "directory" {
            std::fs::create_dir(&kpath).unwrap();
        }
        write_token(tmp.path(), &vm_id, TEST_TOKEN);
        let agent_sock = tmp
            .path()
            .join("vms")
            .join(&vm_id)
            .join("kvm")
            .join("agent.sock");
        let agent = start_agent_unix_server(&agent_sock, |_| json!({ "ok": true, "result": {} }));
        let hooks = Arc::new(FlexHooks::default());
        let sup = KernelSupervisor::new(
            tmp.path().to_path_buf(),
            SlotEnv::default(),
            dummy_docker_hosts(tmp.path()),
            hooks.clone(),
        );
        let vm = custom_vm(&vm_id, &run_dir, &sock, None);
        let res = sup
            .start(
                &vm,
                &LaunchOpts {
                    timeout_ms: 2000,
                    force: true,
                    ..Default::default()
                },
            )
            .await;
        assert_eq!(res["ok"], false, "mode={mode}");
        assert_eq!(res["reason"], "config_missing", "mode={mode}");
        assert_eq!(agent.connections.load(AtomicOrd::SeqCst), 0);
        assert_eq!(hooks.publish_calls.load(AtomicOrd::SeqCst), 0);
    }
}

#[tokio::test]
async fn spec_41_node_sync_run_failure() {
    let tmp = TempDirGuard::new("s41");
    let vm_id = "vm-s41";
    let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
    let docker = start_mock_docker(&tmp.path().join("docker.sock"), |cmd, _| {
        panic!("must not call agent relay after sync_run failure: {cmd:?}");
    });
    let hooks = Arc::new(FlexHooks {
        sync_run_fn: Arc::new(|_| Err("scp run dir failed".into())),
        ..Default::default()
    });
    let sup = KernelSupervisor::new(
        tmp.path().to_path_buf(),
        SlotEnv::default(),
        docker.docker_hosts(),
        hooks.clone(),
    );
    let vm = custom_vm(vm_id, &run_dir, &sock, Some("node-1"));
    let res = sup
        .start(
            &vm,
            &LaunchOpts {
                timeout_ms: 2000,
                force: true,
                ..Default::default()
            },
        )
        .await;
    assert_eq!(res["ok"], false);
    assert_eq!(res["reason"], "slot_sync_failed");
    assert_eq!(res["error"], "scp run dir failed");
    assert!(docker.exec_calls.lock().unwrap().is_empty());
    assert_eq!(hooks.publish_calls.load(AtomicOrd::SeqCst), 0);
}

#[tokio::test]
async fn spec_42_slot_container_name_missing() {
    let tmp = TempDirGuard::new("s42");
    let run_dir = tmp.path().join("run");
    std::fs::create_dir_all(&run_dir).unwrap();
    write_file(&run_dir.join("kernel.json"), default_kernel_json());
    let sock = run_dir.join("kernel.sock");
    let hooks = Arc::new(FlexHooks::default());
    let sup = KernelSupervisor::new(
        tmp.path().to_path_buf(),
        SlotEnv::default(),
        dummy_docker_hosts(tmp.path()),
        hooks.clone(),
    );
    let vm = json!({
        "id": "",
        "kernel": "crag-debian13",
        "runtime": {
            "type": "kvm",
            "accel": "kvm",
            "worker_run_dir": run_dir,
            "kernel_socket": sock,
        }
    });
    let res = sup
        .start(
            &vm,
            &LaunchOpts {
                timeout_ms: 2000,
                force: true,
                ..Default::default()
            },
        )
        .await;
    assert_eq!(res["ok"], false);
    assert_eq!(res["reason"], "container_missing");
    assert_eq!(hooks.publish_calls.load(AtomicOrd::SeqCst), 0);
}

#[tokio::test]
async fn spec_43_docker_host_unavailable() {
    for node_opt in [None, Some("node-1")] {
        let tmp = TempDirGuard::new("s43");
        let vm_id = "vm-s43";
        let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
        write_token(tmp.path(), vm_id, TEST_TOKEN);
        let agent_sock = tmp
            .path()
            .join("vms")
            .join(vm_id)
            .join("kvm")
            .join("agent.sock");
        let agent = start_agent_unix_server(&agent_sock, |_| json!({ "ok": true, "result": {} }));
        let hooks = Arc::new(FlexHooks::default());
        let sup = KernelSupervisor::new(
            tmp.path().to_path_buf(),
            SlotEnv::default(),
            Arc::new(StaticDockerHosts(Err("node docker unreachable".into()))),
            hooks.clone(),
        );
        let vm = custom_vm(vm_id, &run_dir, &sock, node_opt);
        let res = sup
            .start(
                &vm,
                &LaunchOpts {
                    timeout_ms: 2000,
                    force: true,
                    ..Default::default()
                },
            )
            .await;
        assert_eq!(res["ok"], false, "node={node_opt:?}");
        assert_eq!(res["reason"], "container_unavailable", "node={node_opt:?}");
        assert_eq!(res["error"], "node docker unreachable", "node={node_opt:?}");
        assert_eq!(agent.connections.load(AtomicOrd::SeqCst), 0);
        assert_eq!(hooks.publish_calls.load(AtomicOrd::SeqCst), 0);
    }
}

#[tokio::test]
async fn spec_44_crag_subscription_clear_failure() {
    for (code, expected_reason) in [
        ("clear_denied", "clear_denied"),
        ("", "crag_subscription_projection_failed"),
    ] {
        let tmp = TempDirGuard::new("s44");
        let vm_id = "vm-s44";
        let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
        let health = start_ready_health(&sock);
        let code_owned = code.to_owned();
        let hooks = Arc::new(FlexHooks {
            check_license_res: StdMutex::new(json!({ "ok": true, "license": null })),
            clear_fn: Arc::new(move |_| Err((code_owned.clone(), "clear failed".into()))),
            ..Default::default()
        });
        let rpc = ScriptedRpc::new(hooks.events.clone(), |op, _, id, _, _| match op {
            "status" => (reply_ok(id, JsObject::new().with("crag_running", false)), 0),
            other => panic!("must not call {other} after subscription clear failure"),
        });
        let sup = KernelSupervisor::new(
            tmp.path().to_path_buf(),
            SlotEnv::default(),
            dummy_docker_hosts(tmp.path()),
            hooks.clone(),
        );
        let vm = custom_vm(vm_id, &run_dir, &sock, None);
        let docker = sup.docker.docker_for(&vm).await.unwrap();
        let res = sup
            .launch_custom_kvm(
                &docker,
                &vm,
                &LaunchOpts {
                    timeout_ms: 2000,
                    force: false,
                    ..Default::default()
                },
                false,
                &AtomicBool::new(false),
                &AgentClient::new(rpc.clone(), None),
            )
            .await;
        assert_eq!(res["ok"], false);
        assert_eq!(res["reason"], expected_reason, "input code={code:?}");
        assert_eq!(res["error"], "clear failed");
        assert_eq!(rpc.ops(), vec!["status"]);
        assert_eq!(health.hits.load(AtomicOrd::SeqCst), 0);
    }
}

#[tokio::test(start_paused = true)]
async fn spec_45_kernel_health_timeout_includes_health_and_fallback_error() {
    for (body, expected_err) in [
        (
            r#"{"ok":false,"ready":false,"reason":"booting"}"#,
            "rust kernel health timeout",
        ),
        (
            r#"{"ok":false,"ready":false,"error":"upstream still starting"}"#,
            "upstream still starting",
        ),
    ] {
        let tmp = TempDirGuard::new("s45");
        let vm_id = "vm-s45";
        let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
        let body_owned = body.to_owned();
        let _health = start_health_server(&sock, move |_| (200, body_owned.clone(), 300));
        let hooks = Arc::new(FlexHooks::default());
        let rpc = ScriptedRpc::new(hooks.events.clone(), |op, _, id, _, _| match op {
            "status" => (reply_ok(id, JsObject::new().with("crag_running", false)), 0),
            "sync_file" => (reply_ok(id, JsObject::new()), 0),
            other => panic!("unexpected op: {other}"),
        });
        let sup = KernelSupervisor::new(
            tmp.path().to_path_buf(),
            SlotEnv::default(),
            dummy_docker_hosts(tmp.path()),
            hooks.clone(),
        );
        let vm = custom_vm(vm_id, &run_dir, &sock, None);
        let docker = sup.docker.docker_for(&vm).await.unwrap();
        let res = sup
            .launch_custom_kvm(
                &docker,
                &vm,
                &LaunchOpts {
                    timeout_ms: 2000,
                    force: false,
                    ..Default::default()
                },
                true,
                &AtomicBool::new(false),
                &AgentClient::new(rpc, None),
            )
            .await;
        assert_eq!(res["ok"], false);
        assert_eq!(res["reason"], "health_timeout");
        assert_eq!(res["error"], expected_err);
        assert!(res["health"].is_object());
        assert_eq!(hooks.reconcile_calls.load(AtomicOrd::SeqCst), 0);
    }
}

#[tokio::test(start_paused = true)]
async fn spec_46_health_endpoint_reports_guest_error_no_reconcile() {
    let tmp = TempDirGuard::new("s46");
    let vm_id = "vm-s46";
    let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
    let _health = start_health_server(&sock, |_| {
        (
            200,
            r#"{"ok":false,"healthy":false,"error":"guest kernel exited"}"#.into(),
            300,
        )
    });
    let hooks = Arc::new(FlexHooks::default());
    let rpc = ScriptedRpc::new(hooks.events.clone(), |op, _, id, _, _| match op {
        "status" => (reply_ok(id, JsObject::new().with("crag_running", false)), 0),
        "sync_file" => (reply_ok(id, JsObject::new()), 0),
        other => panic!("unexpected op: {other}"),
    });
    let sup = KernelSupervisor::new(
        tmp.path().to_path_buf(),
        SlotEnv::default(),
        dummy_docker_hosts(tmp.path()),
        hooks.clone(),
    );
    let vm = custom_vm(vm_id, &run_dir, &sock, None);
    let docker = sup.docker.docker_for(&vm).await.unwrap();
    let res = sup
        .launch_custom_kvm(
            &docker,
            &vm,
            &LaunchOpts {
                timeout_ms: 2000,
                force: false,
                ..Default::default()
            },
            true,
            &AtomicBool::new(false),
            &AgentClient::new(rpc, None),
        )
        .await;
    assert_eq!(res["ok"], false);
    assert_eq!(res["reason"], "health_timeout");
    assert_eq!(res["error"], "guest kernel exited");
    assert!(res.get("reconcile").is_none());
    assert_eq!(hooks.reconcile_calls.load(AtomicOrd::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn spec_47_missing_credential_disallowed_times_out() {
    let tmp = TempDirGuard::new("s47");
    let vm_id = "vm-s47";
    let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
    // Process is up with cli_pid, but ready=false (missing credential).
    let _health = start_health_server(&sock, |_| {
        (
            200,
            r#"{"ok":true,"ready":false,"healthy":true,"cli_pid":1234,"error":"missing credential"}"#
                .into(),
            300,
        )
    });
    let hooks = Arc::new(FlexHooks::default());
    let rpc = ScriptedRpc::new(hooks.events.clone(), |op, _, id, _, _| match op {
        "status" => (reply_ok(id, JsObject::new().with("crag_running", false)), 0),
        "sync_file" => (reply_ok(id, JsObject::new()), 0),
        other => panic!("unexpected op: {other}"),
    });
    let sup = KernelSupervisor::new(
        tmp.path().to_path_buf(),
        SlotEnv::default(),
        dummy_docker_hosts(tmp.path()),
        hooks.clone(),
    );
    let vm = custom_vm(vm_id, &run_dir, &sock, None);
    let docker = sup.docker.docker_for(&vm).await.unwrap();
    let res = sup
        .launch_custom_kvm(
            &docker,
            &vm,
            &LaunchOpts {
                timeout_ms: 2000,
                allow_missing_credential: false,
                force: false,
                ..Default::default()
            },
            true,
            &AtomicBool::new(false),
            &AgentClient::new(rpc, None),
        )
        .await;
    assert_eq!(res["ok"], false);
    assert_eq!(res["reason"], "health_timeout");
    assert_eq!(hooks.reconcile_calls.load(AtomicOrd::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn spec_48_missing_credential_allowed_with_valid_process_rules() {
    // Positive relaxations: cli_pid > 0, v2_process_pool, headless_bridge transport, headless_bridge caps.
    for (label, body) in [
        (
            "cli_pid",
            r#"{"ok":true,"ready":false,"healthy":true,"cli_pid":1234}"#,
        ),
        (
            "v2_process_pool",
            r#"{"ok":true,"ready":false,"healthy":true,"cli_pid":0,"execution_mode":"v2_process_pool"}"#,
        ),
        (
            "headless_bridge_transport",
            r#"{"ok":true,"ready":false,"healthy":true,"cli_pid":0,"transport":"headless_bridge"}"#,
        ),
        (
            "headless_bridge_caps",
            r#"{"ok":true,"ready":false,"healthy":true,"cli_pid":0,"capabilities":["headless_claude_bridge_v1"]}"#,
        ),
    ] {
        let tmp = TempDirGuard::new(label);
        let vm_id = format!("vm-s48-{label}");
        let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), &vm_id);
        let body_owned = body.to_owned();
        let _health = start_health_server(&sock, move |_| (200, body_owned.clone(), 0));
        let hooks = Arc::new(FlexHooks::default());
        let rpc = ScriptedRpc::new(hooks.events.clone(), |op, _, id, _, _| match op {
            "status" => (reply_ok(id, JsObject::new().with("crag_running", false)), 0),
            "sync_file" => (reply_ok(id, JsObject::new()), 0),
            other => panic!("unexpected op: {other}"),
        });
        let sup = KernelSupervisor::new(
            tmp.path().to_path_buf(),
            SlotEnv::default(),
            dummy_docker_hosts(tmp.path()),
            hooks.clone(),
        );
        let vm = custom_vm(&vm_id, &run_dir, &sock, None);
        let docker = sup.docker.docker_for(&vm).await.unwrap();
        let res = sup
            .launch_custom_kvm(
                &docker,
                &vm,
                &LaunchOpts {
                    timeout_ms: 2000,
                    allow_missing_credential: true,
                    force: false,
                    ..Default::default()
                },
                true,
                &AtomicBool::new(false),
                &AgentClient::new(rpc, None),
            )
            .await;
        assert_eq!(res["ok"], true, "case {label}: {res}");
        assert_eq!(hooks.reconcile_calls.load(AtomicOrd::SeqCst), 1);
    }

    // Negative cases: process not up OR healthy=false must NOT be treated as ready.
    assert!(!runtime_ready(
        &json!({ "ok": false, "cli_pid": 1234 }),
        true
    ));
    assert!(!runtime_ready(
        &json!({ "ok": true, "healthy": false, "cli_pid": 1234, "execution_mode": "v2_process_pool" }),
        true
    ));
}

// ===========================================================================
// 既有模式回归 (Spec examples 49–51)
// ===========================================================================

#[tokio::test]
async fn spec_49_legacy_9p_kvm_does_not_enter_agent_path() {
    let tmp = TempDirGuard::new("s49");
    let vm_id = "vm-s49";
    let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
    write_token(tmp.path(), vm_id, TEST_TOKEN);
    let decoy_sock = tmp
        .path()
        .join("vms")
        .join(vm_id)
        .join("kvm")
        .join("agent.sock");
    let decoy_agent = start_agent_unix_server(
        &decoy_sock,
        |_| json!({ "ok": false, "error": "legacy_kvm_must_not_call_agent" }),
    );
    let _health = start_ready_health(&sock);
    let docker = start_mock_docker(&tmp.path().join("docker.sock"), |cmd, _| {
        let joined = cmd.join(" ");
        if joined.contains("kin-retire:ran") {
            return (0, "kin-retire:ran\n{\"ok\":true}\n".into(), String::new());
        }
        (0, String::new(), String::new())
    });
    let hooks = Arc::new(FlexHooks {
        apparmor: Some("print('apparmor_ok')".into()),
        ..Default::default()
    });
    let sup = KernelSupervisor::new(
        tmp.path().to_path_buf(),
        SlotEnv::default(),
        docker.docker_hosts(),
        hooks.clone(),
    );
    let vm = json!({
        "id": vm_id,
        "kernel": "ubuntu-24.04",
        "runtime": {
            "type": "kvm",
            "accel": "kvm",
            "container": format!("kin-{vm_id}"),
            "worker_run_dir": run_dir,
            "kernel_socket": sock,
        }
    });
    let res = sup
        .start(
            &vm,
            &LaunchOpts {
                timeout_ms: 2000,
                force: true,
                ..Default::default()
            },
        )
        .await;
    assert_eq!(res["ok"], true, "{res}");
    assert_eq!(decoy_agent.connections.load(AtomicOrd::SeqCst), 0);
    assert_eq!(hooks.publish_calls.load(AtomicOrd::SeqCst), 1);
    let execs = docker.exec_calls.lock().unwrap();
    assert!(
        execs
            .iter()
            .any(|c| c.cmd.join(" ").contains("apparmor_ok"))
    );
    assert!(
        execs.iter().any(|c| c.cmd.join(" ").contains("systemctl")
            && c.cmd.join(" ").contains("kin-kernel.service"))
    );
}

#[tokio::test]
async fn spec_50_docker_slot_does_not_enter_agent_path() {
    let tmp = TempDirGuard::new("s50");
    let vm_id = "vm-s50";
    let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
    write_token(tmp.path(), vm_id, TEST_TOKEN);
    let decoy_sock = tmp
        .path()
        .join("vms")
        .join(vm_id)
        .join("kvm")
        .join("agent.sock");
    let decoy_agent = start_agent_unix_server(
        &decoy_sock,
        |_| json!({ "ok": false, "error": "docker_slot_must_not_call_agent" }),
    );
    let health_holder: Arc<StdMutex<Option<MockHealthServer>>> = Arc::new(StdMutex::new(None));
    let hh_bg = health_holder.clone();
    let sock_bg = sock.clone();
    let docker = start_mock_docker(&tmp.path().join("docker.sock"), move |cmd, _| {
        let joined = cmd.join(" ");
        if joined.contains("kin-retire:ran") {
            return (0, "kin-retire:ran\n{\"ok\":true}\n".into(), String::new());
        }
        if joined.contains("--gateway-worker") {
            *hh_bg.lock().unwrap() = Some(start_ready_health(&sock_bg));
        }
        (0, String::new(), String::new())
    });
    let hooks = Arc::new(FlexHooks::default());
    let sup = KernelSupervisor::new(
        tmp.path().to_path_buf(),
        SlotEnv::default(),
        docker.docker_hosts(),
        hooks.clone(),
    );
    // Docker runtime even with a crag-debian13 kernel field must stay on Docker launch path.
    let vm = json!({
        "id": vm_id,
        "kernel": "crag-debian13",
        "runtime": {
            "type": "docker",
            "container": format!("kin-{vm_id}"),
            "worker_run_dir": run_dir,
            "kernel_socket": sock,
        }
    });
    let res = sup
        .start(
            &vm,
            &LaunchOpts {
                timeout_ms: 2000,
                force: true,
                ..Default::default()
            },
        )
        .await;
    assert_eq!(res["ok"], true, "{res}");
    assert_eq!(decoy_agent.connections.load(AtomicOrd::SeqCst), 0);
    let execs = docker.exec_calls.lock().unwrap();
    assert!(!execs.iter().any(|c| is_relay_exec(&c.cmd)));
    assert!(
        execs
            .iter()
            .any(|c| c.detached && c.cmd.join(" ").contains("--gateway-worker"))
    );
}

#[tokio::test]
async fn spec_51_custom_kvm_mode_identification() {
    let default_env = SlotEnv::default();
    let explicit_env = SlotEnv::empty().with("KIN_KVM_MODE", "custom-erofs");

    let crag_debian_kvm = from_serde(&json!({
        "id": "vm-crag-d13",
        "kernel": "crag-debian13",
        "runtime": { "type": "kvm" }
    }));
    let explicit_custom_kvm = from_serde(&json!({
        "id": "vm-explicit",
        "kernel": "ubuntu-24.04",
        "runtime": { "type": "kvm" }
    }));
    let legacy_kvm = from_serde(&json!({
        "id": "vm-legacy",
        "kernel": "ubuntu-24.04",
        "runtime": { "type": "kvm" }
    }));
    let docker_with_crag_name = from_serde(&json!({
        "id": "vm-docker",
        "kernel": "crag-debian13",
        "runtime": { "type": "docker" }
    }));

    let enters_agent = |vm: &JsValue, env: &SlotEnv| {
        vm2_slot::kind::is_kvm_runtime(vm)
            && vm2_slot::kind::is_custom_kvm_mode(vm, &ModeOpts::default(), env)
    };

    assert!(enters_agent(&crag_debian_kvm, &default_env));
    assert!(enters_agent(&explicit_custom_kvm, &explicit_env));
    assert!(!enters_agent(&legacy_kvm, &default_env));
    assert!(!enters_agent(&docker_with_crag_name, &default_env));
    assert!(!enters_agent(&docker_with_crag_name, &explicit_env));

    // Also verify end-to-end routing for explicit custom-erofs runtime mode KVM:
    let tmp = TempDirGuard::new("s51");
    let vm_id = "vm-s51-explicit";
    let (run_dir, _home, sock) = setup_slot_dirs(tmp.path(), vm_id);
    write_token(tmp.path(), vm_id, TEST_TOKEN);
    let _health = start_ready_health(&sock);
    let agent_sock = tmp
        .path()
        .join("vms")
        .join(vm_id)
        .join("kvm")
        .join("agent.sock");
    let agent = start_agent_unix_server(&agent_sock, |req| match req["op"].as_str() {
        Some("status") => json!({ "ok": true, "result": { "crag_running": false } }),
        Some("sync_file") => json!({ "ok": true, "result": {} }),
        other => panic!("unexpected op: {other:?}"),
    });
    let sup = KernelSupervisor::new(
        tmp.path().to_path_buf(),
        explicit_env,
        dummy_docker_hosts(tmp.path()),
        Arc::new(FlexHooks::default()),
    );
    let vm = json!({
        "id": vm_id,
        "kernel": "ubuntu-24.04",
        "runtime": {
            "type": "kvm",
            "accel": "kvm",
            "container": format!("kin-{vm_id}"),
            "worker_run_dir": run_dir,
            "kernel_socket": sock,
        }
    });
    let res = sup
        .start(
            &vm,
            &LaunchOpts {
                timeout_ms: 2000,
                force: false,
                ..Default::default()
            },
        )
        .await;
    assert_eq!(res["ok"], true, "{res}");
    assert!(agent.connections.load(AtomicOrd::SeqCst) >= 2);
}
