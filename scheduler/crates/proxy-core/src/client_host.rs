use crate::dialer::TunnelStream;
use bytes::Bytes;
use std::net::IpAddr;
use std::time::Duration;
use tokio::io::AsyncReadExt;

/// Maximum initial client bytes peeked on an ambiguous shared-IP connection
/// (5-byte TLS record header + 16 KiB max TLS record payload).
pub const AMBIGUOUS_PEEK_MAX_BYTES: usize = 16 * 1024 + 5;

/// Bounded wait for initial client bytes (TLS ClientHello or HTTP request head)
/// on transparent connections to an ambiguous shared IP.
pub const AMBIGUOUS_PEEK_TIMEOUT: Duration = Duration::from_millis(200);

const HTTP_METHOD_PREFIXES: &[&[u8]] = &[
    b"GET ",
    b"POST ",
    b"PUT ",
    b"HEAD ",
    b"DELETE ",
    b"OPTIONS ",
    b"PATCH ",
    b"CONNECT ",
    b"TRACE ",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientHostProbe {
    Found { host: String, source: &'static str },
    None { reason: &'static str },
    NeedMore,
}

/// Peek initial client bytes from `client` without consuming them from the stream.
/// All read bytes (plus any already-buffered prefix) are always replayed ahead of
/// subsequent reads via `client.prepend_prefix(...)`.
///
/// When `allow_wire_read` is `false` (e.g. non-pipelined explicit SOCKS5/HTTP CONNECT
/// where the client waits for our ack before sending TLS ClientHello), only already-buffered
/// bytes in `client` are inspected with zero network wait.
pub async fn peek_client_host(
    client: &mut TunnelStream,
    timeout: Duration,
    allow_wire_read: bool,
) -> (Option<(String, &'static str)>, &'static str) {
    let existing = client.take_prefix();
    let mut peeked = Vec::with_capacity(existing.len().max(512));
    if !existing.is_empty() {
        peeked.extend_from_slice(&existing);
    }

    let mut outcome = extract_client_host(&peeked);
    let mut fallback_reason = match outcome {
        ClientHostProbe::None { reason } => reason,
        ClientHostProbe::Found { .. } => "",
        ClientHostProbe::NeedMore => {
            if !allow_wire_read {
                "explicit_no_early_bytes"
            } else {
                "peek_timeout"
            }
        }
    };

    if matches!(outcome, ClientHostProbe::NeedMore) && allow_wire_read && !timeout.is_zero() {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut chunk = [0u8; 4096];
        while peeked.len() < AMBIGUOUS_PEEK_MAX_BYTES {
            let limit = chunk.len().min(AMBIGUOUS_PEEK_MAX_BYTES - peeked.len());
            match tokio::time::timeout_at(deadline, client.read(&mut chunk[..limit])).await {
                Ok(Ok(0)) => {
                    fallback_reason = "peek_eof";
                    break;
                }
                Ok(Ok(n)) => {
                    peeked.extend_from_slice(&chunk[..n]);
                    outcome = extract_client_host(&peeked);
                    match outcome {
                        ClientHostProbe::Found { .. } => {
                            fallback_reason = "";
                            break;
                        }
                        ClientHostProbe::None { reason } => {
                            fallback_reason = reason;
                            break;
                        }
                        ClientHostProbe::NeedMore => {}
                    }
                }
                Ok(Err(_)) => {
                    fallback_reason = "peek_error";
                    break;
                }
                Err(_) => {
                    fallback_reason = "peek_timeout";
                    break;
                }
            }
        }
    }

    if !peeked.is_empty() {
        client.prepend_prefix(Bytes::from(peeked));
    }

    match outcome {
        ClientHostProbe::Found { host, source } => (Some((host, source)), ""),
        ClientHostProbe::None { reason } => (None, reason),
        ClientHostProbe::NeedMore => (None, fallback_reason),
    }
}

/// Extract TLS ClientHello SNI or plaintext HTTP/1.x `Host` header from initial bytes.
pub fn extract_client_host(buf: &[u8]) -> ClientHostProbe {
    if buf.is_empty() {
        return ClientHostProbe::NeedMore;
    }
    if buf[0] == 0x16 {
        parse_tls_client_hello_sni(buf)
    } else {
        parse_http_host(buf)
    }
}

fn parse_tls_client_hello_sni(buf: &[u8]) -> ClientHostProbe {
    if buf.len() < 5 {
        return ClientHostProbe::NeedMore;
    }
    if buf[0] != 0x16 || buf[1] != 0x03 || buf[2] > 0x04 {
        return ClientHostProbe::None {
            reason: "not_tls_or_http",
        };
    }

    let mut hs = Vec::new();
    let mut off = 0usize;
    while off < buf.len() {
        if buf.len() - off < 5 {
            break;
        }
        if buf[off] != 0x16 || buf[off + 1] != 0x03 || buf[off + 2] > 0x04 {
            if hs.is_empty() {
                return ClientHostProbe::None {
                    reason: "not_tls_or_http",
                };
            }
            break;
        }
        let rec_len = usize::from(u16::from_be_bytes([buf[off + 3], buf[off + 4]]));
        if rec_len == 0 || rec_len > 16_384 {
            return ClientHostProbe::None {
                reason: "invalid_tls",
            };
        }
        let rec_end = off + 5 + rec_len;
        if rec_end > buf.len() {
            hs.extend_from_slice(&buf[off + 5..]);
            break;
        }
        hs.extend_from_slice(&buf[off + 5..rec_end]);
        off = rec_end;
        if hs.len() >= 4 {
            let hs_len =
                (usize::from(hs[1]) << 16) | (usize::from(hs[2]) << 8) | usize::from(hs[3]);
            if hs.len() >= 4 + hs_len {
                break;
            }
        }
    }

    if hs.len() < 4 {
        return if buf.len() >= AMBIGUOUS_PEEK_MAX_BYTES {
            ClientHostProbe::None {
                reason: "tls_truncated",
            }
        } else {
            ClientHostProbe::NeedMore
        };
    }
    if hs[0] != 0x01 {
        return ClientHostProbe::None {
            reason: "not_client_hello",
        };
    }
    let hs_len = (usize::from(hs[1]) << 16) | (usize::from(hs[2]) << 8) | usize::from(hs[3]);
    if hs.len() < 4 + hs_len {
        return if buf.len() >= AMBIGUOUS_PEEK_MAX_BYTES {
            ClientHostProbe::None {
                reason: "tls_truncated",
            }
        } else {
            ClientHostProbe::NeedMore
        };
    }

    let body = &hs[4..4 + hs_len];
    // client_version (2) + random (32)
    let mut pos = 34usize;
    if pos >= body.len() {
        return ClientHostProbe::None {
            reason: "invalid_tls",
        };
    }
    let sid_len = usize::from(body[pos]);
    pos = match pos.checked_add(1 + sid_len) {
        Some(p) if p + 2 <= body.len() => p,
        _ => {
            return ClientHostProbe::None {
                reason: "invalid_tls",
            };
        }
    };
    let cs_len = usize::from(u16::from_be_bytes([body[pos], body[pos + 1]]));
    pos = match pos.checked_add(2 + cs_len) {
        Some(p) if p < body.len() => p,
        _ => {
            return ClientHostProbe::None {
                reason: "invalid_tls",
            };
        }
    };
    let cm_len = usize::from(body[pos]);
    pos = match pos.checked_add(1 + cm_len) {
        Some(p) if p <= body.len() => p,
        _ => {
            return ClientHostProbe::None {
                reason: "invalid_tls",
            };
        }
    };
    if pos == body.len() {
        return ClientHostProbe::None { reason: "no_sni" };
    }
    if pos + 2 > body.len() {
        return ClientHostProbe::None {
            reason: "invalid_tls",
        };
    }
    let ext_len = usize::from(u16::from_be_bytes([body[pos], body[pos + 1]]));
    pos += 2;
    let ext_end = match pos.checked_add(ext_len) {
        Some(end) if end <= body.len() => end,
        _ => {
            return ClientHostProbe::None {
                reason: "invalid_tls",
            };
        }
    };

    while pos + 4 <= ext_end {
        let ext_type = u16::from_be_bytes([body[pos], body[pos + 1]]);
        let e_len = usize::from(u16::from_be_bytes([body[pos + 2], body[pos + 3]]));
        pos += 4;
        if pos + e_len > ext_end {
            return ClientHostProbe::None {
                reason: "invalid_tls",
            };
        }
        if ext_type == 0x0000 {
            let ext = &body[pos..pos + e_len];
            if ext.len() < 2 {
                return ClientHostProbe::None {
                    reason: "invalid_tls",
                };
            }
            let list_len = usize::from(u16::from_be_bytes([ext[0], ext[1]]));
            if 2 + list_len > ext.len() {
                return ClientHostProbe::None {
                    reason: "invalid_tls",
                };
            }
            let mut ep = 2usize;
            let list_end = 2 + list_len;
            while ep + 3 <= list_end {
                let name_type = ext[ep];
                let name_len = usize::from(u16::from_be_bytes([ext[ep + 1], ext[ep + 2]]));
                ep += 3;
                if ep + name_len > list_end {
                    return ClientHostProbe::None {
                        reason: "invalid_tls",
                    };
                }
                if name_type == 0x00 {
                    return match std::str::from_utf8(&ext[ep..ep + name_len]) {
                        Ok(host) => ClientHostProbe::Found {
                            host: host.to_owned(),
                            source: "tls_sni",
                        },
                        Err(_) => ClientHostProbe::None {
                            reason: "invalid_host",
                        },
                    };
                }
                ep += name_len;
            }
            return ClientHostProbe::None { reason: "no_sni" };
        }
        pos += e_len;
    }

    ClientHostProbe::None { reason: "no_sni" }
}

fn parse_http_host(buf: &[u8]) -> ClientHostProbe {
    let mut matched_method = false;
    let mut possible_prefix = false;
    for &m in HTTP_METHOD_PREFIXES {
        if buf.starts_with(m) {
            matched_method = true;
            break;
        }
        if buf.len() < m.len() && m.starts_with(buf) {
            possible_prefix = true;
        }
    }
    if !matched_method {
        return if possible_prefix {
            ClientHostProbe::NeedMore
        } else {
            ClientHostProbe::None {
                reason: "not_tls_or_http",
            }
        };
    }

    let Some(nl) = buf.iter().position(|&b| b == b'\n') else {
        return if buf.len() >= AMBIGUOUS_PEEK_MAX_BYTES {
            ClientHostProbe::None {
                reason: "http_truncated",
            }
        } else {
            ClientHostProbe::NeedMore
        };
    };
    let req_line = buf[..nl].strip_suffix(b"\r").unwrap_or(&buf[..nl]);
    if !req_line.windows(6).any(|w| w == b" HTTP/") {
        return ClientHostProbe::None {
            reason: "not_tls_or_http",
        };
    }

    let mut rest = &buf[nl + 1..];
    loop {
        let Some(idx) = rest.iter().position(|&b| b == b'\n') else {
            return if buf.len() >= AMBIGUOUS_PEEK_MAX_BYTES {
                ClientHostProbe::None {
                    reason: "http_truncated",
                }
            } else {
                ClientHostProbe::NeedMore
            };
        };
        let line = rest[..idx].strip_suffix(b"\r").unwrap_or(&rest[..idx]);
        rest = &rest[idx + 1..];
        if line.is_empty() {
            return ClientHostProbe::None {
                reason: "no_http_host",
            };
        }
        let Some(colon) = line.iter().position(|&b| b == b':') else {
            continue;
        };
        if colon == 0 {
            continue;
        }
        let Ok(name) = std::str::from_utf8(&line[..colon]) else {
            continue;
        };
        if !name.trim().eq_ignore_ascii_case("host") {
            continue;
        }
        let Ok(raw_val) = std::str::from_utf8(&line[colon + 1..]) else {
            return ClientHostProbe::None {
                reason: "invalid_host",
            };
        };
        let val = raw_val.trim();
        if val.is_empty() || val.starts_with('[') {
            return ClientHostProbe::None {
                reason: "invalid_host",
            };
        }
        let host_only = match val.rsplit_once(':') {
            Some((h, port_str)) if !h.contains(':') && port_str.parse::<u16>().is_ok() => h,
            _ => val,
        };
        return ClientHostProbe::Found {
            host: host_only.to_owned(),
            source: "http_host",
        };
    }
}

/// Normalize and validate an extracted TLS SNI or HTTP Host header as a safe DNS hostname.
/// Rejects IP literals, `localhost`/`*.localhost`, control chars, and invalid DNS labels.
pub fn validate_forward_host(raw: &str) -> Option<String> {
    let norm = raw.trim().to_ascii_lowercase();
    let host = norm.trim_end_matches('.');
    if host.is_empty() || host.len() > 253 {
        return None;
    }
    if host.parse::<IpAddr>().is_ok() {
        return None;
    }
    if host == "localhost" || host.ends_with(".localhost") {
        return None;
    }
    for label in host.split('.') {
        if label.is_empty() || label.len() > 63 {
            return None;
        }
        let bytes = label.as_bytes();
        if bytes[0] == b'-' || bytes[bytes.len() - 1] == b'-' {
            return None;
        }
        if !bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
        {
            return None;
        }
    }
    Some(host.to_owned())
}
