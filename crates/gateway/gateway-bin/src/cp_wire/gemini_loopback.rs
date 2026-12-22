//! Gemini panel test-chat in-process loopback (`InProcessGeminiLoopback`), ported from
//! `vm2d/src/wire/gemini_loopback.rs` onto `kin-gateway`'s own internal dataplane Axum router
//! and `vm2_catalog::gemini_policy::policy::ModelPolicy` (zero `vm2-gemini` dependency).
//!
//! Every Gemini panel test run (`POST /api/panel/gemini/environments/:id/test-chat`) POSTs
//! `/v1beta/models/<model>:streamGenerateContent?alt=sse` with the master key and `x-kin-pin-vm` /
//! `x-kin-vm` straight into `kin-gateway`'s internal Axum router (`oneshot`). The response body is
//! streamed frame-by-frame into [`LoopbackResponse::chunks`] so `vm2_gemini_admin::testchat`
//! parses SSE incrementally and dropping the receiver cancels the turn.

use axum::Router;
use axum::body::Body;
use http_body_util::BodyExt as _;
use std::sync::{Arc, OnceLock};
use tower::ServiceExt as _;
use vm2_catalog::gemini_policy::{js, policy::ModelPolicy};
use vm2_gemini_admin::testchat::{LoopbackPost, LoopbackResponse, LoopbackTarget};

/// `resolveSelfLoopbackBaseUrl(cfg)`: wildcard or empty `HOST` → `127.0.0.1`, IPv6 in brackets.
pub fn self_loopback_base_url(listen_host: &str, listen_port: u16) -> String {
    let port = listen_port.to_string();
    let host = js::trim(listen_host);
    if host.is_empty() || matches!(host.to_lowercase().as_str(), "0.0.0.0" | "::" | "[::]") {
        return format!("http://127.0.0.1:{port}");
    }
    if host.contains(':') && !host.starts_with('[') {
        return format!("http://[{host}]:{port}");
    }
    format!("http://{host}:{port}")
}

/// `resolveTestChatLoopback()`: `None` without a master key (the route answers 503
/// `gemini_loopback_unavailable`, matching Node when `cfg.api_key` is empty).
pub fn loopback_target(
    listen_host: &str,
    listen_port: u16,
    api_key: Option<&str>,
) -> Option<LoopbackTarget> {
    let api_key = js::trim(api_key.unwrap_or("")).to_owned();
    let base_url = self_loopback_base_url(listen_host, listen_port)
        .trim()
        .trim_end_matches('/')
        .to_owned();
    (!api_key.is_empty() && !base_url.is_empty()).then_some(LoopbackTarget { base_url, api_key })
}

/// Live Gemini model policy (`PolicyStore::gemini`).
pub type LivePolicy = Arc<vm2_catalog::Live<ModelPolicy>>;

/// In-process Gemini loopback over `kin-gateway`'s internal dataplane Axum router and live
/// `vm2_catalog::gemini_policy::policy::ModelPolicy`.
#[derive(Default)]
pub struct InProcessGeminiLoopback {
    pub router: OnceLock<Router>,
    pub policy: OnceLock<LivePolicy>,
}

impl InProcessGeminiLoopback {
    pub fn bind(&self, router: Router, policy: LivePolicy) {
        let _ = self.router.set(router);
        let _ = self.policy.set(policy);
    }

    /// Current Gemini model policy snapshot (seed before [`Self::bind`]).
    pub fn policy(&self) -> Arc<ModelPolicy> {
        match self.policy.get() {
            Some(p) => p.load(),
            None => Arc::new(ModelPolicy::seed()),
        }
    }
}

type Chunk = Result<Vec<u8>, String>;

#[async_trait::async_trait]
impl LoopbackPost for InProcessGeminiLoopback {
    async fn post(
        &self,
        url: &str,
        headers: Vec<(String, String)>,
        body: String,
    ) -> Result<LoopbackResponse, String> {
        let Some(router) = self.router.get().cloned() else {
            return Err("connect ECONNREFUSED (gateway not ready)".into());
        };
        let target = url::Url::parse(url).map_err(|e| format!("Invalid URL: {e}"))?;
        if target.scheme() != "http" {
            return Err("loopback requires http".into());
        }
        let raw_path = match target.query() {
            Some(q) => format!("{}?{q}", target.path()),
            None => target.path().to_owned(),
        };
        let mut map = http::HeaderMap::new();
        for (k, v) in &headers {
            if let (Ok(n), Ok(v)) = (
                http::HeaderName::from_bytes(k.as_bytes()),
                http::HeaderValue::from_str(v),
            ) {
                map.append(n, v);
            }
        }
        if let Ok(v) = http::HeaderValue::from_str(&body.len().to_string()) {
            map.insert(http::header::CONTENT_LENGTH, v);
        }
        map.insert(
            http::header::CONNECTION,
            http::HeaderValue::from_static("close"),
        );
        if let Some(h) = target.host_str() {
            let host = match target.port() {
                Some(p) => format!("{h}:{p}"),
                None => h.to_owned(),
            };
            if let Ok(v) = http::HeaderValue::from_str(&host) {
                map.insert(http::header::HOST, v);
            }
        }
        let mut builder = axum::http::Request::builder()
            .method("POST")
            .uri(raw_path.as_str());
        if let Some(h) = builder.headers_mut() {
            *h = map;
        }
        let mut request = builder
            .body(Body::from(body))
            .map_err(|e| format!("invalid request: {e}"))?;
        request
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                0,
            ))));
        // Spawn onto a fresh Tokio task so the inner dataplane Router::oneshot call does not nest
        // its stack frame on top of the caller's stack.
        // Dropping a JoinSet aborts the inner request on cancellation or demotion.
        let mut request_task = tokio::task::JoinSet::new();
        request_task.spawn(gateway_upstream::GEMINI_MODEL_TEST.scope(
            Default::default(),
            async move {
                let response = match router.oneshot(request).await {
                    Ok(resp) => resp,
                    Err(infallible) => match infallible {},
                };
                (
                    response,
                    gateway_upstream::GEMINI_MODEL_TEST.with(|result| result.take()),
                )
            },
        ));
        let (resp, evidence) = request_task
            .join_next()
            .await
            .ok_or_else(|| "loopback task missing".to_owned())?
            .map_err(|e| format!("loopback task failed: {e}"))?;
        let status = i64::from(resp.status().as_u16());
        let content_type = resp
            .headers()
            .get(http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let (tx, rx) = tokio::sync::mpsc::channel::<Chunk>(64);
        let mut stream = resp.into_body();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = tx.closed() => return,
                    frame = stream.frame() => match frame {
                        None => return,
                        Some(Err(e)) => {
                            let _ = tx.send(Err(e.to_string())).await;
                            return;
                        }
                        Some(Ok(f)) => {
                            if let Ok(data) = f.into_data() {
                                if !data.is_empty() && tx.send(Ok(data.to_vec())).await.is_err() {
                                    return;
                                }
                            }
                        }
                    },
                }
            }
        });
        Ok(LoopbackResponse {
            evidence,
            status,
            content_type,
            chunks: rx,
        })
    }
}
