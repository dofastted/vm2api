//! The one HTTP/1.1 GET the probes send (node-fetch 2.7 over an agent socket), byte for byte:
//!
//! ```text
//! GET <path?query> HTTP/1.1\r\n
//! <caller headers, as given: `accept: */*`>\r\n
//! User-Agent: node-fetch/1.0 (+https://github.com/bitinn/node-fetch)\r\n
//! [Accept-Encoding: gzip,deflate\r\n]        (compress, the default; latency passes false)
//! Host: <host[:port]>\r\n
//! Connection: close\r\n
//! \r\n
//! ```
//!
//! Only what the probes read is parsed: the status, `content-length`, and (geo) the body, with
//! chunked transfer and gzip / deflate decoding.

use std::io::Read as _;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};

use crate::nodeio::{NodeError, write_all};

pub const NODE_FETCH_UA: &str = "node-fetch/1.0 (+https://github.com/bitinn/node-fetch)";

/// The request bytes for `url` (already parsed), with the caller's headers first.
pub fn request_bytes(url: &url::Url, headers: &[(&str, &str)], compress: bool) -> Vec<u8> {
    let mut path = url.path().to_string();
    if let Some(q) = url.query() {
        path.push('?');
        path.push_str(q);
    }
    let host = match (url.host_str(), url.port()) {
        (Some(h), Some(p)) => format!("{h}:{p}"),
        (Some(h), None) => h.to_string(),
        _ => String::new(),
    };
    let mut out = format!("GET {path} HTTP/1.1\r\n");
    for (k, v) in headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str(&format!("User-Agent: {NODE_FETCH_UA}\r\n"));
    if compress {
        out.push_str("Accept-Encoding: gzip,deflate\r\n");
    }
    out.push_str(&format!("Host: {host}\r\n"));
    out.push_str("Connection: close\r\n\r\n");
    out.into_bytes()
}

/// A response head.
#[derive(Clone, Debug, Default)]
pub struct Head {
    pub status: u16,
    /// Lower-cased names, in arrival order.
    pub headers: Vec<(String, String)>,
}

impl Head {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

/// Why no response head arrived.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HeadError {
    /// The peer closed before a complete head (Node: `socket hang up`, ECONNRESET).
    HangUp,
    /// Bytes that are not an HTTP/1.x response (Node: `Parse Error: Expected HTTP/`).
    Parse,
    Io(NodeError),
}

/// Send the request and read the head; returns the head and any body bytes already read.
pub async fn send_and_read_head<S>(s: &mut S, request: &[u8]) -> Result<(Head, Vec<u8>), HeadError>
where
    S: AsyncRead + AsyncWrite + Unpin + ?Sized,
{
    write_all(s, request).await.map_err(HeadError::Io)?;
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = vec![0u8; 16 * 1024];
    loop {
        let n = match s.read(&mut chunk).await {
            Ok(0) => return Err(HeadError::HangUp),
            Ok(n) => n,
            Err(e) => return Err(HeadError::Io(crate::nodeio::io_error("read", &e))),
        };
        buf.extend_from_slice(&chunk[..n]);
        let mut hs = [httparse::EMPTY_HEADER; 64];
        let mut resp = httparse::Response::new(&mut hs);
        match resp.parse(&buf) {
            Ok(httparse::Status::Complete(len)) => {
                let head = Head {
                    status: resp.code.unwrap_or(0),
                    headers: resp
                        .headers
                        .iter()
                        .map(|h| {
                            (
                                h.name.to_ascii_lowercase(),
                                String::from_utf8_lossy(h.value).trim().to_string(),
                            )
                        })
                        .collect(),
                };
                return Ok((head, buf[len..].to_vec()));
            }
            Ok(httparse::Status::Partial) => {
                if !buf.is_empty() && !b"HTTP/".starts_with(&buf[..buf.len().min(5)]) {
                    return Err(HeadError::Parse);
                }
            }
            Err(_) => return Err(HeadError::Parse),
        }
    }
}

/// Read the rest of the body (`content-length`, chunked, or until close) and decode it.
pub async fn read_body<S>(s: &mut S, head: &Head, mut have: Vec<u8>) -> Result<Vec<u8>, String>
where
    S: AsyncRead + Unpin + ?Sized,
{
    let chunked = head
        .header("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    let len = head
        .header("content-length")
        .and_then(|v| v.parse::<usize>().ok());
    let mut chunk = vec![0u8; 16 * 1024];
    loop {
        if !chunked && len.is_some_and(|l| have.len() >= l) {
            have.truncate(len.unwrap_or(0));
            break;
        }
        if chunked && chunked_complete(&have) {
            break;
        }
        match s.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => have.extend_from_slice(&chunk[..n]),
            Err(e) => return Err(crate::nodeio::io_error("read", &e).message),
        }
    }
    let raw = if chunked { dechunk(&have) } else { have };
    decode(head.header("content-encoding"), raw)
}

fn chunked_complete(b: &[u8]) -> bool {
    let mut i = 0;
    loop {
        let Some(eol) = b[i..].windows(2).position(|w| w == b"\r\n") else {
            return false;
        };
        let size_txt = String::from_utf8_lossy(&b[i..i + eol]);
        let size =
            usize::from_str_radix(size_txt.split(';').next().unwrap_or("").trim(), 16).unwrap_or(0);
        i += eol + 2;
        if size == 0 {
            return true;
        }
        if b.len() < i + size + 2 {
            return false;
        }
        i += size + 2;
    }
}

fn dechunk(b: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(eol) = b[i..].windows(2).position(|w| w == b"\r\n") {
        let size_txt = String::from_utf8_lossy(&b[i..i + eol]);
        let size =
            usize::from_str_radix(size_txt.split(';').next().unwrap_or("").trim(), 16).unwrap_or(0);
        i += eol + 2;
        if size == 0 || b.len() < i + size {
            break;
        }
        out.extend_from_slice(&b[i..i + size]);
        i += size + 2;
        if i > b.len() {
            break;
        }
    }
    out
}

/// node-fetch's `Content-Encoding` handling (gzip / x-gzip, deflate (zlib or raw), else as is).
fn decode(enc: Option<&str>, raw: Vec<u8>) -> Result<Vec<u8>, String> {
    let enc = enc.map(str::to_ascii_lowercase).unwrap_or_default();
    let mut out = Vec::new();
    match enc.as_str() {
        "gzip" | "x-gzip" => {
            flate2::read::GzDecoder::new(&raw[..])
                .read_to_end(&mut out)
                .map_err(|e| e.to_string())?;
            Ok(out)
        }
        "deflate" | "x-deflate" => {
            if raw.first().is_some_and(|b| b & 0x0f == 0x08) {
                flate2::read::ZlibDecoder::new(&raw[..])
                    .read_to_end(&mut out)
                    .map_err(|e| e.to_string())?;
            } else {
                flate2::read::DeflateDecoder::new(&raw[..])
                    .read_to_end(&mut out)
                    .map_err(|e| e.to_string())?;
            }
            Ok(out)
        }
        _ => Ok(raw),
    }
}
