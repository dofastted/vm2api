use crate::config::format_host_port;
use crate::dialer::{MAX_CONNECT_HEAD_BYTES, TunnelStream, find_crlfcrlf};
use crate::error::ProxyError;
use crate::router::ProxyEngine;
use crate::server::forward_resolved_target;
use crate::socket_opts::apply_tcp_keepalive;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use bytes::Bytes;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const EXPLICIT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

/// Handle one explicit SOCKS5 proxy client connection.
/// Username (RFC 1929 method `0x02`) selects `route_key` / `entity_id` / `proxy_id`.
/// Single-exit configs also allow no-auth (`0x00`); multi-route configs fail closed
/// unless a valid routing username is supplied.
pub async fn handle_explicit_socks5(
    engine: Arc<ProxyEngine>,
    mut client: TcpStream,
) -> Result<(), ProxyError> {
    engine
        .metrics
        .explicit_socks_accepted
        .fetch_add(1, Ordering::Relaxed);
    apply_tcp_keepalive(&client);

    let snap = engine.snapshot_arc();
    let (resolved, target_dest) = tokio::time::timeout(EXPLICIT_HANDSHAKE_TIMEOUT, async {
        let mut head = [0u8; 2];
        client
            .read_exact(&mut head)
            .await
            .map_err(|e| ProxyError::Protocol(format!("socks5 read greeting: {e}")))?;
        if head[0] != 0x05 {
            return Err(ProxyError::Protocol(format!(
                "socks5 bad version {}",
                head[0]
            )));
        }
        let nmethods = usize::from(head[1]);
        if nmethods == 0 {
            let _ = client.write_all(&[0x05, 0xff]).await;
            return Err(ProxyError::AuthFailed("no auth methods offered".to_owned()));
        }
        let mut methods = vec![0u8; nmethods];
        client
            .read_exact(&mut methods)
            .await
            .map_err(|e| ProxyError::Protocol(format!("socks5 read methods: {e}")))?;

        let require_auth = snap.requires_explicit_auth();
        let resolved = if methods.contains(&0x02) {
            client.write_all(&[0x05, 0x02]).await?;
            let mut ver_ulen = [0u8; 2];
            client.read_exact(&mut ver_ulen).await?;
            if ver_ulen[0] != 0x01 {
                let _ = client.write_all(&[0x01, 0x01]).await;
                return Err(ProxyError::AuthFailed("bad RFC 1929 version".to_owned()));
            }
            let mut ubuf = vec![0u8; usize::from(ver_ulen[1])];
            client.read_exact(&mut ubuf).await?;
            let mut plen = [0u8; 1];
            client.read_exact(&mut plen).await?;
            let mut pbuf = vec![0u8; usize::from(plen[0])];
            client.read_exact(&mut pbuf).await?;
            let user = String::from_utf8(ubuf)
                .map_err(|_| ProxyError::AuthFailed("non-utf8 username".to_owned()))?;
            let pass = String::from_utf8(pbuf)
                .map_err(|_| ProxyError::AuthFailed("non-utf8 password".to_owned()))?;
            match snap.authenticate_explicit_route(Some(&user), Some(&pass)) {
                Ok(r) => {
                    client.write_all(&[0x01, 0x00]).await?;
                    r
                }
                Err(e @ ProxyError::AuthFailed(_)) => {
                    engine
                        .metrics
                        .dial_auth_failed
                        .fetch_add(1, Ordering::Relaxed);
                    let _ = client.write_all(&[0x01, 0x01]).await;
                    return Err(e);
                }
                Err(e) => {
                    engine.metrics.tcp_no_route.fetch_add(1, Ordering::Relaxed);
                    let _ = client.write_all(&[0x01, 0x01]).await;
                    return Err(e);
                }
            }
        } else if methods.contains(&0x00) && !require_auth {
            match snap.authenticate_explicit_route(None, None) {
                Ok(r) => {
                    client.write_all(&[0x05, 0x00]).await?;
                    r
                }
                Err(e) => {
                    engine.metrics.tcp_no_route.fetch_add(1, Ordering::Relaxed);
                    let _ = client.write_all(&[0x05, 0xff]).await;
                    return Err(e);
                }
            }
        } else {
            let _ = client.write_all(&[0x05, 0xff]).await;
            return Err(ProxyError::AuthFailed(
                "username/password auth (0x02) required for explicit SOCKS5".to_owned(),
            ));
        };

        let mut req_hdr = [0u8; 4];
        client.read_exact(&mut req_hdr).await?;
        if req_hdr[0] != 0x05 {
            return Err(ProxyError::Protocol(
                "socks5 bad request version".to_owned(),
            ));
        }
        if req_hdr[1] != 0x01 {
            let _ = client
                .write_all(&[0x05, 0x07, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await;
            return Err(ProxyError::Protocol(format!(
                "socks5 unsupported command {}",
                req_hdr[1]
            )));
        }
        let host = match req_hdr[3] {
            0x01 => {
                let mut ip = [0u8; 4];
                client.read_exact(&mut ip).await?;
                Ipv4Addr::from(ip).to_string()
            }
            0x04 => {
                let mut ip = [0u8; 16];
                client.read_exact(&mut ip).await?;
                Ipv6Addr::from(ip).to_string()
            }
            0x03 => {
                let mut sz = [0u8; 1];
                client.read_exact(&mut sz).await?;
                if sz[0] == 0 {
                    let _ = client
                        .write_all(&[0x05, 0x08, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                        .await;
                    return Err(ProxyError::InvalidTarget("empty domain".to_owned()));
                }
                let mut d = vec![0u8; usize::from(sz[0])];
                client.read_exact(&mut d).await?;
                String::from_utf8(d)
                    .map_err(|_| ProxyError::InvalidTarget("non-utf8 domain".to_owned()))?
            }
            other => {
                let _ = client
                    .write_all(&[0x05, 0x08, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                    .await;
                return Err(ProxyError::Protocol(format!("socks5 bad atyp {other}")));
            }
        };
        let mut pbytes = [0u8; 2];
        client.read_exact(&mut pbytes).await?;
        let port = u16::from_be_bytes(pbytes);
        if port == 0 {
            let _ = client
                .write_all(&[0x05, 0x02, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await;
            return Err(ProxyError::InvalidTarget("port 0 rejected".to_owned()));
        }
        Ok::<_, ProxyError>((resolved, format_host_port(&host, port)))
    })
    .await
    .map_err(|_| ProxyError::DialTimeout("explicit socks5 handshake timeout".to_owned()))??;

    // Reply success only after upstream connects.
    forward_resolved_target(
        &engine,
        &snap,
        resolved,
        TunnelStream::from_tcp(client),
        &target_dest,
        false,
        Some(ExplicitAck::Socks5),
    )
    .await
}

/// Handle one explicit HTTP/1.1 CONNECT proxy client connection.
/// `Proxy-Authorization: Basic <base64(route_key:...)>` selects the target entity/proxy.
pub async fn handle_explicit_http_connect(
    engine: Arc<ProxyEngine>,
    mut client: TcpStream,
) -> Result<(), ProxyError> {
    engine
        .metrics
        .explicit_http_accepted
        .fetch_add(1, Ordering::Relaxed);
    apply_tcp_keepalive(&client);

    let (head, leftover) = tokio::time::timeout(EXPLICIT_HANDSHAKE_TIMEOUT, async {
        let mut buf = Vec::with_capacity(512);
        let mut chunk = [0u8; 4096];
        loop {
            let rem = MAX_CONNECT_HEAD_BYTES.saturating_sub(buf.len());
            if rem == 0 {
                let _ = client
                    .write_all(b"HTTP/1.1 431 Request Header Fields Too Large\r\nConnection: close\r\n\r\n")
                    .await;
                return Err(ProxyError::Protocol(
                    "explicit HTTP CONNECT request head exceeds 16 KiB".to_owned(),
                ));
            }
            let to_read = chunk.len().min(rem);
            let n = client.read(&mut chunk[..to_read]).await?;
            if n == 0 {
                return Err(ProxyError::Protocol("explicit HTTP CONNECT EOF".to_owned()));
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = find_crlfcrlf(&buf) {
                let end = pos + 4;
                let head = String::from_utf8_lossy(&buf[..end]).into_owned();
                let extra = if end < buf.len() {
                    Bytes::copy_from_slice(&buf[end..])
                } else {
                    Bytes::new()
                };
                return Ok((head, extra));
            }
        }
    })
    .await
    .map_err(|_| ProxyError::DialTimeout("explicit HTTP CONNECT handshake timeout".to_owned()))??;

    let mut lines = head.split("\r\n");
    let req_line = lines.next().unwrap_or("");
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    let version = parts.next().unwrap_or("");
    if !method.eq_ignore_ascii_case("CONNECT") || target.is_empty() || !version.starts_with("HTTP/")
    {
        let _ = client
            .write_all(b"HTTP/1.1 405 Method Not Allowed\r\nConnection: close\r\n\r\n")
            .await;
        return Err(ProxyError::Protocol(format!(
            "unsupported explicit HTTP method {method:?}"
        )));
    }

    let mut credentials: Option<(String, String)> = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("proxy-authorization") {
                if let Some(b64) = v
                    .trim()
                    .strip_prefix("Basic ")
                    .or_else(|| v.trim().strip_prefix("basic "))
                {
                    if let Ok(raw) = BASE64_STD.decode(b64.trim()) {
                        if let Ok(s) = String::from_utf8(raw) {
                            let (u, p) = s.split_once(':').unwrap_or((&s, ""));
                            credentials = Some((u.to_owned(), p.to_owned()));
                        }
                    }
                }
            }
        }
    }

    let snap = engine.snapshot_arc();
    let (user_ref, pass_ref) = match credentials.as_ref() {
        Some((u, p)) => (Some(u.as_str()), Some(p.as_str())),
        None => (None, None),
    };
    let resolved = match snap.authenticate_explicit_route(user_ref, pass_ref) {
        Ok(r) => r,
        Err(e @ ProxyError::AuthFailed(_)) => {
            engine
                .metrics
                .dial_auth_failed
                .fetch_add(1, Ordering::Relaxed);
            let _ = client
                .write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"kin-proxy\"\r\nConnection: close\r\n\r\n")
                .await;
            return Err(e);
        }
        Err(e) => {
            engine.metrics.tcp_no_route.fetch_add(1, Ordering::Relaxed);
            let _ = client
                .write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n")
                .await;
            return Err(e);
        }
    };

    forward_resolved_target(
        &engine,
        &snap,
        resolved,
        TunnelStream::new(client, leftover),
        target,
        false,
        Some(ExplicitAck::HttpConnect),
    )
    .await
}

#[derive(Clone, Copy, Debug)]
pub enum ExplicitAck {
    Socks5,
    HttpConnect,
}

impl ExplicitAck {
    pub async fn send_ok(self, client: &mut TunnelStream) -> Result<(), ProxyError> {
        let bytes: &[u8] = match self {
            Self::Socks5 => &[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0],
            Self::HttpConnect => b"HTTP/1.1 200 Connection Established\r\n\r\n",
        };
        client.write_all(bytes).await?;
        Ok(())
    }

    pub async fn send_err(self, client: &mut TunnelStream, err: &ProxyError) {
        let bytes: &[u8] = match self {
            Self::Socks5 => match err {
                ProxyError::ExitUnavailable { .. }
                | ProxyError::OAuthTokenBlocked { .. }
                | ProxyError::NoRoute { .. }
                | ProxyError::AmbiguousDomain { .. } => &[0x05, 0x02, 0x00, 0x01, 0, 0, 0, 0, 0, 0],
                ProxyError::DialTimeout(_) => &[0x05, 0x06, 0x00, 0x01, 0, 0, 0, 0, 0, 0],
                _ => &[0x05, 0x01, 0x00, 0x01, 0, 0, 0, 0, 0, 0],
            },
            Self::HttpConnect => match err {
                ProxyError::ExitUnavailable { .. }
                | ProxyError::OAuthTokenBlocked { .. }
                | ProxyError::NoRoute { .. }
                | ProxyError::AmbiguousDomain { .. } => {
                    b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n"
                }
                ProxyError::CapacityExceeded { .. } => {
                    b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\n"
                }
                ProxyError::DialTimeout(_) => {
                    b"HTTP/1.1 504 Gateway Timeout\r\nConnection: close\r\n\r\n"
                }
                _ => b"HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\n\r\n",
            },
        };
        let _ = client.write_all(bytes).await;
    }
}
