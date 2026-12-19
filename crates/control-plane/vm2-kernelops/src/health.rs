//! The slot kernel's authenticated health over its Unix socket.
//!
//! Node: `transport/go-worker-client.mjs` `workerPaths` (:91), `readInternalToken` (:105),
//! `workerRequest` (:126, `GET` with both token headers), `workerHealth` (:2665);
//! `transport/rust-kernel-client.mjs` `rustKernelPaths` (:44), `withRustKernelExec` (:55),
//! `withCragCredential` (:1026), `rustKernelHealth` (:1035), `rustKernelReachable` (:1093);
//! `vm/slot-runtime.mjs` `slotExec` (:364).
//!
//! The answer is Node's object: `{ ok, status, ...body }` (transport metadata
//! `internalTokenAuthenticated` is client-owned), `source` with `go-worker` → `rust-kernel`,
//! and a CRAG v2 kernel's `credential` summary filled from the slot's credential file when the
//! kernel did not report one. A transport failure is `{ ok: false, status: 0, error, code }`
//! (`code` = the libuv errno name, `worker_timeout`, `worker_socket_missing`, ...).

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::net::UnixStream;

const MAX_HEALTH_BYTES: usize = 1024 * 1024;

/// `slotExec(projectRoot, vm)` + `runRoot` — the fields the kernel paths read.
#[derive(Clone, Debug, Default)]
pub struct KernelExec {
    pub project_root: PathBuf,
    pub vm: Value,
    /// `exec.runRoot` (`KIN_SLOT_RUN_ROOT` for the inventory; empty elsewhere).
    pub run_root: String,
}

impl KernelExec {
    pub fn new(project_root: &Path, vm: &Value) -> Self {
        Self {
            project_root: project_root.to_path_buf(),
            vm: vm.clone(),
            run_root: String::new(),
        }
    }

    fn vm_id(&self) -> &str {
        self.vm.get("id").and_then(Value::as_str).unwrap_or("")
    }

    /// `exec.homeDir` = `<project>/vms/<id>/cli-home`.
    pub fn home_dir(&self) -> Option<PathBuf> {
        let id = self.vm_id();
        (!id.is_empty()).then(|| self.project_root.join("vms").join(id).join("cli-home"))
    }

    fn runtime_str(&self, key: &str) -> Option<String> {
        self.vm
            .get("runtime")
            .and_then(|r| r.get(key))
            .filter(|v| truthy(Some(v)))
            .map(js_string)
    }
}

/// `rustKernelPaths(exec)`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KernelPaths {
    pub run_dir: Option<PathBuf>,
    pub socket_path: Option<PathBuf>,
    pub token_path: Option<PathBuf>,
    pub config_path: Option<PathBuf>,
}

/// `rustKernelPaths(exec)` over `workerPaths(exec)`.
pub fn kernel_paths(exec: &KernelExec) -> KernelPaths {
    let id = exec.vm_id();
    let run_dir = if !exec.run_root.is_empty() && !id.is_empty() {
        Some(Path::new(&exec.run_root).join(id))
    } else if let Some(d) = exec.runtime_str("worker_run_dir") {
        Some(PathBuf::from(d))
    } else {
        exec.home_dir()
            .and_then(|h| h.parent().map(|p| p.join("run")))
    };
    let socket_path = exec
        .runtime_str("kernel_socket")
        .map(PathBuf::from)
        .or_else(|| run_dir.as_ref().map(|d| d.join("kernel.sock")));
    let token_path = exec
        .runtime_str("worker_token_file")
        .map(PathBuf::from)
        .or_else(|| run_dir.as_ref().map(|d| d.join("internal.token")));
    let config_path = run_dir.as_ref().map(|d| d.join("kernel.json"));
    KernelPaths {
        run_dir,
        socket_path,
        token_path,
        config_path,
    }
}

/// Options of `rustKernelHealth(exec, opts)`.
#[derive(Clone, Copy, Debug)]
pub struct HealthOpts {
    pub timeout: Duration,
    pub require_internal_token: bool,
}

impl Default for HealthOpts {
    fn default() -> Self {
        Self {
            timeout: Duration::from_millis(3000),
            require_internal_token: false,
        }
    }
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|x| x != 0.0 && !x.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".into(),
        other => vm2_crag::js::stringify(other),
    }
}

fn failure(code: &str, error: &str) -> Value {
    let error: String = error.chars().take(300).collect();
    json!({ "ok": false, "status": 0, "error": error, "code": code })
}

/// `readInternalToken(exec)`: the trimmed token file, `''` when unreadable. Read through
/// `tokio::fs` (the blocking pool): a panel poll probes every slot at once from async workers.
async fn read_token(path: Option<&Path>) -> String {
    let Some(p) = path else {
        return String::new();
    };
    tokio::fs::read_to_string(p)
        .await
        .map(|t| t.trim().to_string())
        .unwrap_or_default()
}

/// Node's `error.message` for a socket that cannot be reached.
fn connect_message(err: &std::io::Error, socket: &Path) -> (String, String) {
    let code = vm2_slot::docker_engine::errno_name(err).to_string();
    let verb = "connect";
    (code.clone(), format!("{verb} {code} {}", socket.display()))
}

/// `workerRequest(exec, { requestPath: '/internal/health', ... })` + read + parse.
async fn health_request(
    socket: &Path,
    token: &str,
    timeout: Duration,
) -> Result<(u16, Vec<u8>), (String, String)> {
    let fut = async {
        let stream = UnixStream::connect(socket)
            .await
            .map_err(|e| connect_message(&e, socket))?;
        let (mut sender, conn) = http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|e| ("ECONNRESET".to_string(), e.to_string()))?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let mut req = http::Request::builder()
            .method("GET")
            .uri("/internal/health")
            .header("host", "localhost")
            .header("connection", "keep-alive");
        if !token.is_empty() {
            req = req
                .header("x-kin-internal-token", token)
                .header("x-internal-token", token);
        }
        let req = req
            .body(Full::new(Bytes::new()))
            .map_err(|e| ("worker_transport_error".to_string(), e.to_string()))?;
        let res = sender
            .send_request(req)
            .await
            .map_err(|e| ("ECONNRESET".to_string(), e.to_string()))?;
        let status = res.status().as_u16();
        let mut body = res.into_body();
        let mut out = Vec::new();
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|e| ("ECONNRESET".to_string(), e.to_string()))?;
            if let Some(d) = frame.data_ref() {
                out.extend_from_slice(d);
                if out.len() > MAX_HEALTH_BYTES {
                    return Err((
                        "worker_response_too_large".to_string(),
                        format!("worker response exceeds {MAX_HEALTH_BYTES} bytes"),
                    ));
                }
            }
        }
        Ok((status, out))
    };
    match tokio::time::timeout(timeout, fut).await {
        Ok(r) => r,
        Err(_) => Err((
            "worker_timeout".to_string(),
            format!("slot worker timeout after {}ms", timeout.as_millis()),
        )),
    }
}

/// `parseWorkerJson(buffer)` for the health body (a non-object answer spreads nothing).
fn parse_body(bytes: &[u8]) -> Value {
    let text = String::from_utf8_lossy(bytes);
    vm2_crag::js::parse(&text).unwrap_or_else(|| {
        let t: String = text.chars().take(400).collect();
        json!({ "type": "error", "error": { "type": "worker_error", "code": "worker_invalid_json", "message": t } })
    })
}

/// `workerHealth(withRustKernelExec(exec), opts)`.
pub async fn worker_health(exec: &KernelExec, opts: HealthOpts) -> Value {
    let paths = kernel_paths(exec);
    let Some(socket) = paths.socket_path.clone() else {
        return failure(
            "worker_socket_missing",
            "slot worker socket is not configured",
        );
    };
    let token = read_token(paths.token_path.as_deref()).await;
    if opts.require_internal_token && token.is_empty() {
        return failure(
            "worker_token_missing",
            "slot worker internal token is not configured",
        );
    }
    let (status, bytes) = match health_request(&socket, &token, opts.timeout).await {
        Ok(r) => r,
        Err((code, message)) => return failure(&code, &message),
    };
    let body = parse_body(&bytes);
    let ok = status == 200 && body.get("ok") == Some(&Value::Bool(true));
    // `{ ok, status, ...body }`: body keys override, in the body's order after ok/status.
    let mut h = Map::new();
    h.insert("ok".into(), Value::Bool(ok));
    h.insert("status".into(), json!(status));
    if let Value::Object(b) = &body {
        for (k, v) in b {
            h.insert(k.clone(), v.clone());
        }
    }
    h.remove("internalTokenAuthenticated");
    if opts.require_internal_token {
        h.insert("ok".into(), Value::Bool(ok));
        h.insert("status".into(), json!(status));
        let effective = body.get("effective_config");
        let variant = h.get("runtime_variant");
        let crag = variant.and_then(Value::as_str) == Some("crag-v2")
            || ((variant.is_none() || variant == Some(&Value::Null))
                && h.get("dataplane").and_then(Value::as_str) == Some("crag")
                && h.get("kernel_version").and_then(Value::as_str) == Some("v2"));
        if (ok || status == 503) && crag && effective.is_some_and(Value::is_object) {
            h.insert("internalTokenAuthenticated".into(), Value::Bool(true));
        }
    }
    Value::Object(h)
}

/// `withCragCredential(exec, health)`.
pub fn with_crag_credential(exec: &KernelExec, health: Value, now_ms: f64) -> Value {
    let Value::Object(mut h) = health else {
        return health;
    };
    if truthy(h.get("credential")) {
        return Value::Object(h);
    }
    let native = h.get("runtime_variant").and_then(Value::as_str) == Some("crag-v2")
        || (h.get("dataplane").and_then(Value::as_str) == Some("crag")
            && h.get("kernel_version").and_then(Value::as_str) == Some("v2"));
    if !native {
        return Value::Object(h);
    }
    let Some(home) = exec.home_dir() else {
        return Value::Object(h);
    };
    let Some(file) = vm2_oauth::credfile::read_worker_credential_file(&home) else {
        return Value::Object(h);
    };
    h.insert(
        "credential".into(),
        vm2_oauth::revocation::credential_summary(&file, now_ms),
    );
    Value::Object(h)
}

/// `rustKernelHealth(exec, opts)`.
pub async fn rust_kernel_health(exec: &KernelExec, opts: HealthOpts, now_ms: f64) -> Value {
    let mut health = worker_health(exec, opts).await;
    if let Some(src) = health.get("source").filter(|v| truthy(Some(v))) {
        let s = js_string(src).replace("go-worker", "rust-kernel");
        health["source"] = Value::String(s);
    }
    // The credential summary reads the slot's cli-home file: off the async workers.
    let exec = exec.clone();
    let fallback = health.clone();
    tokio::task::spawn_blocking(move || with_crag_credential(&exec, health, now_ms))
        .await
        .unwrap_or(fallback)
}

fn num(v: Option<&Value>) -> f64 {
    match v {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                0.0
            } else {
                t.parse().unwrap_or(f64::NAN)
            }
        }
        Some(_) => f64::NAN,
    }
}

/// `rustKernelProcessUp(health)`.
pub fn process_up(h: &Value) -> bool {
    if h.is_null() {
        return false;
    }
    truthy(h.get("ok"))
        || num(h.get("status")) == 200.0
        || h.get("engine").and_then(Value::as_str) == Some("rust")
        || truthy(h.get("worker_version"))
}

/// `rustKernelCliReady(health)`.
pub fn cli_ready(h: &Value) -> bool {
    if h.get("ready") == Some(&Value::Bool(false))
        || h.get("license_valid") == Some(&Value::Bool(false))
    {
        return false;
    }
    match h.get("ready_slots") {
        None | Some(Value::Null) => true,
        v => {
            let n = num(v);
            n.is_finite() && n > 0.0
        }
    }
}

/// `rustKernelReachable(health)`.
pub fn reachable(h: &Value) -> bool {
    process_up(h)
        && h.get("healthy") != Some(&Value::Bool(false))
        && h.get("recovering") != Some(&Value::Bool(true))
        && cli_ready(h)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn kernel_health_reads_the_token_file_and_merges_the_worker_body() {
        let run = std::env::temp_dir().join(format!("kh-{}-{}", std::process::id(), line!()));
        std::fs::create_dir_all(&run).unwrap();
        let (sock, token) = (run.join("kernel.sock"), run.join("internal.token"));
        let _ = std::fs::remove_file(&sock);
        std::fs::write(&token, "  tok-test-1  \n").unwrap();
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = s.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_lowercase();
            let body = r#"{"ok":true,"source":"go-worker","dataplane":"crag"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            s.write_all(resp.as_bytes()).await.unwrap();
            req
        });
        let vm = json!({ "id": "vm-kh", "runtime": {
            "kernel_socket": sock.to_string_lossy(),
            "worker_token_file": token.to_string_lossy(),
        }});
        let exec = KernelExec::new(&run, &vm);
        let opts = HealthOpts {
            require_internal_token: true,
            ..HealthOpts::default()
        };
        let h = rust_kernel_health(&exec, opts, 0.0).await;
        assert_eq!(h["ok"], true, "{h}");
        let req = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("the worker was asked")
            .unwrap();
        assert!(
            req.contains("x-kin-internal-token: tok-test-1\r\n"),
            "{req}"
        );
        assert_eq!(h["ok"], true, "{h}");
        assert_eq!(h["source"], "rust-kernel", "{h}");
        // Not a crag-v2 kernel: no credential summary is attached.
        assert!(h.get("credential").is_none(), "{h}");
        // A missing token file fails closed when the token is required.
        std::fs::remove_file(&token).unwrap();
        let h = rust_kernel_health(&exec, opts, 0.0).await;
        assert_eq!(h["code"], "worker_token_missing", "{h}");
        let _ = std::fs::remove_dir_all(&run);
    }
}
