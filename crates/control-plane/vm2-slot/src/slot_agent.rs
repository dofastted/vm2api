use std::future::Future;
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine as _;
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::UnixStream;

use crate::docker_engine::{DockerConnector, Engine, ExecSpec};
use crate::jscompat_local::json::{self as jsjson, JsObject, JsValue, js_trim};
use crate::slot_exec::slot_exec_container;

pub use crate::protocols::{
    AGENT_DEFAULT_TIMEOUT_MS, AGENT_MAX_CONTENT_BYTES, AGENT_MAX_LINE_BYTES,
};

pub const SYNC_TARGETS: [&str; 5] = [
    "credentials",
    "kernel_config",
    "worker_config",
    "managed_preset",
    "claude_profile",
];
pub const DEFAULT_SLOT_SYNC_TARGETS: [&str; 4] = [
    "kernel_config",
    "worker_config",
    "credentials",
    "managed_preset",
];
pub const PRESET_TZ_TIMEOUT_MS: u64 = 5_000;
pub const MAX_LOCALTIME_BYTES: usize = 64 * 1024;

pub const REMOTE_AGENT_RELAY: &str = r#"
import json, os, socket, sys, time
req = json.loads(sys.stdin.read())
with open('/slot/kvm/.agent-token') as f:
    token = f.read().strip().lower()
deadline = time.time() + float(req['timeout'])
line = json.dumps({'id': req['id'], 'token': token, 'op': req['op'], 'params': req['params']}) + '\n'
s = socket.socket(socket.AF_UNIX)
s.settimeout(max(0.1, deadline - time.time()))
s.connect(os.environ.get('KIN_KVM_AGENT_SOCK') or '/slot/kvm/agent.sock')
s.sendall(line.encode())
buf = b''
while time.time() < deadline:
    s.settimeout(max(0.1, deadline - time.time()))
    chunk = s.recv(65536)
    if not chunk:
        break
    buf += chunk
    while b'\n' in buf:
        raw, buf = buf.split(b'\n', 1)
        try:
            reply = json.loads(raw)
        except ValueError:
            continue
        if isinstance(reply, dict) and reply.get('id') == req['id']:
            sys.stdout.write(json.dumps(reply))
            sys.exit(0)
sys.exit(3)
"#;

fn is_hex64(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[derive(Clone, Debug, PartialEq)]
pub struct AgentReply(pub JsObject);

impl AgentReply {
    fn fail(id: Option<&str>, error: &str, message: impl Into<String>) -> Self {
        let mut o = JsObject::new().with("ok", false);
        if let Some(id) = id {
            o.set("id", id);
        }
        o.set("error", error);
        o.set("message", message.into());
        Self(o)
    }

    pub fn ok(&self) -> bool {
        self.0.get("ok") == Some(&JsValue::Bool(true))
    }

    pub fn error(&self) -> String {
        match self.0.get("error") {
            Some(e) if !self.ok() => e.to_js_string(),
            _ => String::new(),
        }
    }

    pub fn message(&self) -> String {
        self.0
            .get("message")
            .map(JsValue::to_js_string)
            .unwrap_or_default()
    }

    pub fn result(&self) -> Option<&JsValue> {
        self.0.get("result")
    }

    pub fn to_js(&self) -> JsValue {
        JsValue::Object(self.0.clone())
    }
}

pub trait AgentRpc: Send + Sync {
    fn call(
        &self,
        op: &str,
        params: &JsObject,
        id: &str,
        timeout_ms: u64,
    ) -> impl Future<Output = AgentReply> + Send;
}

pub fn new_request_id() -> String {
    let mut b = crate::util::random_bytes(16).unwrap_or_else(|_| {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        n.to_le_bytes().to_vec()
    });
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = hex::encode(&b);
    format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

fn build_agent_request_line(
    token: &str,
    op: &str,
    params: &JsObject,
    id: &str,
) -> Result<(String, Vec<u8>), AgentReply> {
    let token = js_trim(token).to_lowercase();
    let op = js_trim(op).to_string();
    let id = js_trim(id).to_string();
    if !is_hex64(&token) {
        return Err(AgentReply::fail(
            Some(&id),
            "invalid_token",
            "token must be 64 lowercase hex chars",
        ));
    }
    if op.is_empty() || id.is_empty() {
        return Err(AgentReply::fail(
            Some(&id),
            "invalid_request",
            "op and id are required",
        ));
    }
    let req = JsObject::new()
        .with("id", id.clone())
        .with("token", token)
        .with("op", op)
        .with("params", params.clone());
    let line = format!("{}\n", jsjson::stringify(&JsValue::Object(req)));
    if line.len() > AGENT_MAX_LINE_BYTES {
        return Err(AgentReply::fail(
            Some(&id),
            "request_too_large",
            format!(
                "RPC line exceeds {AGENT_MAX_LINE_BYTES} bytes ({})",
                line.len()
            ),
        ));
    }
    Ok((id, line.into_bytes()))
}

fn rpc_wait_duration(timeout_ms: u64) -> Duration {
    Duration::from_millis(if timeout_ms == 0 {
        AGENT_DEFAULT_TIMEOUT_MS
    } else {
        timeout_ms.max(10)
    })
}

pub async fn call_agent_rpc(
    socket_path: &str,
    token: &str,
    op: &str,
    params: &JsObject,
    id: &str,
    timeout_ms: u64,
) -> AgentReply {
    let sock = js_trim(socket_path).to_string();
    let clean_id = js_trim(id).to_string();
    if sock.is_empty() {
        return AgentReply::fail(Some(&clean_id), "invalid_socket", "socketPath is required");
    }
    let (id, line) = match build_agent_request_line(token, op, params, id) {
        Ok(v) => v,
        Err(reply) => return reply,
    };
    let op_clean = js_trim(op);
    let wait = rpc_wait_duration(timeout_ms);
    let exchange = exchange_line(&sock, line, &id);
    match tokio::time::timeout(wait, exchange).await {
        Ok(reply) => reply,
        Err(_) => AgentReply::fail(
            Some(&id),
            "agent_timeout",
            format!(
                "kin-slot-agent RPC '{op_clean}' timed out after {}ms",
                wait.as_millis()
            ),
        ),
    }
}

pub async fn call_agent_rpc_on_stream<S>(
    stream: S,
    token: &str,
    op: &str,
    params: &JsObject,
    id: &str,
    timeout_ms: u64,
) -> AgentReply
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (id, line) = match build_agent_request_line(token, op, params, id) {
        Ok(v) => v,
        Err(reply) => return reply,
    };
    let op_clean = js_trim(op);
    let wait = rpc_wait_duration(timeout_ms);
    match tokio::time::timeout(wait, exchange_line_io(stream, &line, &id)).await {
        Ok(reply) => reply,
        Err(_) => AgentReply::fail(
            Some(&id),
            "agent_timeout",
            format!(
                "kin-slot-agent RPC '{op_clean}' timed out after {}ms",
                wait.as_millis()
            ),
        ),
    }
}

async fn exchange_line(sock: &str, line: Vec<u8>, id: &str) -> AgentReply {
    let s = match UnixStream::connect(sock).await {
        Ok(s) => s,
        Err(e) => {
            let code = crate::docker_engine::errno_name(&e);
            let error = if matches!(code, "ENOENT" | "ECONNREFUSED") {
                "agent_unreachable"
            } else {
                "agent_transport_error"
            };
            return AgentReply::fail(Some(id), error, format!("connect {code} {sock}"));
        }
    };
    exchange_line_io(s, &line, id).await
}

pub async fn exchange_line_io<S>(mut s: S, line: &[u8], id: &str) -> AgentReply
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if let Err(e) = s.write_all(line).await {
        return AgentReply::fail(
            Some(id),
            "agent_transport_error",
            format!("write {}", crate::docker_engine::errno_name(&e)),
        );
    }
    let _ = s.flush().await;
    let mut rx: Vec<u8> = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let n = match s.read(&mut chunk).await {
            Ok(0) => {
                return AgentReply::fail(
                    Some(id),
                    "agent_eof",
                    "kin-slot-agent closed connection before sending response line",
                );
            }
            Ok(n) => n,
            Err(e) => {
                return AgentReply::fail(
                    Some(id),
                    "agent_transport_error",
                    format!("read {}", crate::docker_engine::errno_name(&e)),
                );
            }
        };
        if rx.len() + n > AGENT_MAX_LINE_BYTES {
            return AgentReply::fail(
                Some(id),
                "response_too_large",
                format!("kin-slot-agent response exceeded {AGENT_MAX_LINE_BYTES} bytes"),
            );
        }
        rx.extend_from_slice(&chunk[..n]);
        let Some(nl) = rx.iter().position(|b| *b == b'\n') else {
            continue;
        };
        let text = String::from_utf8_lossy(&rx[..nl]).into_owned();
        let raw_line = text.strip_suffix('\r').unwrap_or(&text);
        return reply_from_line(raw_line, id);
    }
}

pub fn reply_from_line(raw_line: &str, id: &str) -> AgentReply {
    let parsed = match jsjson::parse(raw_line) {
        Ok(v) => v,
        Err(e) => {
            return AgentReply::fail(
                Some(id),
                "invalid_response_json",
                format!("failed to parse agent response: {e}"),
            );
        }
    };
    let JsValue::Object(obj) = parsed else {
        return AgentReply::fail(
            Some(id),
            "invalid_response",
            "agent response is not an object",
        );
    };
    if obj.get("id") != Some(&JsValue::String(id.to_string())) {
        let got = match obj.get("id") {
            None => "undefined".to_string(),
            Some(v) => v.to_js_string(),
        };
        return AgentReply::fail(
            Some(id),
            "agent_id_mismatch",
            format!("response id '{got}' does not match request id '{id}'"),
        );
    }
    if obj.get("ok") == Some(&JsValue::Bool(true)) {
        let result = match obj.get("result") {
            None | Some(JsValue::Null) => JsValue::Object(JsObject::new()),
            Some(r) => r.clone(),
        };
        return AgentReply(
            JsObject::new()
                .with("ok", true)
                .with("id", id)
                .with("result", result),
        );
    }
    let error = match obj.get("error") {
        Some(e) if e.truthy() => e.to_js_string(),
        _ => "agent_error".into(),
    };
    let message = match obj.get("message") {
        Some(m) if m.truthy() => m.to_js_string(),
        _ => String::new(),
    };
    AgentReply::fail(Some(id), &error, message)
}

#[derive(Clone, Debug)]
pub struct UnixAgentRpc {
    pub socket_path: String,
    pub token: String,
}

impl AgentRpc for UnixAgentRpc {
    async fn call(&self, op: &str, params: &JsObject, id: &str, timeout_ms: u64) -> AgentReply {
        call_agent_rpc(&self.socket_path, &self.token, op, params, id, timeout_ms).await
    }
}

/// Relays RPC via `docker exec python3` so the agent token stays inside the slot container.
pub struct RemoteAgentRpc<C> {
    pub engine: Engine<C>,
    pub container: String,
}

impl<C> RemoteAgentRpc<C> {
    pub fn for_vm(engine: Engine<C>, vm: &JsValue) -> Self {
        Self {
            engine,
            container: slot_exec_container(vm),
        }
    }
}

pub fn remote_relay_argv(container: &str) -> Vec<String> {
    [
        "exec",
        "-i",
        "-u",
        "0",
        container,
        "python3",
        "-c",
        REMOTE_AGENT_RELAY,
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

pub fn remote_relay_input(id: &str, op: &str, params: &JsObject, timeout_ms: u64) -> String {
    jsjson::stringify(&JsValue::Object(
        JsObject::new()
            .with("id", id)
            .with("op", op)
            .with("params", params.clone())
            .with("timeout", timeout_ms as f64 / 1000.0),
    ))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RelayOutcome {
    Done(String),
    TimedOut,
    Failed,
}

pub fn remote_reply(op: &str, id: &str, outcome: &RelayOutcome) -> AgentReply {
    match outcome {
        RelayOutcome::Done(stdout) => match jsjson::parse(stdout) {
            Ok(JsValue::Object(o)) => AgentReply(o),
            Ok(_) => AgentReply(JsObject::new()),
            Err(_) => AgentReply::fail(
                Some(id),
                "agent_eof",
                "remote kin-slot-agent reply was not JSON",
            ),
        },
        RelayOutcome::TimedOut => AgentReply::fail(
            Some(id),
            "agent_timeout",
            format!("remote kin-slot-agent RPC '{op}' failed"),
        ),
        RelayOutcome::Failed => AgentReply::fail(
            Some(id),
            "agent_unreachable",
            format!("remote kin-slot-agent RPC '{op}' failed"),
        ),
    }
}

impl<C: DockerConnector> AgentRpc for RemoteAgentRpc<C> {
    async fn call(&self, op: &str, params: &JsObject, id: &str, timeout_ms: u64) -> AgentReply {
        let id = js_trim(id).to_string();
        let input = remote_relay_input(&id, op, params, timeout_ms);
        let spec = ExecSpec {
            cmd: remote_relay_argv(&self.container)[5..].to_vec(),
            user: "0".into(),
            env: Vec::new(),
            workdir: None,
            stdin: Some(input.into_bytes()),
        };
        let r = self
            .engine
            .exec_capture(
                &self.container,
                &spec,
                Duration::from_millis(timeout_ms + 5_000),
                4 * 1024 * 1024 - 8,
            )
            .await;
        let outcome = match r {
            Ok(out) if out.exit_code == 0 => RelayOutcome::Done(out.stdout_text()),
            Ok(out) if out.exit_code == 3 => RelayOutcome::TimedOut,
            Ok(_) => RelayOutcome::Failed,
            Err(e) if e.code == "docker_timeout" => RelayOutcome::TimedOut,
            Err(_) => RelayOutcome::Failed,
        };
        remote_reply(op, &id, &outcome)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Content {
    Bytes(Vec<u8>),
    Base64(String),
}

pub fn node_base64_decode(s: &str) -> Vec<u8> {
    let mut sextets = Vec::with_capacity(s.len());
    for b in s.bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => continue,
        };
        sextets.push(v as u32);
    }
    let mut out = Vec::with_capacity(sextets.len() * 3 / 4);
    for chunk in sextets.chunks(4) {
        let mut acc = 0u32;
        for (i, v) in chunk.iter().enumerate() {
            acc |= v << (18 - 6 * i);
        }
        let bytes = [(acc >> 16) as u8, (acc >> 8) as u8, acc as u8];
        let n = match chunk.len() {
            4 => 3,
            3 => 2,
            2 => 1,
            _ => 0,
        };
        out.extend_from_slice(&bytes[..n]);
    }
    out
}

pub fn encode_content_entry(content: &Content, sha256: Option<&str>) -> Result<JsObject, String> {
    let raw = match content {
        Content::Bytes(b) => b.clone(),
        Content::Base64(s) => node_base64_decode(s),
    };
    if raw.len() > AGENT_MAX_CONTENT_BYTES {
        return Err(format!(
            "payload exceeds {AGENT_MAX_CONTENT_BYTES} byte limit ({} bytes)",
            raw.len()
        ));
    }
    let computed = hex::encode(Sha256::digest(&raw));
    if let Some(expected) = sha256.filter(|s| !s.is_empty()) {
        let expected = js_trim(expected).to_lowercase();
        if !is_hex64(&expected) || expected != computed {
            return Err(format!(
                "payload sha256 mismatch: expected {expected}, computed {computed}"
            ));
        }
    }
    Ok(JsObject::new()
        .with(
            "content_b64",
            base64::engine::general_purpose::STANDARD.encode(&raw),
        )
        .with("sha256", computed))
}

pub fn safe_preset_name(name: &str) -> bool {
    name.strip_suffix(".json")
        .is_some_and(|stem| safe_rel_name(stem) && stem.len() <= 128)
}

pub fn safe_rel_name(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty()
        && b.len() <= 128
        && b[0].is_ascii_alphanumeric()
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishFile {
    pub rel: String,
    pub content: Content,
    pub sha256: Option<String>,
}

pub fn normalize_publish_files(files: &[PublishFile]) -> Result<JsValue, String> {
    if files.is_empty() {
        return Err("files must be a non-empty array".into());
    }
    let mut out = Vec::new();
    for f in files {
        let rel = js_trim(&f.rel).to_string();
        let reserved = matches!(
            rel.to_lowercase().as_str(),
            "sync-pending" | "managed" | "lock"
        );
        if !safe_rel_name(&rel) || reserved {
            return Err(format!("unsafe relative file name: {rel}"));
        }
        let enc = encode_content_entry(&f.content, f.sha256.as_deref())?;
        let mut o = JsObject::new().with("rel", rel);
        o.assign(&enc);
        out.push(JsValue::Object(o));
    }
    Ok(JsValue::Array(out))
}

#[derive(Clone, Debug, Default)]
pub struct CallOpts {
    pub id: Option<String>,
    pub timeout_ms: Option<u64>,
}

pub type IdSource = Box<dyn Fn() -> String + Send + Sync>;

pub struct AgentClient<R> {
    pub rpc: R,
    pub timeout_ms: u64,
    pub ids: IdSource,
}

pub type KvmSlotAgentClient<R> = AgentClient<R>;

fn invalid(error: &str, message: impl Into<String>) -> AgentReply {
    AgentReply::fail(None, error, message)
}

impl<R: AgentRpc> AgentClient<R> {
    pub fn new(rpc: R, timeout_ms: Option<u64>) -> Self {
        Self {
            rpc,
            timeout_ms: timeout_ms.unwrap_or(AGENT_DEFAULT_TIMEOUT_MS),
            ids: Box::new(new_request_id),
        }
    }

    pub async fn invoke(&self, op: &str, params: JsObject, o: &CallOpts) -> AgentReply {
        let id = o.id.clone().unwrap_or_else(|| (self.ids)());
        self.rpc
            .call(op, &params, &id, o.timeout_ms.unwrap_or(self.timeout_ms))
            .await
    }

    pub async fn sync_file(
        &self,
        target: &str,
        name: Option<&str>,
        content: &Content,
        sha256: Option<&str>,
        o: &CallOpts,
    ) -> AgentReply {
        let target = js_trim(target).to_string();
        if !SYNC_TARGETS.contains(&target.as_str()) {
            return invalid(
                "invalid_target",
                format!("unsupported sync_file target: {target}"),
            );
        }
        let mut params = JsObject::new().with("target", target.clone());
        if target == "managed_preset" {
            let clean = js_trim(name.unwrap_or("")).to_string();
            if !safe_preset_name(&clean) {
                return invalid(
                    "invalid_preset_name",
                    format!("unsafe managed_preset filename: {clean}"),
                );
            }
            params.set("name", clean);
        } else if let Some(n) = name.filter(|n| !n.is_empty()) {
            params.set("name", js_trim(n));
        }
        match encode_content_entry(content, sha256) {
            Ok(enc) => params.assign(&enc),
            Err(m) => return invalid("invalid_payload", m),
        }
        self.invoke("sync_file", params, o).await
    }

    async fn publish_op(
        &self,
        op: &str,
        scope: &str,
        files: &[PublishFile],
        o: &CallOpts,
    ) -> AgentReply {
        if !matches!(scope, "license" | "host") {
            let what = if op == "publish" {
                "publish"
            } else {
                "publish_universal"
            };
            return invalid("invalid_scope", format!("invalid {what} scope: {scope}"));
        }
        match normalize_publish_files(files) {
            Ok(files) => {
                self.invoke(
                    op,
                    JsObject::new().with("scope", scope).with("files", files),
                    o,
                )
                .await
            }
            Err(m) => invalid("invalid_payload", m),
        }
    }

    pub async fn publish(
        &self,
        scope: Option<&str>,
        files: &[PublishFile],
        o: &CallOpts,
    ) -> AgentReply {
        let scope = js_trim(scope.unwrap_or("license")).to_string();
        self.publish_op("publish", &scope, files, o).await
    }

    pub async fn publish_universal(
        &self,
        scope: Option<&str>,
        files: &[PublishFile],
        o: &CallOpts,
    ) -> AgentReply {
        let scope = js_trim(scope.filter(|s| !s.is_empty()).unwrap_or("license")).to_string();
        self.publish_op("publish_universal", &scope, files, o).await
    }

    pub async fn block(&self, scope: Option<&str>, reason: &str, o: &CallOpts) -> AgentReply {
        let scope = js_trim(scope.filter(|s| !s.is_empty()).unwrap_or("all")).to_string();
        if !matches!(scope.as_str(), "license" | "host" | "all") {
            return invalid("invalid_scope", format!("invalid block scope: {scope}"));
        }
        let mut params = JsObject::new().with("scope", scope);
        if !reason.is_empty() {
            params.set("reason", reason);
        }
        self.invoke("block", params, o).await
    }

    pub async fn clear(&self, scope: Option<&str>, o: &CallOpts) -> AgentReply {
        let scope = js_trim(scope.filter(|s| !s.is_empty()).unwrap_or("all")).to_string();
        if !matches!(scope.as_str(), "license" | "host" | "all") {
            return invalid("invalid_scope", format!("invalid clear scope: {scope}"));
        }
        self.invoke("clear", JsObject::new().with("scope", scope), o)
            .await
    }

    pub async fn status(&self, o: &CallOpts) -> AgentReply {
        self.invoke("status", JsObject::new(), o).await
    }

    pub async fn restart_crag(&self, o: &CallOpts) -> AgentReply {
        self.invoke("restart_crag", JsObject::new(), o).await
    }

    pub async fn reset_session_state(&self, o: &CallOpts) -> AgentReply {
        self.invoke("reset_session_state", JsObject::new(), o).await
    }

    pub async fn wipe_slot_credentials(&self, o: &CallOpts) -> AgentReply {
        self.invoke("wipe_slot_credentials", JsObject::new(), o)
            .await
    }

    pub async fn core_check(&self, expected_sha256: Option<&str>, o: &CallOpts) -> AgentReply {
        let mut params = JsObject::new();
        if let Some(sha) = expected_sha256.filter(|s| !s.is_empty()) {
            let clean = js_trim(sha).to_lowercase();
            if !is_hex64(&clean) {
                return invalid(
                    "invalid_sha256",
                    "expected_sha256 must be 64 lowercase hex chars",
                );
            }
            params.set("expected_sha256", clean);
        }
        self.invoke("core_check", params, o).await
    }

    pub async fn sync_preset_tz(&self, params: JsObject, o: &CallOpts) -> AgentReply {
        let o = CallOpts {
            id: o.id.clone(),
            timeout_ms: Some(o.timeout_ms.unwrap_or(PRESET_TZ_TIMEOUT_MS)),
        };
        self.invoke("sync_preset_tz", params, &o).await
    }
}

pub fn preset_tz_params(
    timezone: &str,
    preset: Option<&[u8]>,
    localtime: Option<&[u8]>,
) -> Option<JsObject> {
    let b64 = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
    let mut p = JsObject::new();
    if !timezone.is_empty() {
        p.set("timezone", timezone);
    }
    if let Some(buf) = preset.filter(|b| !b.is_empty()) {
        p.set("preset_name", "10-slot-preset.json");
        p.set("preset_b64", b64(buf));
        p.set("preset_sha256", hex::encode(Sha256::digest(buf)));
    }
    if let Some(lt) = localtime
        .filter(|b| b.len() >= 44 && b.len() <= MAX_LOCALTIME_BYTES && b.starts_with(b"TZif"))
    {
        p.set("localtime_b64", b64(lt));
        p.set("localtime_sha256", hex::encode(Sha256::digest(lt)));
    }
    (p.contains_key("timezone") || p.contains_key("localtime_b64") || p.contains_key("preset_b64"))
        .then_some(p)
}

pub async fn push_live_slot_timezone_sync(
    project_root: &Path,
    vm: &JsValue,
    env: &crate::env::SlotEnv,
    conn: &AgentConnOverrides,
    require_preset: bool,
    timeout_ms: Option<u64>,
    id: Option<String>,
) -> JsValue {
    push_live_slot_timezone_sync_with(
        project_root,
        vm,
        None,
        env,
        conn,
        require_preset,
        timeout_ms,
        id,
    )
    .await
}

#[allow(clippy::too_many_arguments)] // Node's (projectRoot, vm, syncResult, opts) + the request id
pub async fn push_live_slot_timezone_sync_with(
    project_root: &Path,
    vm: &JsValue,
    sync_result: Option<&JsObject>,
    env: &crate::env::SlotEnv,
    conn: &AgentConnOverrides,
    require_preset: bool,
    timeout_ms: Option<u64>,
    id: Option<String>,
) -> JsValue {
    use crate::kind::{ModeOpts, is_custom_kvm_mode, is_kvm_runtime, str_or_empty};
    let fail = |pairs: &[(&str, JsValue)]| {
        let mut o = JsObject::new();
        for (k, v) in pairs {
            o.set(*k, v.clone());
        }
        JsValue::Object(o)
    };
    let vm_id = str_or_empty(vm.get("id"));
    if project_root.as_os_str().is_empty() || vm_id.is_empty() {
        return fail(&[
            ("ok", false.into()),
            ("skipped", true.into()),
            ("reason", "vm_required".into()),
        ]);
    }
    if !is_kvm_runtime(vm) || !is_custom_kvm_mode(vm, &ModeOpts::default(), env) {
        return fail(&[
            ("ok", false.into()),
            ("skipped", true.into()),
            ("reason", "not_custom_kvm".into()),
        ]);
    }
    let etc = project_root
        .join("vms")
        .join(&vm_id)
        .join("kvm")
        .join("fingerprint")
        .join("system")
        .join("etc");
    let conn = resolve_slot_agent_connection(project_root, &vm_id, conn);
    if conn.socket_path.is_empty()
        || conn.token.is_empty()
        || !Path::new(&conn.socket_path).exists()
    {
        return fail(&[
            ("ok", false.into()),
            ("skipped", true.into()),
            ("reason", "agent_unavailable".into()),
        ]);
    }
    let raw_zone = [
        sync_result.and_then(|s| s.get("timezone")),
        vm.get("timezone"),
        vm.get("fingerprint").and_then(|f| f.get("timezone")),
        vm.get("machine_profile").and_then(|p| p.get("timezone")),
    ]
    .into_iter()
    .flatten()
    .find(|v| !v.is_null())
    .map(JsValue::to_js_string)
    .unwrap_or_default();
    let zone = crate::machine_profile::valid_timezone(&raw_zone);
    let from_sync = |k: &str| {
        sync_result
            .and_then(|s| s.get(k))
            .filter(|v| v.truthy())
            .map(|v| PathBuf::from(v.to_js_string()))
    };
    let preset_path = from_sync("presetPath").unwrap_or_else(|| {
        etc.join("claude-code")
            .join("managed-settings.d")
            .join("10-slot-preset.json")
    });
    let localtime_path = from_sync("localtimePath").unwrap_or_else(|| etc.join("localtime"));
    let preset = std::fs::read(preset_path).ok();
    let localtime = std::fs::read(localtime_path).ok();
    let params = preset_tz_params(&zone, preset.as_deref(), localtime.as_deref());
    if require_preset
        && !params
            .as_ref()
            .is_some_and(|p| p.contains_key("preset_b64"))
    {
        return fail(&[
            ("ok", false.into()),
            ("error", "managed_preset_missing".into()),
        ]);
    }
    let Some(params) = params else {
        return fail(&[
            ("ok", false.into()),
            ("skipped", true.into()),
            ("reason", "nothing_to_push".into()),
        ]);
    };
    let id = id.unwrap_or_else(new_request_id);
    let reply = call_agent_rpc(
        &conn.socket_path,
        &conn.token,
        "sync_preset_tz",
        &params,
        &id,
        timeout_ms.unwrap_or(PRESET_TZ_TIMEOUT_MS),
    )
    .await;
    if require_preset && reply.ok() {
        let result = reply.result();
        let confirmed = result.and_then(|r| r.get("preset_sha256")) == params.get("preset_sha256")
            && matches!(
                result.and_then(|r| r.get("updated")),
                Some(JsValue::Array(a)) if a.iter().any(|u| u.as_str() == Some("managed_preset"))
            );
        if !confirmed {
            return fail(&[
                ("ok", false.into()),
                ("error", "managed_preset_unconfirmed".into()),
            ]);
        }
    }
    reply.to_js()
}

pub fn agent_token_path(kvm_dir: &Path) -> PathBuf {
    kvm_dir.join(".agent-token")
}

pub fn read_slot_agent_token(kvm_dir: &Path) -> String {
    std::fs::read(agent_token_path(kvm_dir))
        .ok()
        .map(|b| js_trim(&String::from_utf8_lossy(&b)).to_lowercase())
        .filter(|t| is_hex64(t))
        .unwrap_or_default()
}

pub fn ensure_slot_agent_token(kvm_dir: &Path) -> std::io::Result<String> {
    std::fs::create_dir_all(kvm_dir)?;
    let path = agent_token_path(kvm_dir);
    let existing = read_slot_agent_token(kvm_dir);
    if !existing.is_empty() {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        return Ok(existing);
    }
    let token = crate::util::random_hex(32)?;
    let tmp = PathBuf::from(format!(
        "{}.tmp.{}",
        path.display(),
        crate::util::random_hex(4)?
    ));
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(format!("{token}\n").as_bytes())?;
    drop(f);
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    std::fs::rename(&tmp, &path)?;
    Ok(token)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentConnection {
    pub kvm_dir: PathBuf,
    pub socket_path: String,
    pub token: String,
}

#[derive(Clone, Debug, Default)]
pub struct AgentConnOverrides {
    pub kvm_dir: Option<PathBuf>,
    pub socket_path: Option<String>,
    /// Explicit token override is trimmed/lowercased without validation.
    pub token: Option<String>,
}

pub fn resolve_slot_agent_connection(
    project_root: &Path,
    vm_id: &str,
    o: &AgentConnOverrides,
) -> AgentConnection {
    let kvm_dir = match o.kvm_dir.clone().filter(|d| !d.as_os_str().is_empty()) {
        Some(d) => d,
        None if !project_root.as_os_str().is_empty() && !vm_id.is_empty() => {
            project_root.join("vms").join(vm_id).join("kvm")
        }
        None => PathBuf::new(),
    };
    let has_dir = !kvm_dir.as_os_str().is_empty();
    let socket_path = match o.socket_path.as_deref().filter(|s| !s.is_empty()) {
        Some(s) => js_trim(s).to_string(),
        None if has_dir => kvm_dir.join("agent.sock").display().to_string(),
        None => String::new(),
    };
    let token = match o.token.as_deref().filter(|t| !t.is_empty()) {
        Some(t) => js_trim(t).to_lowercase(),
        None if has_dir => read_slot_agent_token(&kvm_dir),
        None => String::new(),
    };
    AgentConnection {
        kvm_dir,
        socket_path,
        token,
    }
}

fn read_regular(path: &Path) -> Option<Vec<u8>> {
    let st = std::fs::metadata(path).ok()?;
    if !st.is_file() {
        return None;
    }
    std::fs::read(path).ok()
}

#[derive(Clone, Debug, PartialEq)]
pub struct SyncOutcome {
    pub ok: bool,
    pub target: Option<String>,
    pub error: Option<String>,
    pub message: Option<String>,
    pub synced: Vec<String>,
}

impl SyncOutcome {
    fn done(synced: Vec<String>) -> Self {
        Self {
            ok: true,
            target: None,
            error: None,
            message: None,
            synced,
        }
    }

    fn failed(target: &str, error: String, message: String, synced: Vec<String>) -> Self {
        Self {
            ok: false,
            target: Some(target.to_string()),
            error: Some(error),
            message: Some(message),
            synced,
        }
    }

    pub fn to_js(&self) -> JsValue {
        let mut o = JsObject::new().with("ok", self.ok);
        if let Some(t) = &self.target {
            o.set("target", t.clone());
        }
        if let Some(e) = &self.error {
            o.set("error", e.clone());
        }
        if let Some(m) = &self.message {
            o.set("message", m.clone());
        }
        o.set(
            "synced",
            JsValue::Array(self.synced.iter().cloned().map(JsValue::from).collect()),
        );
        JsValue::Object(o)
    }
}

pub async fn sync_custom_kvm_slot_files<R: AgentRpc>(
    client: &AgentClient<R>,
    slot_dir: &Path,
    targets: Option<&[&str]>,
    required: &[&str],
    timeout_ms: Option<u64>,
) -> SyncOutcome {
    let run_dir = slot_dir.join("run");
    let home_dir = slot_dir.join("cli-home");
    sync_custom_kvm_slot_files_in(
        client, slot_dir, &home_dir, &run_dir, targets, required, timeout_ms,
    )
    .await
}

pub async fn sync_custom_kvm_slot_files_in<R: AgentRpc>(
    client: &AgentClient<R>,
    slot_dir: &Path,
    home: &Path,
    run_dir: &Path,
    targets: Option<&[&str]>,
    required: &[&str],
    timeout_ms: Option<u64>,
) -> SyncOutcome {
    let preset_dir = slot_dir
        .join("kvm")
        .join("fingerprint")
        .join("system")
        .join("etc")
        .join("claude-code")
        .join("managed-settings.d");
    let o = CallOpts {
        id: None,
        timeout_ms,
    };
    let list: Vec<&str> = match targets {
        Some(t) if !t.is_empty() => t.to_vec(),
        _ => DEFAULT_SLOT_SYNC_TARGETS.to_vec(),
    };
    let mut synced: Vec<String> = Vec::new();
    for target in list {
        let (content, missing_msg) = match target {
            "kernel_config" => (
                read_regular(&run_dir.join("kernel.json")),
                "Required host kernel.json is missing or empty",
            ),
            "worker_config" => (
                read_regular(&run_dir.join("worker.json")),
                "Required host worker.json is missing or empty",
            ),
            "credentials" => (
                read_regular(&home.join(".claude").join("credentials.json"))
                    .or_else(|| read_regular(&home.join(".claude").join(".credentials.json"))),
                "Required host credentials.json is missing or empty",
            ),
            "claude_profile" => (
                read_regular(&home.join(".claude").join(".claude.json"))
                    .or_else(|| read_regular(&home.join(".claude.json"))),
                "Required host .claude.json is missing or empty",
            ),
            "managed_preset" => {
                let mut names: Vec<String> = match std::fs::symlink_metadata(&preset_dir) {
                    Ok(m) if m.is_dir() => std::fs::read_dir(&preset_dir)
                        .map(|rd| {
                            rd.filter_map(|e| e.ok())
                                .map(|e| e.file_name().to_string_lossy().into_owned())
                                .collect()
                        })
                        .unwrap_or_default(),
                    _ => Vec::new(),
                };
                names.sort();
                let mut pushed = 0;
                for name in names {
                    if !safe_preset_name(&name) {
                        continue;
                    }
                    let Some(content) =
                        read_regular(&preset_dir.join(&name)).filter(|c| !c.is_empty())
                    else {
                        continue;
                    };
                    let res = client
                        .sync_file(
                            "managed_preset",
                            Some(&name),
                            &Content::Bytes(content),
                            None,
                            &o,
                        )
                        .await;
                    if !res.ok() {
                        return SyncOutcome::failed(
                            &format!("managed_preset:{name}"),
                            res.error(),
                            res.message(),
                            synced,
                        );
                    }
                    synced.push(format!("managed_preset:{name}"));
                    pushed += 1;
                }
                if pushed == 0 && required.contains(&target) {
                    return SyncOutcome::failed(
                        target,
                        format!("{target}_missing"),
                        "Required host managed_preset files are missing or empty".into(),
                        synced,
                    );
                }
                continue;
            }
            _ => continue,
        };
        match content.filter(|c| !c.is_empty()) {
            Some(c) => {
                let res = client
                    .sync_file(target, None, &Content::Bytes(c), None, &o)
                    .await;
                if !res.ok() {
                    return SyncOutcome::failed(target, res.error(), res.message(), synced);
                }
                synced.push(target.to_string());
            }
            None if required.contains(&target) => {
                return SyncOutcome::failed(
                    target,
                    format!("{target}_missing"),
                    missing_msg.into(),
                    synced,
                );
            }
            None => {}
        }
    }
    SyncOutcome::done(synced)
}

/// Treat unreachable or older agents (`unknown_op`/`invalid_params`) as skipped, not failed.
pub fn cleanup_outcome(reply: &AgentReply, fallback_error: &str) -> JsValue {
    if reply.ok() {
        let cleared = reply
            .result()
            .and_then(|r| r.get("cleared"))
            .filter(|c| matches!(c, JsValue::Array(_)))
            .cloned()
            .unwrap_or(JsValue::Array(Vec::new()));
        return JsValue::Object(
            JsObject::new()
                .with("ok", true)
                .with("cleared", cleared)
                .with("result", reply.result().cloned().unwrap_or(JsValue::Null)),
        );
    }
    let err = reply.error();
    let skip = |reason: &str| {
        JsValue::Object(
            JsObject::new()
                .with("ok", true)
                .with("skipped", true)
                .with("reason", reason)
                .with("error", err.clone())
                .with("message", reply.message()),
        )
    };
    match err.as_str() {
        "unknown_op" | "invalid_params" => skip("agent_unsupported"),
        "agent_unreachable" => skip("agent_unreachable"),
        _ => JsValue::Object(
            JsObject::new()
                .with("ok", false)
                .with("skipped", false)
                .with(
                    "error",
                    if err.is_empty() {
                        fallback_error.to_string()
                    } else {
                        err.clone()
                    },
                )
                .with("message", reply.message()),
        ),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CustomKvmPushOutcome {
    Pushed { synced: Vec<String> },
    Skipped { reason: &'static str },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CustomKvmPushError {
    pub code: String,
    pub message: String,
}

impl std::fmt::Display for CustomKvmPushError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for CustomKvmPushError {}

pub async fn is_slot_container_running<C: DockerConnector>(
    engine: &Engine<C>,
    vm: &JsObject,
) -> bool {
    let name = vm
        .get("runtime")
        .and_then(|r| r.get("container_name"))
        .filter(|v| v.truthy())
        .map(JsValue::to_js_string)
        .or_else(|| {
            vm.get("id")
                .filter(|v| v.truthy())
                .map(|id| crate::naming::container_name(&id.to_js_string()))
        })
        .unwrap_or_default();
    if name.is_empty() {
        return false;
    }
    match engine.inspect_container(&name).await {
        Ok(Some(info)) => {
            info.get("State").and_then(|s| s.get("Running")) == Some(&JsValue::Bool(true))
        }
        Ok(None) => false,
        Err(_) => {
            vm.get("status")
                .map(JsValue::to_js_string)
                .unwrap_or_default()
                .to_lowercase()
                == "running"
        }
    }
}

/// Strips email PII and fails closed if the slot container is running while the agent is unreachable.
pub async fn push_custom_kvm_slot_credentials_with_client<R, F, Fut>(
    vm: &JsObject,
    slot_dir: &Path,
    client: &KvmSlotAgentClient<R>,
    timeout_ms: Option<u64>,
    is_running: F,
) -> Result<CustomKvmPushOutcome, CustomKvmPushError>
where
    R: AgentRpc,
    F: FnOnce() -> Fut,
    Fut: Future<Output = bool>,
{
    let home_dir = slot_dir.join("cli-home");
    let local_cred = home_dir.join(".claude").join("credentials.json");
    if !local_cred.exists() {
        return Ok(CustomKvmPushOutcome::Skipped {
            reason: "local_missing",
        });
    }
    let owner = vm2_oauth::credfile::slot_uid_gid_from_home_dir(&home_dir);
    let _ = vm2_oauth::credfile::strip_worker_credential_email(&home_dir, owner);

    let run_dir = vm
        .get("runtime")
        .and_then(|r| r.get("worker_run_dir"))
        .filter(|v| v.truthy())
        .map(|v| PathBuf::from(v.to_js_string()))
        .unwrap_or_else(|| slot_dir.join("run"));
    let has_kernel_config = run_dir.join("kernel.json").exists();
    let targets: &[&str] = if has_kernel_config {
        &["credentials", "kernel_config"]
    } else {
        &["credentials"]
    };
    let synced = sync_custom_kvm_slot_files_in(
        client,
        slot_dir,
        &home_dir,
        &run_dir,
        Some(targets),
        &["credentials"],
        Some(timeout_ms.unwrap_or(AGENT_DEFAULT_TIMEOUT_MS)),
    )
    .await;
    if !synced.ok {
        if synced.error.as_deref() == Some("agent_unreachable") && !is_running().await {
            return Ok(CustomKvmPushOutcome::Skipped {
                reason: "slot_stopped",
            });
        }
        return Err(CustomKvmPushError {
            code: synced
                .error
                .filter(|e| !e.is_empty())
                .unwrap_or_else(|| "kvm_credential_sync_failed".into()),
            message: synced
                .message
                .filter(|m| !m.is_empty())
                .unwrap_or_else(|| "Failed to sync credentials to custom-erofs KVM guest".into()),
        });
    }
    let pushed = if synced.synced.is_empty() {
        vec!["credentials".to_string()]
    } else {
        synced.synced
    };
    Ok(CustomKvmPushOutcome::Pushed { synced: pushed })
}

pub async fn push_custom_kvm_slot_credentials_local<F, Fut>(
    vm: &JsObject,
    slot_dir: &Path,
    conn_overrides: &AgentConnOverrides,
    timeout_ms: Option<u64>,
    is_running: F,
) -> Result<CustomKvmPushOutcome, CustomKvmPushError>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = bool>,
{
    let home_dir = slot_dir.join("cli-home");
    let local_cred = home_dir.join(".claude").join("credentials.json");
    if !local_cred.exists() {
        return Ok(CustomKvmPushOutcome::Skipped {
            reason: "local_missing",
        });
    }
    let owner = vm2_oauth::credfile::slot_uid_gid_from_home_dir(&home_dir);
    let _ = vm2_oauth::credfile::strip_worker_credential_email(&home_dir, owner);

    let vm_id = vm
        .get("id")
        .filter(|v| v.truthy())
        .map(JsValue::to_js_string)
        .unwrap_or_default();
    let project_root = slot_dir
        .parent()
        .and_then(Path::parent)
        .unwrap_or_else(|| Path::new(""));
    let conn = resolve_slot_agent_connection(project_root, &vm_id, conn_overrides);
    let missing_socket = conn.socket_path.is_empty() || !Path::new(&conn.socket_path).exists();
    if missing_socket || conn.token.is_empty() {
        if !is_running().await {
            return Ok(CustomKvmPushOutcome::Skipped {
                reason: "slot_stopped",
            });
        }
        let code = if missing_socket {
            "agent_socket_missing"
        } else {
            "agent_token_missing"
        };
        return Err(CustomKvmPushError {
            code: code.to_string(),
            message: format!("Custom-EROFS KVM slot agent is unavailable ({code})"),
        });
    }
    let client = KvmSlotAgentClient::new(
        UnixAgentRpc {
            socket_path: conn.socket_path,
            token: conn.token,
        },
        timeout_ms,
    );
    push_custom_kvm_slot_credentials_with_client(vm, slot_dir, &client, timeout_ms, is_running)
        .await
}
