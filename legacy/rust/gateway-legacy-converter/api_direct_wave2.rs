//! ARCHIVED — NOT COMPILED. Wave-2 Anthropic-only DOM direct-dispatch pipeline retired from
//! `crates/gateway/gateway-upstream/src/api_direct.rs` (baseline `origin/dev` `e0c1f9774`).
//! Active traffic uses `ApiDirectClient::dispatch_typed_http*` + `gateway_platform::api_direct::*Builder`.
//! See `README.md` in this directory.

use crate::error::{GatewayError, UpstreamStreamError, UpstreamTransportKind};
use bytes::Bytes;
use gateway_proto::{
    ClaudeCodeSpec, FORBIDDEN_INBOUND_FORWARD_HEADERS, current_spec,
    extract_ordered_official_response_headers, is_allowed_inbound_forward_header,
    order_headers_by_wire_order,
};
use gateway_store::ApiEndpointRecord;
use http::header::{AUTHORIZATION, CONTENT_TYPE};
use http::{HeaderMap, HeaderName, HeaderValue};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::time::Duration;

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

impl ApiDirectClient {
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
