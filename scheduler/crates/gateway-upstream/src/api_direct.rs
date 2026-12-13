use crate::error::{GatewayError, UpstreamStreamError, UpstreamTransportKind};
use bytes::Bytes;
use compact_str::CompactString;
use dashmap::DashMap;
use futures_util::StreamExt;
use gateway_proto::{
    ClaudeCodeSpec, FORBIDDEN_INBOUND_FORWARD_HEADERS, SpecRegistry, current_spec,
    extract_ordered_official_response_headers, global_spec_registry,
    is_allowed_inbound_forward_header, order_headers_by_wire_order,
};
use gateway_store::{ApiEndpointKeyRecord, ApiEndpointRecord, RuntimeViewStore};
use http::header::{AUTHORIZATION, CONTENT_TYPE};
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use reqwest::redirect::Policy;
use scheduler_core::SchedulerEngine;
use scheduler_proto::{NodeKey, NodeTelemetryUpdate, TelemetryBatchRequest, TelemetrySource};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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
    partition: String,
}

impl PoolKey {
    #[cfg_attr(not(test), allow(dead_code))]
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
    pub(crate) fn from_reqwest_response(resp: reqwest::Response, idle_timeout: Duration) -> Self {
        Self {
            inner: Box::pin(resp.bytes_stream()),
            idle_timeout,
            finished: false,
        }
    }

    pub fn from_bytes(bytes: Bytes) -> Self {
        let stream: BoxedReqwestStream =
            Box::pin(futures_util::stream::once(async move { Ok(bytes) }));
        Self {
            inner: stream,
            idle_timeout: Duration::ZERO,
            finished: false,
        }
    }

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
    pub selected_key_id: Option<String>,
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
        }
    }

    pub fn with_pool_max_idle(connect_timeout: Duration, pool_max_idle_per_host: usize) -> Self {
        Self {
            clients: DashMap::new(),
            connect_timeout,
            pool_max_idle_per_host,
            spec_registry: Arc::clone(global_spec_registry()),
            sub_key_cursors: DashMap::new(),
            sub_key_cooldowns: DashMap::new(),
            model_cursors: DashMap::new(),
            runtime_view: None,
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

    pub fn now_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    pub fn sub_key_cooldown_until(&self, key_id: &str) -> Option<u64> {
        self.sub_key_cooldowns.get(key_id).map(|v| *v)
    }

    pub fn clear_sub_key_cooldown(&self, key_id: &str) {
        self.sub_key_cooldowns.remove(key_id);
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
                proxy_url: k.proxy_url.clone().or_else(|| endpoint.proxy_url.clone()),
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

    pub fn count_ready_sub_keys(
        &self,
        endpoint: &ApiEndpointRecord,
        excluded_key_ids: &HashSet<String>,
        now_ms: u64,
    ) -> usize {
        self.ready_sub_keys(endpoint, excluded_key_ids, now_ms)
            .len()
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
        self.dispatch_anthropic_with_sub_key(endpoint, req, sticky_rejected_betas, &HashSet::new())
            .await
    }

    /// Forward an Anthropic `/v1/messages` request selecting the next healthy sub-key not in `excluded_key_ids`.
    pub async fn dispatch_anthropic_with_sub_key(
        &self,
        endpoint: &ApiEndpointRecord,
        req: &ApiDirectRequest,
        sticky_rejected_betas: &[String],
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
        self.dispatch_anthropic_with_selected_key(endpoint, req, sticky_rejected_betas, &selected)
            .await
    }

    /// Forward an Anthropic `/v1/messages` request using an explicit caller-selected [`SelectedSubKey`].
    pub async fn dispatch_anthropic_with_selected_key(
        &self,
        endpoint: &ApiEndpointRecord,
        req: &ApiDirectRequest,
        sticky_rejected_betas: &[String],
        selected: &SelectedSubKey,
    ) -> Result<ApiDirectResponse, UpstreamStreamError> {
        let effective_ep = resolve_effective_endpoint_for_sub_key(endpoint, selected);
        let partition = credential_partition_key(endpoint, selected);
        let client = self
            .client_for_proxy_with_tls_and_partition(
                effective_ep.proxy_url.as_deref(),
                req.tls_mode,
                Some(&partition),
            )
            .map_err(|e| UpstreamStreamError::new(UpstreamTransportKind::Proxy, e.to_string()))?;

        let spec = self.spec_registry.spec();
        let url = messages_url(&effective_ep.base_url);
        let resolved_model = self.select_upstream_model(&effective_ep, &req.model);
        let (body_bytes, upstream_model) =
            prepare_anthropic_body(&effective_ep, req, Some(&resolved_model))?;
        let headers = build_anthropic_upstream_headers_with_spec(
            &effective_ep,
            req,
            &spec,
            sticky_rejected_betas,
        );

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
            selected_key_id: selected.key_id.clone(),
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
    cloned.proxy_url = selected
        .proxy_url
        .clone()
        .or_else(|| endpoint.proxy_url.clone());
    cloned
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
    if key.disabled {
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
            if k.disabled {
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
    resolved_upstream_model: Option<&str>,
) -> Result<(Bytes, String), UpstreamStreamError> {
    let upstream_model = resolved_upstream_model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            resolve_upstream_pool(endpoint, &req.model)
                .into_iter()
                .next()
                .unwrap_or_else(|| strip_model_prefix(&req.model, endpoint.prefix.as_deref()))
        });

    let needs_model_rewrite = upstream_model != req.model.as_str();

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

#[cfg(test)]
mod tests {
    use super::*;
    use compact_str::CompactString;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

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
                },
                ApiEndpointKeyRecord {
                    id: CompactString::const_new("k2"),
                    api_key: "sk-2".to_owned(),
                    proxy_url: Some("http://127.0.0.1:8888".to_owned()),
                    disabled: false,
                    cooldown_until_ms: Some(now + 60_000),
                },
                ApiEndpointKeyRecord {
                    id: CompactString::const_new("k3"),
                    api_key: "sk-3".to_owned(),
                    proxy_url: None,
                    disabled: false,
                    cooldown_until_ms: None,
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
