//! `measureHttpsTtfb` (vm/proxy-latency.mjs:133) and `classifyLatencyError` (:68): one HTTPS GET of
//! the fixed target through the proxy, the TLS handshake time as the panel number. Advisory only:
//! a failure is a `latency_error` code, never row health.

use std::time::Duration;

use async_trait::async_trait;
use tokio::io::{AsyncRead, AsyncWrite};

use crate::agent::{HttpTunnelError, ProxyKind, ProxyUrl, http_connect, socks_connect};
use crate::httpc::{HeadError, request_bytes, send_and_read_head};
use crate::nodeio::{Clock, Dialer, NodeError};
use crate::tls::{Trust, verified_handshake};

pub const LATENCY_TARGET_DEFAULT: &str = "https://www.gstatic.com/generate_204";
pub const DEFAULT_LATENCY_TIMEOUT_MS: u64 = 8000;
pub const MAX_LATENCY_BODY_BYTES: u64 = 64 * 1024;

/// Result of one measurement (`{ ok, latency_ms, ttfb_ms?, status }` / `{ ok: false, error }`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Measured {
    Ok {
        latency_ms: i64,
        ttfb_ms: Option<i64>,
        status: u16,
    },
    Err(String),
}

impl Measured {
    pub fn err(code: &str) -> Self {
        Measured::Err(code.to_string())
    }
}

/// What failed, in the terms `classifyLatencyError` reads (`name`, `code`, `type`, `message`).
#[derive(Clone, Debug, Default)]
pub struct JsErr {
    pub name: String,
    pub code: String,
    pub kind: String,
    pub message: String,
}

fn has_ci(hay: &str, needles: &[&str]) -> bool {
    let h = hay.to_ascii_lowercase();
    needles.iter().any(|n| h.contains(n))
}

/// `classifyLatencyError(error, { timedOut })`.
pub fn classify_latency_error(e: &JsErr, timed_out: bool) -> &'static str {
    if timed_out {
        return "timeout";
    }
    if e.name == "AbortError"
        || e.name == "TimeoutError"
        || e.kind == "aborted"
        || matches!(e.code.as_str(), "ABORT_ERR" | "ETIMEDOUT")
    {
        return "timeout";
    }
    if e.kind == "request-timeout" || has_ci(&e.message, &["timed out", "timeout"]) {
        return "timeout";
    }
    if e.kind == "max-size" {
        return "response_too_large";
    }
    if matches!(e.code.as_str(), "ENOTFOUND" | "EAI_AGAIN" | "ENODATA") {
        return "dns_error";
    }
    let m = e.message.to_ascii_lowercase();
    if m.contains("socks5 authentication failed")
        || m.contains("authentication failed")
        || m.contains("auth rejected")
        || m.contains("authentication rejected")
    {
        return "proxy_auth_failed";
    }
    if m.contains("proxy rejected connection")
        || m.contains("rejected connection")
        || m.contains("host unreachable")
        || m.contains("network unreachable")
        || m.contains("not allowed")
    {
        return "proxy_tunnel_failed";
    }
    if m.contains("invalid socks")
        || m.contains("negotiation error")
        || socks_closed(&m)
        || m.contains("socket closed")
    {
        return "proxy_connect_failed";
    }
    const TLS_CODES: [&str; 10] = [
        "CERT_HAS_EXPIRED",
        "CERT_NOT_YET_VALID",
        "DEPTH_ZERO_SELF_SIGNED_CERT",
        "EPROTO",
        "ERR_SSL_WRONG_VERSION_NUMBER",
        "ERR_TLS_CERT_ALTNAME_INVALID",
        "SELF_SIGNED_CERT_IN_CHAIN",
        "UNABLE_TO_GET_ISSUER_CERT",
        "UNABLE_TO_GET_ISSUER_CERT_LOCALLY",
        "UNABLE_TO_VERIFY_LEAF_SIGNATURE",
    ];
    if TLS_CODES.contains(&e.code.as_str())
        || has_ci(
            &e.message,
            &[
                "certificate",
                "self signed",
                "self-signed",
                "altname",
                "ssl routines",
                "tls error",
                "tls alert",
                "handshake failure",
            ],
        )
    {
        return "tls_error";
    }
    if matches!(
        e.code.as_str(),
        "ECONNREFUSED" | "ECONNRESET" | "EHOSTUNREACH" | "ENETUNREACH" | "EPIPE"
    ) {
        return "proxy_connect_failed";
    }
    if e.kind == "system" || !e.code.is_empty() {
        return "network_error";
    }
    "unknown_error"
}

/// `/socks.*closed/i`.
fn socks_closed(m: &str) -> bool {
    m.find("socks").is_some_and(|i| m[i..].contains("closed"))
}

fn clamp_timeout(ms: Option<u64>) -> u64 {
    match ms {
        Some(n) if n > 0 => n.clamp(100, 120_000),
        _ => DEFAULT_LATENCY_TIMEOUT_MS,
    }
}

/// `normalizeLatencyTarget(target)`: https without userinfo.
pub fn normalize_latency_target(target: &str) -> Option<url::Url> {
    let mut u = url::Url::parse(if target.is_empty() {
        LATENCY_TARGET_DEFAULT
    } else {
        target
    })
    .ok()?;
    if u.scheme() != "https" || !u.username().is_empty() || u.password().is_some() {
        return None;
    }
    u.set_fragment(None);
    Some(u)
}

/// One latency measurement through a proxy (`latencyProbe` / `measureHttpsTtfb`). Injected so the
/// pool tests never reach the public target.
#[async_trait]
pub trait LatencyProbe: Send + Sync {
    /// `proxy_url`: `socksProxyUrl(proxy, 'socks5h')` (empty = no URL).
    async fn measure(&self, proxy_url: &str, target: &str, timeout_ms: Option<u64>) -> Measured;
}

/// The production measurement.
pub struct HttpsTtfb {
    pub dialer: std::sync::Arc<dyn Dialer>,
    pub trust: Trust,
    pub now: Clock,
}

#[async_trait]
impl LatencyProbe for HttpsTtfb {
    async fn measure(&self, proxy_url: &str, target: &str, timeout_ms: Option<u64>) -> Measured {
        measure_https_ttfb(
            &*self.dialer,
            &self.trust,
            proxy_url,
            target,
            timeout_ms,
            &self.now,
        )
        .await
    }
}

/// `measureHttpsTtfb({ proxy, target, timeoutMs })` with the proxy already as its URL.
pub async fn measure_https_ttfb(
    dialer: &dyn Dialer,
    trust: &Trust,
    proxy_url: &str,
    target: &str,
    timeout_ms: Option<u64>,
    now: &Clock,
) -> Measured {
    let Some(t) = normalize_latency_target(target) else {
        return Measured::err("invalid_target");
    };
    if proxy_url.is_empty() {
        return Measured::err("proxy_unavailable");
    }
    let Some(proxy) = ProxyUrl::parse(proxy_url) else {
        return Measured::err("proxy_unavailable");
    };
    let timeout = Duration::from_millis(clamp_timeout(timeout_ms));
    let host = t.host_str().unwrap_or("").to_string();
    let port = t.port_or_known_default().unwrap_or(443);
    let started = now();
    let run = async {
        // The agent's own bound (`{ timeout }`) covers the SOCKS connect + negotiation.
        let tunnel = match proxy.kind {
            ProxyKind::Http => match http_connect(dialer, &proxy, &host, port).await {
                Ok(s) => s,
                Err(HttpTunnelError::Status(_)) => return Measured::err("http_status"),
                Err(HttpTunnelError::Io(e)) => return Measured::Err(classify_node(&e).into()),
            },
            ProxyKind::Socks5 | ProxyKind::Socks5h => {
                match socks_connect(dialer, &proxy, &host, port, Some(timeout)).await {
                    Ok(s) => s,
                    Err(e) => return Measured::Err(classify_node(&e).into()),
                }
            }
        };
        let mut tls = match verified_handshake(tunnel, &host, trust).await {
            Ok(s) => s,
            Err(e) => {
                return Measured::Err(
                    classify_latency_error(
                        &JsErr {
                            code: e.code,
                            message: e.message,
                            kind: "system".into(),
                            ..Default::default()
                        },
                        false,
                    )
                    .into(),
                );
            }
        };
        let handshake_at = now() - started;
        let req = request_bytes(&t, &[("accept", "*/*")], false);
        exchange(&mut tls, &req, now, started, handshake_at).await
    };
    match tokio::time::timeout(timeout, run).await {
        Err(_) => Measured::err("timeout"),
        Ok(m) => m,
    }
}

async fn exchange<S>(
    s: &mut S,
    req: &[u8],
    now: &Clock,
    started: i64,
    handshake_at: i64,
) -> Measured
where
    S: AsyncRead + AsyncWrite + Unpin + ?Sized,
{
    let (head, _) = match send_and_read_head(s, req).await {
        Ok(h) => h,
        Err(HeadError::HangUp) => {
            return Measured::Err(
                classify_latency_error(
                    &JsErr {
                        code: "ECONNRESET".into(),
                        message: "socket hang up".into(),
                        kind: "system".into(),
                        ..Default::default()
                    },
                    false,
                )
                .into(),
            );
        }
        Err(HeadError::Parse) => {
            return Measured::Err(
                classify_latency_error(
                    &JsErr {
                        code: "HPE_INVALID_CONSTANT".into(),
                        message: "Parse Error: Expected HTTP/".into(),
                        kind: "system".into(),
                        ..Default::default()
                    },
                    false,
                )
                .into(),
            );
        }
        Err(HeadError::Io(e)) => return Measured::Err(classify_node(&e).into()),
    };
    let latency_ms = (now() - started).max(0);
    let status = head.status;
    if !(200..300).contains(&status) {
        return Measured::err("http_status");
    }
    if head
        .header("content-length")
        .and_then(|v| v.parse::<f64>().ok())
        .is_some_and(|n| n >= 0.0 && n > MAX_LATENCY_BODY_BYTES as f64)
    {
        return Measured::err("response_too_large");
    }
    let handshake = handshake_at.max(0);
    if handshake > latency_ms {
        Measured::Ok {
            latency_ms,
            ttfb_ms: None,
            status,
        }
    } else {
        Measured::Ok {
            latency_ms: handshake,
            ttfb_ms: Some(latency_ms),
            status,
        }
    }
}

/// A transport error before the response: node-fetch wraps it as `FetchError(type: 'system')`
/// with the original `code` (empty for the `socks` library's errors).
pub fn classify_node(e: &NodeError) -> &'static str {
    classify_latency_error(
        &JsErr {
            code: e.code.clone(),
            message: format!("request failed, reason: {}", e.message),
            kind: "system".into(),
            ..Default::default()
        },
        false,
    )
}
