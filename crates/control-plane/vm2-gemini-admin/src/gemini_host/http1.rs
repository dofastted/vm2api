//! Minimal HTTP/1.1 client over a Unix socket, written for byte-exact requests.
//!
//! Node's `http.request` writes header names with the caller's casing, in insertion order,
//! then appends `Host`/`Connection` when the caller did not set them. hyper lowercases and
//! reorders, so the Gemini clients build request heads here instead. Responses are parsed
//! with `httparse`; bodies honour chunked / Content-Length / read-until-close framing like
//! llhttp does for responses.
//!
//! The write and the read of a request run concurrently: when the peer answers early and
//! closes (a size rejection before it read the body), the answer is still read and wins over
//! the broken write. Node races the two and often reports only the write error (`EPIPE`),
//! which is how gemini #3820 surfaced as a retryable 503; see DIFFERENCES.md.

use bytes::{Buf, Bytes, BytesMut};
use std::io;
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

/// Node's default `maxHeaderSize`.
const MAX_HEAD_BYTES: usize = 16 * 1024;
const WRITE_SLICE: usize = 256 * 1024;

/// Encodes a request head: `POST <path> HTTP/1.1`, the headers in order, a blank line.
/// Header values are latin1 strings (what Node holds for inbound header values); characters
/// above U+00FF are not representable and the caller must drop them before.
pub fn encode_head(method: &str, path: &str, headers: &[(String, String)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(128 + headers.len() * 48);
    out.extend_from_slice(method.as_bytes());
    out.push(b' ');
    out.extend_from_slice(path.as_bytes());
    out.extend_from_slice(b" HTTP/1.1\r\n");
    for (name, value) in headers {
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(b": ");
        out.extend(value.chars().map(|c| c as u32 as u8));
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"\r\n");
    out
}

/// True when every char fits Node's header-value check (`[\t\x20-\x7e\x80-\xff]`).
pub fn valid_header_value(value: &str) -> bool {
    value
        .chars()
        .all(|c| c == '\t' || (' '..='\u{7e}').contains(&c) || ('\u{80}'..='\u{ff}').contains(&c))
}

/// True when Node would accept the request path (`/[^!-ÿ]/` rejects).
pub fn valid_request_path(path: &str) -> bool {
    !path.is_empty() && path.chars().all(|c| ('\u{21}'..='\u{ff}').contains(&c))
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
            libc::EAGAIN => "EAGAIN",
            libc::ETIMEDOUT => "ETIMEDOUT",
            libc::ENAMETOOLONG => "ENAMETOOLONG",
            libc::EINVAL => "EINVAL",
            libc::ELOOP => "ELOOP",
            libc::EMFILE => "EMFILE",
            libc::ENFILE => "ENFILE",
            libc::ENOMEM => "ENOMEM",
            libc::ENOBUFS => "ENOBUFS",
            libc::ENOTSOCK => "ENOTSOCK",
            libc::EPROTOTYPE => "EPROTOTYPE",
            libc::ECONNABORTED => "ECONNABORTED",
            libc::ENOTCONN => "ENOTCONN",
            libc::EISDIR => "EISDIR",
            libc::EINTR => "EINTR",
            _ => "EUNKNOWN",
        };
    }
    match err.kind() {
        io::ErrorKind::NotFound => "ENOENT",
        io::ErrorKind::PermissionDenied => "EACCES",
        io::ErrorKind::ConnectionRefused => "ECONNREFUSED",
        io::ErrorKind::ConnectionReset => "ECONNRESET",
        io::ErrorKind::BrokenPipe => "EPIPE",
        io::ErrorKind::UnexpectedEof => "ECONNRESET",
        io::ErrorKind::InvalidInput => "ENAMETOOLONG",
        io::ErrorKind::TimedOut => "ETIMEDOUT",
        _ => "EUNKNOWN",
    }
}

/// Connects to a Unix socket; the error is the libuv errno name.
pub async fn connect(path: &Path) -> Result<UnixStream, &'static str> {
    UnixStream::connect(path).await.map_err(|e| errno_name(&e))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WriteFailure {
    pub code: &'static str,
    /// Bytes of the request (head + body) accepted by the socket before the failure.
    pub written: usize,
    pub total: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExchangeError {
    /// The request could not be written in full and no response head followed.
    Write(WriteFailure),
    /// The connection failed or closed before a complete response head (`socket hang up`).
    Read { code: &'static str },
    /// The response head did not parse (llhttp error name).
    Parse { code: &'static str },
}

impl ExchangeError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Write(w) => w.code,
            Self::Read { code } | Self::Parse { code } => code,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResponseHead {
    pub status: u16,
    /// Header names as sent, values as latin1 strings (Node's view).
    pub headers: Vec<(String, String)>,
}

impl ResponseHead {
    /// First value of a header, case-insensitive (Node keeps the first `content-type`).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// `String(res.headers['content-type'] || '').split(';')[0].trim().toLowerCase()`.
    pub fn media_type(&self) -> String {
        let raw = self.header("content-type").unwrap_or("");
        vm2_catalog::gemini_policy::js::trim(raw.split(';').next().unwrap_or("")).to_lowercase()
    }
}

#[derive(Debug, Clone, Copy)]
enum Framing {
    Length(u64),
    Chunked(ChunkState),
    Close,
    Empty,
}

#[derive(Debug, Clone, Copy)]
enum ChunkState {
    Size,
    Data(u64),
    DataCrlf,
    Trailers,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BodyError {
    /// The peer closed before the declared end (`'aborted'`, code `ECONNRESET`).
    Aborted,
    /// Socket error while reading.
    Io(&'static str),
    /// Bad chunked framing (llhttp error name).
    Malformed(&'static str),
}

/// A response body being read off the socket. Holds the whole stream so the write side
/// stays open (Node never half-closes a request; a FIN could read as a disconnect).
#[derive(Debug)]
pub struct Body {
    stream: UnixStream,
    buf: BytesMut,
    framing: Framing,
    done: bool,
}

impl Body {
    /// Next piece of the body; `Ok(None)` at the end.
    pub async fn next_chunk(&mut self) -> Result<Option<Bytes>, BodyError> {
        loop {
            if self.done {
                return Ok(None);
            }
            match self.framing {
                Framing::Empty => {
                    self.done = true;
                    return Ok(None);
                }
                Framing::Close => {
                    if !self.buf.is_empty() {
                        return Ok(Some(self.buf.split().freeze()));
                    }
                    if self.fill().await? == 0 {
                        self.done = true;
                        return Ok(None);
                    }
                }
                Framing::Length(remaining) => {
                    if remaining == 0 {
                        self.done = true;
                        return Ok(None);
                    }
                    if !self.buf.is_empty() {
                        let take = remaining.min(self.buf.len() as u64) as usize;
                        self.framing = Framing::Length(remaining - take as u64);
                        return Ok(Some(self.buf.split_to(take).freeze()));
                    }
                    if self.fill().await? == 0 {
                        return Err(BodyError::Aborted);
                    }
                }
                Framing::Chunked(ChunkState::Size) => match httparse::parse_chunk_size(&self.buf) {
                    Ok(httparse::Status::Complete((used, size))) => {
                        self.buf.advance(used);
                        self.framing = Framing::Chunked(if size == 0 {
                            ChunkState::Trailers
                        } else {
                            ChunkState::Data(size)
                        });
                    }
                    Ok(httparse::Status::Partial) => {
                        if self.buf.len() > 1024 {
                            return Err(BodyError::Malformed("HPE_INVALID_CHUNK_SIZE"));
                        }
                        if self.fill().await? == 0 {
                            return Err(BodyError::Aborted);
                        }
                    }
                    Err(_) => return Err(BodyError::Malformed("HPE_INVALID_CHUNK_SIZE")),
                },
                Framing::Chunked(ChunkState::Data(remaining)) => {
                    if !self.buf.is_empty() {
                        let take = remaining.min(self.buf.len() as u64) as usize;
                        let left = remaining - take as u64;
                        self.framing = Framing::Chunked(if left == 0 {
                            ChunkState::DataCrlf
                        } else {
                            ChunkState::Data(left)
                        });
                        return Ok(Some(self.buf.split_to(take).freeze()));
                    }
                    if self.fill().await? == 0 {
                        return Err(BodyError::Aborted);
                    }
                }
                Framing::Chunked(ChunkState::DataCrlf) => {
                    if self.buf.len() >= 2 {
                        if &self.buf[..2] != b"\r\n" {
                            return Err(BodyError::Malformed("HPE_STRICT"));
                        }
                        self.buf.advance(2);
                        self.framing = Framing::Chunked(ChunkState::Size);
                    } else if self.fill().await? == 0 {
                        return Err(BodyError::Aborted);
                    }
                }
                Framing::Chunked(ChunkState::Trailers) => {
                    if let Some(pos) = find_crlf(&self.buf) {
                        self.buf.advance(pos + 2);
                        if pos == 0 {
                            self.done = true;
                            return Ok(None);
                        }
                    } else {
                        if self.buf.len() > MAX_HEAD_BYTES {
                            return Err(BodyError::Malformed("HPE_HEADER_OVERFLOW"));
                        }
                        if self.fill().await? == 0 {
                            return Err(BodyError::Aborted);
                        }
                    }
                }
            }
        }
    }

    async fn fill(&mut self) -> Result<usize, BodyError> {
        if self.buf.capacity() - self.buf.len() < 8192 {
            self.buf.reserve(64 * 1024);
        }
        match self.stream.read_buf(&mut self.buf).await {
            Ok(n) => Ok(n),
            // UDS: data the peer sent before closing is delivered first, then its reset.
            Err(e) => Err(match errno_name(&e) {
                "ECONNRESET" if matches!(self.framing, Framing::Close) => {
                    self.done = true;
                    return Ok(0);
                }
                "ECONNRESET" => BodyError::Aborted,
                code => BodyError::Io(code),
            }),
        }
    }
}

fn find_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(2).position(|w| w == b"\r\n")
}

/// A response whose head has been read.
#[derive(Debug)]
pub struct Response {
    pub head: ResponseHead,
    pub body: Body,
    /// Set when the response arrived although the request was not written in full.
    pub write_failure: Option<WriteFailure>,
}

/// Writes `head` + `body` and reads the response head, concurrently.
///
/// When the write breaks, the read keeps going for up to `early_grace` so a response the peer
/// sent before closing still wins; without one the write failure is returned. Timeouts and
/// cancellation are the caller's (drop the future to abort; the socket closes with it).
pub async fn exchange(
    mut stream: UnixStream,
    head: &[u8],
    body: &[u8],
    early_grace: Duration,
) -> Result<Response, ExchangeError> {
    let total = head.len() + body.len();
    let mut written = 0usize;
    let mut buf = BytesMut::with_capacity(8192);
    let mut write_failure: Option<WriteFailure> = None;
    let mut grace_until: Option<tokio::time::Instant> = None;
    let parsed = {
        let (mut rd, mut wr) = stream.split();
        loop {
            match parse_head(&buf)? {
                HeadParse::Complete(parsed)
                    if parsed.status >= 100 && parsed.status < 200 && parsed.status != 101 =>
                {
                    buf.advance(parsed.used);
                    continue;
                }
                HeadParse::Complete(parsed) => {
                    buf.advance(parsed.used);
                    break parsed;
                }
                HeadParse::Partial => {}
            }
            let writing = write_failure.is_none() && written < total;
            let pending: &[u8] = if written < head.len() {
                &head[written..]
            } else if written < total {
                &body[written - head.len()..]
            } else {
                &[]
            };
            let slice = &pending[..pending.len().min(WRITE_SLICE)];
            let grace = grace_until;
            tokio::select! {
                biased;
                r = rd.read_buf(&mut buf) => match r {
                    Ok(0) => return Err(closed_early(write_failure, "ECONNRESET", written, total)),
                    Ok(_) => {
                        if buf.len() > MAX_HEAD_BYTES {
                            return Err(ExchangeError::Parse { code: "HPE_HEADER_OVERFLOW" });
                        }
                    }
                    Err(e) => return Err(closed_early(write_failure, errno_name(&e), written, total)),
                },
                w = wr.write(slice), if writing => match w {
                    Ok(0) => {
                        write_failure = Some(WriteFailure { code: "EPIPE", written, total });
                        grace_until = Some(tokio::time::Instant::now() + early_grace);
                    }
                    Ok(n) => written += n,
                    Err(e) => {
                        write_failure = Some(WriteFailure { code: errno_name(&e), written, total });
                        grace_until = Some(tokio::time::Instant::now() + early_grace);
                    }
                },
                _ = sleep_until_opt(grace), if grace.is_some() => {
                    if let Some(w) = write_failure {
                        return Err(ExchangeError::Write(w));
                    }
                }
            }
        }
    };
    let framing = framing_for(&parsed)?;
    let write_failure = match write_failure {
        Some(w) => Some(w),
        None if written < total => Some(WriteFailure {
            code: "EARLY_RESPONSE",
            written,
            total,
        }),
        None => None,
    };
    if written >= total {
        // Flush is a no-op for UnixStream but keeps the intent explicit.
        let _ = stream.flush().await;
    }
    Ok(Response {
        head: ResponseHead {
            status: parsed.status,
            headers: parsed.headers.clone(),
        },
        body: Body {
            stream,
            buf,
            framing,
            done: false,
        },
        write_failure,
    })
}

/// The connection ended before a response head. If the request was not fully written, the
/// peer cut the upload short (whichever side noticed first: our write or our read).
fn closed_early(
    write_failure: Option<WriteFailure>,
    code: &'static str,
    written: usize,
    total: usize,
) -> ExchangeError {
    match write_failure {
        Some(w) => ExchangeError::Write(w),
        None if written < total => ExchangeError::Write(WriteFailure {
            code,
            written,
            total,
        }),
        None => ExchangeError::Read { code },
    }
}

async fn sleep_until_opt(at: Option<tokio::time::Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

struct ParsedHead {
    status: u16,
    headers: Vec<(String, String)>,
    used: usize,
}

enum HeadParse {
    Complete(ParsedHead),
    Partial,
}

fn parse_head(buf: &[u8]) -> Result<HeadParse, ExchangeError> {
    if buf.is_empty() {
        return Ok(HeadParse::Partial);
    }
    let mut headers = [httparse::EMPTY_HEADER; 128];
    let mut resp = httparse::Response::new(&mut headers);
    match resp.parse(buf) {
        Ok(httparse::Status::Complete(used)) => {
            let status = resp.code.unwrap_or(0);
            let headers = resp
                .headers
                .iter()
                .map(|h| {
                    (
                        h.name.to_owned(),
                        h.value.iter().map(|&b| b as char).collect::<String>(),
                    )
                })
                .collect();
            Ok(HeadParse::Complete(ParsedHead {
                status,
                headers,
                used,
            }))
        }
        Ok(httparse::Status::Partial) => Ok(HeadParse::Partial),
        Err(httparse::Error::TooManyHeaders) => Err(ExchangeError::Parse {
            code: "HPE_HEADER_OVERFLOW",
        }),
        Err(_) => Err(ExchangeError::Parse {
            code: "HPE_INVALID_CONSTANT",
        }),
    }
}

fn framing_for(head: &ParsedHead) -> Result<Framing, ExchangeError> {
    if head.status == 204 || head.status == 304 {
        return Ok(Framing::Empty);
    }
    let te = head
        .headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("transfer-encoding"))
        .map(|(_, v)| v.to_ascii_lowercase())
        .collect::<Vec<_>>()
        .join(",");
    if te
        .rsplit(',')
        .next()
        .is_some_and(|last| last.trim() == "chunked")
    {
        return Ok(Framing::Chunked(ChunkState::Size));
    }
    if let Some((_, v)) = head
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
    {
        return v
            .trim()
            .parse::<u64>()
            .map(Framing::Length)
            .map_err(|_| ExchangeError::Parse {
                code: "HPE_INVALID_CONTENT_LENGTH",
            });
    }
    Ok(Framing::Close)
}

/// Reads the whole body, keeping at most `keep` bytes (later bytes are drained and dropped).
pub async fn read_body_capped(body: &mut Body, keep: usize) -> Result<(Vec<u8>, usize), BodyError> {
    let mut out = Vec::new();
    let mut total = 0usize;
    while let Some(chunk) = body.next_chunk().await? {
        total += chunk.len();
        if out.len() < keep {
            let take = (keep - out.len()).min(chunk.len());
            out.extend_from_slice(&chunk[..take]);
        }
    }
    Ok((out, total))
}
