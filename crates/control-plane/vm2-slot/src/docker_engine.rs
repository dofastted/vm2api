//! Docker Engine API client over the daemon's Unix socket — the execution
//! side of [`crate::docker_api::DockerApi`] (plan S3/S4).
//!
//! Port of Node's own Engine API client `cluster/docker-remote.mjs`
//! (2.0.148.2; the control plane uses it through `localDocker()` for memory
//! raises, slot shells and the CRAG zombie guard, and through SSH
//! `direct-streamlocal` for cluster nodes): request heads byte for byte
//! (`Host: docker`, `Connection: close`, `Content-Length: 0` on empty POSTs,
//! JSON bodies as `JSON.stringify`), the per-call timeouts, the 8 MiB response
//! cap, `dockerMessage`, the status → `ClusterError` mapping, `execCapture`'s
//! output limits and exit-code verification, and the hijacked
//! (`Upgrade: tcp`) exec start of `openExecStream` / `openExecTty`.
//!
//! Where Node runs the docker CLI instead (`vm-runtime.mjs` inspect/run/stop/
//! rm/update), the [`DockerApi`] implementation reproduces what the CLI does:
//! the 13-field `INSPECT_FORMAT` line is rendered from the inspect document
//! and parsed by the same [`parse_inspect_stdout`]; `docker run` argv becomes
//! the create body the CLI would send ([`crate::engine_create`]).
//!
//! Error contract (D12/X13 in DIFFERENCES.md): [`DockerError::NotFound`] only
//! for an Engine **404 whose message names the missing object** ("No such
//! container" / "No such image" / "network … not found") — exactly the texts
//! Node's CLI path matches (`isDockerInspectNotFound`). A 404 of an unknown
//! route, a refused/missing socket, a timeout or a broken connection is never
//! "gone".

use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::UnixStream;

use crate::docker_api::{
    ContainerDetails, DockerApi, DockerError, ExecOutput, ExecRequest, NetworkInfo, UpdateRequest,
};
use crate::jscompat_local::json::{self as jsjson, JsObject, JsValue};
use crate::naming::parse_inspect_stdout;
use crate::recreate::InspectedContainer;
use crate::spec::ContainerSpec;

/// `DOCKER_SOCKET_PATH` (`cluster/ssh-link.mjs:23`).
pub const DOCKER_SOCKET_PATH: &str = concat!("/var", "/run", "/docker.sock");
/// `MAX_RESPONSE_BYTES`: bytes of a response body kept (the rest is read and dropped).
pub const MAX_RESPONSE_BYTES: usize = 8 << 20;
/// `PUBLIC_HOST || '166.88.96.199'` (`vm-runtime.mjs`), the `ip` of host-network containers.
pub const DEFAULT_PUBLIC_IP: &str = "166.88.96.199";

/// `const PUBLIC_IP = process.env.PUBLIC_HOST || '166.88.96.199'` (vm-runtime.mjs:143): unset or
/// empty falls back to Node's default (prod sets no `PUBLIC_HOST`, so Node writes `166.88.96.199`
/// into `vm.json` `runtime.ip`; vm2d must write the same on boot / reload). The value is used as is
/// (Node does not trim it).
pub fn public_ip(public_host: Option<&str>) -> &str {
    public_host
        .filter(|v| !v.is_empty())
        .unwrap_or(DEFAULT_PUBLIC_IP)
}
/// `execCapture` defaults.
pub const EXEC_DEFAULT_TIMEOUT: Duration = Duration::from_millis(10_000);
pub const EXEC_DEFAULT_MAX_OUTPUT: usize = 65_536;

const MAX_HEAD_BYTES: usize = 64 * 1024;

// ---------------------------------------------------------------------------
// Errors

/// A failed Engine call, shaped like Node's `ClusterError(status, code, message)`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{code}: {message}")]
pub struct EngineError {
    /// `ClusterError.status` (404 / 409 pass through, other answers 502, timeouts 504, bad input 400).
    pub status: u16,
    /// `ClusterError.code` (`docker_api_error`, `docker_timeout`, …).
    pub code: &'static str,
    pub message: String,
    /// The HTTP status when the daemon answered (`None`: no answer or refused locally).
    pub http_status: Option<u16>,
}

impl EngineError {
    fn new(status: u16, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            http_status: None,
        }
    }

    /// An error answer (`dockerJson`: 404 / 409 keep their status, the rest is 502).
    fn answer(code: &'static str, res: &RawResponse) -> Self {
        Self {
            status: match res.status {
                404 => 404,
                409 => 409,
                _ => 502,
            },
            code,
            message: docker_message(res),
            http_status: Some(res.status),
        }
    }

    /// Whether the daemon answered 404 and the message names the missing object.
    pub fn is_missing(&self, what: Missing) -> bool {
        self.http_status == Some(404) && what.matches(&self.message)
    }

    /// Whether the daemon never answered (socket missing/refused, timeout, broken stream).
    pub fn is_unreachable(&self) -> bool {
        self.http_status.is_none() && self.status != 400
    }

    /// Map onto the trait's error, `NotFound` only for `what`'s 404 text.
    pub fn into_docker(self, what: Missing) -> DockerError {
        if self.is_missing(what) {
            return DockerError::NotFound;
        }
        match self.http_status {
            Some(status) => DockerError::Api {
                status,
                message: self.message,
            },
            None if self.status == 400 => DockerError::Api {
                status: 400,
                message: self.message,
            },
            None => DockerError::Unreachable(format!("{}: {}", self.code, self.message)),
        }
    }
}

/// Which object a 404 must name to count as "does not exist".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Missing {
    Container,
    Image,
    Network,
    Exec,
}

impl Missing {
    fn matches(self, message: &str) -> bool {
        let m = message.to_lowercase();
        match self {
            // dockerd: "No such container: <id>"; the CLI path also accepts "No such object".
            Missing::Container => m.contains("no such container") || m.contains("no such object"),
            Missing::Image => m.contains("no such image"),
            Missing::Network => m.starts_with("network ") && m.contains("not found"),
            Missing::Exec => m.contains("no such exec instance"),
        }
    }
}

/// `dockerMessage(res)`: the JSON body's `message`, else the raw text, else `HTTP <status>`.
pub fn docker_message(res: &RawResponse) -> String {
    let text = String::from_utf8_lossy(&res.body).into_owned();
    match jsjson::parse(&text) {
        Ok(v) => match v.get("message") {
            Some(m) if m.truthy() => m.to_js_string(),
            _ => text,
        },
        Err(_) if text.is_empty() => format!("HTTP {}", res.status),
        Err(_) => text,
    }
}

/// libuv-style errno name of an I/O error (`err.code` in Node).
pub fn errno_name(err: &io::Error) -> &'static str {
    if let Some(code) = err.raw_os_error() {
        return match code {
            libc::ENOENT => "ENOENT",
            libc::ECONNREFUSED => "ECONNREFUSED",
            libc::EACCES => "EACCES",
            libc::EPERM => "EPERM",
            libc::ENOTDIR => "ENOTDIR",
            libc::ECONNRESET => "ECONNRESET",
            libc::EPIPE => "EPIPE",
            libc::ETIMEDOUT => "ETIMEDOUT",
            libc::ENAMETOOLONG => "ENAMETOOLONG",
            libc::ENOTSOCK => "ENOTSOCK",
            libc::EINVAL => "EINVAL",
            libc::EPROTOTYPE => "EPROTOTYPE",
            _ => "EUNKNOWN",
        };
    }
    match err.kind() {
        io::ErrorKind::NotFound => "ENOENT",
        io::ErrorKind::PermissionDenied => "EACCES",
        io::ErrorKind::ConnectionRefused => "ECONNREFUSED",
        io::ErrorKind::ConnectionReset => "ECONNRESET",
        io::ErrorKind::BrokenPipe => "EPIPE",
        io::ErrorKind::TimedOut => "ETIMEDOUT",
        _ => "EUNKNOWN",
    }
}

// ---------------------------------------------------------------------------
// Transport

/// Opens one connection to a Docker daemon (one-shot, like Node's `keepAlive: false` agent).
pub trait DockerConnector: Send + Sync {
    type Io: AsyncRead + AsyncWrite + Unpin + Send + 'static;
    fn connect(&self) -> impl Future<Output = Result<Self::Io, EngineError>> + Send;
}

/// `localDocker(socketPath)`: the daemon's Unix socket on this host.
#[derive(Clone, Debug)]
pub struct UnixConnector {
    pub path: PathBuf,
}

impl UnixConnector {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// `/var/run/docker.sock`.
    pub fn local() -> Self {
        Self::new(DOCKER_SOCKET_PATH)
    }
}

impl DockerConnector for UnixConnector {
    type Io = UnixStream;

    async fn connect(&self) -> Result<UnixStream, EngineError> {
        UnixStream::connect(&self.path).await.map_err(|e| {
            let p = self.path.display();
            EngineError::new(
                502,
                "docker_unavailable",
                format!("本机 {p} 不可用：connect {} {p}", errno_name(&e)),
            )
        })
    }
}

/// One HTTP answer (`{ status, headers, body }` of `dockerRequest`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RawResponse {
    pub status: u16,
    /// Header names lower-cased, in arrival order.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl RawResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn json(&self) -> Option<JsValue> {
        jsjson::parse(&String::from_utf8_lossy(&self.body)).ok()
    }
}

/// The request head `http.request` writes for `dockerRequest` / `hijackExecStart`.
pub fn request_head(method: &str, path: &str, body_len: Option<usize>, upgrade: bool) -> Vec<u8> {
    let mut h = format!("{method} {path} HTTP/1.1\r\n");
    if let Some(n) = body_len {
        h.push_str(&format!(
            "content-type: application/json\r\ncontent-length: {n}\r\n"
        ));
    }
    if upgrade {
        h.push_str("connection: Upgrade\r\nupgrade: tcp\r\nHost: docker\r\n\r\n");
        return h.into_bytes();
    }
    h.push_str("Host: docker\r\nConnection: close\r\n");
    // Node adds `Content-Length: 0` to a body-less request whose method normally carries one.
    if body_len.is_none() && !matches!(method, "GET" | "HEAD" | "DELETE" | "OPTIONS" | "TRACE") {
        h.push_str("Content-Length: 0\r\n");
    }
    h.push_str("\r\n");
    h.into_bytes()
}

#[derive(Debug)]
enum HttpFail {
    /// The connector failed (`docker_unavailable`).
    Connect(EngineError),
    /// Closed before a complete response head (`socket hang up`).
    HangUp,
    /// Closed before the declared end of the body.
    Premature,
    Io(io::Error),
    Malformed,
    /// The body sink asked to stop (output limit).
    Stopped,
}

struct Head {
    status: u16,
    headers: Vec<(String, String)>,
}

struct HttpConn<IO> {
    io: IO,
    buf: Vec<u8>,
}

impl<IO: AsyncRead + AsyncWrite + Unpin> HttpConn<IO> {
    async fn fill(&mut self) -> Result<usize, HttpFail> {
        // Read straight into the heap buffer: no large array inside the future.
        self.buf.reserve(16 * 1024);
        self.io.read_buf(&mut self.buf).await.map_err(HttpFail::Io)
    }

    async fn read_head(&mut self) -> Result<Head, HttpFail> {
        loop {
            let parsed = {
                let mut headers = [httparse::EMPTY_HEADER; 96];
                let mut resp = httparse::Response::new(&mut headers);
                match resp.parse(&self.buf) {
                    Ok(httparse::Status::Complete(used)) => Some((
                        used,
                        resp.code.unwrap_or(0),
                        resp.headers
                            .iter()
                            .map(|h| {
                                (
                                    h.name.to_ascii_lowercase(),
                                    String::from_utf8_lossy(h.value).into_owned(),
                                )
                            })
                            .collect::<Vec<_>>(),
                    )),
                    Ok(httparse::Status::Partial) => None,
                    Err(_) => return Err(HttpFail::Malformed),
                }
            };
            if let Some((used, status, headers)) = parsed {
                self.buf.drain(..used);
                if (100..200).contains(&status) && status != 101 {
                    continue;
                }
                return Ok(Head { status, headers });
            }
            if self.buf.len() > MAX_HEAD_BYTES {
                return Err(HttpFail::Malformed);
            }
            if self.fill().await? == 0 {
                return Err(HttpFail::HangUp);
            }
        }
    }

    /// Reads the body, handing each piece to `sink` (false = stop reading).
    async fn read_body(
        &mut self,
        head: &Head,
        method: &str,
        sink: &mut (dyn FnMut(&[u8]) -> bool + Send),
    ) -> Result<(), HttpFail> {
        if method == "HEAD" || matches!(head.status, 101 | 204 | 304) {
            return Ok(());
        }
        let header = |n: &str| {
            head.headers
                .iter()
                .find(|(k, _)| k == n)
                .map(|(_, v)| v.trim().to_ascii_lowercase())
        };
        let mut emit = |data: &[u8]| -> Result<(), HttpFail> {
            if data.is_empty() || sink(data) {
                Ok(())
            } else {
                Err(HttpFail::Stopped)
            }
        };
        if header("transfer-encoding").is_some_and(|te| te.ends_with("chunked")) {
            loop {
                let (used, size) = loop {
                    match httparse::parse_chunk_size(&self.buf) {
                        Ok(httparse::Status::Complete((used, size))) => break (used, size),
                        Ok(httparse::Status::Partial) => {
                            if self.buf.len() > 1024 {
                                return Err(HttpFail::Malformed);
                            }
                            if self.fill().await? == 0 {
                                return Err(HttpFail::Premature);
                            }
                        }
                        Err(_) => return Err(HttpFail::Malformed),
                    }
                };
                self.buf.drain(..used);
                if size == 0 {
                    // Trailers up to the empty line.
                    loop {
                        if let Some(pos) = self.buf.windows(2).position(|w| w == b"\r\n") {
                            self.buf.drain(..pos + 2);
                            if pos == 0 {
                                return Ok(());
                            }
                        } else if self.fill().await? == 0 {
                            return Ok(());
                        }
                    }
                }
                let mut left = size as usize;
                while left > 0 {
                    if self.buf.is_empty() && self.fill().await? == 0 {
                        return Err(HttpFail::Premature);
                    }
                    let take = left.min(self.buf.len());
                    let piece: Vec<u8> = self.buf.drain(..take).collect();
                    left -= take;
                    emit(&piece)?;
                }
                while self.buf.len() < 2 {
                    if self.fill().await? == 0 {
                        return Err(HttpFail::Premature);
                    }
                }
                if &self.buf[..2] != b"\r\n" {
                    return Err(HttpFail::Malformed);
                }
                self.buf.drain(..2);
            }
        }
        if let Some(len) = header("content-length") {
            let mut left: usize = len.parse().map_err(|_| HttpFail::Malformed)?;
            while left > 0 {
                if self.buf.is_empty() && self.fill().await? == 0 {
                    return Err(HttpFail::Premature);
                }
                let take = left.min(self.buf.len());
                let piece: Vec<u8> = self.buf.drain(..take).collect();
                left -= take;
                emit(&piece)?;
            }
            return Ok(());
        }
        // Read until the daemon closes (hijacked exec streams answer this way).
        loop {
            if !self.buf.is_empty() {
                let piece = std::mem::take(&mut self.buf);
                emit(&piece)?;
            }
            match self.fill().await {
                Ok(0) => return Ok(()),
                Ok(_) => {}
                Err(HttpFail::Io(e)) if e.kind() == io::ErrorKind::ConnectionReset => {
                    return Ok(());
                }
                Err(e) => return Err(e),
            }
        }
    }
}

/// The raw stream of a hijacked exec (`101 Switching Protocols`), bytes the
/// daemon already sent after the head first.
pub struct Hijacked<IO> {
    pub io: IO,
    pub leftover: Vec<u8>,
}

impl<IO: AsyncRead + Unpin> Hijacked<IO> {
    /// Next bytes of the stream (`Ok(empty)` = end).
    pub async fn read_chunk(&mut self) -> io::Result<Vec<u8>> {
        if !self.leftover.is_empty() {
            return Ok(std::mem::take(&mut self.leftover));
        }
        let mut chunk = vec![0u8; 16 * 1024];
        let n = self.io.read(&mut chunk).await?;
        chunk.truncate(n);
        Ok(chunk)
    }
}

/// `encodeURIComponent` (path segments and query values).
pub fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `CONTAINER_ID_RE`: `^[a-zA-Z0-9][a-zA-Z0-9_.-]{0,127}$`.
pub fn valid_container_ref(id: &str) -> bool {
    let b = id.as_bytes();
    !b.is_empty()
        && b.len() <= 128
        && b[0].is_ascii_alphanumeric()
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'-'))
}

/// `NAME_RE`: `^[a-zA-Z0-9][a-zA-Z0-9_.-]{0,62}$` (rename).
pub fn valid_container_name(name: &str) -> bool {
    valid_container_ref(name) && name.len() <= 63
}

fn container_path(id: &str) -> Result<String, EngineError> {
    if !valid_container_ref(id) {
        return Err(EngineError::new(400, "invalid_container", "容器 ID 不合法"));
    }
    Ok(format!("/containers/{}", encode_uri_component(id)))
}

/// `EXEC_ID_RE`: 64 lower-case hex.
fn exec_path(exec_id: &str) -> Result<String, EngineError> {
    let ok = exec_id.len() == 64
        && exec_id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if !ok {
        return Err(EngineError::new(400, "invalid_exec", "exec ID 不合法"));
    }
    Ok(format!("/exec/{exec_id}"))
}

fn deadline_error() -> EngineError {
    EngineError::new(504, "docker_timeout", "Docker API 操作超时（含连接建立）")
}

// ---------------------------------------------------------------------------
// Exec output

/// One frame of Docker's multiplexed stream (`[type,0,0,0,size BE]` + payload).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub stream: u8,
    pub data: Vec<u8>,
}

/// `createDockerFrameDecoder`: frames may straddle chunks; empty frames are skipped.
#[derive(Debug, Default)]
pub struct FrameDecoder {
    pending: Vec<u8>,
}

impl FrameDecoder {
    pub fn push(&mut self, chunk: &[u8]) -> Vec<Frame> {
        self.pending.extend_from_slice(chunk);
        let mut out = Vec::new();
        while self.pending.len() >= 8 {
            let size = u32::from_be_bytes([
                self.pending[4],
                self.pending[5],
                self.pending[6],
                self.pending[7],
            ]) as usize;
            if self.pending.len() < 8 + size {
                break;
            }
            let stream = self.pending[0];
            let data = self.pending[8..8 + size].to_vec();
            self.pending.drain(..8 + size);
            if size > 0 {
                out.push(Frame { stream, data });
            }
        }
        out
    }
}

/// `captureDockerOutput(buf, maxOutputBytes)`: strict framing, payload total ≤ the limit.
pub fn capture_docker_output(
    buf: &[u8],
    max_output: usize,
) -> Result<(Vec<u8>, Vec<u8>), EngineError> {
    let invalid = || {
        EngineError::new(
            502,
            "docker_exec_invalid_output",
            "Docker exec 输出帧不完整或不合法",
        )
    };
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let (mut off, mut size) = (0usize, 0usize);
    while off < buf.len() {
        if off + 8 > buf.len() || !matches!(buf[off], 1 | 2) || buf[off + 1..off + 4] != [0, 0, 0] {
            return Err(invalid());
        }
        let len =
            u32::from_be_bytes([buf[off + 4], buf[off + 5], buf[off + 6], buf[off + 7]]) as usize;
        if off + 8 + len > buf.len() {
            return Err(invalid());
        }
        size += len;
        if size > max_output {
            return Err(output_limit());
        }
        let data = &buf[off + 8..off + 8 + len];
        if buf[off] == 2 {
            stderr.extend_from_slice(data);
        } else {
            stdout.extend_from_slice(data);
        }
        off += 8 + len;
    }
    Ok((stdout, stderr))
}

fn output_limit() -> EngineError {
    EngineError::new(502, "docker_exec_output_limit", "Docker exec 输出超过上限")
}

/// What [`Engine::exec_capture`] runs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExecSpec {
    pub cmd: Vec<String>,
    /// Empty = the image's user (`User` omitted, like `...(user ? { User } : {})`).
    pub user: String,
    pub env: Vec<String>,
    pub workdir: Option<String>,
    /// Bytes for the process's stdin (`AttachStdin`, hijacked start, then half-close).
    pub stdin: Option<Vec<u8>>,
}

/// A finished exec: demuxed output and the verified exit code.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExecCaptured {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub exit_code: i64,
}

impl ExecCaptured {
    /// `Buffer.concat(stdout).toString('utf8')`.
    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    pub fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }
}

// ---------------------------------------------------------------------------
// Client

/// A Docker Engine API client on one daemon.
#[derive(Clone, Debug)]
pub struct Engine<C> {
    connector: C,
    public_ip: String,
}

impl Engine<UnixConnector> {
    /// The local daemon (`/var/run/docker.sock`).
    pub fn local(public_ip: &str) -> Self {
        Self::new(UnixConnector::local(), public_ip)
    }

    pub fn unix(path: &Path, public_ip: &str) -> Self {
        Self::new(UnixConnector::new(path), public_ip)
    }
}

/// Strict Docker network delete result (`P1-3`): distinguishes `204` (removed) and `404`
/// (confirmed absent) from `403` / `409` (in-use / forbidden — NEVER reported as removed!).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetworkDeleteOutcome {
    Removed,
    NotFound,
    InUseOrForbidden(u16),
}

impl<C: DockerConnector> Engine<C> {
    pub fn new(connector: C, public_ip: &str) -> Self {
        Self {
            connector,
            public_ip: if public_ip.is_empty() {
                DEFAULT_PUBLIC_IP.to_string()
            } else {
                public_ip.to_string()
            },
        }
    }

    pub fn connector(&self) -> &C {
        &self.connector
    }

    /// `dockerRequest(connect, { method, path, body, timeoutMs, onChunk })`.
    pub async fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&JsValue>,
        timeout: Duration,
    ) -> Result<RawResponse, EngineError> {
        self.request_with(method, path, body, timeout, &mut |_| true)
            .await
    }

    async fn request_with(
        &self,
        method: &str,
        path: &str,
        body: Option<&JsValue>,
        timeout: Duration,
        on_chunk: &mut (dyn FnMut(&[u8]) -> bool + Send),
    ) -> Result<RawResponse, EngineError> {
        let payload = body.map(|b| jsjson::stringify(b).into_bytes());
        let mut wire = request_head(method, path, payload.as_ref().map(Vec::len), false);
        if let Some(p) = &payload {
            wire.extend_from_slice(p);
        }
        let connector = &self.connector;
        let exchange = async move {
            let io = connector.connect().await.map_err(HttpFail::Connect)?;
            let mut conn = HttpConn {
                io,
                buf: Vec::new(),
            };
            conn.io.write_all(&wire).await.map_err(HttpFail::Io)?;
            let head = conn.read_head().await?;
            let mut body = Vec::new();
            let mut kept = 0usize;
            let mut sink = |piece: &[u8]| {
                if !on_chunk(piece) {
                    return false;
                }
                if kept < MAX_RESPONSE_BYTES {
                    kept += piece.len();
                    body.extend_from_slice(piece);
                }
                true
            };
            conn.read_body(&head, method, &mut sink).await?;
            Ok::<_, HttpFail>(RawResponse {
                status: head.status,
                headers: head.headers,
                body,
            })
        };
        match tokio::time::timeout(timeout, exchange).await {
            Err(_) => Err(EngineError::new(
                504,
                "docker_timeout",
                format!("Docker API 超时：{method} {path}"),
            )),
            Ok(Ok(res)) => Ok(res),
            Ok(Err(fail)) => Err(Self::transport_error(fail, method, path)),
        }
    }

    fn transport_error(fail: HttpFail, method: &str, path: &str) -> EngineError {
        match fail {
            HttpFail::Connect(e) => e,
            HttpFail::HangUp => {
                EngineError::new(502, "docker_io_failed", "Docker API 失败：socket hang up")
            }
            HttpFail::Premature | HttpFail::Stopped => EngineError::new(
                502,
                "docker_io_failed",
                format!("Docker API 连接提前关闭：{method} {path}"),
            ),
            HttpFail::Io(e) => EngineError::new(
                502,
                "docker_io_failed",
                format!("Docker API 失败：read {}", errno_name(&e)),
            ),
            HttpFail::Malformed => EngineError::new(
                502,
                "docker_io_failed",
                "Docker API 失败：Parse Error: Invalid response",
            ),
        }
    }

    /// `dockerJson(connect, opts, okStatuses)` with the caller's error code.
    async fn json(
        &self,
        method: &str,
        path: &str,
        body: Option<&JsValue>,
        timeout: Duration,
        ok: &[u16],
        code: &'static str,
    ) -> Result<JsValue, EngineError> {
        let res = self.request(method, path, body, timeout).await?;
        if !ok.contains(&res.status) {
            return Err(EngineError::answer(code, &res));
        }
        if res.body.is_empty() {
            return Ok(JsValue::Null);
        }
        res.json()
            .ok_or_else(|| EngineError::new(502, "docker_io_failed", "Docker API 返回的不是 JSON"))
    }

    async fn within<T>(
        &self,
        timeout: Duration,
        op: impl Future<Output = Result<T, EngineError>>,
    ) -> Result<T, EngineError> {
        tokio::time::timeout(timeout, op)
            .await
            .unwrap_or_else(|_| Err(deadline_error()))
    }

    // -- system ------------------------------------------------------------

    /// `dockerPing`.
    pub async fn ping(&self) -> Result<(), EngineError> {
        let res = self
            .request("GET", "/_ping", None, Duration::from_secs(10))
            .await?;
        if res.status != 200 {
            return Err(EngineError {
                status: 502,
                code: "docker_unavailable",
                message: docker_message(&res),
                http_status: Some(res.status),
            });
        }
        Ok(())
    }

    // -- containers --------------------------------------------------------

    /// `inspectContainerOrNull`: the inspect document, `None` on 404.
    pub async fn inspect_container(&self, id: &str) -> Result<Option<JsValue>, EngineError> {
        let path = format!("{}/json", container_path(id)?);
        let res = self
            .request("GET", &path, None, Duration::from_secs(15))
            .await?;
        if res.status == 404 {
            let err = EngineError::answer("docker_api_error", &res);
            // Only a 404 that names the container means "absent" (DIFFERENCES.md X13).
            return if err.is_missing(Missing::Container) {
                Ok(None)
            } else {
                Err(err)
            };
        }
        if res.status != 200 {
            return Err(EngineError::answer("docker_api_error", &res));
        }
        res.json()
            .map(Some)
            .ok_or_else(|| EngineError::new(502, "docker_io_failed", "Docker API 返回的不是 JSON"))
    }

    /// `listContainers` (raw rows of `GET /containers/json?all=1`).
    pub async fn list_containers(&self) -> Result<Vec<JsValue>, EngineError> {
        let v = self
            .json(
                "GET",
                "/containers/json?all=1",
                None,
                Duration::from_secs(30),
                &[200],
                "docker_api_error",
            )
            .await?;
        Ok(v.as_array().cloned().unwrap_or_default())
    }

    /// `createContainerRaw(connect, name, body)`: the new container's ID.
    pub async fn create_container(
        &self,
        name: &str,
        body: &JsValue,
    ) -> Result<String, EngineError> {
        let mut path = format!("/containers/create?name={}", encode_uri_component(name));
        if body
            .get("Labels")
            .and_then(|l| l.get("kin.vm.platform"))
            .and_then(JsValue::as_str)
            == Some("linux/arm64")
        {
            path.push_str("&platform=linux%2Farm64");
        }
        let res = self
            .request("POST", &path, Some(body), Duration::from_secs(60))
            .await?;
        if res.status != 201 {
            let mut e = EngineError::answer("docker_create_failed", &res);
            if e.status == 404 {
                e.status = 502;
            }
            return Err(e);
        }
        res.json()
            .and_then(|v| v.get("Id").and_then(JsValue::as_str).map(str::to_string))
            .ok_or_else(|| EngineError::new(502, "docker_create_failed", "Docker 未返回容器 ID"))
    }

    /// `containerAction(connect, id, 'start' | 'stop' | 'restart', { t })` (304 = already there).
    pub async fn container_action(
        &self,
        id: &str,
        action: &str,
        t: Option<u32>,
    ) -> Result<(), EngineError> {
        if !matches!(action, "start" | "stop" | "restart") {
            return Err(EngineError::new(400, "invalid_action", "不支持的容器操作"));
        }
        let q = match (action, t) {
            ("stop", Some(t)) => format!("?t={t}"),
            _ => String::new(),
        };
        // docker-remote.mjs gives every action 60 s; the local `docker stop -t <grace>` runs
        // under the CLI default of 90 s (vm-runtime.mjs:2475) — grace + 60 s covers both.
        let timeout = Duration::from_secs(60.max(u64::from(t.unwrap_or(0)) + 60));
        let path = format!("{}/{action}{q}", container_path(id)?);
        self.json(
            "POST",
            &path,
            None,
            timeout,
            &[204, 304],
            "docker_api_error",
        )
        .await
        .map(|_| ())
    }

    /// `signalContainer(connect, id, signal)` (`docker kill -s`).
    pub async fn kill(&self, id: &str, signal: &str) -> Result<(), EngineError> {
        if signal.is_empty()
            || !signal
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        {
            return Err(EngineError::new(400, "invalid_signal", "信号名不合法"));
        }
        let path = format!("{}/kill?signal={signal}", container_path(id)?);
        self.json(
            "POST",
            &path,
            None,
            Duration::from_secs(30),
            &[204],
            "docker_api_error",
        )
        .await
        .map(|_| ())
    }

    /// `DELETE /containers/{id}`: `removeContainer` (cluster nodes) sends `?force=1&v=1`; the
    /// local slot path is the CLI's `docker rm -f <id>` = `?force=1` (anonymous volumes kept).
    pub async fn remove_container(
        &self,
        id: &str,
        force: bool,
        remove_volumes: bool,
    ) -> Result<(), EngineError> {
        let q = match (force, remove_volumes) {
            (true, true) => "?force=1&v=1",
            (true, false) => "?force=1",
            (false, true) => "?v=1",
            (false, false) => "",
        };
        let path = format!("{}{q}", container_path(id)?);
        self.json(
            "DELETE",
            &path,
            None,
            Duration::from_secs(60),
            &[204],
            "docker_api_error",
        )
        .await
        .map(|_| ())
    }

    /// `renameContainer`.
    pub async fn rename_container(&self, id: &str, name: &str) -> Result<(), EngineError> {
        if !valid_container_name(name) {
            return Err(EngineError::new(400, "invalid_name", "容器名不合法"));
        }
        let path = format!(
            "{}/rename?name={}",
            container_path(id)?,
            encode_uri_component(name)
        );
        self.json(
            "POST",
            &path,
            None,
            Duration::from_secs(30),
            &[204],
            "docker_api_error",
        )
        .await
        .map(|_| ())
    }

    /// `POST /containers/{id}/update` with a raw body (warnings returned).
    pub async fn update_container(
        &self,
        id: &str,
        body: &JsValue,
        timeout: Duration,
    ) -> Result<Vec<String>, EngineError> {
        let path = format!("{}/update", container_path(id)?);
        let op = async {
            let v = self
                .json(
                    "POST",
                    &path,
                    Some(body),
                    timeout,
                    &[200],
                    "docker_api_error",
                )
                .await?;
            Ok(v.get("Warnings")
                .and_then(JsValue::as_array)
                .map(|a| a.iter().map(JsValue::to_js_string).collect())
                .unwrap_or_default())
        };
        self.within(timeout, op).await
    }

    /// `updateContainerMemory(connect, id, { memory, memorySwap })` (15 s, whole operation).
    pub async fn update_memory(
        &self,
        id: &str,
        memory: i64,
        memory_swap: i64,
    ) -> Result<Vec<String>, EngineError> {
        const MAX_SAFE: i64 = (1 << 53) - 1;
        if !(1..=MAX_SAFE).contains(&memory) || !(-1..=MAX_SAFE).contains(&memory_swap) {
            return Err(EngineError::new(
                400,
                "invalid_memory",
                "Docker 内存上限不合法",
            ));
        }
        let body = JsObject::new()
            .with("Memory", memory)
            .with("MemorySwap", memory_swap);
        self.update_container(id, &JsValue::Object(body), Duration::from_secs(15))
            .await
    }

    /// `updateContainerPids(connect, id, pidsLimit)`.
    pub async fn update_pids(&self, id: &str, pids_limit: i64) -> Result<Vec<String>, EngineError> {
        if !(1..=(1 << 53) - 1).contains(&pids_limit) {
            return Err(EngineError::new(
                400,
                "invalid_pids_limit",
                "Docker pids 上限不合法",
            ));
        }
        let body = JsObject::new().with("PidsLimit", pids_limit);
        self.update_container(id, &JsValue::Object(body), Duration::from_secs(15))
            .await
    }

    // -- exec --------------------------------------------------------------

    /// Exec create body. `stream`: `openExecStream`'s shape (`Env` always present); otherwise
    /// `execCapture`'s, with `Env` only when given and `AttachStdin` when stdin is attached
    /// (what `docker exec [-i]` sends).
    fn exec_create_body(spec: &ExecSpec, attach_stdin: bool, stream: bool) -> JsValue {
        let mut b = JsObject::new();
        b.set(
            "Cmd",
            JsValue::Array(spec.cmd.iter().cloned().map(JsValue::from).collect()),
        );
        if attach_stdin {
            // openExecStream: { Cmd, Env, Tty, AttachStdin, AttachStdout, AttachStderr, User? }
            if stream || !spec.env.is_empty() {
                b.set(
                    "Env",
                    JsValue::Array(spec.env.iter().cloned().map(JsValue::from).collect()),
                );
            }
            b.set("Tty", false);
            b.set("AttachStdin", true);
        } else {
            // execCapture: { Cmd, Tty, AttachStdout, AttachStderr, User? } (+ Env when given)
            if !spec.env.is_empty() {
                b.set(
                    "Env",
                    JsValue::Array(spec.env.iter().cloned().map(JsValue::from).collect()),
                );
            }
            b.set("Tty", false);
        }
        b.set("AttachStdout", true);
        b.set("AttachStderr", true);
        if !spec.user.is_empty() {
            b.set("User", spec.user.clone());
        }
        if let Some(w) = spec.workdir.as_deref().filter(|w| !w.is_empty()) {
            b.set("WorkingDir", w);
        }
        JsValue::Object(b)
    }

    /// `POST /containers/{id}/exec` → the exec ID.
    pub async fn exec_create(
        &self,
        id: &str,
        body: &JsValue,
        timeout: Duration,
    ) -> Result<String, EngineError> {
        let path = format!("{}/exec", container_path(id)?);
        let v = self
            .json(
                "POST",
                &path,
                Some(body),
                timeout,
                &[201],
                "docker_api_error",
            )
            .await?;
        v.get("Id")
            .and_then(JsValue::as_str)
            .map(str::to_string)
            .ok_or_else(|| EngineError::new(502, "docker_api_error", "Docker 未返回 exec ID"))
    }

    /// `inspectExec`.
    pub async fn inspect_exec(
        &self,
        exec_id: &str,
        timeout: Duration,
    ) -> Result<JsValue, EngineError> {
        let path = format!("{}/json", exec_path(exec_id)?);
        self.json("GET", &path, None, timeout, &[200], "docker_api_error")
            .await
    }

    /// `execCapture(connect, id, cmd, { user, timeoutMs, maxOutputBytes })`, plus stdin:
    /// with `spec.stdin` the start is hijacked (`openExecStream`'s body), the bytes are
    /// written and the write side half-closed. Finite non-TTY commands only; a timeout
    /// closes the stream but does not kill the process (as in Node).
    pub async fn exec_capture(
        &self,
        id: &str,
        spec: &ExecSpec,
        timeout: Duration,
        max_output: usize,
    ) -> Result<ExecCaptured, EngineError> {
        if max_output == 0 || max_output > MAX_RESPONSE_BYTES / 2 - 8 {
            return Err(EngineError::new(
                400,
                "invalid_output_limit",
                "invalid Docker exec output limit",
            ));
        }
        let op = async {
            let created = self
                .exec_create(
                    id,
                    &Self::exec_create_body(spec, spec.stdin.is_some(), false),
                    timeout,
                )
                .await?;
            let wire = match &spec.stdin {
                None => {
                    let start = JsObject::new().with("Detach", false).with("Tty", false);
                    let mut wire_bytes = 0usize;
                    let mut overflow = false;
                    let res = self
                        .request_with(
                            "POST",
                            &format!("{}/start", exec_path(&created)?),
                            Some(&JsValue::Object(start)),
                            timeout,
                            &mut |chunk: &[u8]| {
                                wire_bytes += chunk.len();
                                // Bound framing overhead too, including a stream of empty frames.
                                if wire_bytes > max_output * 2 + 8 {
                                    overflow = true;
                                    return false;
                                }
                                true
                            },
                        )
                        .await;
                    if overflow {
                        return Err(output_limit());
                    }
                    let res = res?;
                    if res.status != 200 {
                        return Err(EngineError::answer("docker_api_error", &res));
                    }
                    res.body
                }
                Some(input) => {
                    let s = self.exec_start_hijacked(&created, false, None).await?;
                    let (mut rd, mut wr) = tokio::io::split(s.io);
                    // Write stdin and read the output at the same time: a process may answer
                    // before it consumed its whole input.
                    let write = async {
                        wr.write_all(input).await?;
                        wr.shutdown().await
                    };
                    let read = async {
                        let mut wire = s.leftover;
                        let mut chunk = vec![0u8; 16 * 1024];
                        loop {
                            if wire.len() > max_output * 2 + 8 {
                                return Err(output_limit());
                            }
                            match rd.read(&mut chunk).await {
                                Ok(0) => return Ok(wire),
                                Ok(n) => wire.extend_from_slice(&chunk[..n]),
                                Err(e) => {
                                    return Err(EngineError::new(
                                        502,
                                        "docker_io_failed",
                                        format!("Docker API 读取失败：read {}", errno_name(&e)),
                                    ));
                                }
                            }
                        }
                    };
                    let (written, wire) = tokio::join!(write, read);
                    let wire = wire?;
                    // A process that exits without reading all of its stdin closes the pipe;
                    // that is the process's business (its exit code says so), not a transport error.
                    if let Err(e) = written {
                        if wire.is_empty() {
                            return Err(EngineError::new(
                                502,
                                "docker_io_failed",
                                format!("Docker API 失败：write {}", errno_name(&e)),
                            ));
                        }
                    }
                    wire
                }
            };
            let (stdout, stderr) = capture_docker_output(&wire, max_output)?;
            let inspected = self.inspect_exec(&created, timeout).await?;
            let exit = inspected.get("ExitCode").and_then(JsValue::as_f64);
            let verified = inspected.get("Running") == Some(&JsValue::Bool(false))
                && exit.is_some_and(|c| c.fract() == 0.0 && c >= 0.0);
            if !verified {
                return Err(EngineError::new(
                    502,
                    "docker_exec_unverified",
                    "无法确认 Docker exec 已结束及退出码",
                ));
            }
            Ok(ExecCaptured {
                stdout,
                stderr,
                exit_code: exit.unwrap_or(0.0) as i64,
            })
        };
        self.within(timeout, op).await
    }

    /// `execDetached` (`docker exec -d`): fire and forget. `Env` / `WorkingDir` only when given
    /// (Node's `execDetached` never sets them; `docker exec -d -e … -w …` does).
    pub async fn exec_detached(&self, id: &str, spec: &ExecSpec) -> Result<(), EngineError> {
        let mut b = JsObject::new();
        b.set(
            "Cmd",
            JsValue::Array(spec.cmd.iter().cloned().map(JsValue::from).collect()),
        );
        b.set("AttachStdout", false);
        b.set("AttachStderr", false);
        if !spec.user.is_empty() {
            b.set("User", spec.user.clone());
        }
        if !spec.env.is_empty() {
            b.set(
                "Env",
                JsValue::Array(spec.env.iter().cloned().map(JsValue::from).collect()),
            );
        }
        if let Some(w) = spec.workdir.as_deref().filter(|w| !w.is_empty()) {
            b.set("WorkingDir", w);
        }
        let created = self
            .exec_create(id, &JsValue::Object(b), Duration::from_secs(30))
            .await?;
        let start = JsObject::new().with("Detach", true);
        self.json(
            "POST",
            &format!("/exec/{created}/start"),
            Some(&JsValue::Object(start)),
            Duration::from_secs(30),
            &[200],
            "docker_api_error",
        )
        .await
        .map(|_| ())
    }

    /// `hijackExecStart`: `POST /exec/{id}/start` with `Upgrade: tcp`; anything but 101 is a
    /// refusal (`docker_exec_failed`). 30 s until the upgrade.
    pub async fn exec_start_hijacked(
        &self,
        exec_id: &str,
        tty: bool,
        console_size: Option<(u32, u32)>,
    ) -> Result<Hijacked<C::Io>, EngineError> {
        let path = format!("{}/start", exec_path(exec_id)?);
        let mut start = JsObject::new().with("Detach", false).with("Tty", tty);
        if let Some((rows, cols)) = console_size {
            start.set(
                "ConsoleSize",
                JsValue::Array(vec![JsValue::from(rows), JsValue::from(cols)]),
            );
        }
        let payload = jsjson::stringify(&JsValue::Object(start)).into_bytes();
        let mut wire = request_head("POST", &path, Some(payload.len()), true);
        wire.extend_from_slice(&payload);
        let connector = &self.connector;
        let fut = async move {
            let io = connector.connect().await.map_err(HttpFail::Connect)?;
            let mut conn = HttpConn {
                io,
                buf: Vec::new(),
            };
            conn.io.write_all(&wire).await.map_err(HttpFail::Io)?;
            let head = conn.read_head().await?;
            if head.status == 101 {
                return Ok(Ok(Hijacked {
                    io: conn.io,
                    leftover: conn.buf,
                }));
            }
            let mut body = Vec::new();
            conn.read_body(&head, "POST", &mut |p: &[u8]| {
                body.extend_from_slice(p);
                true
            })
            .await?;
            Ok::<_, HttpFail>(Err(RawResponse {
                status: head.status,
                headers: head.headers,
                body,
            }))
        };
        match tokio::time::timeout(Duration::from_secs(30), fut).await {
            Err(_) => Err(EngineError::new(
                504,
                "docker_timeout",
                format!("Docker API 超时：POST {path}"),
            )),
            Ok(Err(fail)) => Err(Self::transport_error(fail, "POST", &path)),
            Ok(Ok(Ok(h))) => Ok(h),
            Ok(Ok(Err(res))) => {
                let mut e = EngineError::answer("docker_exec_failed", &res);
                if !matches!(res.status, 404 | 409) {
                    e.status = 502;
                }
                Err(e)
            }
        }
    }

    /// `openExecStream`: binary-safe exec (no TTY); demux the stream with [`FrameDecoder`],
    /// write stdin raw, half-close to end it.
    pub async fn open_exec_stream(
        &self,
        id: &str,
        cmd: &[String],
        env: &[String],
        user: &str,
    ) -> Result<(String, Hijacked<C::Io>), EngineError> {
        let spec = ExecSpec {
            cmd: cmd.to_vec(),
            user: user.to_string(),
            env: env.to_vec(),
            workdir: None,
            stdin: Some(Vec::new()),
        };
        let created = self
            .exec_create(
                id,
                &Self::exec_create_body(&spec, true, true),
                Duration::from_secs(30),
            )
            .await?;
        let stream = self.exec_start_hijacked(&created, false, None).await?;
        Ok((created, stream))
    }

    /// `openExecTty(connect, id, { cmd, env, user, workingDir, cols, rows })`: `docker exec -it`
    /// (raw stream, no frames).
    pub async fn open_exec_tty(
        &self,
        id: &str,
        spec: &ExecSpec,
        cols: u32,
        rows: u32,
    ) -> Result<(String, Hijacked<C::Io>), EngineError> {
        let mut b = JsObject::new();
        b.set(
            "Cmd",
            JsValue::Array(spec.cmd.iter().cloned().map(JsValue::from).collect()),
        );
        b.set(
            "Env",
            JsValue::Array(spec.env.iter().cloned().map(JsValue::from).collect()),
        );
        b.set("Tty", true);
        b.set("AttachStdin", true);
        b.set("AttachStdout", true);
        b.set("AttachStderr", true);
        if !spec.user.is_empty() {
            b.set("User", spec.user.clone());
        }
        if let Some(w) = spec.workdir.as_deref().filter(|w| !w.is_empty()) {
            b.set("WorkingDir", w);
        }
        let created = self
            .exec_create(id, &JsValue::Object(b), Duration::from_secs(30))
            .await?;
        let stream = self
            .exec_start_hijacked(&created, true, Some((rows, cols)))
            .await?;
        Ok((created, stream))
    }

    /// `resizeExec`.
    pub async fn resize_exec(
        &self,
        exec_id: &str,
        cols: u32,
        rows: u32,
    ) -> Result<(), EngineError> {
        let path = format!("{}/resize?h={rows}&w={cols}", exec_path(exec_id)?);
        self.json(
            "POST",
            &path,
            None,
            Duration::from_secs(30),
            &[200, 201],
            "docker_api_error",
        )
        .await
        .map(|_| ())
    }

    // -- images ------------------------------------------------------------

    /// `imageIdOrNull`: the local image ID of a reference, `None` on 404.
    pub async fn image_id_or_null(&self, reference: &str) -> Result<Option<String>, EngineError> {
        self.image_id_for_platform(reference, None).await
    }

    pub async fn image_id_for_platform(
        &self,
        reference: &str,
        arch: Option<&str>,
    ) -> Result<Option<String>, EngineError> {
        let path = format!("/images/{}/json", encode_uri_component(reference));
        let res = self
            .request("GET", &path, None, Duration::from_secs(15))
            .await?;
        if res.status == 404 {
            return Ok(None);
        }
        if res.status != 200 {
            return Err(EngineError::answer("docker_api_error", &res));
        }
        Ok(res.json().and_then(|v| {
            if let Some(arch) = arch {
                if v.get("Os").and_then(JsValue::as_str) != Some("linux")
                    || v.get("Architecture").and_then(JsValue::as_str) != Some(arch)
                {
                    return None;
                }
            }
            v.get("Id")
                .filter(|i| i.truthy())
                .map(JsValue::to_js_string)
        }))
    }

    /// `pullImage`: `POST /images/create?fromImage=`, NDJSON progress, an `error` line fails.
    pub async fn pull_image(&self, image: &str) -> Result<(), EngineError> {
        self.pull_image_for_platform(image, None).await
    }

    pub async fn pull_image_for_platform(
        &self,
        image: &str,
        platform: Option<&str>,
    ) -> Result<(), EngineError> {
        let mut path = format!("/images/create?fromImage={}", encode_uri_component(image));
        if let Some(platform) = platform {
            path.push_str(&format!("&platform={}", encode_uri_component(platform)));
        }
        let mut tail = String::new();
        let mut stream_error: Option<String> = None;
        let res = self
            .request_with(
                "POST",
                &path,
                None,
                Duration::from_secs(600),
                &mut |chunk: &[u8]| {
                    tail.push_str(&String::from_utf8_lossy(chunk));
                    let lines: Vec<String> = tail.split('\n').map(str::to_string).collect();
                    tail = lines.last().cloned().unwrap_or_default();
                    for line in &lines[..lines.len() - 1] {
                        if let Ok(evt) = jsjson::parse(line) {
                            if let Some(e) = evt.get("error").filter(|e| e.truthy()) {
                                stream_error = Some(e.to_js_string());
                            }
                        }
                    }
                    true
                },
            )
            .await?;
        if res.status != 200 {
            return Err(EngineError {
                status: 502,
                code: "docker_pull_failed",
                message: docker_message(&res),
                http_status: Some(res.status),
            });
        }
        if let Some(e) = stream_error {
            return Err(EngineError::new(
                502,
                "docker_pull_failed",
                format!("拉取镜像失败：{e}"),
            ));
        }
        Ok(())
    }

    // -- networks ----------------------------------------------------------

    /// `listNetworks`.
    /// P1-2 (P1-B): Fail closed with `Err` if HTTP 200 returns malformed, non-array, or
    /// structurally invalid network entries (e.g. `[{}]` with missing/empty `Id` or `Name`),
    /// so live egress bridges/rundirs can NEVER look orphaned due to a truncated/corrupt response.
    pub async fn list_networks(&self) -> Result<Vec<JsValue>, EngineError> {
        let res = self
            .request("GET", "/networks", None, Duration::from_secs(20))
            .await?;
        if res.status != 200 {
            return Err(EngineError::answer("docker_api_error", &res));
        }
        let Some(JsValue::Array(arr)) = res.json() else {
            return Err(EngineError {
                status: 502,
                code: "docker_invalid_json",
                message: "docker GET /networks returned non-array or malformed JSON".into(),
                http_status: Some(res.status),
            });
        };
        for item in &arr {
            let valid = item.as_object().is_some_and(|obj| {
                let id_ok = obj
                    .get("Id")
                    .and_then(JsValue::as_str)
                    .is_some_and(|s| !s.trim().is_empty());
                let name_ok = obj
                    .get("Name")
                    .and_then(JsValue::as_str)
                    .is_some_and(|s| !s.trim().is_empty());
                let driver_ok = obj
                    .get("Driver")
                    .and_then(JsValue::as_str)
                    .is_some_and(|s| !s.trim().is_empty());
                id_ok && name_ok && driver_ok
            });
            if !valid {
                return Err(EngineError {
                    status: 502,
                    code: "docker_invalid_json",
                    message: "docker GET /networks entry missing non-empty Id/Name/Driver".into(),
                    http_status: Some(res.status),
                });
            }
        }
        Ok(arr)
    }

    /// `inspectNetworkOrNull`.
    /// P1-2 (P1-B): Return `Ok(None)` ONLY on HTTP 404; fail closed with `Err` on HTTP 200 with
    /// malformed, non-object, incomplete (`{Id, Name}` without `Driver`, or owned `kin-eg-*`
    /// missing `Options["com.docker.network.bridge.name"]`), or identity-mismatched JSON!
    pub async fn inspect_network(&self, name: &str) -> Result<Option<JsValue>, EngineError> {
        let path = format!("/networks/{}", encode_uri_component(name));
        let res = self
            .request("GET", &path, None, Duration::from_secs(15))
            .await?;
        if res.status == 404 {
            return Ok(None);
        }
        if res.status != 200 {
            return Err(EngineError::answer("docker_api_error", &res));
        }
        match res.json() {
            Some(v @ JsValue::Object(_)) => {
                let id_str = v
                    .get("Id")
                    .and_then(JsValue::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                let name_str = v
                    .get("Name")
                    .and_then(JsValue::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                let driver_str = v
                    .get("Driver")
                    .and_then(JsValue::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                if id_str.is_empty() || name_str.is_empty() || driver_str.is_empty() {
                    return Err(EngineError {
                        status: 502,
                        code: "docker_invalid_json",
                        message: format!(
                            "docker GET {path} object missing non-empty Id/Name/Driver"
                        ),
                        http_status: Some(res.status),
                    });
                }
                let identity_matches =
                    name_str == name || id_str == name || id_str.starts_with(name);
                if !identity_matches {
                    return Err(EngineError {
                        status: 502,
                        code: "docker_invalid_json",
                        message: format!(
                            "docker GET {path} identity mismatch: got Name={name_str}, Id={id_str}"
                        ),
                        http_status: Some(res.status),
                    });
                }
                Ok(Some(v))
            }
            _ => Err(EngineError {
                status: 502,
                code: "docker_invalid_json",
                message: format!("docker GET {path} returned malformed or non-object JSON"),
                http_status: Some(res.status),
            }),
        }
    }

    /// `createNetwork` (409 = a concurrent create won; the caller re-inspects).
    pub async fn create_network(&self, body: &JsValue) -> Result<(), EngineError> {
        let res = self
            .request(
                "POST",
                "/networks/create",
                Some(body),
                Duration::from_secs(30),
            )
            .await?;
        if res.status != 201 && res.status != 409 {
            return Err(EngineError {
                status: 502,
                code: "docker_network_failed",
                message: docker_message(&res),
                http_status: Some(res.status),
            });
        }
        Ok(())
    }

    /// Strict network delete (`P1-3`) for B4 deferred remote cleanup: never collapses HTTP 403 or
    /// 409 into `Ok(())`.
    pub async fn remove_network_strict(
        &self,
        id_or_name: &str,
    ) -> Result<NetworkDeleteOutcome, EngineError> {
        let path = format!("/networks/{}", encode_uri_component(id_or_name));
        let res = self
            .request("DELETE", &path, None, Duration::from_secs(30))
            .await?;
        match res.status {
            204 => Ok(NetworkDeleteOutcome::Removed),
            404 => Ok(NetworkDeleteOutcome::NotFound),
            403 | 409 => Ok(NetworkDeleteOutcome::InUseOrForbidden(res.status)),
            _ => Err(EngineError {
                status: 502,
                code: "docker_network_failed",
                message: docker_message(&res),
                http_status: Some(res.status),
            }),
        }
    }

    /// `removeNetwork` (404 gone; 403/409 still in use — kept).
    pub async fn remove_network(&self, name: &str) -> Result<(), EngineError> {
        let path = format!("/networks/{}", encode_uri_component(name));
        let res = self
            .request("DELETE", &path, None, Duration::from_secs(30))
            .await?;
        if matches!(res.status, 204 | 404 | 403 | 409) {
            return Ok(());
        }
        Err(EngineError {
            status: 502,
            code: "docker_network_failed",
            message: docker_message(&res),
            http_status: Some(res.status),
        })
    }

    /// `connectContainerToNetwork`.
    pub async fn connect_network(
        &self,
        network: &str,
        container: &str,
        endpoint: &JsValue,
    ) -> Result<(), EngineError> {
        let body = JsObject::new()
            .with("Container", container)
            .with("EndpointConfig", endpoint.clone());
        self.json(
            "POST",
            &format!("/networks/{}/connect", encode_uri_component(network)),
            Some(&JsValue::Object(body)),
            Duration::from_secs(30),
            &[200, 204],
            "docker_api_error",
        )
        .await
        .map(|_| ())
    }

    /// `disconnectContainerFromNetwork` (404 = already detached).
    pub async fn disconnect_network(
        &self,
        network: &str,
        container: &str,
    ) -> Result<(), EngineError> {
        let body = JsObject::new().with("Container", container);
        self.json(
            "POST",
            &format!("/networks/{}/disconnect", encode_uri_component(network)),
            Some(&JsValue::Object(body)),
            Duration::from_secs(30),
            &[200, 204, 404],
            "docker_api_error",
        )
        .await
        .map(|_| ())
    }
}

// ---------------------------------------------------------------------------
// `docker inspect --format INSPECT_FORMAT` from the inspect document

/// `{{.Field}}` of a typed Go field: a missing key prints the zero value (`""`, `0`, `false`),
/// a nil pointer `<nil>`.
#[derive(Clone, Copy)]
enum GoType {
    Str,
    Int,
    Bool,
    PtrBool,
}

fn go_field(v: Option<&JsValue>, t: GoType) -> String {
    match (v, t) {
        (None | Some(JsValue::Null), GoType::Str) => String::new(),
        (None | Some(JsValue::Null), GoType::Int) => "0".into(),
        (None | Some(JsValue::Null), GoType::Bool) => "false".into(),
        (None | Some(JsValue::Null), GoType::PtrBool) => "<nil>".into(),
        (Some(JsValue::Number(n)), _) if n.fract() == 0.0 && n.abs() < 9.0e15 => {
            format!("{}", *n as i64)
        }
        (Some(JsValue::Number(n)), _) => jsjson::js_number_to_string(*n),
        (Some(JsValue::Bool(b)), _) => b.to_string(),
        (Some(JsValue::String(s)), _) => s.clone(),
        (Some(other), _) => jsjson::stringify(other),
    }
}

fn path<'a>(doc: &'a JsValue, keys: &[&str]) -> Option<&'a JsValue> {
    keys.iter().try_fold(doc, |v, k| v.get(k))
}

/// The line `docker inspect --format INSPECT_FORMAT` prints (without the newline) for an
/// inspect document: the CLI decodes into typed structs, so absent fields print their zero
/// value, a nil `*bool` (`HostConfig.Init`) `<nil>`, `{{json …}}` of a nil list `null`, a
/// missing label `""`.
pub fn render_inspect_line(doc: &JsValue) -> String {
    let label = |k: &str| {
        path(doc, &["Config", "Labels", k])
            .and_then(JsValue::as_str)
            .unwrap_or("")
            .to_string()
    };
    let security = match path(doc, &["HostConfig", "SecurityOpt"]) {
        None | Some(JsValue::Null) => "null".to_string(),
        Some(v) => jsjson::stringify(v),
    };
    use GoType::*;
    [
        go_field(path(doc, &["State", "Running"]), Bool),
        go_field(path(doc, &["State", "Pid"]), Int),
        go_field(path(doc, &["HostConfig", "NetworkMode"]), Str),
        go_field(path(doc, &["State", "StartedAt"]), Str),
        go_field(path(doc, &["Config", "Image"]), Str),
        go_field(path(doc, &["Config", "Hostname"]), Str),
        label("kin.vm.runtime"),
        label("kin.vm.role"),
        go_field(path(doc, &["State", "Restarting"]), Bool),
        go_field(path(doc, &["HostConfig", "RestartPolicy", "Name"]), Str),
        security,
        go_field(path(doc, &["HostConfig", "Init"]), PtrBool),
        go_field(doc.get("Image"), Str),
    ]
    .join("|")
}

/// [`ContainerDetails`] from an inspect document (name = what the caller inspected).
pub fn container_details(name: &str, doc: &JsValue, public_ip: &str) -> ContainerDetails {
    let line = render_inspect_line(doc);
    let info = parse_inspect_stdout(name, &line, public_ip);
    // `{{json .Config.Env}}` → JSON.parse: a nil list is `null` (= no rows).
    let env = match path(doc, &["Config", "Env"]) {
        Some(JsValue::Array(a)) => Some(a.iter().map(JsValue::to_js_string).collect()),
        _ => Some(Vec::new()),
    };
    ContainerDetails {
        id: doc
            .get("Id")
            .and_then(JsValue::as_str)
            .unwrap_or("")
            .to_string(),
        inspected: InspectedContainer {
            info,
            env,
            mounts: Some(doc.get("Mounts").cloned().unwrap_or(JsValue::Null)),
        },
    }
}

impl<C: DockerConnector> DockerApi for Engine<C> {
    async fn inspect(&self, name_or_id: &str) -> Result<ContainerDetails, DockerError> {
        match self.inspect_container(name_or_id).await {
            Ok(Some(doc)) => Ok(container_details(name_or_id, &doc, &self.public_ip)),
            Ok(None) => Err(DockerError::NotFound),
            Err(e) => Err(e.into_docker(Missing::Container)),
        }
    }

    async fn create(&self, spec: &ContainerSpec) -> Result<String, DockerError> {
        let body = crate::engine_create::create_body(spec).map_err(|e| DockerError::Api {
            status: 400,
            message: e.to_string(),
        })?;
        self.create_container(spec.name(), &body)
            .await
            .map_err(|e| e.into_docker(Missing::Image))
    }

    async fn start(&self, id: &str) -> Result<(), DockerError> {
        self.container_action(id, "start", None)
            .await
            .map_err(|e| e.into_docker(Missing::Container))
    }

    async fn stop(&self, id: &str, timeout_secs: u32) -> Result<(), DockerError> {
        self.container_action(id, "stop", Some(timeout_secs))
            .await
            .map_err(|e| e.into_docker(Missing::Container))
    }

    /// `docker rm [-f] <id>` (no `-v`, as Node's local teardown).
    async fn remove(&self, id: &str, force: bool) -> Result<(), DockerError> {
        self.remove_container(id, force, false)
            .await
            .map_err(|e| e.into_docker(Missing::Container))
    }

    /// `execCapture` defaults (10 s, 64 KiB); callers with their own budget use
    /// [`crate::slot_exec::run_in_slot`] / [`Engine::exec_capture`].
    async fn exec(&self, id: &str, req: &ExecRequest) -> Result<ExecOutput, DockerError> {
        if req.tty {
            return Err(DockerError::Api {
                status: 400,
                message: "a TTY exec is interactive; use open_exec_tty".into(),
            });
        }
        let spec = ExecSpec {
            cmd: req.cmd.clone(),
            user: req.user.clone(),
            env: req.env.clone(),
            workdir: req.workdir.clone(),
            stdin: req.stdin.clone(),
        };
        let out = self
            .exec_capture(id, &spec, EXEC_DEFAULT_TIMEOUT, EXEC_DEFAULT_MAX_OUTPUT)
            .await
            .map_err(|e| e.into_docker(Missing::Container))?;
        Ok(ExecOutput {
            exit_code: out.exit_code,
            stdout: out.stdout,
            stderr: out.stderr,
        })
    }

    async fn update(&self, id: &str, req: &UpdateRequest) -> Result<(), DockerError> {
        let mut body = JsObject::new();
        if let Some(m) = req.memory_bytes {
            body.set("Memory", m);
        }
        if let Some(m) = req.memory_swap_bytes {
            body.set("MemorySwap", m);
        }
        if let Some(p) = &req.restart_policy {
            // `docker update --restart <p>`
            body.set(
                "RestartPolicy",
                JsObject::new()
                    .with("Name", p.clone())
                    .with("MaximumRetryCount", 0),
            );
        }
        self.update_container(id, &JsValue::Object(body), Duration::from_secs(15))
            .await
            .map(|_| ())
            .map_err(|e| e.into_docker(Missing::Container))
    }

    async fn image_id(&self, reference: &str) -> Result<Option<String>, DockerError> {
        self.image_id_or_null(reference)
            .await
            .map_err(|e| e.into_docker(Missing::Image))
    }

    async fn networks(&self) -> Result<Vec<NetworkInfo>, DockerError> {
        let rows = self
            .list_networks()
            .await
            .map_err(|e| e.into_docker(Missing::Network))?;
        Ok(rows
            .iter()
            .map(|n| NetworkInfo {
                id: n.get("Id").map(JsValue::to_js_string).unwrap_or_default(),
                name: n.get("Name").map(JsValue::to_js_string).unwrap_or_default(),
                driver: n
                    .get("Driver")
                    .map(JsValue::to_js_string)
                    .unwrap_or_default(),
            })
            .collect())
    }
}

#[cfg(test)]
mod p1_2_network_json_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn p1_2_rejects_malformed_and_non_array_200_network_responses() {
        let sock = std::env::temp_dir().join(format!(
            "vm2-docker-p12-{}-{}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_file(&sock);
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let srv = tokio::spawn(async move {
            let mut list_calls = 0usize;
            for _ in 0..7 {
                let Ok((mut s, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let (status, body) = if req.starts_with("GET /networks/kin-eg-bad ") {
                    ("200 OK", "{not-valid-json")
                } else if req.starts_with("GET /networks/kin-eg-empty ") {
                    // Valid JSON object `{}` missing Id/Name/Driver!
                    ("200 OK", "{}")
                } else if req.starts_with("GET /networks/kin-eg-px-live ") {
                    // Valid JSON `{Id, Name}` without Driver or bridge!
                    ("200 OK", r#"{"Id":"net-1","Name":"kin-eg-px-live"}"#)
                } else if req.starts_with("GET /networks/kin-eg-mismatch ") {
                    // Inspect returns a DIFFERENT network Name/Id than requested!
                    (
                        "200 OK",
                        r#"{"Id":"net-other","Name":"kin-eg-other","Driver":"bridge","Options":{"com.docker.network.bridge.name":"kegother"}}"#,
                    )
                } else if req.starts_with("GET /networks/kin-eg-404 ") {
                    ("404 Not Found", "{\"message\":\"no such network\"}")
                } else {
                    list_calls += 1;
                    if list_calls == 1 {
                        // HTTP 200 returning a JSON object instead of an array!
                        ("200 OK", "{\"unexpected\":\"object\"}")
                    } else {
                        // Valid JSON array containing unnamed/driverless object `[{}]`!
                        ("200 OK", "[{}]")
                    }
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let eng = Engine::new(UnixConnector::new(sock.to_string_lossy().as_ref()), "");
        let err_list = eng
            .list_networks()
            .await
            .expect_err("200 non-array /networks must return Err, never []");
        assert_eq!(err_list.code, "docker_invalid_json");

        let err_empty_row = eng
            .list_networks()
            .await
            .expect_err("200 [{}] /networks must return Err, never unnamed rows");
        assert_eq!(err_empty_row.code, "docker_invalid_json");

        let err_insp = eng
            .inspect_network("kin-eg-bad")
            .await
            .expect_err("200 malformed /networks/<name> must return Err, never Ok(None)");
        assert_eq!(err_insp.code, "docker_invalid_json");

        let err_empty_insp = eng
            .inspect_network("kin-eg-empty")
            .await
            .expect_err("200 {} /networks/<name> must return Err, never empty NetworkView");
        assert_eq!(err_empty_insp.code, "docker_invalid_json");

        let err_partial = eng
            .inspect_network("kin-eg-px-live")
            .await
            .expect_err("200 {Id,Name} without Driver/bridge must return Err");
        assert_eq!(err_partial.code, "docker_invalid_json");

        let err_mismatch = eng
            .inspect_network("kin-eg-mismatch")
            .await
            .expect_err("200 inspect returning wrong Name/Id must return Err");
        assert_eq!(err_mismatch.code, "docker_invalid_json");

        let ok_404 = eng
            .inspect_network("kin-eg-404")
            .await
            .expect("404 inspect returns Ok(None)");
        assert!(ok_404.is_none());

        srv.abort();
        let _ = std::fs::remove_file(&sock);
    }

    #[tokio::test]
    async fn p1_3_remove_network_strict_distinguishes_204_404_from_403_and_409() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::UnixListener;

        let sock = std::env::temp_dir().join(format!(
            "vm2-docker-del-strict-{}-{}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();

        let srv = tokio::spawn(async move {
            let responses = [
                (403u16, r#"{"message":"network forbidden"}"#),
                (409u16, r#"{"message":"network has active endpoints"}"#),
                (404u16, r#"{"message":"no such network"}"#),
                (204u16, ""),
            ];
            for (status, body) in responses {
                let Ok((mut s, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 {status} TEST\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let eng = Engine::new(UnixConnector::new(sock.to_string_lossy().as_ref()), "");
        assert_eq!(
            eng.remove_network_strict("net-id-1").await.unwrap(),
            NetworkDeleteOutcome::InUseOrForbidden(403)
        );
        assert_eq!(
            eng.remove_network_strict("net-id-1").await.unwrap(),
            NetworkDeleteOutcome::InUseOrForbidden(409)
        );
        assert_eq!(
            eng.remove_network_strict("net-id-1").await.unwrap(),
            NetworkDeleteOutcome::NotFound
        );
        assert_eq!(
            eng.remove_network_strict("net-id-1").await.unwrap(),
            NetworkDeleteOutcome::Removed
        );

        srv.abort();
        let _ = std::fs::remove_file(&sock);
    }
}
