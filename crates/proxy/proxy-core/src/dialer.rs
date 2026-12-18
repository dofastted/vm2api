use crate::config::{ParsedProxyUrl, ProxyScheme, format_host_port, split_host_port, unmap_ip};
use crate::error::ProxyError;
use crate::events::ProxyMetrics;
use crate::socket_opts::connect_tcp_addr;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use bytes::{Buf, Bytes};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;

/// Upper bound on HTTP/1.1 CONNECT response header size (exact parity with Go `maxConnectResponse`).
pub const MAX_CONNECT_HEAD_BYTES: usize = 16 * 1024;

/// A connected TCP stream carrying optional unread bytes already buffered after
/// a protocol handshake (e.g. early tunnel payload immediately following HTTP
/// CONNECT `\r\n\r\n`, or non-`KIN-BLOCK\n` sniffed prefix on TCP/443).
#[derive(Debug)]
pub struct TunnelStream {
    inner: TcpStream,
    read_prefix: Bytes,
}

impl TunnelStream {
    pub fn new(inner: TcpStream, read_prefix: Bytes) -> Self {
        Self { inner, read_prefix }
    }

    pub fn from_tcp(inner: TcpStream) -> Self {
        Self {
            inner,
            read_prefix: Bytes::new(),
        }
    }

    pub fn into_parts(self) -> (TcpStream, Bytes) {
        (self.inner, self.read_prefix)
    }

    pub fn get_ref(&self) -> &TcpStream {
        &self.inner
    }

    pub fn read_prefix(&self) -> &[u8] {
        &self.read_prefix
    }

    /// Take and clear any unread buffered bytes currently held in `read_prefix`.
    pub fn take_prefix(&mut self) -> Bytes {
        std::mem::take(&mut self.read_prefix)
    }

    /// Prepend `head` ahead of any unread buffered bytes in `read_prefix`.
    pub fn prepend_prefix(&mut self, head: Bytes) {
        if head.is_empty() {
            return;
        }
        if self.read_prefix.is_empty() {
            self.read_prefix = head;
            return;
        }
        let mut combined = Vec::with_capacity(head.len() + self.read_prefix.len());
        combined.extend_from_slice(&head);
        combined.extend_from_slice(&self.read_prefix);
        self.read_prefix = Bytes::from(combined);
    }
}

impl AsyncRead for TunnelStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if !self.read_prefix.is_empty() {
            let take = self.read_prefix.len().min(buf.remaining());
            buf.put_slice(&self.read_prefix[..take]);
            self.read_prefix.advance(take);
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for TunnelStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Build a pure-Rust `rustls::ClientConfig` backed by `ring` + Mozilla `webpki-roots`
/// (with optional extra root certs for deterministic local TLS tests).
pub fn build_tls_client_config(
    custom_roots: Option<rustls::RootCertStore>,
) -> Arc<rustls::ClientConfig> {
    let roots = custom_roots.unwrap_or_else(|| {
        let mut store = rustls::RootCertStore::empty();
        store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        store
    });
    #[allow(deprecated)] // Workspace pins `rustls` with pure-Rust `ring` (zero C++ aws-lc).
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("ring provider supports default TLS versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    Arc::new(cfg)
}

/// Upstream SOCKS5 / SOCKS5h / HTTP CONNECT dialer.
#[derive(Clone, Debug)]
pub struct ProxyDialer {
    pub url: ParsedProxyUrl,
    pub timeout: Duration,
    pub bind_source_ip: Option<IpAddr>,
    pub allow_loopback_targets: bool,
}

impl ProxyDialer {
    pub fn new(
        raw_url: &str,
        timeout: Duration,
        bind_source_ip: Option<IpAddr>,
        allow_loopback_targets: bool,
    ) -> Result<Self, ProxyError> {
        let url = ParsedProxyUrl::parse(raw_url)?;
        Ok(Self::from_parsed(
            url,
            timeout,
            bind_source_ip,
            allow_loopback_targets,
        ))
    }

    pub fn from_parsed(
        url: ParsedProxyUrl,
        timeout: Duration,
        bind_source_ip: Option<IpAddr>,
        allow_loopback_targets: bool,
    ) -> Self {
        let timeout = if timeout.is_zero() {
            Duration::from_secs(15)
        } else {
            timeout
        };
        Self {
            url,
            timeout,
            bind_source_ip: bind_source_ip.map(unmap_ip),
            allow_loopback_targets,
        }
    }

    /// Dial `target` (`host:port`) through the configured upstream proxy.
    ///
    /// **Strict retry redline**:
    /// - Once ANY byte has been sent on the upstream TCP socket: **0 retries**.
    /// - On HTTP `407` or SOCKS5 auth failure (`0x02` / `0xff`): **0 retries**.
    /// - Only on a 0-byte pre-connect TCP transport error (`DialTransport` before
    ///   connection establishment): at most **1 retry** within the dial deadline.
    pub async fn dial(
        &self,
        target: &str,
        timeout_override: Option<Duration>,
        metrics: Option<&ProxyMetrics>,
    ) -> Result<TunnelStream, ProxyError> {
        let (target_host, target_port) = validate_dial_target(
            target,
            &self.url.host,
            self.url.port,
            self.allow_loopback_targets,
        )?;
        let normalized_target = format_host_port(&target_host, target_port);
        let budget = timeout_override.unwrap_or(self.timeout);
        let deadline = tokio::time::Instant::now() + budget;

        let proxy_addr = self.resolve_proxy_addr(deadline).await?;

        // Phase 1: 0-byte pre-connect TCP dial (at most 1 retry on transient transport error).
        let mut attempt = 0u8;
        let stream = loop {
            attempt += 1;
            if let Some(m) = metrics {
                m.dial_attempts.fetch_add(1, Ordering::Relaxed);
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                if let Some(m) = metrics {
                    m.dial_timeouts.fetch_add(1, Ordering::Relaxed);
                }
                return Err(ProxyError::DialTimeout(format!(
                    "dial {} timed out before connect",
                    self.url.address
                )));
            }
            match connect_tcp_addr(proxy_addr, self.bind_source_ip, remaining).await {
                Ok(s) => break s,
                Err(ProxyError::DialTransport(msg)) if attempt == 1 => {
                    // Strictly 0 bytes have been written; allow 1 immediate pre-connect retry
                    // if meaningful budget remains.
                    let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                    if left <= Duration::from_millis(20) {
                        return Err(ProxyError::DialTransport(msg));
                    }
                    if let Some(m) = metrics {
                        m.dial_retries.fetch_add(1, Ordering::Relaxed);
                    }
                    continue;
                }
                Err(ProxyError::DialTimeout(msg)) => {
                    if let Some(m) = metrics {
                        m.dial_timeouts.fetch_add(1, Ordering::Relaxed);
                    }
                    return Err(ProxyError::DialTimeout(msg));
                }
                Err(err) => return Err(err),
            }
        };

        // Phase 2: Protocol handshake — bytes WILL be sent; strictly 0 retries from here on.
        let handshake_res = tokio::time::timeout_at(deadline, async move {
            match self.url.scheme {
                ProxyScheme::Http => {
                    self.negotiate_http_connect(stream, &normalized_target)
                        .await
                }
                ProxyScheme::Socks5 | ProxyScheme::Socks5h => {
                    self.negotiate_socks5(stream, &target_host, target_port)
                        .await
                }
            }
        })
        .await;

        match handshake_res {
            Ok(Ok(tunnel)) => Ok(tunnel),
            Ok(Err(err)) => {
                if let Some(m) = metrics {
                    if err.is_auth_failure() {
                        m.dial_auth_failed.fetch_add(1, Ordering::Relaxed);
                    } else if err.is_timeout() {
                        m.dial_timeouts.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Err(err)
            }
            Err(_) => {
                if let Some(m) = metrics {
                    m.dial_timeouts.fetch_add(1, Ordering::Relaxed);
                }
                Err(ProxyError::DialTimeout(format!(
                    "{} handshake timed out for target {target}",
                    self.url.scheme.as_str()
                )))
            }
        }
    }

    async fn resolve_proxy_addr(
        &self,
        deadline: tokio::time::Instant,
    ) -> Result<SocketAddr, ProxyError> {
        let matches_bind = |addr: &SocketAddr| match self.bind_source_ip {
            None => true,
            Some(IpAddr::V4(_)) => addr.is_ipv4(),
            Some(IpAddr::V6(_)) => addr.is_ipv6(),
        };
        if let Ok(ip) = self.url.host.parse::<IpAddr>() {
            let addr = SocketAddr::new(unmap_ip(ip), self.url.port);
            if !matches_bind(&addr) {
                return Err(ProxyError::DialTransport(format!(
                    "proxy address {addr} does not match bind_source_ip {:?} address family",
                    self.bind_source_ip
                )));
            }
            return Ok(addr);
        }
        let addrs = tokio::time::timeout_at(
            deadline,
            tokio::net::lookup_host((self.url.host.as_str(), self.url.port)),
        )
        .await
        .map_err(|_| ProxyError::DialTimeout(format!("resolve proxy host {}", self.url.host)))?
        .map_err(|e| {
            ProxyError::DialTransport(format!("resolve proxy host {}: {e}", self.url.host))
        })?;
        let mut saw_any = false;
        for addr in addrs {
            saw_any = true;
            if matches_bind(&addr) {
                return Ok(addr);
            }
        }
        if saw_any {
            Err(ProxyError::DialTransport(format!(
                "proxy host {} resolved to no addresses matching bind_source_ip {:?} address family",
                self.url.host, self.bind_source_ip
            )))
        } else {
            Err(ProxyError::DialTransport(format!(
                "proxy host {} resolved to no addresses",
                self.url.host
            )))
        }
    }

    async fn negotiate_socks5(
        &self,
        mut stream: TcpStream,
        target_host: &str,
        target_port: u16,
    ) -> Result<TunnelStream, ProxyError> {
        let has_creds = !self.url.username.is_empty() || !self.url.password.is_empty();
        let greeting: &[u8] = if has_creds {
            &[0x05, 0x02, 0x00, 0x02]
        } else {
            &[0x05, 0x01, 0x00]
        };
        stream
            .write_all(greeting)
            .await
            .map_err(|e| ProxyError::Protocol(format!("write SOCKS5 greeting: {e}")))?;

        let mut reply = [0u8; 2];
        stream
            .read_exact(&mut reply)
            .await
            .map_err(|e| ProxyError::Protocol(format!("read SOCKS5 greeting: {e}")))?;
        if reply[0] != 0x05 {
            return Err(ProxyError::Protocol(format!(
                "unexpected SOCKS version {}",
                reply[0]
            )));
        }
        match reply[1] {
            0x00 => {}
            0x02 => {
                if !has_creds {
                    return Err(ProxyError::AuthFailed(
                        "SOCKS5 proxy requires username/password authentication (0x02)".to_owned(),
                    ));
                }
                self.socks5_auth(&mut stream).await?;
            }
            0xff => {
                return Err(ProxyError::AuthFailed(
                    "SOCKS5 proxy rejected all authentication methods (0xff)".to_owned(),
                ));
            }
            other => {
                return Err(ProxyError::Protocol(format!(
                    "unsupported SOCKS5 authentication method {other}"
                )));
            }
        }

        let req = build_socks5_connect_request(target_host, target_port)?;
        stream
            .write_all(&req)
            .await
            .map_err(|e| ProxyError::Protocol(format!("write SOCKS5 connect: {e}")))?;

        let mut hdr = [0u8; 4];
        stream
            .read_exact(&mut hdr)
            .await
            .map_err(|e| ProxyError::Protocol(format!("read SOCKS5 connect header: {e}")))?;
        if hdr[0] != 0x05 {
            return Err(ProxyError::Protocol(format!(
                "unexpected SOCKS version {}",
                hdr[0]
            )));
        }
        if hdr[1] != 0x00 {
            return Err(ProxyError::UpstreamRejected(format!(
                "SOCKS5 connect failed: {}",
                socks5_reply_message(hdr[1])
            )));
        }
        discard_socks5_bound_addr(&mut stream, hdr[3]).await?;
        Ok(TunnelStream::from_tcp(stream))
    }

    async fn socks5_auth(&self, stream: &mut TcpStream) -> Result<(), ProxyError> {
        let user = self.url.username.as_bytes();
        let pass = self.url.password.as_bytes();
        let mut req = Vec::with_capacity(3 + user.len() + pass.len());
        req.push(0x01);
        req.push(user.len() as u8);
        req.extend_from_slice(user);
        req.push(pass.len() as u8);
        req.extend_from_slice(pass);
        stream
            .write_all(&req)
            .await
            .map_err(|e| ProxyError::Protocol(format!("write SOCKS5 authentication: {e}")))?;

        let mut reply = [0u8; 2];
        stream
            .read_exact(&mut reply)
            .await
            .map_err(|e| ProxyError::Protocol(format!("read SOCKS5 authentication: {e}")))?;
        if reply[0] != 0x01 {
            return Err(ProxyError::Protocol(format!(
                "unexpected SOCKS5 RFC 1929 auth reply version {}",
                reply[0]
            )));
        }
        if reply[1] != 0x00 {
            return Err(ProxyError::AuthFailed(
                "SOCKS5 authentication failed".to_owned(),
            ));
        }
        Ok(())
    }

    async fn negotiate_http_connect(
        &self,
        mut stream: TcpStream,
        target: &str,
    ) -> Result<TunnelStream, ProxyError> {
        let mut req = String::with_capacity(96 + target.len() * 2);
        req.push_str("CONNECT ");
        req.push_str(target);
        req.push_str(" HTTP/1.1\r\nHost: ");
        req.push_str(target);
        req.push_str("\r\n");
        if !self.url.username.is_empty() || !self.url.password.is_empty() {
            let raw = format!("{}:{}", self.url.username, self.url.password);
            let encoded = BASE64_STD.encode(raw.as_bytes());
            req.push_str("Proxy-Authorization: Basic ");
            req.push_str(&encoded);
            req.push_str("\r\n");
        }
        req.push_str("\r\n");

        stream
            .write_all(req.as_bytes())
            .await
            .map_err(|e| ProxyError::Protocol(format!("write HTTP CONNECT: {e}")))?;

        let (head, leftover) = read_http_head_buffered(&mut stream, MAX_CONNECT_HEAD_BYTES).await?;
        let status_line = head.split("\r\n").next().unwrap_or("");
        let mut parts = status_line.split_whitespace();
        let version = parts.next().unwrap_or("");
        let code_str = parts.next().unwrap_or("");
        if !version.starts_with("HTTP/") || code_str.is_empty() {
            return Err(ProxyError::Protocol(format!(
                "not an HTTP proxy: unexpected response {:?}",
                truncate_str(status_line, 64)
            )));
        }
        let code: u16 = code_str.parse().map_err(|_| {
            ProxyError::Protocol(format!(
                "not an HTTP proxy: bad status {:?}",
                truncate_str(status_line, 64)
            ))
        })?;
        match code {
            200..=299 => Ok(TunnelStream::new(stream, leftover)),
            407 => Err(ProxyError::AuthFailed(
                "HTTP proxy authentication failed (407)".to_owned(),
            )),
            _ => Err(ProxyError::UpstreamRejected(format!(
                "HTTP CONNECT failed: {}",
                truncate_str(status_line, 128)
            ))),
        }
    }
}

/// Buffered reader for HTTP/1.1 response head (eliminates Go's 1-byte `ReadFull` syscall loop).
/// Strictly enforces `max_bytes` (16 KiB) for the header up to and including `\r\n\r\n`,
/// while preserving any extra tunnel bytes read after `\r\n\r\n` inside the returned `Bytes`.
pub async fn read_http_head_buffered<R: AsyncRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<(String, Bytes), ProxyError> {
    let mut buf = Vec::with_capacity(512);
    let mut chunk = [0u8; 4096];
    let mut scan_from = 0usize;

    loop {
        let remaining_head = max_bytes.saturating_sub(buf.len());
        if remaining_head == 0 {
            return Err(ProxyError::Protocol(format!(
                "response head exceeds {} KiB",
                max_bytes / 1024
            )));
        }
        let to_read = chunk.len().min(remaining_head);
        let n = reader
            .read(&mut chunk[..to_read])
            .await
            .map_err(|e| ProxyError::Protocol(format!("read HTTP CONNECT response: {e}")))?;
        if n == 0 {
            return Err(ProxyError::Protocol(
                "read HTTP CONNECT response: unexpected EOF".to_owned(),
            ));
        }
        if buf.is_empty() && chunk[0] != b'H' {
            return Err(ProxyError::Protocol(format!(
                "not an HTTP proxy: first byte 0x{:02x}",
                chunk[0]
            )));
        }
        buf.extend_from_slice(&chunk[..n]);

        if let Some(rel) = find_crlfcrlf(&buf[scan_from..]) {
            let end = scan_from + rel + 4;
            if end > max_bytes {
                return Err(ProxyError::Protocol(format!(
                    "response head exceeds {} KiB",
                    max_bytes / 1024
                )));
            }
            let head = String::from_utf8_lossy(&buf[..end]).into_owned();
            let leftover = if end < buf.len() {
                Bytes::copy_from_slice(&buf[end..])
            } else {
                Bytes::new()
            };
            return Ok((head, leftover));
        }
        scan_from = buf.len().saturating_sub(3);
    }
}

pub fn find_crlfcrlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

/// Validate target address before dialing upstream.
/// - Always rejects malformed host:port, port 0, control chars/CRLF/whitespace.
/// - Always rejects unspecified IP (`0.0.0.0`, `::`).
/// - Always rejects dialing the proxy's own host:port (anti-recursion).
/// - Rejects loopback target IPs (`127.0.0.0/8`, `::1`, `localhost`) unless `allow_loopback_targets`.
pub fn validate_dial_target(
    target: &str,
    proxy_host: &str,
    proxy_port: u16,
    allow_loopback_targets: bool,
) -> Result<(String, u16), ProxyError> {
    if target
        .bytes()
        .any(|b| b <= 0x20 || b == 0x7f || b == b'\r' || b == b'\n')
    {
        return Err(ProxyError::InvalidTarget(format!(
            "target contains forbidden control or whitespace characters: {target:?}"
        )));
    }
    let (host, port) = split_host_port(target)?;
    let host_lower = host.to_ascii_lowercase();
    if host_lower == proxy_host.to_ascii_lowercase() && port == proxy_port {
        return Err(ProxyError::SelfDestined {
            dest: format_host_port(&host, port),
        });
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        let ip = unmap_ip(ip);
        if ip.is_unspecified() {
            return Err(ProxyError::InvalidTarget(format!(
                "refusing unspecified target IP {ip}"
            )));
        }
        if !allow_loopback_targets && ip.is_loopback() {
            return Err(ProxyError::InvalidTarget(format!(
                "refusing loopback target IP {ip}"
            )));
        }
        return Ok((ip.to_string(), port));
    }
    if !allow_loopback_targets && (host_lower == "localhost" || host_lower.ends_with(".localhost"))
    {
        return Err(ProxyError::InvalidTarget(format!(
            "refusing loopback target hostname {host:?}"
        )));
    }
    if host.len() > 255 {
        return Err(ProxyError::InvalidTarget(
            "target hostname must contain 1-255 bytes".to_owned(),
        ));
    }
    Ok((host, port))
}

fn build_socks5_connect_request(host: &str, port: u16) -> Result<Vec<u8>, ProxyError> {
    let mut req = Vec::with_capacity(8 + host.len());
    req.extend_from_slice(&[0x05, 0x01, 0x00]);
    if let Ok(ip) = host.parse::<IpAddr>() {
        match unmap_ip(ip) {
            IpAddr::V4(v4) => {
                req.push(0x01);
                req.extend_from_slice(&v4.octets());
            }
            IpAddr::V6(v6) => {
                req.push(0x04);
                req.extend_from_slice(&v6.octets());
            }
        }
    } else {
        if host.is_empty() || host.len() > 255 {
            return Err(ProxyError::InvalidTarget(
                "target hostname must contain 1-255 bytes".to_owned(),
            ));
        }
        req.push(0x03);
        req.push(host.len() as u8);
        req.extend_from_slice(host.as_bytes());
    }
    req.extend_from_slice(&port.to_be_bytes());
    Ok(req)
}

async fn discard_socks5_bound_addr(stream: &mut TcpStream, atyp: u8) -> Result<(), ProxyError> {
    let len = match atyp {
        0x01 => 4usize + 2,
        0x04 => 16usize + 2,
        0x03 => {
            let mut sz = [0u8; 1];
            stream
                .read_exact(&mut sz)
                .await
                .map_err(|e| ProxyError::Protocol(format!("read SOCKS5 bound domain len: {e}")))?;
            usize::from(sz[0]) + 2
        }
        other => {
            return Err(ProxyError::Protocol(format!(
                "unknown SOCKS5 address type {other}"
            )));
        }
    };
    let mut sink = [0u8; 260];
    stream
        .read_exact(&mut sink[..len])
        .await
        .map_err(|e| ProxyError::Protocol(format!("read SOCKS5 bound address: {e}")))?;
    Ok(())
}

fn socks5_reply_message(code: u8) -> &'static str {
    match code {
        0x01 => "general failure",
        0x02 => "connection not allowed",
        0x03 => "network unreachable",
        0x04 => "host unreachable",
        0x05 => "connection refused",
        0x06 => "TTL expired",
        0x07 => "command not supported",
        0x08 => "address type not supported",
        _ => "unknown SOCKS5 error",
    }
}

fn truncate_str(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}
