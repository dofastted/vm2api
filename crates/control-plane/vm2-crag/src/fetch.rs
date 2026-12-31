use std::io::Read;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

#[derive(Clone, Debug)]
pub struct FetchRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
    pub cache_no_store: bool,
    pub timeout: Duration,
    pub max_body: usize,
}

#[derive(Clone, Debug, Default)]
pub struct FetchResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl FetchResponse {
    pub fn header(&self, name: &str) -> Option<String> {
        let name = name.to_ascii_lowercase();
        let values: Vec<&str> = self
            .headers
            .iter()
            .filter(|(k, _)| *k == name)
            .map(|(_, v)| v.as_str())
            .collect();
        if values.is_empty() {
            None
        } else {
            Some(values.join(", "))
        }
    }
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum FetchError {
    #[error("invalid url")]
    InvalidUrl,
    #[error("timeout")]
    Timeout,
    #[error("connect: {0}")]
    Connect(String),
    #[error("tls: {0}")]
    Tls(String),
    #[error("protocol: {0}")]
    Protocol(String),
    #[error("redirect {0} refused")]
    Redirect(u16, Option<String>),
    #[error("response body too large")]
    TooLarge,
}

pub trait Fetch: Send + Sync {
    fn fetch(
        &self,
        req: FetchRequest,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<FetchResponse, FetchError>> + Send + '_>,
    >;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub https: bool,
    pub host: String,
    pub port: u16,
    pub host_header: String,
    pub path: String,
}

pub fn parse_target(raw: &str) -> Result<Target, FetchError> {
    let u = url::Url::parse(raw).map_err(|_| FetchError::InvalidUrl)?;
    let https = match u.scheme() {
        "https" => true,
        "http" => false,
        _ => return Err(FetchError::InvalidUrl),
    };
    let host = u.host_str().ok_or(FetchError::InvalidUrl)?.to_string();
    let port = u.port_or_known_default().ok_or(FetchError::InvalidUrl)?;
    let host_header = match u.port() {
        Some(p) => format!("{host}:{p}"),
        None => host.clone(),
    };
    let mut path = u.path().to_string();
    if let Some(q) = u.query() {
        path.push('?');
        path.push_str(q);
    }
    Ok(Target {
        https,
        host,
        port,
        host_header,
        path,
    })
}

fn has(headers: &[(String, String)], name: &str) -> bool {
    headers.iter().any(|(k, _)| k.eq_ignore_ascii_case(name))
}

pub fn wire_bytes(req: &FetchRequest) -> Result<Vec<u8>, FetchError> {
    let t = parse_target(&req.url)?;
    let mut out = String::new();
    out.push_str(&format!("{} {} HTTP/1.1\r\n", req.method, t.path));
    out.push_str(&format!("host: {}\r\n", t.host_header));
    out.push_str("connection: keep-alive\r\n");
    for (k, v) in &req.headers {
        out.push_str(&format!("{}: {}\r\n", k.to_ascii_lowercase(), v.trim()));
    }
    if !has(&req.headers, "accept") {
        out.push_str("accept: */*\r\n");
    }
    if !has(&req.headers, "accept-language") {
        out.push_str("accept-language: *\r\n");
    }
    out.push_str("sec-fetch-mode: cors\r\n");
    if !has(&req.headers, "user-agent") {
        out.push_str("user-agent: node\r\n");
    }
    if req.cache_no_store {
        if !has(&req.headers, "pragma") {
            out.push_str("pragma: no-cache\r\n");
        }
        if !has(&req.headers, "cache-control") {
            out.push_str("cache-control: no-cache\r\n");
        }
    }
    if !has(&req.headers, "accept-encoding") {
        out.push_str("accept-encoding: gzip, deflate\r\n");
    }
    match &req.body {
        Some(b) => out.push_str(&format!("content-length: {}\r\n", b.len())),
        None if req.method == "POST" || req.method == "PUT" => {
            out.push_str("content-length: 0\r\n")
        }
        None => {}
    }
    out.push_str("\r\n");
    let mut bytes = out.into_bytes();
    if let Some(b) = &req.body {
        bytes.extend_from_slice(b);
    }
    Ok(bytes)
}

fn tls_config() -> Arc<rustls::ClientConfig> {
    static CFG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    CFG.get_or_init(|| {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let cfg = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map(|b| b.with_root_certificates(roots).with_no_client_auth())
            .unwrap_or_else(|_| {
                rustls::ClientConfig::builder()
                    .with_root_certificates(rustls::RootCertStore::empty())
                    .with_no_client_auth()
            });
        Arc::new(cfg)
    })
    .clone()
}

#[derive(Clone, Debug, Default)]
pub struct NodeFetch;

impl Fetch for NodeFetch {
    fn fetch(
        &self,
        req: FetchRequest,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<FetchResponse, FetchError>> + Send + '_>,
    > {
        Box::pin(async move {
            let timeout = req.timeout;
            match tokio::time::timeout(timeout, exchange(&req)).await {
                Ok(r) => r,
                Err(_) => Err(FetchError::Timeout),
            }
        })
    }
}

async fn exchange(req: &FetchRequest) -> Result<FetchResponse, FetchError> {
    let t = parse_target(&req.url)?;
    let bytes = wire_bytes(req)?;
    let tcp = TcpStream::connect((t.host.as_str(), t.port))
        .await
        .map_err(|e| FetchError::Connect(e.to_string()))?;
    let _ = tcp.set_nodelay(true);
    if t.https {
        let name = rustls::pki_types::ServerName::try_from(t.host.clone())
            .map_err(|e| FetchError::Tls(e.to_string()))?;
        let connector = tokio_rustls::TlsConnector::from(tls_config());
        let stream = connector
            .connect(name, tcp)
            .await
            .map_err(|e| FetchError::Tls(e.to_string()))?;
        round_trip(stream, &bytes, &req.method, req.max_body).await
    } else {
        round_trip(tcp, &bytes, &req.method, req.max_body).await
    }
}

async fn round_trip<S: AsyncRead + AsyncWrite + Unpin>(
    mut s: S,
    bytes: &[u8],
    method: &str,
    max_body: usize,
) -> Result<FetchResponse, FetchError> {
    s.write_all(bytes)
        .await
        .map_err(|e| FetchError::Connect(e.to_string()))?;
    s.flush()
        .await
        .map_err(|e| FetchError::Connect(e.to_string()))?;
    let mut buf: Vec<u8> = Vec::with_capacity(8192);
    let mut chunk = [0u8; 8192];
    let (status, headers, head_len) = loop {
        let n = s
            .read(&mut chunk)
            .await
            .map_err(|e| FetchError::Protocol(e.to_string()))?;
        if n == 0 {
            return Err(FetchError::Protocol(
                "connection closed before response".into(),
            ));
        }
        buf.extend_from_slice(&chunk[..n]);
        let mut hs = [httparse::EMPTY_HEADER; 128];
        let mut resp = httparse::Response::new(&mut hs);
        match resp.parse(&buf) {
            Ok(httparse::Status::Complete(len)) => {
                let status = resp.code.unwrap_or(0);
                let headers: Vec<(String, String)> = resp
                    .headers
                    .iter()
                    .map(|h| {
                        (
                            h.name.to_ascii_lowercase(),
                            String::from_utf8_lossy(h.value).trim().to_string(),
                        )
                    })
                    .collect();
                if (100..200).contains(&status) && status != 101 {
                    buf.drain(..len);
                    continue;
                }
                break (status, headers, len);
            }
            Ok(httparse::Status::Partial) => {
                if buf.len() > 256 * 1024 {
                    return Err(FetchError::Protocol("response head too large".into()));
                }
            }
            Err(e) => return Err(FetchError::Protocol(e.to_string())),
        }
    };
    if matches!(status, 301 | 302 | 303 | 307 | 308) {
        let location = headers
            .iter()
            .find(|(k, _)| k == "location")
            .map(|(_, v)| v.clone());
        return Err(FetchError::Redirect(status, location));
    }
    let rest = buf.split_off(head_len);
    let get = |n: &str| {
        headers
            .iter()
            .filter(|(k, _)| k == n)
            .map(|(_, v)| v.clone())
            .collect::<Vec<_>>()
    };
    let no_body = method == "HEAD" || status == 204 || status == 304;
    let raw_cap = max_body.saturating_mul(4).saturating_add(64 * 1024);
    let raw = if no_body {
        Vec::new()
    } else if get("transfer-encoding")
        .iter()
        .any(|v| v.to_ascii_lowercase().contains("chunked"))
    {
        read_chunked(&mut s, rest, raw_cap).await?
    } else if let Some(cl) = get("content-length").first() {
        let n: usize = cl
            .split(',')
            .next()
            .unwrap_or("")
            .trim()
            .parse()
            .map_err(|_| FetchError::Protocol("bad content-length".into()))?;
        if n > raw_cap {
            return Err(FetchError::TooLarge);
        }
        let mut body = rest;
        while body.len() < n {
            let k = s
                .read(&mut chunk)
                .await
                .map_err(|e| FetchError::Protocol(e.to_string()))?;
            if k == 0 {
                return Err(FetchError::Protocol("truncated body".into()));
            }
            body.extend_from_slice(&chunk[..k]);
        }
        body.truncate(n);
        body
    } else {
        let mut body = rest;
        loop {
            let k = s
                .read(&mut chunk)
                .await
                .map_err(|e| FetchError::Protocol(e.to_string()))?;
            if k == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..k]);
            if body.len() > raw_cap {
                return Err(FetchError::TooLarge);
            }
        }
        body
    };
    let encoding = get("content-encoding").join(",").to_ascii_lowercase();
    let body = decode_body(&raw, &encoding, max_body)?;
    Ok(FetchResponse {
        status,
        headers,
        body,
    })
}

async fn read_chunked<S: AsyncRead + Unpin>(
    s: &mut S,
    mut buf: Vec<u8>,
    cap: usize,
) -> Result<Vec<u8>, FetchError> {
    let mut out = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut pos = 0usize;
    async fn fill<S: AsyncRead + Unpin>(
        s: &mut S,
        buf: &mut Vec<u8>,
        chunk: &mut [u8],
    ) -> Result<(), FetchError> {
        let k = s
            .read(chunk)
            .await
            .map_err(|e| FetchError::Protocol(e.to_string()))?;
        if k == 0 {
            return Err(FetchError::Protocol("truncated chunked body".into()));
        }
        buf.extend_from_slice(&chunk[..k]);
        Ok(())
    }
    loop {
        let line_end = loop {
            if let Some(i) = buf[pos..].windows(2).position(|w| w == b"\r\n") {
                break pos + i;
            }
            fill(s, &mut buf, &mut chunk).await?;
        };
        let line = String::from_utf8_lossy(&buf[pos..line_end]).to_string();
        let size_hex = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_hex, 16)
            .map_err(|_| FetchError::Protocol("bad chunk size".into()))?;
        pos = line_end + 2;
        if size == 0 {
            loop {
                let end = loop {
                    if let Some(i) = buf[pos..].windows(2).position(|w| w == b"\r\n") {
                        break pos + i;
                    }
                    fill(s, &mut buf, &mut chunk).await?;
                };
                let empty = end == pos;
                pos = end + 2;
                if empty {
                    return Ok(out);
                }
            }
        }
        while buf.len() < pos + size + 2 {
            fill(s, &mut buf, &mut chunk).await?;
        }
        out.extend_from_slice(&buf[pos..pos + size]);
        if out.len() > cap {
            return Err(FetchError::TooLarge);
        }
        pos += size + 2;
    }
}

fn decode_body(raw: &[u8], encoding: &str, max_body: usize) -> Result<Vec<u8>, FetchError> {
    let codings: Vec<String> = encoding
        .split(',')
        .map(|c| c.trim().to_string())
        .filter(|c| !c.is_empty() && c != "identity")
        .collect();
    let mut data = raw.to_vec();
    for c in codings.iter().rev() {
        let mut out = Vec::new();
        let limit = (max_body as u64).saturating_add(1);
        match c.as_str() {
            "gzip" | "x-gzip" => {
                let mut d = flate2::read::MultiGzDecoder::new(&data[..]).take(limit);
                d.read_to_end(&mut out)
                    .map_err(|e| FetchError::Protocol(e.to_string()))?;
            }
            "deflate" => {
                let mut d = flate2::read::ZlibDecoder::new(&data[..]).take(limit);
                if d.read_to_end(&mut out).is_err() {
                    out.clear();
                    let mut r = flate2::read::DeflateDecoder::new(&data[..]).take(limit);
                    r.read_to_end(&mut out)
                        .map_err(|e| FetchError::Protocol(e.to_string()))?;
                }
            }
            _ => return Ok(data),
        }
        data = out;
    }
    if data.len() > max_body {
        return Err(FetchError::TooLarge);
    }
    Ok(data)
}
