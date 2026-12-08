use crate::error::{GatewayError, UpstreamStreamError, UpstreamTransportKind};
use bytes::Bytes;
use dashmap::DashMap;
use futures_util::StreamExt;
use gateway_proto::{
    ClaudeCodeSpec, FORBIDDEN_INBOUND_FORWARD_HEADERS, SpecRegistry, current_spec,
    extract_ordered_official_response_headers, global_spec_registry,
    is_allowed_inbound_forward_header, order_headers_by_wire_order,
};
use gateway_store::ApiEndpointRecord;
use http::header::{AUTHORIZATION, CONTENT_TYPE};
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use reqwest::redirect::Policy;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

const DEFAULT_ANTHROPIC_VERSION: &str = "2023-06-01";
const DEFAULT_POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
const DEFAULT_TCP_KEEPALIVE: Duration = Duration::from_secs(30);

/// TLS verification mode included in the `ApiDirectClient` connection pool key.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum UpstreamTlsMode {
    #[default]
    Default,
    InsecureSkipVerify,
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
struct PoolKey {
    proxy_url: String,
    tls_mode: UpstreamTlsMode,
}

impl PoolKey {
    fn normalize(proxy_url: Option<&str>, tls_mode: UpstreamTlsMode) -> Self {
        let trimmed = proxy_url.unwrap_or("").trim();
        let normalized = if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("direct") {
            String::new()
        } else {
            trimmed.to_owned()
        };
        Self {
            proxy_url: normalized,
            tls_mode,
        }
    }
}

/// Request payload for `ApiDirectClient::dispatch_anthropic`.
#[derive(Clone, Debug)]
pub struct ApiDirectRequest {
    pub model: String,
    pub raw_body_bytes: Bytes,
    pub fallback_body_json: Option<serde_json::Value>,
    pub caller_headers: HeaderMap,
    pub passthrough: bool,
    pub official_traffic: bool,
    pub tls_mode: UpstreamTlsMode,
    pub first_byte_timeout: Duration,
    pub stream_idle_timeout: Duration,
}

type BoxedReqwestStream =
    Pin<Box<dyn futures_util::Stream<Item = Result<Bytes, reqwest::Error>> + Send>>;

/// Streaming HTTP body returned by `ApiDirectClient` with per-chunk idle timeout.
pub struct ApiDirectBodyStream {
    inner: BoxedReqwestStream,
    idle_timeout: Duration,
    finished: bool,
}

impl ApiDirectBodyStream {
    pub async fn next_chunk(&mut self) -> Option<Result<Bytes, UpstreamStreamError>> {
        if self.finished {
            return None;
        }
        loop {
            let fut = self.inner.next();
            let item = if self.idle_timeout.is_zero() {
                fut.await
            } else {
                match tokio::time::timeout(self.idle_timeout, fut).await {
                    Ok(v) => v,
                    Err(_) => {
                        self.finished = true;
                        return Some(Err(UpstreamStreamError::new(
                            UpstreamTransportKind::IdleTimeout,
                            format!(
                                "api-direct stream idle timeout after {}ms",
                                self.idle_timeout.as_millis()
                            ),
                        )));
                    }
                }
            };
            match item {
                Some(Ok(bytes)) => {
                    if !bytes.is_empty() {
                        return Some(Ok(bytes));
                    }
                }
                Some(Err(err)) => {
                    self.finished = true;
                    return Some(Err(classify_reqwest_error(&err)));
                }
                None => {
                    self.finished = true;
                    return None;
                }
            }
        }
    }

    pub async fn collect_bounded(
        &mut self,
        max_bytes: usize,
    ) -> Result<Bytes, UpstreamStreamError> {
        let mut out = Vec::new();
        while let Some(chunk) = self.next_chunk().await {
            let bytes = chunk?;
            let remaining = max_bytes.saturating_sub(out.len());
            if remaining == 0 {
                break;
            }
            let take = bytes.len().min(remaining);
            out.extend_from_slice(&bytes[..take]);
            if out.len() >= max_bytes {
                break;
            }
        }
        Ok(Bytes::from(out))
    }
}

pub struct ApiDirectResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: ApiDirectBodyStream,
    pub upstream_url: String,
    pub upstream_model: String,
}

/// Direct HTTP/2 + SOCKS5 connection pool absorbing `kin-api-kernel` (zero UDS hops).
/// Caches one `reqwest::Client` per `(normalized_proxy_url, tls_mode)` key.
pub struct ApiDirectClient {
    clients: DashMap<PoolKey, reqwest::Client>,
    connect_timeout: Duration,
    pool_max_idle_per_host: usize,
    spec_registry: Arc<SpecRegistry>,
}

impl Default for ApiDirectClient {
    fn default() -> Self {
        Self::new(Duration::from_secs(15))
    }
}

impl ApiDirectClient {
    pub fn new(connect_timeout: Duration) -> Self {
        Self {
            clients: DashMap::new(),
            connect_timeout,
            pool_max_idle_per_host: 64,
            spec_registry: Arc::clone(global_spec_registry()),
        }
    }

    pub fn with_pool_max_idle(connect_timeout: Duration, pool_max_idle_per_host: usize) -> Self {
        Self {
            clients: DashMap::new(),
            connect_timeout,
            pool_max_idle_per_host,
            spec_registry: Arc::clone(global_spec_registry()),
        }
    }

    pub fn with_spec_registry(mut self, spec_registry: Arc<SpecRegistry>) -> Self {
        self.spec_registry = spec_registry;
        self
    }

    pub fn spec_registry(&self) -> &Arc<SpecRegistry> {
        &self.spec_registry
    }

    pub fn cached_pool_len(&self) -> usize {
        self.clients.len()
    }

    pub fn client_for_proxy(
        &self,
        proxy_url: Option<&str>,
    ) -> Result<reqwest::Client, GatewayError> {
        self.client_for_proxy_with_tls(proxy_url, UpstreamTlsMode::Default)
    }

    pub fn client_for_proxy_with_tls(
        &self,
        proxy_url: Option<&str>,
        tls_mode: UpstreamTlsMode,
    ) -> Result<reqwest::Client, GatewayError> {
        let key = PoolKey::normalize(proxy_url, tls_mode);
        if let Some(existing) = self.clients.get(&key) {
            return Ok(existing.clone());
        }
        let mut builder = reqwest::Client::builder()
            .redirect(Policy::none())
            .connect_timeout(self.connect_timeout)
            .pool_max_idle_per_host(self.pool_max_idle_per_host)
            .pool_idle_timeout(DEFAULT_POOL_IDLE_TIMEOUT)
            .tcp_keepalive(DEFAULT_TCP_KEEPALIVE)
            .danger_accept_invalid_certs(tls_mode == UpstreamTlsMode::InsecureSkipVerify);

        if !key.proxy_url.is_empty() {
            let proxy = reqwest::Proxy::all(&key.proxy_url)
                .map_err(|e| GatewayError::Upstream(format!("invalid proxy url: {e}")))?;
            builder = builder.proxy(proxy);
        } else {
            builder = builder.no_proxy();
        }

        let client = builder
            .build()
            .map_err(|e| GatewayError::Upstream(format!("build reqwest client failed: {e}")))?;
        self.clients.insert(key, client.clone());
        Ok(client)
    }

    /// Forward an Anthropic `/v1/messages` request directly over HTTP/2 + optional SOCKS5/HTTP proxy.
    ///
    /// Streams raw body bytes directly without double `JSON.stringify` whenever model mapping is a
    /// no-op, merges spec-governed Anthropic protocol headers, filters response headers per
    /// `spec.wire_defaults.headers`, and enforces first-byte & idle timeouts.
    pub async fn dispatch_anthropic(
        &self,
        endpoint: &ApiEndpointRecord,
        req: &ApiDirectRequest,
    ) -> Result<ApiDirectResponse, UpstreamStreamError> {
        self.dispatch_anthropic_with_rejected_betas(endpoint, req, &[])
            .await
    }

    /// Forward an Anthropic `/v1/messages` request with explicit `sticky_rejected_betas` filtering
    /// applied to the outbound `anthropic-beta` header.
    pub async fn dispatch_anthropic_with_rejected_betas(
        &self,
        endpoint: &ApiEndpointRecord,
        req: &ApiDirectRequest,
        sticky_rejected_betas: &[String],
    ) -> Result<ApiDirectResponse, UpstreamStreamError> {
        let client = self
            .client_for_proxy_with_tls(endpoint.proxy_url.as_deref(), req.tls_mode)
            .map_err(|e| UpstreamStreamError::new(UpstreamTransportKind::Proxy, e.to_string()))?;

        let spec = self.spec_registry.spec();
        let url = messages_url(&endpoint.base_url);
        let (body_bytes, upstream_model) = prepare_anthropic_body(endpoint, req)?;
        let headers =
            build_anthropic_upstream_headers_with_spec(endpoint, req, &spec, sticky_rejected_betas);

        let req_builder = client.post(&url).headers(headers).body(body_bytes);

        let send_fut = req_builder.send();
        let resp = if req.first_byte_timeout.is_zero() {
            send_fut.await.map_err(|e| classify_reqwest_error(&e))?
        } else {
            match tokio::time::timeout(req.first_byte_timeout, send_fut).await {
                Ok(Ok(r)) => r,
                Ok(Err(err)) => return Err(classify_reqwest_error(&err)),
                Err(_) => {
                    return Err(UpstreamStreamError::new(
                        UpstreamTransportKind::Timeout,
                        format!(
                            "api-direct first-byte timeout after {}ms",
                            req.first_byte_timeout.as_millis()
                        ),
                    ));
                }
            }
        };

        let status = resp.status();
        let resp_headers = filter_anthropic_response_headers_with_spec(resp.headers(), &spec);
        let stream = Box::pin(resp.bytes_stream());

        Ok(ApiDirectResponse {
            status,
            headers: resp_headers,
            body: ApiDirectBodyStream {
                inner: stream,
                idle_timeout: req.stream_idle_timeout,
                finished: false,
            },
            upstream_url: url,
            upstream_model,
        })
    }

    /// Generic multi-protocol HTTP/2 + SOCKS5 dispatch for Anthropic, OpenAI (Chat & Responses),
    /// and Google Gemini API-Direct endpoints, as well as local `cli-replay serve` HTTP mocks.
    #[allow(clippy::too_many_arguments)]
    pub async fn dispatch_typed_http(
        &self,
        endpoint: &ApiEndpointRecord,
        endpoint_path: &str,
        upstream_model: String,
        body_bytes: Bytes,
        builder_headers: HeaderMap,
        tls_mode: UpstreamTlsMode,
        first_byte_timeout: Duration,
        stream_idle_timeout: Duration,
    ) -> Result<ApiDirectResponse, UpstreamStreamError> {
        let client = self
            .client_for_proxy_with_tls(endpoint.proxy_url.as_deref(), tls_mode)
            .map_err(|e| UpstreamStreamError::new(UpstreamTransportKind::Proxy, e.to_string()))?;

        let base = trim_base_url(&endpoint.base_url);
        let rel = if endpoint_path.starts_with('/') {
            endpoint_path.to_owned()
        } else {
            format!("/{endpoint_path}")
        };
        let url = format!("{base}{rel}");

        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));

        for (k, v) in &builder_headers {
            headers.insert(k.clone(), v.clone());
        }

        let mut auth_scheme = String::new();
        for (raw_k, raw_v) in &endpoint.headers {
            let key_lower = raw_k.trim().to_ascii_lowercase();
            let val_trimmed = raw_v.trim();
            if val_trimmed.is_empty() || val_trimmed.contains('\r') || val_trimmed.contains('\n') {
                continue;
            }
            if matches!(
                key_lower.as_str(),
                "auth_scheme" | "authscheme" | "anthropic_apikey_auth_scheme"
            ) {
                auth_scheme = val_trimmed.to_ascii_lowercase().replace('-', "_");
                continue;
            }
            if let (Ok(hn), Ok(hv)) = (
                HeaderName::from_bytes(key_lower.as_bytes()),
                HeaderValue::from_str(val_trimmed),
            ) {
                headers.insert(hn, hv);
            }
        }

        let api_key = endpoint.api_key.trim();
        if !api_key.is_empty() {
            let proto_lower = endpoint.protocol.to_ascii_lowercase();
            if proto_lower.contains("gemini") || proto_lower.contains("google") {
                if matches!(
                    auth_scheme.as_str(),
                    "authorization_bearer" | "bearer" | "authorization"
                ) {
                    if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {api_key}")) {
                        headers.insert(AUTHORIZATION, hv);
                    }
                } else if let Ok(hv) = HeaderValue::from_str(api_key) {
                    headers.insert(HeaderName::from_static("x-goog-api-key"), hv);
                }
            } else if proto_lower.contains("anthropic") {
                if !headers.contains_key("anthropic-version") {
                    headers.insert(
                        HeaderName::from_static("anthropic-version"),
                        HeaderValue::from_static(DEFAULT_ANTHROPIC_VERSION),
                    );
                }
                if matches!(
                    auth_scheme.as_str(),
                    "authorization_bearer" | "bearer" | "authorization"
                ) {
                    if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {api_key}")) {
                        headers.insert(AUTHORIZATION, hv);
                    }
                } else if let Ok(hv) = HeaderValue::from_str(api_key) {
                    headers.insert(HeaderName::from_static("x-api-key"), hv);
                }
            } else if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {api_key}")) {
                headers.insert(AUTHORIZATION, hv);
            }
        }

        let send_fut = client.post(&url).headers(headers).body(body_bytes).send();
        let resp = if first_byte_timeout.is_zero() {
            send_fut.await.map_err(|e| classify_reqwest_error(&e))?
        } else {
            match tokio::time::timeout(first_byte_timeout, send_fut).await {
                Ok(Ok(r)) => r,
                Ok(Err(err)) => return Err(classify_reqwest_error(&err)),
                Err(_) => {
                    return Err(UpstreamStreamError::new(
                        UpstreamTransportKind::Timeout,
                        format!(
                            "api-direct first-byte timeout after {}ms",
                            first_byte_timeout.as_millis()
                        ),
                    ));
                }
            }
        };

        let status = resp.status();
        let mut resp_headers = HeaderMap::new();
        for (k, v) in resp.headers() {
            resp_headers.insert(k.clone(), v.clone());
        }
        let stream = Box::pin(resp.bytes_stream());

        Ok(ApiDirectResponse {
            status,
            headers: resp_headers,
            body: ApiDirectBodyStream {
                inner: stream,
                idle_timeout: stream_idle_timeout,
                finished: false,
            },
            upstream_url: url,
            upstream_model,
        })
    }
}

/// Normalize an endpoint base URL (matching `src/lib/pool/api-presets.mjs:trimBaseUrl`).
pub fn trim_base_url(base_url: &str) -> &str {
    let trimmed = base_url.trim().trim_end_matches('/');
    if let Some(stripped) = strip_suffix_ignore_ascii_case(trimmed, "/v1beta") {
        stripped
    } else if let Some(stripped) = strip_suffix_ignore_ascii_case(trimmed, "/v1") {
        stripped
    } else {
        trimmed
    }
}

fn strip_suffix_ignore_ascii_case<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    if s.len() < suffix.len() {
        return None;
    }
    let split = s.len() - suffix.len();
    if s.is_char_boundary(split) && s[split..].eq_ignore_ascii_case(suffix) {
        Some(&s[..split])
    } else {
        None
    }
}

/// Build the Anthropic Messages upstream URL (`<base>/v1/messages?beta=true`).
pub fn messages_url(base_url: &str) -> String {
    format!("{}/v1/messages?beta=true", trim_base_url(base_url))
}

/// Determine whether an inbound caller header is whitelisted for Anthropic Messages passthrough
/// using the live `ClaudeCodeSpec` (`wire_defaults.headers`).
pub fn is_whitelisted_anthropic_caller_header(name_lower: &str, passthrough: bool) -> bool {
    let spec = current_spec();
    is_whitelisted_anthropic_caller_header_with_spec(name_lower, passthrough, passthrough, &spec)
}

/// Data-driven caller header whitelist driven by `spec.wire_defaults.headers`.
///
/// Security invariant:
/// - Always blocks hop-by-hop, credential, and `x-kin-*` headers.
/// - Forwards `x-claude-1p-*` (including `x-claude-1p-request-class`) ONLY for verified official
///   requests (`verified_official == true`); spoofed `x-claude-1p-*` headers from non-official
///   callers are ALWAYS stripped even if `passthrough` is set.
pub fn is_whitelisted_anthropic_caller_header_with_spec(
    name_lower: &str,
    verified_official: bool,
    passthrough: bool,
    spec: &ClaudeCodeSpec,
) -> bool {
    let key = name_lower.trim().to_ascii_lowercase();
    if key.is_empty()
        || key.starts_with("x-kin-")
        || FORBIDDEN_INBOUND_FORWARD_HEADERS.contains(&key.as_str())
    {
        return false;
    }
    if key.starts_with("x-claude-1p-") && !verified_official {
        return false;
    }
    if key == "user-agent" {
        return passthrough;
    }
    if is_allowed_inbound_forward_header(&key, verified_official, spec) {
        return true;
    }
    key.starts_with("anthropic-") || key.starts_with("x-stainless-")
}

/// Filter and order upstream HTTP response headers per `spec.wire_defaults.headers`
/// (`response_allow_exact` / `response_allow_prefixes` + `wire_order`), preserving `content-type`
/// for downstream SSE/JSON framing.
pub fn filter_anthropic_response_headers_with_spec(
    upstream: &HeaderMap,
    spec: &ClaudeCodeSpec,
) -> HeaderMap {
    let mut out = HeaderMap::new();
    if let Some(ct) = upstream.get(CONTENT_TYPE) {
        if let Ok(val_str) = ct.to_str() {
            let trimmed = val_str.trim();
            if !trimmed.is_empty() && !trimmed.contains('\r') && !trimmed.contains('\n') {
                if let Ok(val) = HeaderValue::from_str(trimmed) {
                    out.insert(CONTENT_TYPE, val);
                }
            }
        }
    }
    for (name, val) in extract_ordered_official_response_headers(upstream, spec) {
        if let (Ok(hname), Ok(hval)) = (
            HeaderName::from_bytes(name.to_ascii_lowercase().as_bytes()),
            HeaderValue::from_str(&val),
        ) {
            out.insert(hname, hval);
        }
    }
    out
}

/// Assemble upstream HTTP headers for an Anthropic API-Direct endpoint using the live spec.
pub fn build_anthropic_upstream_headers(
    endpoint: &ApiEndpointRecord,
    req: &ApiDirectRequest,
) -> HeaderMap {
    let spec = current_spec();
    build_anthropic_upstream_headers_with_spec(endpoint, req, &spec, &[])
}

/// Assemble upstream HTTP headers for an Anthropic API-Direct endpoint using an explicit
/// `ClaudeCodeSpec` and optional `sticky_rejected_betas` filter:
/// 1. Endpoint auth (`x-api-key` or `authorization: Bearer`) + default `anthropic-version` from spec;
/// 2. Endpoint-configured custom headers (override caller except `anthropic-beta`);
/// 3. Spec-governed caller protocol headers (`x-claude-1p-*` ONLY for verified official requests;
///    spoofed `x-claude-1p-*` stripped for non-official requests; `anthropic-beta` union-merged
///    and filtered against `sticky_rejected_betas`);
/// 4. Ordered deterministically via `spec.wire_defaults.headers.wire_order`.
pub fn build_anthropic_upstream_headers_with_spec(
    endpoint: &ApiEndpointRecord,
    req: &ApiDirectRequest,
    spec: &ClaudeCodeSpec,
    sticky_rejected_betas: &[String],
) -> HeaderMap {
    let mut merged: BTreeMap<String, String> = BTreeMap::new();
    merged.insert("content-type".to_owned(), "application/json".to_owned());

    // Detect auth scheme from endpoint headers config (matches api-presets.mjs:upstreamAuthHeaders).
    let mut auth_scheme = String::new();
    let mut configured_lower: BTreeSet<String> = BTreeSet::new();
    let mut beta_tokens: BTreeSet<String> = BTreeSet::new();
    let rejected_beta_set: HashSet<String> = sticky_rejected_betas
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    for (raw_k, raw_v) in &endpoint.headers {
        let key_lower = raw_k.trim().to_ascii_lowercase();
        let val_trimmed = raw_v.trim();
        if val_trimmed.is_empty() || val_trimmed.contains('\r') || val_trimmed.contains('\n') {
            continue;
        }
        if matches!(
            key_lower.as_str(),
            "auth_scheme" | "authscheme" | "anthropic_apikey_auth_scheme"
        ) {
            auth_scheme = val_trimmed.to_ascii_lowercase().replace('-', "_");
            continue;
        }
        if key_lower == "anthropic-beta" {
            for tok in val_trimmed
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !rejected_beta_set.contains(&tok.to_ascii_lowercase()) {
                    beta_tokens.insert(tok.to_owned());
                }
            }
            configured_lower.insert(key_lower);
            continue;
        }
        merged.insert(key_lower.clone(), val_trimmed.to_owned());
        configured_lower.insert(key_lower);
    }

    // Apply endpoint API key auth (caller auth headers are never forwarded).
    let api_key = endpoint.api_key.trim();
    if !api_key.is_empty() {
        let use_bearer = matches!(
            auth_scheme.as_str(),
            "authorization_bearer" | "bearer" | "authorization"
        );
        if use_bearer {
            merged.remove("x-api-key");
            merged.insert("authorization".to_owned(), format!("Bearer {api_key}"));
        } else {
            merged.remove("authorization");
            merged.insert("x-api-key".to_owned(), api_key.to_owned());
        }
    }

    // Merge spec-whitelisted caller protocol headers.
    // Verified official traffic forwards `x-claude-1p-*` & `x-claude-code-*` per spec;
    // non-official traffic ALWAYS strips spoofed `x-claude-1p-*`.
    let verified_official = req.official_traffic;
    if verified_official || req.passthrough {
        for (name, val) in &req.caller_headers {
            let lower = name.as_str().to_ascii_lowercase();
            if !is_whitelisted_anthropic_caller_header_with_spec(
                &lower,
                verified_official,
                req.passthrough,
                spec,
            ) {
                continue;
            }
            let Ok(val_str) = val.to_str() else {
                continue;
            };
            let trimmed = val_str.trim();
            if trimmed.is_empty() || trimmed.contains('\r') || trimmed.contains('\n') {
                continue;
            }
            if lower == "anthropic-beta" {
                for tok in trimmed.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    if !rejected_beta_set.contains(&tok.to_ascii_lowercase()) {
                        beta_tokens.insert(tok.to_owned());
                    }
                }
                continue;
            }
            if configured_lower.contains(&lower) {
                continue;
            }
            merged.insert(lower, trimmed.to_owned());
        }
    } else {
        // Non-official, non-passthrough: still merge safe caller `anthropic-beta` &
        // `anthropic-version` while strictly stripping spoofed `x-claude-1p-*` headers.
        for (name, val) in &req.caller_headers {
            let lower = name.as_str().to_ascii_lowercase();
            if lower.starts_with("x-claude-1p-") {
                continue;
            }
            if !matches!(lower.as_str(), "anthropic-beta" | "anthropic-version") {
                continue;
            }
            let Ok(val_str) = val.to_str() else {
                continue;
            };
            let trimmed = val_str.trim();
            if trimmed.is_empty() || trimmed.contains('\r') || trimmed.contains('\n') {
                continue;
            }
            if lower == "anthropic-beta" {
                for tok in trimmed.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    if !rejected_beta_set.contains(&tok.to_ascii_lowercase()) {
                        beta_tokens.insert(tok.to_owned());
                    }
                }
            } else if !configured_lower.contains(&lower) {
                merged.insert(lower, trimmed.to_owned());
            }
        }
    }

    if !beta_tokens.is_empty() {
        let joined: Vec<&str> = beta_tokens.iter().map(String::as_str).collect();
        merged.insert("anthropic-beta".to_owned(), joined.join(","));
    }

    if !merged.contains_key("anthropic-version") {
        let ver = if spec.wire_defaults.anthropic_version.trim().is_empty() {
            DEFAULT_ANTHROPIC_VERSION
        } else {
            spec.wire_defaults.anthropic_version.as_str()
        };
        merged.insert("anthropic-version".to_owned(), ver.to_owned());
    }

    let mut out = HeaderMap::new();
    for (k, v) in order_headers_by_wire_order(&merged, spec) {
        let lower = k.to_ascii_lowercase();
        if let (Ok(hname), Ok(hval)) = (
            HeaderName::from_bytes(lower.as_bytes()),
            HeaderValue::from_str(&v),
        ) {
            out.insert(hname, hval);
        }
    }
    // Preserve exact HeaderName constants for `Authorization` and `Content-Type` already inserted.
    if !out.contains_key(CONTENT_TYPE) {
        out.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    }
    if let Some(auth_val) = merged.get("authorization") {
        if !out.contains_key(AUTHORIZATION) {
            if let Ok(hval) = HeaderValue::from_str(auth_val) {
                out.insert(AUTHORIZATION, hval);
            }
        }
    }
    out
}

fn prepare_anthropic_body(
    endpoint: &ApiEndpointRecord,
    req: &ApiDirectRequest,
) -> Result<(Bytes, String), UpstreamStreamError> {
    let mapped_model = endpoint
        .model_map
        .get(&req.model)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());

    let needs_model_rewrite = mapped_model.is_some_and(|m| m != req.model.as_str());
    let upstream_model = mapped_model.unwrap_or(req.model.as_str()).to_owned();

    // Fast zero-copy path: no model rewrite and raw bytes present -> ZERO re-serialization!
    if !needs_model_rewrite && !req.raw_body_bytes.is_empty() {
        return Ok((req.raw_body_bytes.clone(), upstream_model));
    }

    let mut json_val = match &req.fallback_body_json {
        Some(v) => v.clone(),
        None => serde_json::from_slice(&req.raw_body_bytes).map_err(|e| {
            UpstreamStreamError::new(
                UpstreamTransportKind::Protocol,
                format!("parse request body for model remap: {e}"),
            )
        })?,
    };
    if needs_model_rewrite {
        if let Some(obj) = json_val.as_object_mut() {
            obj.insert(
                "model".to_owned(),
                serde_json::Value::String(upstream_model.clone()),
            );
        }
    }
    let bytes = serde_json::to_vec(&json_val).map_err(|e| {
        UpstreamStreamError::new(
            UpstreamTransportKind::Protocol,
            format!("serialize api-direct body: {e}"),
        )
    })?;
    Ok((Bytes::from(bytes), upstream_model))
}

pub fn classify_reqwest_error(err: &reqwest::Error) -> UpstreamStreamError {
    let msg = err.to_string();
    let lower = msg.to_ascii_lowercase();
    let kind = if err.is_timeout() {
        UpstreamTransportKind::Timeout
    } else if lower.contains("socks") || lower.contains("proxy") {
        UpstreamTransportKind::Proxy
    } else if lower.contains("tls") || lower.contains("certificate") || lower.contains("rustls") {
        UpstreamTransportKind::Tls
    } else if err.is_connect() {
        UpstreamTransportKind::Connect
    } else if err.is_body() || err.is_decode() {
        UpstreamTransportKind::StreamReset
    } else {
        UpstreamTransportKind::Connect
    };
    UpstreamStreamError::new(kind, msg)
}
