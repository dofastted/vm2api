use crate::error::{GatewayError, UpstreamStreamError, UpstreamTransportKind};
use bytes::Bytes;
use compact_str::CompactString;
use dashmap::DashMap;
use futures_util::StreamExt;
use gateway_proto::{SpecRegistry, global_spec_registry};
use gateway_store::{ApiEndpointKeyRecord, ApiEndpointRecord, RuntimeViewStore};
use http::header::{AUTHORIZATION, CONTENT_TYPE};
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use reqwest::redirect::Policy;
use scheduler_core::SchedulerEngine;
use scheduler_proto::{NodeKey, NodeTelemetryUpdate, TelemetryBatchRequest, TelemetrySource};
use std::collections::HashSet;
use std::io::{self, BufRead, Read};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DEFAULT_ANTHROPIC_VERSION: &str = "2023-06-01";
const SIWC_RESPONSES_URL: &str = "https://api.openai.com/v1/responses";
// A credential partition can go quiet while its host is busy. Evict
// sockets before a short (5s) peer keep-alive closes them during a POST.
// This does not change the deadline or idle limit of an active stream.
const DEFAULT_POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(4);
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
    partition: String,
}

impl PoolKey {
    #[cfg(test)]
    fn normalize(proxy_url: Option<&str>, tls_mode: UpstreamTlsMode) -> Self {
        Self::normalize_partitioned(proxy_url, tls_mode, None)
    }

    fn normalize_partitioned(
        proxy_url: Option<&str>,
        tls_mode: UpstreamTlsMode,
        partition: Option<&str>,
    ) -> Self {
        let trimmed = proxy_url.unwrap_or("").trim();
        let normalized = if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("direct") {
            String::new()
        } else if let Some((scheme, rest)) = trimmed.split_once("://") {
            if scheme.eq_ignore_ascii_case("socks5") {
                format!("socks5h://{rest}")
            } else {
                trimmed.to_owned()
            }
        } else {
            trimmed.to_owned()
        };
        Self {
            proxy_url: normalized,
            tls_mode,
            partition: partition.unwrap_or("").trim().to_owned(),
        }
    }
}

fn credential_partition_key(endpoint: &ApiEndpointRecord, selected: &SelectedSubKey) -> String {
    match selected.key_id.as_deref() {
        Some(kid) if !kid.is_empty() => format!("{}:{kid}", endpoint.id),
        _ => endpoint.id.to_string(),
    }
}

type BoxedReqwestStream =
    Pin<Box<dyn futures_util::Stream<Item = Result<Bytes, reqwest::Error>> + Send>>;

// flate2 retains its header, deflate and trailer state across WouldBlock. Only
// transport EOF ends a member sequence and permits a successful final read.
#[derive(Default)]
struct GzipInput {
    chunk: Bytes,
    eof: bool,
}

impl BufRead for GzipInput {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.chunk.is_empty() && !self.eof {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        Ok(&self.chunk)
    }

    fn consume(&mut self, n: usize) {
        bytes::Buf::advance(&mut self.chunk, n);
    }
}

impl Read for GzipInput {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.fill_buf()?.read(buf)?;
        self.consume(n);
        Ok(n)
    }
}

struct GzipStream {
    decoder: flate2::bufread::MultiGzDecoder<GzipInput>,
    output: Box<[u8]>,
}

/// Streaming HTTP body returned by `ApiDirectClient` with per-chunk idle timeout.
pub struct ApiDirectBodyStream {
    inner: BoxedReqwestStream,
    gzip: Option<Box<GzipStream>>,
    idle_timeout: Duration,
    finished: bool,
}

impl ApiDirectBodyStream {
    pub(crate) fn from_reqwest_response(resp: reqwest::Response, idle_timeout: Duration) -> Self {
        Self {
            inner: Box::pin(resp.bytes_stream()),
            gzip: None,
            idle_timeout,
            finished: false,
        }
    }

    pub fn from_bytes(bytes: Bytes) -> Self {
        let stream: BoxedReqwestStream =
            Box::pin(futures_util::stream::once(async move { Ok(bytes) }));
        Self {
            inner: stream,
            gzip: None,
            idle_timeout: Duration::ZERO,
            finished: false,
        }
    }

    pub async fn next_chunk(&mut self) -> Option<Result<Bytes, UpstreamStreamError>> {
        if self.finished {
            return None;
        }
        loop {
            if let Some(gzip) = &mut self.gzip {
                match gzip.decoder.read(&mut gzip.output) {
                    Ok(0) => {
                        self.finished = true;
                        return None;
                    }
                    Ok(n) => return Some(Ok(Bytes::copy_from_slice(&gzip.output[..n]))),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(e) => {
                        self.finished = true;
                        return Some(Err(UpstreamStreamError::new(
                            UpstreamTransportKind::InvalidResponse,
                            format!("invalid upstream gzip stream ({:?})", e.kind()),
                        )));
                    }
                }
            }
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
                    if let Some(gzip) = &mut self.gzip {
                        gzip.decoder.get_mut().chunk = bytes;
                    } else if !bytes.is_empty() {
                        return Some(Ok(bytes));
                    }
                }
                Some(Err(err)) => {
                    self.finished = true;
                    return Some(Err(classify_reqwest_error(&err)));
                }
                None => match &mut self.gzip {
                    Some(gzip) => gzip.decoder.get_mut().eof = true,
                    None => {
                        self.finished = true;
                        return None;
                    }
                },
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
    pub selected_key_id: Option<String>,
}

impl ApiDirectResponse {
    pub(crate) fn decode_caller_gzip(&mut self) {
        if !self
            .headers
            .get(http::header::CONTENT_ENCODING)
            .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"gzip"))
        {
            return;
        }
        self.headers.remove(http::header::CONTENT_ENCODING);
        self.headers.remove(http::header::CONTENT_LENGTH);
        self.body.gzip = Some(Box::new(GzipStream {
            decoder: flate2::bufread::MultiGzDecoder::new(GzipInput::default()),
            output: vec![0; 32 * 1024].into_boxed_slice(),
        }));
    }
}

/// Selected sub-key credentials and per-key proxy override for an API-Direct attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectedSubKey {
    pub key_id: Option<String>,
    pub api_key: String,
    pub proxy_url: Option<String>,
}

/// Direct HTTP/2 + SOCKS5 connection pool absorbing `kin-api-kernel` (zero UDS hops).
/// Caches one `reqwest::Client` per `(normalized_proxy_url, tls_mode)` key and maintains
/// per-endpoint sub-key round-robin cursors, sub-key cooldowns, and multi-target alias cursors.
pub struct ApiDirectClient {
    clients: DashMap<PoolKey, reqwest::Client>,
    connect_timeout: Duration,
    pool_max_idle_per_host: usize,
    spec_registry: Arc<SpecRegistry>,
    sub_key_cursors: DashMap<String, usize>,
    sub_key_cooldowns: DashMap<String, u64>,
    model_cursors: DashMap<String, usize>,
    runtime_view: Option<Arc<RuntimeViewStore>>,
    #[cfg(test)]
    siwc_endpoint_override: std::sync::RwLock<Option<String>>,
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
            sub_key_cursors: DashMap::new(),
            sub_key_cooldowns: DashMap::new(),
            model_cursors: DashMap::new(),
            runtime_view: None,
            #[cfg(test)]
            siwc_endpoint_override: std::sync::RwLock::new(None),
        }
    }

    pub fn with_spec_registry(mut self, spec_registry: Arc<SpecRegistry>) -> Self {
        self.spec_registry = spec_registry;
        self
    }

    pub fn with_runtime_view(mut self, runtime_view: Arc<RuntimeViewStore>) -> Self {
        self.runtime_view = Some(runtime_view);
        self
    }

    #[cfg(test)]
    pub(crate) fn set_siwc_endpoint_override(&self, endpoint: impl Into<String>) {
        *self.siwc_endpoint_override.write().unwrap() = Some(endpoint.into());
    }

    pub fn now_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    pub fn sub_key_cooldown_until(&self, key_id: &str) -> Option<u64> {
        self.sub_key_cooldowns.get(key_id).map(|v| *v)
    }

    /// Return all ready sub-keys for `endpoint` at `now_ms`, excluding `excluded_key_ids`.
    /// When `api_key_entries` is non-empty and none are ready, returns empty (never falls back
    /// to legacy `endpoint.api_key`). When `api_key_entries` is empty, preserves legacy single-key
    /// or unauthenticated local mock/bridge dispatch.
    pub fn ready_sub_keys(
        &self,
        endpoint: &ApiEndpointRecord,
        excluded_key_ids: &HashSet<String>,
        now_ms: u64,
    ) -> Vec<SelectedSubKey> {
        if endpoint.api_key_entries.is_empty() {
            return vec![SelectedSubKey {
                key_id: None,
                api_key: endpoint.api_key.clone(),
                proxy_url: endpoint.proxy_url.clone(),
            }];
        }
        endpoint
            .api_key_entries
            .iter()
            .filter(|k| {
                !excluded_key_ids.contains(k.id.as_str())
                    && is_sub_key_ready(
                        k,
                        now_ms,
                        endpoint.disable_cooling,
                        self.sub_key_cooldown_until(k.id.as_str()),
                    )
            })
            .map(|k| SelectedSubKey {
                key_id: Some(k.id.to_string()),
                api_key: k.api_key.clone(),
                proxy_url: k.proxy_url.clone(),
            })
            .collect()
    }

    /// Select the next sub-key for `endpoint` using per-endpoint round-robin parity with Node `subKeyCursor`.
    pub fn select_sub_key(
        &self,
        endpoint: &ApiEndpointRecord,
        excluded_key_ids: &HashSet<String>,
        now_ms: u64,
    ) -> Option<SelectedSubKey> {
        let ready = self.ready_sub_keys(endpoint, excluded_key_ids, now_ms);
        if ready.is_empty() {
            return None;
        }
        if endpoint.api_key_entries.is_empty() {
            return ready.into_iter().next();
        }
        let mut cursor = self
            .sub_key_cursors
            .entry(endpoint.id.to_string())
            .or_insert(0);
        let idx = *cursor % ready.len();
        *cursor = (*cursor + 1) % 0x7fff_ffff;
        drop(cursor);
        ready.into_iter().nth(idx)
    }

    pub fn has_ready_sub_key(
        &self,
        endpoint: &ApiEndpointRecord,
        excluded_key_ids: &HashSet<String>,
        now_ms: u64,
    ) -> bool {
        !self
            .ready_sub_keys(endpoint, excluded_key_ids, now_ms)
            .is_empty()
    }

    /// Cool down a sub-key on 401, non-refusal 403, or 429 (parity with `handle-protocol.mjs:3561-3576`),
    /// updating both the in-process overlay map and `RuntimeViewStore` (SQLite/PG + memory cache).
    pub async fn mark_sub_key_cooldown(
        &self,
        endpoint: &ApiEndpointRecord,
        key_id: Option<&str>,
        status: StatusCode,
        retry_after_sec: Option<u64>,
        body_text: Option<&str>,
        now_ms: u64,
    ) -> Option<u64> {
        if endpoint.disable_cooling {
            return None;
        }
        let kid = key_id.map(str::trim).filter(|s| !s.is_empty())?;
        let should_cool = status == StatusCode::UNAUTHORIZED
            || status == StatusCode::TOO_MANY_REQUESTS
            || (status == StatusCode::FORBIDDEN
                && !is_api_content_policy_error_text(body_text.unwrap_or("")));
        if !should_cool {
            return None;
        }
        let delay_sec = retry_after_sec.filter(|&s| s > 0).unwrap_or(60);
        let until_ms = now_ms.saturating_add(delay_sec.saturating_mul(1000));
        self.sub_key_cooldowns.insert(kid.to_owned(), until_ms);
        if let Some(ref rv) = self.runtime_view {
            let _ = rv.set_api_endpoint_key_cooldown(kid, Some(until_ms)).await;
        }
        Some(until_ms)
    }

    /// Resolve upstream target model using `prefix` stripping, `model_aliases` pool round-robin,
    /// and `model_map` fallback.
    pub fn select_upstream_model(
        &self,
        endpoint: &ApiEndpointRecord,
        requested_model: &str,
    ) -> String {
        let pool = resolve_upstream_pool(endpoint, requested_model);
        if pool.is_empty() {
            return strip_model_prefix(requested_model, endpoint.prefix.as_deref());
        }
        if pool.len() == 1 {
            return pool.into_iter().next().unwrap_or_default();
        }
        let stripped = strip_model_prefix(requested_model, endpoint.prefix.as_deref());
        let cursor_key = format!("{}\0{}", endpoint.id, stripped.to_ascii_lowercase());
        let mut cursor = self.model_cursors.entry(cursor_key).or_insert(0);
        let idx = *cursor % pool.len();
        *cursor = (*cursor + 1) % 0x7fff_ffff;
        drop(cursor);
        pool.into_iter().nth(idx).unwrap_or(stripped)
    }

    pub fn build_endpoint_telemetry_update(
        &self,
        endpoint: &ApiEndpointRecord,
        now_ms: u64,
    ) -> NodeTelemetryUpdate {
        build_api_endpoint_telemetry_update(endpoint, now_ms, Some(&self.sub_key_cooldowns))
    }

    /// Build a DataPlane telemetry update without pinning `schedulable = false` when
    /// all enabled sub-keys are merely in a bounded cooldown window (`all_api_keys_cooling`).
    /// Keeps the endpoint `Restricted` during cooldown so it recovers automatically once
    /// `Retry-After` expires instead of staying permanently `Unavailable` ("offline").
    pub fn build_dataplane_endpoint_telemetry_update(
        &self,
        endpoint: &ApiEndpointRecord,
        now_ms: u64,
    ) -> NodeTelemetryUpdate {
        let mut upd = self.build_endpoint_telemetry_update(endpoint, now_ms);
        if endpoint.enabled
            && upd.unschedulable_reason.as_ref().and_then(|r| r.as_deref())
                == Some("no_ready_api_key")
            && upd
                .temp_unschedulable_until_ms
                .flatten()
                .is_some_and(|until| until > now_ms)
        {
            upd.schedulable = Some(true);
            upd.unschedulable_reason = Some(None);
        }
        upd
    }

    /// Cool down `key_id` and sync bounded `DataPlane` telemetry into `engine` when
    /// all enabled sub-keys of `endpoint` enter cooldown.
    #[allow(clippy::too_many_arguments)]
    pub async fn mark_sub_key_cooldown_and_sync(
        &self,
        engine: &SchedulerEngine,
        endpoint: &ApiEndpointRecord,
        key_id: Option<&str>,
        status: StatusCode,
        retry_after_sec: Option<u64>,
        body_text: Option<&str>,
        now_ms: u64,
    ) -> Option<u64> {
        let cooled_until = self
            .mark_sub_key_cooldown(endpoint, key_id, status, retry_after_sec, body_text, now_ms)
            .await;
        if cooled_until.is_some() && !self.has_ready_sub_key(endpoint, &HashSet::new(), now_ms) {
            let upd = self.build_dataplane_endpoint_telemetry_update(endpoint, now_ms);
            let _ = engine.update_telemetry_from(
                TelemetrySource::DataPlane,
                TelemetryBatchRequest {
                    source: TelemetrySource::DataPlane,
                    nodes: vec![upd],
                },
            );
        }
        cooled_until
    }

    pub fn spec_registry(&self) -> &Arc<SpecRegistry> {
        &self.spec_registry
    }

    #[cfg(test)]
    pub fn cached_pool_len(&self) -> usize {
        self.clients.len()
    }

    #[cfg(test)]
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
        self.client_for_proxy_with_tls_and_partition(proxy_url, tls_mode, None)
    }

    pub fn client_for_proxy_with_tls_and_partition(
        &self,
        proxy_url: Option<&str>,
        tls_mode: UpstreamTlsMode,
        partition: Option<&str>,
    ) -> Result<reqwest::Client, GatewayError> {
        let key = PoolKey::normalize_partitioned(proxy_url, tls_mode, partition);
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
                .map_err(|_| GatewayError::Upstream("invalid proxy url".to_owned()))?;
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
        self.dispatch_typed_http_with_sub_key(
            endpoint,
            endpoint_path,
            upstream_model,
            body_bytes,
            builder_headers,
            tls_mode,
            first_byte_timeout,
            stream_idle_timeout,
            &HashSet::new(),
        )
        .await
    }

    /// Send an official SIWC Responses request through the selected slot exit.
    ///
    /// This path does not use API-endpoint credentials or caller authorization headers. The
    /// provider hands it one in-memory access token and the slot's required proxy for this request.
    #[allow(clippy::too_many_arguments)]
    pub async fn dispatch_siwc_http(
        &self,
        proxy_url: &str,
        access_token: &str,
        upstream_model: String,
        body_bytes: Bytes,
        first_byte_timeout: Duration,
        stream_idle_timeout: Duration,
    ) -> Result<ApiDirectResponse, UpstreamStreamError> {
        #[cfg(test)]
        let endpoint = self
            .siwc_endpoint_override
            .read()
            .unwrap()
            .clone()
            .unwrap_or_else(|| SIWC_RESPONSES_URL.to_owned());
        #[cfg(not(test))]
        let endpoint = SIWC_RESPONSES_URL.to_owned();
        self.dispatch_siwc_http_at(
            &endpoint,
            proxy_url,
            access_token,
            upstream_model,
            body_bytes,
            first_byte_timeout,
            stream_idle_timeout,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch_siwc_http_at(
        &self,
        endpoint_url: &str,
        proxy_url: &str,
        access_token: &str,
        upstream_model: String,
        body_bytes: Bytes,
        first_byte_timeout: Duration,
        stream_idle_timeout: Duration,
    ) -> Result<ApiDirectResponse, UpstreamStreamError> {
        let proxy_url = proxy_url.trim();
        if proxy_url.is_empty() || access_token.trim().is_empty() {
            return Err(UpstreamStreamError::new(
                UpstreamTransportKind::Proxy,
                "SIWC requires a slot proxy and access credential",
            ));
        }
        let client = self
            .client_for_proxy_with_tls_and_partition(
                Some(proxy_url),
                UpstreamTlsMode::Default,
                Some("siwc"),
            )
            .map_err(|e| UpstreamStreamError::new(UpstreamTransportKind::Proxy, e.to_string()))?;
        let bearer =
            HeaderValue::from_str(&format!("Bearer {}", access_token.trim())).map_err(|_| {
                UpstreamStreamError::new(
                    UpstreamTransportKind::Protocol,
                    "SIWC access credential is not a valid header value",
                )
            })?;
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(AUTHORIZATION, bearer);
        headers.insert(
            http::header::ACCEPT,
            HeaderValue::from_static("text/event-stream, application/json"),
        );
        let send_fut = send_direct(
            client.post(endpoint_url).headers(headers).body(body_bytes),
            false,
        );
        let resp = if first_byte_timeout.is_zero() {
            send_fut.await.map_err(|e| classify_reqwest_error(&e))?
        } else {
            match tokio::time::timeout(first_byte_timeout, send_fut).await {
                Ok(Ok(response)) => response,
                Ok(Err(err)) => return Err(classify_reqwest_error(&err)),
                Err(_) => {
                    return Err(UpstreamStreamError::new(
                        UpstreamTransportKind::Timeout,
                        format!(
                            "SIWC first-byte timeout after {}ms",
                            first_byte_timeout.as_millis()
                        ),
                    ));
                }
            }
        };
        let status = resp.status();
        let mut resp_headers = HeaderMap::new();
        for (key, value) in resp.headers() {
            resp_headers.insert(key.clone(), value.clone());
        }
        Ok(ApiDirectResponse {
            status,
            headers: resp_headers,
            body: ApiDirectBodyStream::from_reqwest_response(resp, stream_idle_timeout),
            upstream_url: endpoint_url.to_owned(),
            upstream_model,
            selected_key_id: None,
        })
    }

    /// Same as `dispatch_typed_http`, additionally excluding sub-key IDs already tried in this request.
    #[allow(clippy::too_many_arguments)]
    pub async fn dispatch_typed_http_with_sub_key(
        &self,
        endpoint: &ApiEndpointRecord,
        endpoint_path: &str,
        upstream_model: String,
        body_bytes: Bytes,
        builder_headers: HeaderMap,
        tls_mode: UpstreamTlsMode,
        first_byte_timeout: Duration,
        stream_idle_timeout: Duration,
        excluded_key_ids: &HashSet<String>,
    ) -> Result<ApiDirectResponse, UpstreamStreamError> {
        let now_ms = Self::now_ms();
        let selected = self
            .select_sub_key(endpoint, excluded_key_ids, now_ms)
            .ok_or_else(|| {
                UpstreamStreamError::new(
                    UpstreamTransportKind::Protocol,
                    format!("api endpoint '{}' has no ready sub-keys", endpoint.id),
                )
            })?;
        self.dispatch_typed_http_with_selected_key(
            endpoint,
            endpoint_path,
            upstream_model,
            body_bytes,
            builder_headers,
            tls_mode,
            first_byte_timeout,
            stream_idle_timeout,
            &selected,
        )
        .await
    }

    /// Forward a typed HTTP request using an explicit caller-selected [`SelectedSubKey`].
    #[allow(clippy::too_many_arguments)]
    pub async fn dispatch_typed_http_with_selected_key(
        &self,
        endpoint: &ApiEndpointRecord,
        endpoint_path: &str,
        upstream_model: String,
        body_bytes: Bytes,
        builder_headers: HeaderMap,
        tls_mode: UpstreamTlsMode,
        first_byte_timeout: Duration,
        stream_idle_timeout: Duration,
        selected: &SelectedSubKey,
    ) -> Result<ApiDirectResponse, UpstreamStreamError> {
        let effective_ep = resolve_effective_endpoint_for_sub_key(endpoint, selected);
        let partition = credential_partition_key(endpoint, selected);
        let client = self
            .client_for_proxy_with_tls_and_partition(
                effective_ep.proxy_url.as_deref(),
                tls_mode,
                Some(&partition),
            )
            .map_err(|e| UpstreamStreamError::new(UpstreamTransportKind::Proxy, e.to_string()))?;

        let base = trim_base_url(&effective_ep.base_url);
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
        for (raw_k, raw_v) in &effective_ep.headers {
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

        let api_key = effective_ep.api_key.trim();
        if !api_key.is_empty() {
            let proto_lower = effective_ep.protocol.to_ascii_lowercase();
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

        let direct = effective_ep
            .proxy_url
            .as_deref()
            .is_none_or(|v| v.trim().is_empty());
        let send_fut = send_direct(client.post(&url).headers(headers).body(body_bytes), direct);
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
        Ok(ApiDirectResponse {
            status,
            headers: resp_headers,
            body: ApiDirectBodyStream::from_reqwest_response(resp, stream_idle_timeout),
            upstream_url: url,
            upstream_model,
            selected_key_id: selected.key_id.clone(),
        })
    }
}

fn resolve_effective_endpoint_for_sub_key(
    endpoint: &ApiEndpointRecord,
    selected: &SelectedSubKey,
) -> ApiEndpointRecord {
    let mut cloned = endpoint.clone();
    cloned.api_key = selected.api_key.clone();
    cloned.proxy_url = selected.proxy_url.clone();
    cloned
}

/// Public request name used by both the endpoint catalog and the panel price fallback.
pub fn api_endpoint_model_id(prefix: &str, alias: &str) -> String {
    let alias = alias.trim();
    match prefix.trim() {
        "" => alias.to_owned(),
        prefix => format!("{prefix}/{alias}"),
    }
}

/// Strip an optional `<prefix>/` namespace from `model` (parity with `api-scheduler.mjs:stripPrefix`).
pub fn strip_model_prefix(model: &str, prefix: Option<&str>) -> String {
    let raw = model.trim();
    let Some(p) = prefix.map(str::trim).filter(|s| !s.is_empty()) else {
        return raw.to_owned();
    };
    let needle = format!("{p}/");
    if raw.len() >= needle.len()
        && raw.as_bytes()[..needle.len()].eq_ignore_ascii_case(needle.as_bytes())
    {
        raw[needle.len()..].to_owned()
    } else {
        raw.to_owned()
    }
}

fn push_unique_model_target(out: &mut Vec<String>, seen: &mut HashSet<String>, candidate: &str) {
    let trimmed = candidate.trim();
    if trimmed.is_empty() {
        return;
    }
    let lower = trimmed.to_ascii_lowercase();
    if seen.insert(lower) {
        out.push(trimmed.to_owned());
    }
}

/// Resolve ordered upstream target model names for `requested_model` using `prefix` stripping,
/// `model_aliases` (multi-target pool), and `model_map` fallback.
pub fn resolve_upstream_pool(endpoint: &ApiEndpointRecord, requested_model: &str) -> Vec<String> {
    let stripped = strip_model_prefix(requested_model, endpoint.prefix.as_deref());
    if stripped.is_empty() {
        return Vec::new();
    }
    let want_lower = stripped.to_ascii_lowercase();
    let mut out: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for (alias, targets) in &endpoint.model_aliases {
        if alias.trim().to_ascii_lowercase() != want_lower {
            continue;
        }
        if targets.is_empty() {
            push_unique_model_target(&mut out, &mut seen, alias);
        } else {
            for target in targets {
                let effective = if target.trim().is_empty() {
                    alias.as_str()
                } else {
                    target.as_str()
                };
                push_unique_model_target(&mut out, &mut seen, effective);
            }
        }
    }
    if !out.is_empty() {
        return out;
    }

    let raw_trimmed = requested_model.trim();
    let raw_lower = raw_trimmed.to_ascii_lowercase();
    for (alias, target) in &endpoint.model_map {
        let alias_lower = alias.trim().to_ascii_lowercase();
        if alias_lower == want_lower || alias_lower == raw_lower {
            let effective = if target.trim().is_empty() {
                alias.as_str()
            } else {
                target.as_str()
            };
            push_unique_model_target(&mut out, &mut seen, effective);
        }
    }
    if !out.is_empty() {
        return out;
    }

    if let Some(wildcard) = endpoint.model_map.get("*").map(String::as_str) {
        push_unique_model_target(&mut out, &mut seen, wildcard);
    }
    out
}

/// Check sub-key readiness parity with `api-scheduler.mjs:keyReady`.
pub fn is_sub_key_ready(
    key: &ApiEndpointKeyRecord,
    now_ms: u64,
    disable_cooling: bool,
    overlay_cooldown_until_ms: Option<u64>,
) -> bool {
    if key.disabled || key.proxy_unavailable.is_some() {
        return false;
    }
    if disable_cooling {
        return true;
    }
    let effective_cooldown = match (key.cooldown_until_ms, overlay_cooldown_until_ms) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    effective_cooldown.is_none_or(|until| until <= now_ms)
}

/// Client-facing reason when every key of `endpoint` is bound to a proxy that cannot be used.
pub fn unusable_proxies_message(endpoint: &ApiEndpointRecord) -> Option<String> {
    let mut reasons: Vec<&'static str> = Vec::new();
    for key in endpoint.api_key_entries.iter().filter(|k| !k.disabled) {
        let reason = key.proxy_unavailable?.message();
        if !reasons.contains(&reason) {
            reasons.push(reason);
        }
    }
    (!reasons.is_empty()).then(|| {
        format!(
            "渠道 {} 的密钥绑定的代理都不可用（{}），请求没有发出。请在 API 渠道页给密钥换代理，或改成直连。",
            endpoint.id,
            reasons.join("、")
        )
    })
}

/// Check whether an upstream error snippet represents a content/usage policy refusal
/// (parity with `handle-protocol.mjs:isApiContentPolicyFailure`).
pub fn is_api_content_policy_error_text(body_text: &str) -> bool {
    let lower = body_text.to_ascii_lowercase();
    lower.contains("refusal_guard")
        || lower.contains("content_policy")
        || lower.contains("content_filter")
        || lower.contains("content_moderation")
        || lower.contains("usage_policy")
        || lower.contains("usage policy")
        || lower.contains("output blocked by content filtering")
        || lower.contains("violate our usage policy")
}

/// Build scheduler telemetry update reflecting sub-key health & earliest cooldown expiry
/// (parity with `api-scheduler.mjs:buildApiEndpointTelemetryUpdate`).
pub fn build_api_endpoint_telemetry_update(
    endpoint: &ApiEndpointRecord,
    now_ms: u64,
    overlay_cooldowns: Option<&DashMap<String, u64>>,
) -> NodeTelemetryUpdate {
    let (enabled_count, ready_count, earliest_cooldown) = if endpoint.api_key_entries.is_empty() {
        let has_legacy = !endpoint.api_key.trim().is_empty();
        (usize::from(has_legacy), usize::from(has_legacy), None)
    } else {
        let mut enabled = 0usize;
        let mut ready = 0usize;
        let mut earliest: Option<u64> = None;
        for k in &endpoint.api_key_entries {
            if k.disabled || k.proxy_unavailable.is_some() {
                continue;
            }
            enabled += 1;
            let overlay = overlay_cooldowns.and_then(|m| m.get(k.id.as_str()).map(|v| *v));
            if is_sub_key_ready(k, now_ms, endpoint.disable_cooling, overlay) {
                ready += 1;
            } else if !endpoint.disable_cooling {
                let effective = match (k.cooldown_until_ms, overlay) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
                if let Some(until) = effective.filter(|&u| u > now_ms) {
                    earliest = Some(earliest.map_or(until, |cur| cur.min(until)));
                }
            }
        }
        (enabled, ready, if ready == 0 { earliest } else { None })
    };

    let disabled = !endpoint.enabled;
    let schedulable = !disabled && ready_count > 0;
    let unschedulable_reason = if disabled {
        Some(Some(CompactString::const_new("disabled")))
    } else if enabled_count == 0 {
        Some(Some(CompactString::const_new("no_api_key")))
    } else if ready_count == 0 {
        Some(Some(CompactString::const_new("no_ready_api_key")))
    } else {
        Some(None)
    };
    let has_cooldown_window = !disabled && ready_count == 0 && earliest_cooldown.is_some();

    NodeTelemetryUpdate {
        node_key: NodeKey::from(format!("api_endpoint:{}", endpoint.id)),
        schedulable: Some(schedulable),
        unschedulable_reason,
        active_hours_ok: Some(true),
        host_memory_pressure: Some(false),
        proxy_ready: Some(true),
        crag_license_ok: Some(true),
        external_in_flight: Some(0),
        temp_unschedulable_until_ms: Some(Some(if has_cooldown_window {
            earliest_cooldown.unwrap_or(0)
        } else {
            0
        })),
        temp_unschedulable_reason: Some(if has_cooldown_window {
            Some(CompactString::const_new("all_api_keys_cooling"))
        } else {
            None
        }),
        ..NodeTelemetryUpdate::default()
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

fn transport_io_kind(err: &reqwest::Error) -> Option<std::io::ErrorKind> {
    use std::error::Error;
    let mut source = err.source();
    while let Some(e) = source {
        if let Some(io) = e.downcast_ref::<std::io::Error>() {
            return Some(io.kind());
        }
        source = e.source();
    }
    None
}

// Only retry a failed direct connect that could not have delivered a
// request. No redirects, proxy negotiation, response errors or ambiguous
// socket writes. Both attempts share the caller's original header timeout.
async fn send_direct(
    request: reqwest::RequestBuilder,
    direct: bool,
) -> reqwest::Result<reqwest::Response> {
    let backup = if direct { request.try_clone() } else { None };
    let err = match request.send().await {
        Ok(resp) => return Ok(resp),
        Err(e) => e,
    };
    let kind = transport_io_kind(&err);
    let before_write = retryable_connect(&err, direct);
    tracing::debug!(target:"gateway_dispatch::transport",direct,connect=err.is_connect(),?kind,before_write);
    if before_write && let Some(retry) = backup {
        tracing::debug!(target:"gateway_dispatch::connect_retry","retrying direct connect before delivery");
        return retry.send().await;
    }
    Err(err)
}

fn retryable_connect(err: &reqwest::Error, direct: bool) -> bool {
    use std::io::ErrorKind;
    direct
        && err.is_connect()
        && !err.is_timeout()
        && matches!(
            transport_io_kind(err),
            Some(
                ErrorKind::ConnectionRefused
                    | ErrorKind::AddrNotAvailable
                    | ErrorKind::NetworkUnreachable
                    | ErrorKind::HostUnreachable
            )
        )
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
    } else {
        // Generic send failures do not establish whether bytes were sent.
        UpstreamTransportKind::StreamReset
    };
    UpstreamStreamError::new(kind, msg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use compact_str::CompactString;
    use gateway_platform::UpstreamEventDecoder;
    use http::{Request, Response};
    use http_body_util::{BodyExt, Full};
    use hyper::body::Incoming;
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use serde_json::Value;
    use std::collections::BTreeMap;
    use std::collections::VecDeque;
    use std::convert::Infallible;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_fake_siwc_responses_service(
        replies: Vec<(StatusCode, &'static str, &'static str)>,
    ) -> (
        String,
        Arc<Mutex<Vec<(String, String, Vec<u8>)>>>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let queue = Arc::new(Mutex::new(VecDeque::from(replies)));
        let captured = Arc::new(Mutex::new(Vec::new()));
        let captured_for_server = Arc::clone(&captured);
        let server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let queue = Arc::clone(&queue);
                let captured = Arc::clone(&captured_for_server);
                tokio::spawn(async move {
                    let service = service_fn(move |request: Request<Incoming>| {
                        let queue = Arc::clone(&queue);
                        let captured = Arc::clone(&captured);
                        async move {
                            let uri = request.uri().to_string();
                            let authorization = request
                                .headers()
                                .get(AUTHORIZATION)
                                .and_then(|value| value.to_str().ok())
                                .unwrap_or_default()
                                .to_owned();
                            let body = request.into_body().collect().await.unwrap().to_bytes();
                            captured
                                .lock()
                                .unwrap()
                                .push((uri, authorization, body.to_vec()));
                            let request_json = serde_json::from_slice::<Value>(&body).ok();
                            if request_json
                                .as_ref()
                                .and_then(|body| body.get("store"))
                                != Some(&Value::Bool(false))
                                || request_json
                                    .as_ref()
                                    .and_then(|body| body.get("stream"))
                                    != Some(&Value::Bool(true))
                            {
                                return Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::BAD_REQUEST)
                                        .header("content-type", "application/json")
                                        .body(Full::new(Bytes::from_static(
                                            br#"{"error":{"code":"invalid_request"}}"#,
                                        )))
                                        .unwrap(),
                                );
                            }
                            let (status, content_type, response_body) = queue
                                .lock()
                                .unwrap()
                                .pop_front()
                                .expect("fake Responses reply queue is exhausted");
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(status)
                                    .header("content-type", content_type)
                                    .body(Full::new(Bytes::from(response_body)))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        (format!("http://{addr}"), captured, server)
    }

    fn decode_sse_body(
        body: &[u8],
        decoder: &mut gateway_platform::codex_oauth::ResponsesUpstreamEventDecoder,
    ) {
        let text = String::from_utf8(body.to_vec()).unwrap();
        for frame in text.split("\n\n") {
            let mut event = None;
            let mut data = String::new();
            for line in frame.lines() {
                if let Some(value) = line.strip_prefix("event: ") {
                    event = Some(value.to_owned());
                } else if let Some(value) = line.strip_prefix("data: ") {
                    data.push_str(value);
                }
            }
            if !data.is_empty() {
                let mut events = Vec::new();
                decoder
                    .decode_chunk(event.as_deref(), &data, &mut events)
                    .unwrap();
            }
        }
    }

    #[tokio::test]
    async fn fake_siwc_service_rejects_non_stream_requests() {
        let (proxy_url, _captured, server) = spawn_fake_siwc_responses_service(vec![(
            StatusCode::OK,
            "text/event-stream",
            "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp-1\",\"status\":\"completed\"}}\n\n",
        )])
        .await;

        let response = ApiDirectClient::default()
            .dispatch_siwc_http_at(
                "http://siwc.test/v1/responses",
                &proxy_url,
                "fixture-access-credential",
                "gpt-6.3-astra".to_owned(),
                Bytes::from_static(
                    br#"{"model":"gpt-6.3-astra","input":[],"store":false,"stream":false}"#,
                ),
                Duration::from_secs(2),
                Duration::from_secs(2),
            )
            .await
            .unwrap();

        assert_eq!(response.status, StatusCode::BAD_REQUEST);
        server.abort();
    }

    #[tokio::test]
    async fn siwc_http_uses_the_slot_proxy_and_decodes_fake_responses_lifecycle() {
        let (proxy_url, captured, server) = spawn_fake_siwc_responses_service(vec![
            (
                StatusCode::OK,
                "text/event-stream",
                "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-stream\"}}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp-stream\",\"status\":\"completed\",\"usage\":{\"input_tokens\":2,\"output_tokens\":3,\"total_tokens\":5}}}\n\n",
            ),
            (
                StatusCode::OK,
                "text/event-stream",
                "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-json\"}}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp-json\",\"status\":\"completed\",\"usage\":{\"input_tokens\":4,\"output_tokens\":1,\"total_tokens\":5}}}\n\n",
            ),
            (
                StatusCode::OK,
                "text/event-stream",
                "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-cut\"}}\n\n",
            ),
            (
                StatusCode::TOO_MANY_REQUESTS,
                "application/json",
                "{\"error\":{\"code\":\"subscription_sharing_usage_limit_exceeded\"}}",
            ),
        ])
        .await;
        let client = ApiDirectClient::default();
        let endpoint = "http://siwc.test/v1/responses";
        let credential = "fixture-access-credential";

        let mut stream_response = client
            .dispatch_siwc_http_at(
                endpoint,
                &proxy_url,
                credential,
                "gpt-6.3-astra".to_owned(),
                Bytes::from_static(
                    br#"{"model":"gpt-6.3-astra","input":[{"role":"user","content":"stream"}],"tools":[{"type":"function","name":"lookup","parameters":{"type":"object"}}],"store":false,"stream":true}"#,
                ),
                Duration::from_secs(2),
                Duration::from_secs(2),
            )
            .await
            .unwrap();
        assert_eq!(stream_response.status, StatusCode::OK);
        let mut stream_body = Vec::new();
        while let Some(chunk) = stream_response.body.next_chunk().await {
            stream_body.extend_from_slice(&chunk.unwrap());
        }
        let mut decoder =
            gateway_platform::codex_oauth::ResponsesUpstreamEventDecoder::for_codex("siwc-test");
        decode_sse_body(&stream_body, &mut decoder);
        assert!(decoder.has_emitted_stop());

        let mut aggregated_response = client
            .dispatch_siwc_http_at(
                endpoint,
                &proxy_url,
                credential,
                "gpt-6.3-astra".to_owned(),
                Bytes::from_static(
                    br#"{"model":"gpt-6.3-astra","input":[{"role":"user","content":"full history"}],"store":false,"stream":true}"#,
                ),
                Duration::from_secs(2),
                Duration::from_secs(2),
            )
            .await
            .unwrap();
        let aggregated_body = aggregated_response.body.collect_bounded(4096).await.unwrap();
        let mut aggregated_decoder =
            gateway_platform::codex_oauth::ResponsesUpstreamEventDecoder::for_codex("siwc-test");
        decode_sse_body(&aggregated_body, &mut aggregated_decoder);
        assert!(aggregated_decoder.has_emitted_stop());

        let mut cut_response = client
            .dispatch_siwc_http_at(
                endpoint,
                &proxy_url,
                credential,
                "gpt-6.3-astra".to_owned(),
                Bytes::from_static(
                    br#"{"model":"gpt-6.3-astra","input":[{"role":"user","content":"disconnect"}],"store":false,"stream":true}"#,
                ),
                Duration::from_secs(2),
                Duration::from_secs(2),
            )
            .await
            .unwrap();
        let cut_body = cut_response.body.collect_bounded(4096).await.unwrap();
        let mut cut_decoder =
            gateway_platform::codex_oauth::ResponsesUpstreamEventDecoder::for_codex("siwc-test");
        decode_sse_body(&cut_body, &mut cut_decoder);
        assert!(
            !cut_decoder.has_emitted_stop(),
            "fake disconnect lacked completion"
        );

        let mut limited = client
            .dispatch_siwc_http_at(
                endpoint,
                &proxy_url,
                credential,
                "gpt-6.3-astra".to_owned(),
                Bytes::from_static(
                    br#"{"model":"gpt-6.3-astra","input":[],"store":false,"stream":true}"#,
                ),
                Duration::from_secs(2),
                Duration::from_secs(2),
            )
            .await
            .unwrap();
        assert_eq!(limited.status, StatusCode::TOO_MANY_REQUESTS);
        let limited_body = limited.body.collect_bounded(4096).await.unwrap();
        assert!(
            limited_body
                .windows(b"subscription_sharing_usage_limit_exceeded".len())
                .any(|window| window == b"subscription_sharing_usage_limit_exceeded")
        );

        let captured = captured.lock().unwrap().clone();
        assert_eq!(captured.len(), 4);
        for (uri, authorization, body) in &captured {
            assert!(uri.ends_with("/v1/responses"));
            assert_eq!(authorization, "Bearer fixture-access-credential");
            let body: Value = serde_json::from_slice(body).unwrap();
            assert_eq!(body["store"], false);
        }
        let first_body: Value = serde_json::from_slice(&captured[0].2).unwrap();
        assert_eq!(first_body["tools"][0]["type"], "function");
        assert_eq!(first_body["stream"], true);
        let second_body: Value = serde_json::from_slice(&captured[1].2).unwrap();
        assert_eq!(second_body["stream"], true);
        server.abort();
    }

    #[tokio::test]
    async fn siwc_http_requires_a_proxy_before_any_request() {
        let result = ApiDirectClient::default()
            .dispatch_siwc_http(
                "",
                "fixture-access-credential",
                "gpt-6.3-astra".to_owned(),
                Bytes::from_static(br#"{"model":"gpt-6.3-astra"}"#),
                Duration::from_secs(1),
                Duration::from_secs(1),
            )
            .await;
        match result {
            Err(error) => assert_eq!(error.kind, UpstreamTransportKind::Proxy),
            Ok(_) => panic!("SIWC must reject a request without the slot proxy"),
        }
    }

    #[tokio::test]
    async fn claude_native_boundary_gzip_members_and_integrity() {
        use std::io::Write;

        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let plain = vec![b'x'; 80 * 1024];
        encoder.write_all(&plain).unwrap();
        let member = encoder.finish().unwrap();
        let mut corrupt = member.clone();
        let crc = corrupt.len() - 8;
        corrupt[crc] ^= 1;
        for (wire, valid) in [
            ([member.as_slice(), member.as_slice()].concat(), true),
            (member[..member.len() - 1].to_vec(), false),
            (corrupt, false),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert("content-encoding", HeaderValue::from_static("gzip"));
            headers.insert("content-length", wire.len().into());
            let mut response = ApiDirectResponse {
                status: StatusCode::OK,
                headers,
                body: ApiDirectBodyStream {
                    inner: Box::pin(futures_util::stream::iter(
                        wire.into_iter().map(|b| Ok(Bytes::from(vec![b]))),
                    )),
                    idle_timeout: Duration::ZERO,
                    finished: false,
                    gzip: None,
                },
                upstream_url: String::new(),
                upstream_model: String::new(),
                selected_key_id: None,
            };
            response.decode_caller_gzip();
            assert!(response.headers.is_empty());
            let mut received = Vec::new();
            let mut failed = false;
            while let Some(next) = response.body.next_chunk().await {
                match next {
                    Ok(chunk) => {
                        assert!(chunk.len() <= 32 * 1024);
                        received.extend_from_slice(&chunk);
                    }
                    Err(err) => {
                        assert_eq!(err.kind, UpstreamTransportKind::InvalidResponse);
                        failed = true;
                    }
                }
            }
            assert_eq!(failed, !valid);
            if valid {
                assert_eq!(received.len(), plain.len() * 2);
                assert!(received.iter().all(|b| *b == b'x'));
            }
        }
    }

    #[tokio::test]
    async fn only_direct_refused_connect_is_eligible() {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .build()
            .unwrap();
        let err = client
            .post(format!("http://{}/", socket.local_addr().unwrap()))
            .send()
            .await
            .unwrap_err();
        assert!(retryable_connect(&err, true));
        assert!(!retryable_connect(&err, false));
    }

    #[tokio::test]
    async fn lost_response_after_post_is_never_replayed() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut sent = Vec::new();
            while !sent.ends_with(b"payload") {
                let mut chunk = [0; 512];
                let n = socket.read(&mut chunk).await.unwrap();
                assert!(n > 0);
                sent.extend_from_slice(&chunk[..n]);
            }
            drop(socket);
            assert!(
                tokio::time::timeout(Duration::from_millis(250), listener.accept())
                    .await
                    .is_err()
            );
        });
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .build()
            .unwrap();
        let error = tokio::time::timeout(
            Duration::from_secs(3),
            send_direct(client.post(format!("http://{addr}/")).body("payload"), true),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert!(!error.is_connect());
        assert!(!retryable_connect(&error, true));
        assert_eq!(
            classify_reqwest_error(&error).kind,
            UpstreamTransportKind::StreamReset
        );
        server.await.unwrap();
    }

    #[test]
    fn sub_key_round_robin_skips_disabled_and_cooling_and_honors_disable_cooling() {
        let now = 1_700_000_000_000u64;
        let mut ep = ApiEndpointRecord {
            id: CompactString::const_new("ep-1"),
            node_key: NodeKey::from("api_endpoint:ep-1"),
            base_url: "https://api.example.com".to_owned(),
            api_key: "sk-legacy-unused".to_owned(),
            protocol: CompactString::const_new("openai_chat"),
            enabled: true,
            api_key_entries: vec![
                ApiEndpointKeyRecord {
                    id: CompactString::const_new("k1"),
                    api_key: "sk-1".to_owned(),
                    proxy_url: None,
                    disabled: true,
                    cooldown_until_ms: None,
                    proxy_unavailable: None,
                },
                ApiEndpointKeyRecord {
                    id: CompactString::const_new("k2"),
                    api_key: "sk-2".to_owned(),
                    proxy_url: Some("http://127.0.0.1:8888".to_owned()),
                    disabled: false,
                    cooldown_until_ms: Some(now + 60_000),
                    proxy_unavailable: None,
                },
                ApiEndpointKeyRecord {
                    id: CompactString::const_new("k3"),
                    api_key: "sk-3".to_owned(),
                    proxy_url: None,
                    disabled: false,
                    cooldown_until_ms: None,
                    proxy_unavailable: None,
                },
            ],
            ..ApiEndpointRecord::default()
        };

        let client = ApiDirectClient::default();
        let excluded = HashSet::new();
        let first = client.select_sub_key(&ep, &excluded, now).unwrap();
        assert_eq!(first.key_id.as_deref(), Some("k3"));
        assert_eq!(first.api_key, "sk-3");

        // When disable_cooling = true, k2 is also eligible and rotates with k3 (k1 still skipped).
        ep.disable_cooling = true;
        let a = client.select_sub_key(&ep, &excluded, now).unwrap();
        let b = client.select_sub_key(&ep, &excluded, now).unwrap();
        assert_ne!(a.key_id, b.key_id);
        assert!(matches!(a.key_id.as_deref(), Some("k2") | Some("k3")));
        assert!(matches!(b.key_id.as_deref(), Some("k2") | Some("k3")));

        // When api_key_entries is non-empty and none are ready, NEVER fall back to legacy api_key.
        ep.disable_cooling = false;
        ep.api_key_entries[2].cooldown_until_ms = Some(now + 30_000);
        assert!(client.select_sub_key(&ep, &excluded, now).is_none());

        let tel = client.build_endpoint_telemetry_update(&ep, now);
        assert_eq!(tel.schedulable, Some(false));
        assert_eq!(
            tel.unschedulable_reason,
            Some(Some(CompactString::const_new("no_ready_api_key")))
        );
        assert_eq!(
            tel.temp_unschedulable_reason,
            Some(Some(CompactString::const_new("all_api_keys_cooling")))
        );
        assert_eq!(tel.temp_unschedulable_until_ms, Some(Some(now + 30_000)));
    }

    #[test]
    fn sub_key_without_a_proxy_never_borrows_the_endpoint_proxy() {
        let key = |id: &'static str, proxy: Option<&str>| ApiEndpointKeyRecord {
            id: CompactString::const_new(id),
            api_key: format!("sk-{id}"),
            proxy_url: proxy.map(str::to_owned),
            ..ApiEndpointKeyRecord::default()
        };
        let mut ep = ApiEndpointRecord {
            id: CompactString::const_new("ep-exit"),
            enabled: true,
            proxy_url: Some("http://127.0.0.1:8001".to_owned()),
            api_key_entries: vec![key("a", Some("http://127.0.0.1:8001")), key("direct", None)],
            ..ApiEndpointRecord::default()
        };
        let client = ApiDirectClient::default();
        let ready = client.ready_sub_keys(&ep, &HashSet::new(), 1);
        assert_eq!(ready[1].key_id.as_deref(), Some("direct"));
        assert_eq!(ready[1].proxy_url, None);
        assert_eq!(
            resolve_effective_endpoint_for_sub_key(&ep, &ready[1]).proxy_url,
            None
        );

        // A key whose proxy is gone is skipped; the others keep serving.
        ep.api_key_entries[0].proxy_unavailable = Some(gateway_store::ProxyUnavailable::Deleted);
        let ready = client.ready_sub_keys(&ep, &HashSet::new(), 1);
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].key_id.as_deref(), Some("direct"));
    }

    #[tokio::test]
    async fn sub_key_cooldown_marks_401_403_429_and_skips_refusal_403() {
        let now = 1_700_000_000_000u64;
        let ep = ApiEndpointRecord {
            id: CompactString::const_new("ep-cool"),
            node_key: NodeKey::from("api_endpoint:ep-cool"),
            enabled: true,
            api_key_entries: vec![ApiEndpointKeyRecord {
                id: CompactString::const_new("k1"),
                api_key: "sk-1".to_owned(),
                ..ApiEndpointKeyRecord::default()
            }],
            ..ApiEndpointRecord::default()
        };
        let client = ApiDirectClient::default();

        // Refusal 403 does NOT cool the key.
        assert_eq!(
            client
                .mark_sub_key_cooldown(
                    &ep,
                    Some("k1"),
                    StatusCode::FORBIDDEN,
                    None,
                    Some(r#"{"error":{"code":"content_policy_violation"}}"#),
                    now,
                )
                .await,
            None
        );

        // Non-refusal 403 cools for 60s default.
        assert_eq!(
            client
                .mark_sub_key_cooldown(
                    &ep,
                    Some("k1"),
                    StatusCode::FORBIDDEN,
                    None,
                    Some(r#"{"error":{"message":"invalid api key"}}"#),
                    now,
                )
                .await,
            Some(now + 60_000)
        );

        // 429 honors retry_after_sec.
        assert_eq!(
            client
                .mark_sub_key_cooldown(
                    &ep,
                    Some("k1"),
                    StatusCode::TOO_MANY_REQUESTS,
                    Some(15),
                    None,
                    now,
                )
                .await,
            Some(now + 15_000)
        );
        let dp_tel = client.build_dataplane_endpoint_telemetry_update(&ep, now);
        assert_eq!(dp_tel.schedulable, Some(true));
        assert_eq!(dp_tel.unschedulable_reason, Some(None));
        assert_eq!(dp_tel.temp_unschedulable_until_ms, Some(Some(now + 15_000)));
        assert_eq!(
            dp_tel.temp_unschedulable_reason,
            Some(Some(CompactString::const_new("all_api_keys_cooling")))
        );
        assert!(
            client
                .select_sub_key(&ep, &HashSet::new(), now + 1_000)
                .is_none()
        );
        assert!(
            client
                .select_sub_key(&ep, &HashSet::new(), now + 15_000)
                .is_some()
        );
    }

    #[test]
    fn prefix_strip_and_model_alias_pool_rotation() {
        let mut model_aliases = BTreeMap::new();
        model_aliases.insert(
            "claude-sonnet-4-6".to_owned(),
            vec![
                "upstream-sonnet-a".to_owned(),
                "upstream-sonnet-b".to_owned(),
            ],
        );
        let ep = ApiEndpointRecord {
            id: CompactString::const_new("ep-alias"),
            prefix: Some("team".to_owned()),
            model_aliases,
            ..ApiEndpointRecord::default()
        };
        let client = ApiDirectClient::default();
        assert_eq!(
            client.select_upstream_model(&ep, "TEAM/claude-sonnet-4-6"),
            "upstream-sonnet-a"
        );
        assert_eq!(
            client.select_upstream_model(&ep, "team/claude-sonnet-4-6"),
            "upstream-sonnet-b"
        );
        assert_eq!(
            client.select_upstream_model(&ep, "team/unmapped-model"),
            "unmapped-model"
        );
    }

    #[tokio::test]
    async fn dispatch_typed_http_rotates_sub_keys_after_401_cooldown() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for idx in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req_str = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                let (status_line, body) = if idx == 0 {
                    assert!(req_str.contains("authorization: bearer sk-bad"));
                    ("HTTP/1.1 401 Unauthorized", r#"{"error":"bad key"}"#)
                } else {
                    assert!(req_str.contains("authorization: bearer sk-good"));
                    ("HTTP/1.1 200 OK", r#"{"id":"ok"}"#)
                };
                let resp = format!(
                    "{status_line}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let ep = ApiEndpointRecord {
            id: CompactString::const_new("ep-http"),
            node_key: NodeKey::from("api_endpoint:ep-http"),
            base_url: format!("http://{addr}"),
            protocol: CompactString::const_new("openai_chat"),
            enabled: true,
            api_key_entries: vec![
                ApiEndpointKeyRecord {
                    id: CompactString::const_new("k1"),
                    api_key: "sk-bad".to_owned(),
                    ..ApiEndpointKeyRecord::default()
                },
                ApiEndpointKeyRecord {
                    id: CompactString::const_new("k2"),
                    api_key: "sk-good".to_owned(),
                    ..ApiEndpointKeyRecord::default()
                },
            ],
            ..ApiEndpointRecord::default()
        };

        let client = ApiDirectClient::default();
        let mut excluded = HashSet::new();
        let first = client
            .dispatch_typed_http_with_sub_key(
                &ep,
                "/v1/chat/completions",
                "gpt-5.4".to_owned(),
                Bytes::from_static(br#"{"model":"gpt-5.4"}"#),
                HeaderMap::new(),
                UpstreamTlsMode::Default,
                Duration::from_secs(5),
                Duration::from_secs(5),
                &excluded,
            )
            .await
            .unwrap();
        assert_eq!(first.status, StatusCode::UNAUTHORIZED);
        assert_eq!(first.selected_key_id.as_deref(), Some("k1"));
        client
            .mark_sub_key_cooldown(
                &ep,
                first.selected_key_id.as_deref(),
                first.status,
                None,
                None,
                ApiDirectClient::now_ms(),
            )
            .await;
        excluded.insert("k1".to_owned());

        let second = client
            .dispatch_typed_http_with_sub_key(
                &ep,
                "/v1/chat/completions",
                "gpt-5.4".to_owned(),
                Bytes::from_static(br#"{"model":"gpt-5.4"}"#),
                HeaderMap::new(),
                UpstreamTlsMode::Default,
                Duration::from_secs(5),
                Duration::from_secs(5),
                &excluded,
            )
            .await
            .unwrap();
        assert_eq!(second.status, StatusCode::OK);
        assert_eq!(second.selected_key_id.as_deref(), Some("k2"));
        server.await.unwrap();
    }

    #[test]
    fn strip_model_prefix_handles_multibyte_utf8_without_panicking() {
        // `needle = "openrouter/"` (len = 11), while `'型'` spans bytes 9..12 in `"测试模型名称"`.
        assert_eq!(
            strip_model_prefix("测试模型名称", Some("openrouter")),
            "测试模型名称"
        );
        assert_eq!(
            strip_model_prefix("OpenRouter/gpt-5.4", Some("openrouter")),
            "gpt-5.4"
        );
    }

    #[test]
    fn pool_key_normalizes_socks5_to_socks5h_for_remote_dns() {
        let lower = PoolKey::normalize(
            Some("  socks5://user:pass@127.0.0.1:1080  "),
            UpstreamTlsMode::Default,
        );
        let upper = PoolKey::normalize(
            Some("SOCKS5://user:pass@127.0.0.1:1080"),
            UpstreamTlsMode::Default,
        );
        let remote_dns = PoolKey::normalize(
            Some("socks5h://user:pass@127.0.0.1:1080"),
            UpstreamTlsMode::Default,
        );
        assert_eq!(lower.proxy_url, "socks5h://user:pass@127.0.0.1:1080");
        assert_eq!(upper, lower);
        assert_eq!(remote_dns, lower);

        assert_eq!(
            PoolKey::normalize(Some("http://127.0.0.1:8080"), UpstreamTlsMode::Default).proxy_url,
            "http://127.0.0.1:8080"
        );
        assert_eq!(
            PoolKey::normalize(Some("DIRECT"), UpstreamTlsMode::Default).proxy_url,
            ""
        );
        assert_eq!(
            PoolKey::normalize(None, UpstreamTlsMode::Default).proxy_url,
            ""
        );

        // Pooling deduplicates socks5:// and socks5h:// onto one reqwest client.
        let client = ApiDirectClient::default();
        client
            .client_for_proxy(Some("socks5://user:pass@127.0.0.1:1080"))
            .expect("socks5 proxy client builds");
        client
            .client_for_proxy(Some("socks5h://user:pass@127.0.0.1:1080"))
            .expect("socks5h proxy client reuses pool entry");
        assert_eq!(client.clients.len(), 1);

        // Credential partitioning keeps HTTP/2 connections isolated across distinct accounts/sub-keys.
        client
            .client_for_proxy_with_tls_and_partition(
                Some("socks5://user:pass@127.0.0.1:1080"),
                UpstreamTlsMode::Default,
                Some("ep-a:key-1"),
            )
            .expect("partition A client builds");
        client
            .client_for_proxy_with_tls_and_partition(
                Some("socks5://user:pass@127.0.0.1:1080"),
                UpstreamTlsMode::Default,
                Some("ep-a:key-2"),
            )
            .expect("partition B client builds");
        assert_eq!(client.clients.len(), 3);
    }
}
