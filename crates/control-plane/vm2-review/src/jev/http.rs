//! The judge HTTP call. [`JudgeTransport`] is the seam the client uses (tests plug in a scripted
//! one); [`ReqwestTransport`] is the production one.
//!
//! Node (`fetch`, undici) semantics kept:
//! - one `POST` with `content-type: application/json` and, for a key, `authorization: Bearer <key>`;
//!   undici adds `accept: */*`, `accept-language: *`, `sec-fetch-mode: cors`, `user-agent: node`
//!   — sent here too, so the judge sees the same request;
//! - the timeout covers connect, headers **and** reading the body (`AbortSignal.timeout` aborts
//!   `response.json()` as well), so the deadline is passed in and applied to the whole exchange;
//! - non-2xx: keep the status and only a recognized, bounded TypeSafe error code;
//! - HTTP/1.1 only and no proxy from the environment (undici's `fetch` uses neither);
//! - no redirects followed (undici follows; the judge never redirects — see DIFFERENCES D7);
//! - `accept-encoding` is not sent: reqwest here has no decompression, and advertising gzip
//!   without decoding it would break the reply (undici decodes; DIFFERENCES D7);
//! - an aborted parent (client gone) ends the call at once.

use std::future::Future;
use std::pin::Pin;
use std::time::{Duration, SystemTime};

use tokio::time::Instant;

pub const LONG_CONTEXT_HEADER: &str = "typesafe-danger-zone-long-context";
pub const MAX_TOKENS_EXCEEDED: &str = "max_tokens_exceeded";
const ERROR_BODY_LIMIT: usize = 8192;

/// Resolve this per attempt: a single key pool may also contain other judges.
pub fn is_typesafe_systemone(url: &str) -> bool {
    let Ok(url) = url::Url::parse(url) else {
        return false;
    };
    matches!(
        url.origin().ascii_serialization().as_str(),
        "https://api.typesafe.ai" | "https://api.us.typesafe.ai"
    ) && url.path() == "/v1/systemone"
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
}

/// Error messages may echo the submitted document. Only persist a fixed code.
pub fn http_error_outcome(status: u16, body: &[u8]) -> &'static str {
    if status != 400 || body.len() > ERROR_BODY_LIMIT {
        return "http_error";
    }
    let Ok(error) = serde_json::from_slice::<serde_json::Value>(body) else {
        return "http_error";
    };
    for field in [&error, &error["detail"], &error["error"]] {
        if [field, &field["code"], &field["type"], &field["error"]]
            .iter()
            .any(|value| value.as_str() == Some(MAX_TOKENS_EXCEEDED))
        {
            return MAX_TOKENS_EXCEEDED;
        }
    }
    "http_error"
}

pub async fn read_http_error(mut response: reqwest::Response, deadline: Instant) -> &'static str {
    if response.status().as_u16() != 400 || !is_typesafe_systemone(response.url().as_str()) {
        return "http_error";
    }
    let mut body = Vec::new();
    loop {
        match tokio::time::timeout_at(deadline, response.chunk()).await {
            Ok(Ok(Some(chunk))) if body.len() + chunk.len() <= ERROR_BODY_LIMIT => {
                body.extend_from_slice(&chunk);
            }
            Ok(Ok(None)) => return http_error_outcome(400, &body),
            _ => return "http_error",
        }
    }
}

/// One request to the judge.
#[derive(Clone, Debug)]
pub struct JudgeRequest {
    pub url: String,
    /// `""` = no `authorization` header.
    pub api_key: String,
    /// `JSON.stringify(payload)` as UTF-8 (shared by every attempt of a call).
    pub body: bytes::Bytes,
    pub typesafe_long_context: bool,
    /// Absolute deadline (`AbortSignal.timeout(timeout_ms)` from the attempt start).
    pub deadline: Instant,
}

/// What came back.
#[derive(Clone, Debug, PartialEq)]
pub enum JudgeReply {
    /// 2xx and the whole body read before the deadline.
    Ok {
        status: u16,
        body: Vec<u8>,
        /// Upstream `X-Request-Id` response header when present (bounded to 256 chars).
        request_id: Option<String>,
    },
    /// Non-2xx. Never propagate response text to a log or the requesting client.
    Status {
        status: u16,
        outcome: &'static str,
        retry_after_ms: Option<i64>,
    },
    /// 2xx headers arrived, then reading the body failed (deadline or connection lost): Node has
    /// already recorded the status when `response.json()` throws.
    BodyFailed { status: u16, failure: JudgeFailure },
}

/// Why no reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JudgeFailure {
    /// The deadline passed (connect, headers or body).
    Timeout,
    /// Connection refused/reset, DNS, TLS, protocol error.
    Network,
}

pub type JudgeFuture<'a> =
    Pin<Box<dyn Future<Output = Result<JudgeReply, JudgeFailure>> + Send + 'a>>;

/// Sends one judge request.
pub trait JudgeTransport: Send + Sync {
    fn send(&self, req: JudgeRequest) -> JudgeFuture<'_>;
}

/// The production transport (rustls, HTTP/1.1 + HTTP/2, pooled).
#[derive(Clone)]
pub struct ReqwestTransport {
    client: reqwest::Client,
}

impl ReqwestTransport {
    pub fn new() -> Result<Self, reqwest::Error> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .http1_only()
            .pool_max_idle_per_host(32)
            .tcp_keepalive(Duration::from_secs(30))
            // undici's user agent (see the module docs).
            .user_agent("node")
            .build()?;
        Ok(Self { client })
    }
}

pub fn retry_after_ms(headers: &reqwest::header::HeaderMap, now: SystemTime) -> Option<i64> {
    let mut values = headers.get_all(reqwest::header::RETRY_AFTER).iter();
    let raw = values.next()?.to_str().ok()?.trim();
    if values.next().is_some() {
        return None;
    }
    if raw.bytes().all(|b| b.is_ascii_digit()) {
        let secs = raw.parse::<u64>().ok()?;
        let end = now.checked_add(Duration::from_secs(secs))?;
        if end.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_secs() >= 253_402_300_800 {
            return None;
        }
        return i64::try_from(secs.checked_mul(1000)?).ok();
    }
    let delay = httpdate::parse_http_date(raw)
        .ok()?
        .duration_since(now)
        .ok()?;
    i64::try_from(delay.as_millis()).ok()
}

impl JudgeTransport for ReqwestTransport {
    fn send(&self, req: JudgeRequest) -> JudgeFuture<'_> {
        Box::pin(async move {
            let left = req.deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(JudgeFailure::Timeout);
            }
            if let Some(builtin) = super::config::safe_jev_builtin_api_key()
                && req.api_key == builtin
                && !super::config::is_safe_jev_verdict_url(&req.url)
            {
                return Err(JudgeFailure::Network);
            }
            let mut rb = self
                .client
                .post(&req.url)
                .header("content-type", "application/json");
            if !req.api_key.is_empty() {
                rb = rb.header("authorization", format!("Bearer {}", req.api_key));
            }
            if req.typesafe_long_context && is_typesafe_systemone(&req.url) {
                rb = rb.header(LONG_CONTEXT_HEADER, "true");
            }
            rb = rb
                .header("accept", "*/*")
                .header("accept-language", "*")
                .header("sec-fetch-mode", "cors")
                .body(req.body);
            let resp = match tokio::time::timeout_at(req.deadline, rb.send()).await {
                Err(_) => return Err(JudgeFailure::Timeout),
                Ok(Err(e)) if e.is_timeout() => return Err(JudgeFailure::Timeout),
                Ok(Err(_)) => return Err(JudgeFailure::Network),
                Ok(Ok(resp)) => resp,
            };
            let status = resp.status().as_u16();
            if !resp.status().is_success() {
                let retry_after_ms = retry_after_ms(resp.headers(), SystemTime::now());
                let outcome = read_http_error(resp, req.deadline).await;
                return Ok(JudgeReply::Status {
                    status,
                    outcome,
                    retry_after_ms,
                });
            }
            let request_id = resp
                .headers()
                .get("x-request-id")
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty() && s.len() <= 256)
                .map(str::to_owned);
            match tokio::time::timeout_at(req.deadline, resp.bytes()).await {
                Ok(Ok(body)) => Ok(JudgeReply::Ok {
                    status,
                    body: body.to_vec(),
                    request_id,
                }),
                Ok(Err(_)) => Ok(JudgeReply::BodyFailed {
                    status,
                    failure: JudgeFailure::Network,
                }),
                Err(_) => Ok(JudgeReply::BodyFailed {
                    status,
                    failure: JudgeFailure::Timeout,
                }),
            }
        })
    }
}
