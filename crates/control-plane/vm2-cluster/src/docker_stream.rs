//! Streaming Docker Engine requests on a node (`dockerRequest` with `stream` / `onChunk`,
//! docker-remote.mjs:41): an uploaded body (the gzip build context, sent chunked like Node's
//! piped request) and a progressively read NDJSON answer (`POST /build`, `POST /images/create`).
//! vm2-slot's Engine client only sends JSON bodies, so these two calls live here.

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use vm2_slot::docker_engine::{DockerConnector, MAX_RESPONSE_BYTES};

use crate::error::{ClusterError, ClusterResult};

/// The answer of one exchange (body capped at `MAX_RESPONSE_BYTES`, like Node).
pub struct StreamResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

/// `dockerMessage(res)` on a raw body.
pub fn docker_message(status: u16, body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body).to_string();
    match serde_json::from_str::<serde_json::Value>(&text) {
        Ok(v) => match v.get("message") {
            Some(serde_json::Value::String(m)) if !m.is_empty() => m.clone(),
            Some(m) if !m.is_null() && m != &serde_json::Value::Bool(false) => {
                vm2_slot::json_bridge::from_serde(m).to_js_string()
            }
            _ => text,
        },
        Err(_) if text.is_empty() => format!("HTTP {status}"),
        Err(_) => text,
    }
}

fn io_fail(e: impl std::fmt::Display) -> ClusterError {
    ClusterError::new(502, "docker_io_failed", format!("Docker API 失败：{e}"))
}

/// One request on a fresh connection. `upload` = `(content-type, body pieces)`.
pub async fn exchange<C: DockerConnector>(
    connector: &C,
    method: &str,
    path: &str,
    upload: Option<(&str, mpsc::Receiver<ClusterResult<Vec<u8>>>)>,
    timeout: Duration,
    on_chunk: &mut (dyn FnMut(&[u8]) + Send),
) -> ClusterResult<StreamResponse> {
    let work = async {
        let mut io = connector
            .connect()
            .await
            .map_err(|e| ClusterError::new(e.status, e.code, e.message))?;
        let mut head = format!("{method} {path} HTTP/1.1\r\n");
        let chunked = upload.is_some();
        if let Some((ct, _)) = &upload {
            head.push_str(&format!("content-type: {ct}\r\n"));
        }
        head.push_str("Host: docker\r\nConnection: close\r\n");
        if chunked {
            head.push_str("Transfer-Encoding: chunked\r\n");
        } else if !matches!(method, "GET" | "HEAD" | "DELETE" | "OPTIONS" | "TRACE") {
            head.push_str("Content-Length: 0\r\n");
        }
        head.push_str("\r\n");
        io.write_all(head.as_bytes()).await.map_err(io_fail)?;
        if let Some((_, mut rx)) = upload {
            while let Some(piece) = rx.recv().await {
                let piece = piece.map_err(|e| {
                    ClusterError::new(502, "docker_io_failed", format!("上传失败：{}", e.message))
                })?;
                if piece.is_empty() {
                    continue;
                }
                io.write_all(format!("{:x}\r\n", piece.len()).as_bytes())
                    .await
                    .map_err(io_fail)?;
                io.write_all(&piece).await.map_err(io_fail)?;
                io.write_all(b"\r\n").await.map_err(io_fail)?;
            }
            io.write_all(b"0\r\n\r\n").await.map_err(io_fail)?;
        }
        io.flush().await.map_err(io_fail)?;
        // Head.
        let mut buf: Vec<u8> = Vec::new();
        let mut chunk = vec![0u8; 64 * 1024];
        let (status, headers, used) = loop {
            let mut hs = [httparse::EMPTY_HEADER; 64];
            let mut res = httparse::Response::new(&mut hs);
            match res.parse(&buf) {
                Ok(httparse::Status::Complete(used)) => {
                    let hv: Vec<(String, String)> = res
                        .headers
                        .iter()
                        .map(|h| {
                            (
                                h.name.to_ascii_lowercase(),
                                String::from_utf8_lossy(h.value).trim().to_string(),
                            )
                        })
                        .collect();
                    break (res.code.unwrap_or(0), hv, used);
                }
                Ok(httparse::Status::Partial) => {}
                Err(_) => return Err(io_fail("Parse Error: Invalid response")),
            }
            let n = io.read(&mut chunk).await.map_err(io_fail)?;
            if n == 0 {
                return Err(io_fail("socket hang up"));
            }
            buf.extend_from_slice(&chunk[..n]);
        };
        buf.drain(..used);
        let header = |n: &str| {
            headers
                .iter()
                .find(|(k, _)| k == n)
                .map(|(_, v)| v.to_ascii_lowercase())
        };
        let mut body = Vec::new();
        let mut keep = |piece: &[u8], body: &mut Vec<u8>| {
            on_chunk(piece);
            if body.len() < MAX_RESPONSE_BYTES {
                body.extend_from_slice(piece);
            }
        };
        let premature = || {
            ClusterError::new(
                502,
                "docker_io_failed",
                format!("Docker API 连接提前关闭：{method} {path}"),
            )
        };
        if matches!(status, 204 | 304) || method == "HEAD" {
        } else if header("transfer-encoding").is_some_and(|t| t.ends_with("chunked")) {
            loop {
                let (used, size) = loop {
                    match httparse::parse_chunk_size(&buf) {
                        Ok(httparse::Status::Complete(x)) => break x,
                        Ok(httparse::Status::Partial) => {
                            let n = io.read(&mut chunk).await.map_err(io_fail)?;
                            if n == 0 {
                                return Err(premature());
                            }
                            buf.extend_from_slice(&chunk[..n]);
                        }
                        Err(_) => return Err(io_fail("Parse Error: Invalid response")),
                    }
                };
                buf.drain(..used);
                if size == 0 {
                    break;
                }
                let mut left = size as usize;
                while left > 0 {
                    if buf.is_empty() {
                        let n = io.read(&mut chunk).await.map_err(io_fail)?;
                        if n == 0 {
                            return Err(premature());
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    let take = left.min(buf.len());
                    let piece: Vec<u8> = buf.drain(..take).collect();
                    left -= take;
                    keep(&piece, &mut body);
                }
                while buf.len() < 2 {
                    let n = io.read(&mut chunk).await.map_err(io_fail)?;
                    if n == 0 {
                        return Err(premature());
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                buf.drain(..2);
            }
        } else if let Some(len) = header("content-length") {
            let mut left: usize = len.parse().map_err(|_| io_fail("bad content-length"))?;
            while left > 0 {
                if buf.is_empty() {
                    let n = io.read(&mut chunk).await.map_err(io_fail)?;
                    if n == 0 {
                        return Err(premature());
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let take = left.min(buf.len());
                let piece: Vec<u8> = buf.drain(..take).collect();
                left -= take;
                keep(&piece, &mut body);
            }
        } else {
            loop {
                if !buf.is_empty() {
                    let piece = std::mem::take(&mut buf);
                    keep(&piece, &mut body);
                }
                match io.read(&mut chunk).await {
                    Ok(0) => break,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    Err(e) => return Err(io_fail(e)),
                }
            }
        }
        Ok(StreamResponse { status, body })
    };
    match tokio::time::timeout(timeout, work).await {
        Ok(r) => r,
        Err(_) => Err(ClusterError::new(
            504,
            "docker_timeout",
            format!("Docker API 超时：{method} {path}"),
        )),
    }
}

/// NDJSON progress (`pullImage` / `buildImage` `onChunk`): keeps the last partial line, reports
/// `stream || status || error` of every complete line, remembers the last `error`.
pub struct NdjsonProgress<'a> {
    tail: String,
    pub stream_error: Option<String>,
    /// `buildImage` reads `evt.stream` first; `pullImage` only `status || error`.
    with_stream: bool,
    on_log: &'a mut (dyn FnMut(String) + Send),
}

impl<'a> NdjsonProgress<'a> {
    pub fn new(with_stream: bool, on_log: &'a mut (dyn FnMut(String) + Send)) -> Self {
        Self {
            tail: String::new(),
            stream_error: None,
            with_stream,
            on_log,
        }
    }

    pub fn push(&mut self, chunk: &[u8]) {
        self.tail.push_str(&String::from_utf8_lossy(chunk));
        self.tail = crate::ssh::text::js_slice_tail(&self.tail, 65_536);
        let mut lines: Vec<String> = self.tail.split('\n').map(str::to_string).collect();
        self.tail = lines.pop().unwrap_or_default();
        for line in lines {
            if crate::ssh::text::js_trim(&line).is_empty() {
                continue;
            }
            let Ok(evt) = serde_json::from_str::<serde_json::Value>(&line) else {
                continue;
            };
            let truthy = |k: &str| {
                evt.get(k)
                    .filter(|v| {
                        !matches!(v, serde_json::Value::Null | serde_json::Value::Bool(false))
                    })
                    .filter(|v| v.as_str() != Some(""))
                    .filter(|v| v.as_f64() != Some(0.0))
            };
            let js = |v: &serde_json::Value| vm2_slot::json_bridge::from_serde(v).to_js_string();
            if let Some(e) = truthy("error") {
                self.stream_error = Some(js(e));
            }
            let text = (if self.with_stream {
                truthy("stream")
            } else {
                None
            })
            .or_else(|| truthy("status"))
            .or_else(|| truthy("error"));
            if let Some(t) = text {
                (self.on_log)(js(t));
            }
        }
    }
}
