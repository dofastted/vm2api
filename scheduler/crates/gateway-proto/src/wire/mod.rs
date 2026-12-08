//! Wire-layer traits (`InboundParser`, `ClientStreamEncoder`, `ClientResponseRenderer`)
//! and isolated protocol submodules so parallel protocol authors edit independent files.

pub mod anthropic;
pub mod error_localize;
pub mod gemini;
pub mod openai_chat;
pub mod openai_responses;

use bytes::{Bytes, BytesMut};
use gateway_ir::{
    CollectedFlatResponse, FlatStreamEvent, IrError, NormalizedFlatRequest, RoutingFacts,
    WireProtocol,
};
use http::{HeaderMap, StatusCode};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum WireError {
    #[error("invalid JSON wire payload: {0}")]
    InvalidJson(#[from] serde_json::Error),
    #[error("invalid wire request: {0}")]
    InvalidRequest(String),
    #[error("IR invariant error: {0}")]
    Ir(#[from] IrError),
    #[error("malformed wire stream: {0}")]
    MalformedStream(String),
    #[error("wire adapter not yet implemented: {0}")]
    Unimplemented(&'static str),
}

/// Rendered non-streaming HTTP response ready to write back to the caller.
#[derive(Clone, Debug)]
pub struct RenderedClientResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl RenderedClientResponse {
    pub fn json(status: StatusCode, body: Bytes) -> Self {
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json; charset=utf-8"),
        );
        Self {
            status,
            headers,
            body,
        }
    }
}

/// Step 1 & Step 2 inbound wire parser (1 implementation per client wire protocol).
pub trait InboundParser: Send + Sync {
    fn wire_protocol(&self) -> WireProtocol;

    /// Lightweight Step 1 routing & risk extraction (bounded `tail_text_8kb` <= 8192B, C4).
    fn extract_facts(&self, raw: &[u8], headers: &HeaderMap) -> Result<RoutingFacts, WireError>;

    /// Parses raw wire bytes into a `NormalizedFlatRequest` prior to `after_parse()`.
    fn parse(&self, raw: &[u8], headers: &HeaderMap) -> Result<NormalizedFlatRequest, WireError>;

    /// Canonical entrypoint: parses raw wire bytes and enforces all 5 `after_parse()` invariants.
    fn parse_normalized(
        &self,
        raw: &[u8],
        headers: &HeaderMap,
    ) -> Result<NormalizedFlatRequest, WireError> {
        let mut req = self.parse(raw, headers)?;
        req.after_parse();
        Ok(req)
    }
}

/// Step 5 streaming SSE/chunk encoder (converts canonical `FlatStreamEvent` into client wire frames).
pub trait ClientStreamEncoder: Send {
    fn wire_protocol(&self) -> WireProtocol;

    fn content_type(&self) -> &'static str {
        "text/event-stream; charset=utf-8"
    }

    fn set_service_tier(&mut self, _tier: Option<compact_str::CompactString>) {}

    fn set_usage_iterations(&mut self, _iterations: Option<Vec<serde_json::Value>>) {}

    fn encode(&mut self, ev: FlatStreamEvent, out: &mut BytesMut) -> Result<(), WireError>;

    fn finish(&mut self, out: &mut BytesMut) -> Result<(), WireError>;

    fn keepalive(&mut self, out: &mut BytesMut);
}

/// Step 5 non-streaming response renderer (consumes `CollectedFlatResponse` produced by
/// `FlatResultCollector` so `stream=false` shares 100% of stream normalization invariants).
pub trait ClientResponseRenderer: Send + Sync {
    fn wire_protocol(&self) -> WireProtocol;

    fn render(&self, response: &CollectedFlatResponse)
    -> Result<RenderedClientResponse, WireError>;
}
