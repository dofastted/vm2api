//! `probeAnthropicThroughProxy` / `probeAnthropicDirect` (vm/proxy-anthropic-probe.mjs): one
//! verified TLS handshake with `api.anthropic.com:443` (the proxy resolves the name: SOCKS5 ATYP 3
//! / `CONNECT host:443`). Informational only: never touches row health or slots.

use std::time::Duration;

use serde_json::{Value, json};
use tokio::net::TcpStream;

use crate::handshake::{basic_token, find, status_code};
use crate::nodeio::{Clock, Dialer, NodeError, ReadOutcome, read_idle, write_all};
use crate::tls::{Trust, verified_handshake};

pub const ANTHROPIC_HOST: &str = "api.anthropic.com";
pub const ANTHROPIC_PORT: u16 = 443;
pub const DEFAULT_TIMEOUT_MS: u64 = 8000;
const MAX_HTTP_HEAD_BYTES: usize = 16 * 1024;

/// `{ host, port }` (tests point it at a local fake; production is api.anthropic.com:443).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub host: String,
    pub port: u16,
}

impl Default for Target {
    fn default() -> Self {
        Self {
            host: ANTHROPIC_HOST.into(),
            port: ANTHROPIC_PORT,
        }
    }
}

/// The proxy as the probe dials it.
#[derive(Clone, Debug, Default)]
pub struct Exit {
    pub http: bool,
    /// `normalizeSocksHost(proxy.host)` already applied by the caller.
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
}

/// `detailOf(value)`: `String(value?.message || value).slice(0, 200)` (UTF-16 units).
pub fn detail(s: &str) -> String {
    utf16_slice(s, 200)
}

pub fn utf16_slice(s: &str, n: usize) -> String {
    let mut used = 0;
    let mut out = String::new();
    for c in s.chars() {
        let w = c.len_utf16();
        if used + w > n {
            break;
        }
        used += w;
        out.push(c);
    }
    out
}

fn answer(
    mode: &str,
    ok: bool,
    latency: Option<i64>,
    code: Option<&str>,
    err: Option<String>,
) -> Value {
    json!({
        "mode": mode,
        "ok": ok,
        "latency_ms": latency,
        "code": code,
        "error": err.map(|e| detail(&e)),
    })
}

/// `tlsErrorVerdict(err)`.
fn tls_verdict(code: &str, message: &str) -> (&'static str, String) {
    let cert = is_cert_error_code(code);
    (
        if cert {
            "tls_cert_invalid"
        } else {
            "tls_failed"
        },
        format!("{code} {}", detail(message)).trim().to_string(),
    )
}

/// `CERT_ERROR_CODE`.
fn is_cert_error_code(code: &str) -> bool {
    if matches!(
        code,
        "ERR_TLS_CERT_ALTNAME_INVALID"
            | "DEPTH_ZERO_SELF_SIGNED_CERT"
            | "SELF_SIGNED_CERT_IN_CHAIN"
            | "INVALID_CA"
            | "PATH_LENGTH_EXCEEDED"
            | "INVALID_PURPOSE"
            | "HOSTNAME_MISMATCH"
    ) {
        return true;
    }
    let word = |rest: &str| rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    for p in [
        "UNABLE_TO_GET",
        "UNABLE_TO_VERIFY",
        "UNABLE_TO_DECRYPT",
        "UNABLE_TO_DECODE",
    ] {
        if let Some(rest) = code.strip_prefix(p) {
            return word(rest);
        }
    }
    code.strip_prefix("CERT_")
        .is_some_and(|rest| !rest.is_empty() && word(rest))
}

/// Phase of an attempt (`connect` until the tunnel is up, then `tls`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Connect,
    Tls,
}

/// `probeAnthropicThroughProxy(proxy, { target, timeoutMs, ca })`.
pub async fn through_proxy(
    dialer: &dyn Dialer,
    trust: &Trust,
    exit: &Exit,
    target: &Target,
    timeout_ms: u64,
    now: &Clock,
) -> Value {
    let started = now();
    let fail = |code: &str, err: Option<String>| answer("proxy", false, None, Some(code), err);
    if exit.host.is_empty() {
        return fail("proxy_connect_failed", Some("invalid_proxy_host".into()));
    }
    if target.host.len() > 255 {
        return fail("target_unreachable", Some("target_host_too_long".into()));
    }
    let mut phase = Phase::Connect;
    let run = async {
        let (sock, _) = dialer
            .connect(&exit.host, exit.port)
            .await
            .map_err(|e| ("proxy_connect_failed", Some(e.message)))?;
        let sock = if exit.http {
            http_tunnel(sock, exit, target).await?
        } else {
            socks_tunnel(sock, exit, target).await?
        };
        Ok::<TcpStream, (&'static str, Option<String>)>(sock)
    };
    let deadline = Duration::from_millis(timeout_ms);
    let tunnel = match tokio::time::timeout(deadline, run).await {
        Err(_) => return fail("timeout", Some("connect_timeout".into())),
        Ok(Err((code, err))) => return fail(code, err),
        Ok(Ok(s)) => s,
    };
    phase = match phase {
        Phase::Connect => Phase::Tls,
        p => p,
    };
    let left = deadline.saturating_sub(Duration::from_millis((now() - started).max(0) as u64));
    match tokio::time::timeout(left, verified_handshake(tunnel, &target.host, trust)).await {
        Err(_) => fail("tls_timeout", Some("tls_handshake_timeout".into())),
        Ok(Ok(_)) => answer("proxy", true, Some(now() - started), None, None),
        Ok(Err(e)) => {
            let _ = phase;
            if e.message == crate::tls::DISCONNECTED {
                // `secure.once('close')` / `error` with ECONNRESET: Node's error event comes first.
                let (code, err) = tls_verdict(&e.code, &e.message);
                return fail(code, Some(err));
            }
            let (code, err) = tls_verdict(&e.code, &e.message);
            fail(code, Some(err))
        }
    }
}

type TunnelResult = Result<TcpStream, (&'static str, Option<String>)>;

/// `socksTunnel(...)`: greeting `05 02 00 02`, user/pass, CONNECT ATYP 3 `<host>`; data that
/// arrives in the same chunk after the reply is consumed with it (Node buffers then switches the
/// `data` listener off).
async fn socks_tunnel(mut s: TcpStream, exit: &Exit, target: &Target) -> TunnelResult {
    let closed = || {
        (
            "proxy_connect_failed",
            Some("connection_closed".to_string()),
        )
    };
    write_all(&mut s, &[0x05, 0x02, 0x00, 0x02])
        .await
        .map_err(|e| ("proxy_connect_failed", Some(e.message)))?;
    let mut buf: Vec<u8> = Vec::new();
    let mut st = 0u8; // 0 greeting, 1 auth, 2 connect
    let mut chunk = vec![0u8; 16 * 1024];
    let user = exit.username.as_bytes();
    let pass = exit.password.as_bytes();
    loop {
        match read_idle(&mut s, &mut chunk, Duration::from_secs(3600)).await {
            ReadOutcome::Data(n) => buf.extend_from_slice(&chunk[..n]),
            ReadOutcome::Closed | ReadOutcome::Timeout => return Err(closed()),
            ReadOutcome::Error(e) => return Err(("proxy_connect_failed", Some(e.message))),
        }
        let send_connect = |s: &mut Vec<u8>| {
            let d = target.host.as_bytes();
            s.extend_from_slice(&[0x05, 0x01, 0x00, 0x03, d.len() as u8]);
            s.extend_from_slice(d);
            s.extend_from_slice(&target.port.to_be_bytes());
        };
        let mut out = Vec::new();
        match st {
            0 => {
                if buf.len() < 2 {
                    continue;
                }
                if buf[0] != 0x05 {
                    return Err(("not_socks5", Some("first_byte_not_0x05".into())));
                }
                let m = buf[1];
                buf.drain(..2);
                if m == 0xff {
                    return Err((
                        "proxy_auth_failed",
                        Some("no_acceptable_auth_method".into()),
                    ));
                }
                if m == 0x02 {
                    if user.is_empty() && pass.is_empty() {
                        return Err((
                            "proxy_auth_required",
                            Some("proxy_requires_credentials".into()),
                        ));
                    }
                    if user.len() > 255 || pass.len() > 255 {
                        return Err(("proxy_auth_failed", Some("credentials_too_long".into())));
                    }
                    st = 1;
                    out.extend_from_slice(&[0x01, user.len() as u8]);
                    out.extend_from_slice(user);
                    out.push(pass.len() as u8);
                    out.extend_from_slice(pass);
                } else if m != 0x00 {
                    return Err(("not_socks5", Some(format!("unexpected_method_0x{m:x}"))));
                } else {
                    st = 2;
                    send_connect(&mut out);
                }
            }
            1 => {
                if buf.len() < 2 {
                    continue;
                }
                let accepted = buf[0] == 0x01 && buf[1] == 0x00;
                buf.drain(..2);
                if !accepted {
                    return Err(("proxy_auth_failed", Some("credentials_rejected".into())));
                }
                st = 2;
                send_connect(&mut out);
            }
            _ => {
                if buf.len() < 4 {
                    continue;
                }
                if buf[0] != 0x05 {
                    return Err(("not_socks5", Some("connect_reply_not_socks5".into())));
                }
                if buf[1] != 0x00 {
                    return Err((
                        "target_unreachable",
                        Some(format!("socks_rep=0x{:x}", buf[1])),
                    ));
                }
                let atyp = buf[3];
                let need: i64 = match atyp {
                    0x01 => 10,
                    0x04 => 22,
                    0x03 => 7 + i64::from(buf.get(4).copied().unwrap_or(0)),
                    _ => -1,
                };
                if need < 0 {
                    return Err(("not_socks5", Some(format!("unexpected_atyp_0x{atyp:x}"))));
                }
                if (buf.len() as i64) < need {
                    continue;
                }
                return Ok(s);
            }
        }
        if !out.is_empty() {
            write_all(&mut s, &out)
                .await
                .map_err(|e| ("proxy_connect_failed", Some(e.message)))?;
        }
    }
}

/// `httpTunnel(...)`: `CONNECT host:port` (+ Basic auth), status first, then the blank line.
async fn http_tunnel(mut s: TcpStream, exit: &Exit, target: &Target) -> TunnelResult {
    let authority = format!("{}:{}", target.host, target.port);
    let mut lines = vec![
        format!("CONNECT {authority} HTTP/1.1"),
        format!("Host: {authority}"),
    ];
    if !exit.username.is_empty() {
        lines.push(format!(
            "Proxy-Authorization: Basic {}",
            basic_token(&exit.username, &exit.password)
        ));
    }
    write_all(&mut s, format!("{}\r\n\r\n", lines.join("\r\n")).as_bytes())
        .await
        .map_err(|e| ("proxy_connect_failed", Some(e.message)))?;
    let mut buf = Vec::new();
    let mut chunk = vec![0u8; 16 * 1024];
    loop {
        match read_idle(&mut s, &mut chunk, Duration::from_secs(3600)).await {
            ReadOutcome::Data(n) => buf.extend_from_slice(&chunk[..n]),
            ReadOutcome::Closed | ReadOutcome::Timeout => {
                return Err(("proxy_connect_failed", Some("connection_closed".into())));
            }
            ReadOutcome::Error(e) => return Err(("proxy_connect_failed", Some(e.message))),
        }
        let Some(eol) = find(&buf, b"\r\n") else {
            if buf.len() > 4096 {
                return Err(("not_http_proxy", Some("no_status_line".into())));
            }
            continue;
        };
        let Some(status) = status_code(&buf[..eol]) else {
            return Err(("not_http_proxy", Some("not_a_status_line".into())));
        };
        if status == 407 {
            return Err(if exit.username.is_empty() {
                ("proxy_auth_required", Some("http_407".into()))
            } else {
                ("proxy_auth_failed", Some("http_407".into()))
            });
        }
        if !(200..300).contains(&status) {
            return Err(("target_unreachable", Some(format!("http_{status}"))));
        }
        if find(&buf, b"\r\n\r\n").is_none() {
            if buf.len() > MAX_HTTP_HEAD_BYTES {
                return Err(("not_http_proxy", Some("response_head_too_large".into())));
            }
            continue;
        }
        return Ok(s);
    }
}

/// `probeAnthropicDirect({ target, timeoutMs, ca })`.
pub async fn direct(
    dialer: &dyn Dialer,
    trust: &Trust,
    target: &Target,
    timeout_ms: u64,
    now: &Clock,
) -> Value {
    let started = now();
    let deadline = Duration::from_millis(timeout_ms);
    let fail = |code: &str, err: Option<String>| answer("direct", false, None, Some(code), err);
    let sock = match tokio::time::timeout(deadline, dialer.connect(&target.host, target.port)).await
    {
        Err(_) => return fail("timeout", Some("connect_timeout".into())),
        Ok(Err(e)) => return fail("target_unreachable", Some(direct_connect_detail(&e))),
        Ok(Ok((s, _))) => s,
    };
    let left = deadline.saturating_sub(Duration::from_millis((now() - started).max(0) as u64));
    match tokio::time::timeout(left, verified_handshake(sock, &target.host, trust)).await {
        Err(_) => fail("tls_timeout", Some("tls_handshake_timeout".into())),
        Ok(Ok(_)) => answer("direct", true, Some(now() - started), None, None),
        Ok(Err(e)) => {
            let (code, err) = tls_verdict(&e.code, &e.message);
            fail(code, Some(err))
        }
    }
}

fn direct_connect_detail(e: &NodeError) -> String {
    e.message.clone()
}
