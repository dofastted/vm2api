//! Single-request HTTP/1.1 connections. No redirect, ambient proxy or implicit HTTP retry.

use std::io::Read;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use flate2::read::{DeflateDecoder, MultiGzDecoder, ZlibDecoder};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Bytes;
use hyper::client::conn::http1;
use hyper::{HeaderMap, Request};
use hyper_util::rt::TokioIo;
use proxy_core::{ProxyDialer, TunnelStream};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::time::{Instant, timeout_at};
use tokio_rustls::TlsConnector;

use super::credential::Credential;
use super::{
    WorkerExecutor, WorkerOp, WorkerTarget, error, failure, normalize_panel_cli_version,
    normalize_panel_oauth_user_agent, read_existing_worker_config, resolve_panel_oauth_egress,
};
use crate::{contract::CLIENT_ID, credfile, js, mode};

const API: &str = "api.anthropic.com";
const TOKEN: &str = "platform.claude.com";
const MAX_BODY: usize = 4 << 20;
const TRANSPORT: &str = "upstream_transport_error";

static TLS: LazyLock<Result<Arc<rustls::ClientConfig>, rustls::Error>> = LazyLock::new(|| {
    use rustls::crypto::ring::kx_group::{SECP256R1, SECP384R1, X25519};
    #[allow(deprecated)]
    let mut provider = rustls::crypto::ring::default_provider();
    provider.kx_groups = vec![X25519, SECP256R1, SECP384R1];
    let order = [
        0x1302, 0x1303, 0x1301, 0xc02b, 0xc02f, 0xc02c, 0xc030, 0xcca9, 0xcca8,
    ];
    provider
        .cipher_suites
        .sort_by_key(|suite| order.iter().position(|&id| id == u16::from(suite.suite())));
    let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let mut config = rustls::ClientConfig::builder_with_provider(provider.into())
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
});

pub(super) struct Client {
    pub file: PathBuf,
    pub skew_ms: i64,
    proxy: Option<ProxyDialer>,
    cli: String,
    user_agent: String,
    #[cfg(test)]
    test_addr: Option<std::net::SocketAddr>,
}

pub(super) struct Response {
    pub status: u16,
    pub body: Vec<u8>,
    headers: HeaderMap,
}

pub(super) struct TransportError {
    pub submitted: bool,
    pub code: &'static str,
    pub status: u16,
}

impl Client {
    pub fn new(_executor: &WorkerExecutor, target: &WorkerTarget) -> Result<Self, Value> {
        let home = target
            .home_dir
            .as_deref()
            .ok_or_else(|| error("credential_required", 0))?;
        let file = credfile::assert_safe_slot_credential_paths(home)
            .map_err(|e| failure(&e.code, Some(&e.message)))?;
        let egress = resolve_panel_oauth_egress(&target.egress)
            .map_err(|e| failure(&e.code, Some(&e.message)))?;
        let proxy = if !egress.proxy_url.trim().is_empty() {
            Some(
                ProxyDialer::new(&egress.proxy_url, Duration::from_secs(30), None, cfg!(test))
                    .map_err(|_| error("config_failed", 0))?,
            )
        } else if egress.egress_mode == "transparent" && !egress.proxy_required {
            None
        } else {
            return Err(error("proxy_required", 0));
        };
        // Only these three fields are trusted from the slot. The two HTTPS origins are fixed.
        let existing = home.parent().and_then(read_existing_worker_config);
        let get = |key: &str| existing.as_ref().and_then(|map| map.get(key));
        let version = normalize_panel_cli_version(get("cli_version"));
        let skew = js::to_number(get("refresh_skew_seconds"));
        Ok(Self {
            file: super::path_resolve(&file),
            skew_ms: if skew > 0.0 {
                (skew * 1000.0) as i64
            } else {
                300_000
            },
            proxy,
            cli: format!("claude-cli/{version} (external, cli)"),
            user_agent: normalize_panel_oauth_user_agent(get("oauth_user_agent")),
            #[cfg(test)]
            test_addr: _executor.test_addr,
        })
    }

    pub async fn token(&self, token: &str, deadline: Instant) -> Result<Response, TransportError> {
        // Go encoding/json sorts map keys and escapes HTML-sensitive characters.
        let body =
            json!({"client_id":CLIENT_ID,"grant_type":"refresh_token","refresh_token":token})
                .to_string()
                .replace('&', "\\u0026")
                .replace('<', "\\u003c")
                .replace('>', "\\u003e")
                .replace('\u{2028}', "\\u2028")
                .replace('\u{2029}', "\\u2029");
        let req = Request::post("/v1/oauth/token")
            .header("host", TOKEN)
            .header("user-agent", "axios/1.15.2")
            .header("content-length", body.len())
            .header("accept", "application/json, text/plain, */*")
            .header("content-type", "application/json")
            .header("accept-encoding", "gzip, compress, deflate, br")
            .body(Full::new(Bytes::from(body)));
        self.send(TOKEN, req, 1 << 20, deadline).await
    }

    pub async fn query(&self, op: WorkerOp, input: Option<&Value>, deadline: Instant) -> Value {
        let (path, body) = match op {
            WorkerOp::Usage => ("/api/oauth/usage".into(), String::new()),
            WorkerOp::Profile => ("/api/oauth/profile".into(), String::new()),
            WorkerOp::Models => ("/v1/models?limit=1000".into(), String::new()),
            WorkerOp::ResetStatus => (
                "/api/oauth/usage?cedar_ember=1&skip_spend=1".into(),
                String::new(),
            ),
            WorkerOp::ResetRedeem => match input.and_then(redeem) {
                Some(request) => request,
                None => return error("invalid_arguments", 0),
            },
            _ => return error("worker_op_invalid", 0),
        };
        let Some(cred) = Credential::load(&self.file).filter(|c| !c.access.is_empty()) else {
            return error("credential_required", 0);
        };
        let reset = matches!(op, WorkerOp::ResetStatus | WorkerOp::ResetRedeem);
        let ua = if reset || self.user_agent.is_empty() {
            &self.cli
        } else {
            &self.user_agent
        };
        // Construct only the allowed headers. No cookie or caller-supplied auth can pass through.
        let mut req = if body.is_empty() {
            Request::get(path)
        } else {
            Request::post(path)
        }
        .header("host", API)
        .header("user-agent", ua);
        if !body.is_empty() {
            req = req.header("content-length", body.len());
        }
        let oauth_read_endpoint = matches!(
            op,
            WorkerOp::Usage | WorkerOp::Profile | WorkerOp::ResetStatus
        );
        req = req
            .header(
                "accept",
                if oauth_read_endpoint {
                    "application/json, text/plain, */*"
                } else {
                    "application/json"
                },
            )
            .header("anthropic-beta", "oauth-2025-04-20");
        if !oauth_read_endpoint {
            req = req.header("anthropic-version", "2023-06-01");
        }
        if cred.scheme == mode::AUTH_SCHEME_BEARER {
            req = req.header("authorization", format!("Bearer {}", cred.access));
        }
        if !body.is_empty() {
            req = req.header("content-type", "application/json");
        }
        if cred.scheme == mode::AUTH_SCHEME_X_API_KEY {
            req = req.header("x-api-key", cred.access);
        }
        if reset {
            req = req.header("x-app", "cli");
        }
        let req = req
            .header("accept-encoding", "gzip, compress, deflate, br")
            .body(Full::new(Bytes::from(body)));
        match self.send(API, req, MAX_BODY, deadline).await {
            Ok(response) => response.envelope(),
            Err(e) => error(e.code, e.status),
        }
    }

    async fn send(
        &self,
        host: &'static str,
        request: hyper::http::Result<Request<Full<Bytes>>>,
        limit: usize,
        deadline: Instant,
    ) -> Result<Response, TransportError> {
        let mut state = TransportError {
            submitted: false,
            code: TRANSPORT,
            status: 0,
        };
        let send = async {
            let request = request.map_err(|_| TRANSPORT)?;
            #[cfg(test)]
            if let Some(addr) = self.test_addr {
                let stream = self.connect(&addr.to_string()).await?;
                return exchange(stream, request, limit, &mut state).await;
            }
            let stream = self.connect(&format!("{host}:443")).await?;
            let tls = TLS.as_ref().map_err(|_| "config_failed")?;
            let server = host.try_into().map_err(|_| "config_failed")?;
            let stream = TlsConnector::from(tls.clone())
                .connect(server, stream)
                .await
                .map_err(|_| TRANSPORT)?;
            exchange(stream, request, limit, &mut state).await
        };
        match timeout_at(deadline, send).await {
            Ok(Ok(response)) => Ok(response),
            Ok(Err(code)) => Err(TransportError { code, ..state }),
            Err(_) => Err(TransportError {
                code: "worker_timeout",
                ..state
            }),
        }
    }

    async fn connect(&self, target: &str) -> Result<TunnelStream, &'static str> {
        match &self.proxy {
            Some(proxy) => proxy
                .dial(target, None, None)
                .await
                .map_err(|_| "proxy_required"),
            None => TcpStream::connect(target)
                .await
                .map(TunnelStream::from_tcp)
                .map_err(|_| TRANSPORT),
        }
    }
}

async fn exchange<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    request: Request<Full<Bytes>>,
    limit: usize,
    state: &mut TransportError,
) -> Result<Response, &'static str> {
    let (mut sender, connection) = http1::Builder::new()
        .title_case_headers(true)
        .handshake(TokioIo::new(stream))
        .await
        .map_err(|_| TRANSPORT)?;
    let receive = async {
        // After handing the request to hyper we can no longer prove that zero bytes went out.
        state.submitted = true;
        let response = sender.send_request(request).await.map_err(|_| TRANSPORT)?;
        state.status = response.status().as_u16();
        let (parts, body) = response.into_parts();
        let mut headers = parts.headers;
        let bytes = Limited::new(body, limit)
            .collect()
            .await
            .map_err(|_| TRANSPORT)?
            .to_bytes();
        let encoding = headers
            .get("content-encoding")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim().to_ascii_lowercase());
        let body = match encoding.as_deref() {
            Some("gzip") | Some("x-gzip") => {
                headers.remove("content-encoding");
                headers.remove("content-length");
                let mut output = Vec::new();
                MultiGzDecoder::new(&bytes[..])
                    .take(limit as u64 + 1)
                    .read_to_end(&mut output)
                    .map_err(|_| TRANSPORT)?;
                if output.len() > limit {
                    return Err(TRANSPORT);
                }
                output
            }
            Some("br") => {
                headers.remove("content-encoding");
                headers.remove("content-length");
                let mut output = Vec::new();
                brotli::Decompressor::new(&bytes[..], 4096)
                    .take(limit as u64 + 1)
                    .read_to_end(&mut output)
                    .map_err(|_| TRANSPORT)?;
                if output.len() > limit {
                    return Err(TRANSPORT);
                }
                output
            }
            Some("deflate") => {
                headers.remove("content-encoding");
                headers.remove("content-length");
                let mut output = Vec::new();
                let zlib_ok = ZlibDecoder::new(&bytes[..])
                    .take(limit as u64 + 1)
                    .read_to_end(&mut output)
                    .is_ok();
                if !zlib_ok {
                    output.clear();
                    DeflateDecoder::new(&bytes[..])
                        .take(limit as u64 + 1)
                        .read_to_end(&mut output)
                        .map_err(|_| TRANSPORT)?;
                }
                if output.len() > limit {
                    return Err(TRANSPORT);
                }
                output
            }
            _ => bytes.to_vec(),
        };
        Ok(Response {
            status: state.status,
            headers,
            body,
        })
    };
    // Drive hyper within the operation deadline so cancellation drops the socket as well.
    tokio::pin!(receive);
    tokio::select! {
        result = &mut receive => result,
        _ = connection => receive.await,
    }
}

fn redeem(input: &Value) -> Option<(String, String)> {
    let org = input["organization_uuid"].as_str()?;
    let grant = input["grant_id"].as_str()?;
    let request = input["request_id"].as_str()?;
    let uuid = uuid::Uuid::parse_str(org).ok()?;
    let valid = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    };
    if uuid.is_nil()
        || org.len() != 36
        || !(1..=40).contains(&grant.len())
        || !valid(grant)
        || grant.bytes().any(|b| b.is_ascii_uppercase())
        || !(1..=64).contains(&request.len())
        || !valid(request)
    {
        return None;
    }
    Some((
        format!("/api/organizations/{uuid}/reset_rate_limits"),
        json!({"grant_id":grant,"program":"cedar_ember","request_id":request}).to_string(),
    ))
}

impl Response {
    fn envelope(self) -> Value {
        let mut headers = Map::new();
        for key in self.headers.keys() {
            if matches!(key.as_str(), "authorization" | "set-cookie" | "x-api-key") {
                continue;
            }
            let values = self
                .headers
                .get_all(key)
                .iter()
                .map(|v| String::from_utf8_lossy(v.as_bytes()))
                .collect::<Vec<_>>();
            headers.insert(key.to_string(), json!(values.join(", ")));
        }
        let status = self.status;
        let decoded = serde_json::from_slice::<Value>(&self.body);
        let ok = decoded.is_ok() && (200..300).contains(&status);
        let body = match decoded {
            Ok(v @ (Value::Object(_) | Value::Array(_))) => v,
            Ok(_) => json!({}),
            Err(_) => {
                let text = String::from_utf8_lossy(&self.body);
                json!({"error":{"code":"non_json", "message":&text[..text.floor_char_boundary(300)]}})
            }
        };
        json!({"ok":ok, "status":status, "body":body, "headers":headers, "via":"panel-worker"})
    }
}
