//! The health handshakes of one proxy row — ports of `_socksProbe` (vm/proxy-pool.mjs:2219-2414)
//! and `_httpProbe` (:2464-2516), plus the forwarder targets and DNS query (:114-136).
//!
//! Event model kept from Node: one phase step per received chunk (`socket.on('data')`), the
//! socket's idle timer (`socket.setTimeout(timeout)`: restarted by every read and write), and the
//! same error texts, which end up in `last_error` and the slot hold message.

use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpStream;

use crate::nodeio::{Clock, Dialer, NodeError, ReadOutcome, read_idle, write_all};
use crate::tls::{TlsFailure, forwarder_handshake};

/// `FORWARDER_CONNECT_TARGETS` entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForwarderTarget {
    pub host: [u8; 4],
    pub port: u16,
    pub kind: TargetKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TargetKind {
    Tls { servername: &'static str },
    Dns,
}

/// `[{ 1.1.1.1:443 tls one.one.one.one }, { 8.8.8.8:53 dns }]`.
pub fn forwarder_targets() -> [ForwarderTarget; 2] {
    [
        ForwarderTarget {
            host: [1, 1, 1, 1],
            port: 443,
            kind: TargetKind::Tls {
                servername: "one.one.one.one",
            },
        },
        ForwarderTarget {
            host: [8, 8, 8, 8],
            port: 53,
            kind: TargetKind::Dns,
        },
    ]
}

/// `HTTP_PROBE_TARGET` (`1.1.1.1:443`).
pub const HTTP_PROBE_AUTHORITY: &str = "1.1.1.1:443";

/// `forwarderDnsQuery()` with the given id: an `A example.com` query, RD set.
pub fn forwarder_dns_query(id: u16) -> Vec<u8> {
    let mut q = Vec::with_capacity(29);
    q.extend_from_slice(&id.to_be_bytes());
    q.extend_from_slice(&0x0100u16.to_be_bytes());
    q.extend_from_slice(&1u16.to_be_bytes());
    q.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    for label in ["example", "com"] {
        q.push(label.len() as u8);
        q.extend_from_slice(label.as_bytes());
    }
    q.push(0);
    q.extend_from_slice(&1u16.to_be_bytes());
    q.extend_from_slice(&1u16.to_be_bytes());
    q
}

/// Outcome of one `_socksProbe` / `_httpProbe` before the caller's policy re-check.
#[derive(Clone, Debug, PartialEq)]
pub struct Handshake {
    pub ok: bool,
    /// `Date.now() - started` on success.
    pub latency_ms: Option<i64>,
    pub error: Option<String>,
    /// `retryable: true` (the next forwarder target is worth a try).
    pub retryable: bool,
    /// `reply`: the SOCKS reply code of a refused CONNECT.
    pub reply: Option<u8>,
}

impl Handshake {
    fn ok(now: &Clock, started: i64) -> Self {
        Self {
            ok: true,
            latency_ms: Some(now() - started),
            error: None,
            retryable: false,
            reply: None,
        }
    }
    fn fail(error: impl Into<String>) -> Self {
        Self {
            ok: false,
            latency_ms: None,
            error: Some(error.into()),
            retryable: false,
            reply: None,
        }
    }
    fn retry(mut self) -> Self {
        self.retryable = true;
        self
    }
}

/// What a handshake needs to know about the row.
#[derive(Clone, Debug, Default)]
pub struct Creds {
    pub username: String,
    pub password: String,
}

pub const NOT_SOCKS5: &str = "not_socks5：请填写 SOCKS5 端口";
pub const NOT_HTTP_PROXY: &str = "not_http_proxy：请填写 HTTP 代理端口";
pub const AUTH_FAILED: &str = "proxy_auth_failed：代理拒绝用户名密码";
pub const AUTH_REQUIRED: &str = "proxy_auth_required：代理要求用户名密码";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    Greeting,
    Auth,
    Connect,
    Dns,
}

/// Random source of the DNS query id (`crypto.randomInt(0, 0x10000)`).
pub type DnsId = Arc<dyn Fn() -> u16 + Send + Sync>;

/// `_socksProbe(proxy, host, timeout, target)`.
#[allow(clippy::too_many_arguments)] // Node's (proxy, host, timeout, target) + dialer, DNS id, clock
pub async fn socks_probe(
    dialer: &dyn Dialer,
    host: &str,
    port: u16,
    creds: &Creds,
    timeout_ms: u64,
    target: Option<&ForwarderTarget>,
    dns_id: &DnsId,
    now: &Clock,
) -> Handshake {
    let idle = Duration::from_millis(timeout_ms);
    let started = now();
    // Before 'connect' the idle timer runs from net.connect; `connected` stays false.
    let mut sock: TcpStream = match tokio::time::timeout(idle, dialer.connect(host, port)).await {
        Err(_) => return Handshake::fail("timeout"),
        Ok(Err(e)) => return Handshake::fail(e.message),
        Ok(Ok((s, _))) => s,
    };
    let mut greeted = false;
    // notSocks(): connected && !greeted.
    let not_socks = |greeted: bool| (!greeted).then(|| NOT_SOCKS5.to_string());
    if let Err(e) = write_all(&mut sock, &[0x05, 0x02, 0x00, 0x02]).await {
        return Handshake::fail(not_socks(greeted).unwrap_or(e.message));
    }
    let mut phase = Phase::Greeting;
    let mut buf: Vec<u8> = Vec::new();
    let mut dns_query_id = 0u16;
    let mut chunk = vec![0u8; 16 * 1024];
    loop {
        let n = match read_idle(&mut sock, &mut chunk, idle).await {
            ReadOutcome::Data(n) => n,
            ReadOutcome::Timeout => {
                let msg = not_socks(greeted).unwrap_or_else(|| {
                    match phase {
                        Phase::Connect => "egress_timeout：经代理连接检测目标超时",
                        Phase::Dns => "egress_dns_timeout：经代理 DNS 探测超时",
                        _ => "timeout",
                    }
                    .to_string()
                });
                let h = Handshake::fail(msg);
                return if phase == Phase::Dns { h.retry() } else { h };
            }
            ReadOutcome::Error(e) => {
                let h = Handshake::fail(not_socks(greeted).unwrap_or(e.message));
                return if phase == Phase::Dns { h.retry() } else { h };
            }
            ReadOutcome::Closed => {
                let h = Handshake::fail(
                    not_socks(greeted).unwrap_or_else(|| "connection_closed".to_string()),
                );
                return if phase == Phase::Dns { h.retry() } else { h };
            }
        };
        buf.extend_from_slice(&chunk[..n]);
        // One `data` event: at most one phase step.
        let step: Step = match phase {
            Phase::Greeting => {
                if buf.len() < 2 {
                    Step::Wait
                } else {
                    greeted = true;
                    if buf[0] != 0x05 {
                        Step::Done(Handshake::fail(NOT_SOCKS5))
                    } else {
                        let method = buf[1];
                        buf.drain(..2);
                        if method == 0xff {
                            Step::Done(Handshake::fail(
                                "proxy_auth_unsupported：代理不接受提供的认证方式",
                            ))
                        } else if method == 0x02 {
                            let user = creds.username.as_bytes();
                            let pass = creds.password.as_bytes();
                            if user.is_empty() && pass.is_empty() {
                                Step::Done(Handshake::fail(AUTH_REQUIRED))
                            } else if user.len() > 255 || pass.len() > 255 {
                                Step::Done(Handshake::fail("proxy_auth_too_long"))
                            } else {
                                phase = Phase::Auth;
                                let mut out = vec![0x01, user.len() as u8];
                                out.extend_from_slice(user);
                                out.push(pass.len() as u8);
                                out.extend_from_slice(pass);
                                Step::Write(out)
                            }
                        } else if method != 0x00 {
                            Step::Done(Handshake::fail(NOT_SOCKS5))
                        } else {
                            start_connect(target, &mut phase, now, started)
                        }
                    }
                }
            }
            Phase::Auth => {
                if buf.len() < 2 {
                    Step::Wait
                } else {
                    let accepted = buf[0] == 0x01 && buf[1] == 0x00;
                    buf.drain(..2);
                    if !accepted {
                        Step::Done(Handshake::fail(AUTH_FAILED))
                    } else {
                        start_connect(target, &mut phase, now, started)
                    }
                }
            }
            Phase::Connect => {
                if buf.len() < 4 {
                    Step::Wait
                } else if buf[0] != 0x05 {
                    Step::Done(Handshake::fail(NOT_SOCKS5))
                } else if buf[1] != 0x00 {
                    let code = buf[1];
                    let mut h = Handshake::fail(format!(
                        "egress_unreachable：代理无法连接检测目标 (rep=0x{code:x})"
                    ))
                    .retry();
                    h.reply = Some(code);
                    Step::Done(h)
                } else {
                    let atyp = buf[3];
                    let need: i64 = match atyp {
                        0x01 => 10,
                        0x04 => 22,
                        0x03 => 7 + i64::from(buf.get(4).copied().unwrap_or(0)),
                        _ => -1,
                    };
                    if need < 0 {
                        Step::Done(Handshake::fail(NOT_SOCKS5))
                    } else if (buf.len() as i64) < need {
                        Step::Wait
                    } else {
                        match target.map(|t| &t.kind) {
                            None => Step::Done(Handshake::ok(now, started)),
                            Some(TargetKind::Tls { servername }) => Step::Tls(servername),
                            Some(TargetKind::Dns) => {
                                phase = Phase::Dns;
                                buf.clear();
                                let id = dns_id();
                                dns_query_id = id;
                                let q = forwarder_dns_query(id);
                                let mut frame = (q.len() as u16).to_be_bytes().to_vec();
                                frame.extend_from_slice(&q);
                                Step::Write(frame)
                            }
                        }
                    }
                }
            }
            Phase::Dns => {
                if buf.len() < 2 {
                    Step::Wait
                } else {
                    let need = 2 + usize::from(u16::from_be_bytes([buf[0], buf[1]]));
                    if buf.len() < need {
                        Step::Wait
                    } else {
                        let resp = &buf[2..need];
                        if resp.len() < 12
                            || u16::from_be_bytes([resp[0], resp[1]]) != dns_query_id
                            || resp[2] & 0x80 == 0
                        {
                            Step::Done(
                                Handshake::fail("egress_dns_invalid：经代理 DNS 响应无效").retry(),
                            )
                        } else {
                            Step::Done(Handshake::ok(now, started))
                        }
                    }
                }
            }
        };
        match step {
            Step::Wait => {}
            Step::Done(h) => return h,
            Step::Write(bytes) => {
                if let Err(e) = write_all(&mut sock, &bytes).await {
                    let h = Handshake::fail(not_socks(greeted).unwrap_or(e.message));
                    return if phase == Phase::Dns { h.retry() } else { h };
                }
            }
            Step::Tls(servername) => {
                return match forwarder_handshake(sock, servername, idle).await {
                    Ok(()) => Handshake::ok(now, started),
                    Err(TlsFailure::Timeout) => {
                        Handshake::fail("egress_tls_timeout：经代理 TLS 握手超时").retry()
                    }
                    Err(TlsFailure::Closed) => {
                        Handshake::fail("egress_tls_closed：代理在 TLS 握手前断开").retry()
                    }
                    Err(TlsFailure::Error(msg)) => {
                        Handshake::fail(format!("egress_tls_failed：经代理 TLS 握手失败 ({msg})"))
                            .retry()
                    }
                };
            }
        }
    }
}

enum Step {
    Wait,
    Done(Handshake),
    Write(Vec<u8>),
    Tls(&'static str),
}

/// `startConnect()`: no target = the greeting was the whole check.
fn start_connect(
    target: Option<&ForwarderTarget>,
    phase: &mut Phase,
    now: &Clock,
    started: i64,
) -> Step {
    let Some(t) = target else {
        return Step::Done(Handshake::ok(now, started));
    };
    *phase = Phase::Connect;
    let mut out = vec![0x05, 0x01, 0x00, 0x01];
    out.extend_from_slice(&t.host);
    out.extend_from_slice(&t.port.to_be_bytes());
    Step::Write(out)
}

/// `_httpProbe(proxy, host, timeout)`: `CONNECT 1.1.1.1:443` with optional Basic auth.
pub async fn http_probe(
    dialer: &dyn Dialer,
    host: &str,
    port: u16,
    creds: &Creds,
    timeout_ms: u64,
    now: &Clock,
) -> Handshake {
    let idle = Duration::from_millis(timeout_ms);
    let started = now();
    let mut sock = match tokio::time::timeout(idle, dialer.connect(host, port)).await {
        Err(_) => return Handshake::fail("timeout"),
        Ok(Err(e)) => return Handshake::fail(e.message),
        Ok(Ok((s, _))) => s,
    };
    if let Err(e) = write_all(&mut sock, http_connect_request(creds).as_bytes()).await {
        return Handshake::fail(e.message);
    }
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = vec![0u8; 16 * 1024];
    loop {
        match read_idle(&mut sock, &mut chunk, idle).await {
            ReadOutcome::Timeout => return Handshake::fail("timeout"),
            ReadOutcome::Error(e) => return Handshake::fail(e.message),
            ReadOutcome::Closed => {
                return Handshake::fail(if buf.is_empty() {
                    "connection_closed"
                } else {
                    NOT_HTTP_PROXY
                });
            }
            ReadOutcome::Data(n) => {
                buf.extend_from_slice(&chunk[..n]);
                let Some(eol) = find(&buf, b"\r\n") else {
                    if buf.len() > 4096 {
                        return Handshake::fail(NOT_HTTP_PROXY);
                    }
                    continue;
                };
                let Some(code) = status_code(&buf[..eol]) else {
                    return Handshake::fail(NOT_HTTP_PROXY);
                };
                if (200..300).contains(&code) {
                    return Handshake::ok(now, started);
                }
                if code == 407 {
                    return Handshake::fail(if creds.username.is_empty() {
                        AUTH_REQUIRED
                    } else {
                        AUTH_FAILED
                    });
                }
                return Handshake::fail(format!(
                    "egress_unreachable：代理无法连接检测目标 (http {code})"
                ));
            }
        }
    }
}

/// The CONNECT request `_httpProbe` writes.
pub fn http_connect_request(creds: &Creds) -> String {
    let mut lines = vec![
        format!("CONNECT {HTTP_PROBE_AUTHORITY} HTTP/1.1"),
        format!("Host: {HTTP_PROBE_AUTHORITY}"),
    ];
    if !creds.username.is_empty() {
        lines.push(format!(
            "Proxy-Authorization: Basic {}",
            basic_token(&creds.username, &creds.password)
        ));
    }
    format!("{}\r\n\r\n", lines.join("\r\n"))
}

/// `Buffer.from(`${user}:${pass}`, 'utf8').toString('base64')`.
pub fn basic_token(user: &str, pass: &str) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"))
}

pub fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// `/^HTTP\/1\.[01] (\d{3})/` on the latin1 status line.
pub fn status_code(line: &[u8]) -> Option<u16> {
    let rest = line
        .strip_prefix(b"HTTP/1.0 ")
        .or_else(|| line.strip_prefix(b"HTTP/1.1 "))?;
    let d = rest.get(..3)?;
    if !d.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(d).ok()?.parse().ok()
}

impl From<NodeError> for Handshake {
    fn from(e: NodeError) -> Self {
        Handshake::fail(e.message)
    }
}
