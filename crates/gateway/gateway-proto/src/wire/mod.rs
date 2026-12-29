//! Wire-layer traits (`InboundParser`, `ClientStreamEncoder`, `ClientResponseRenderer`)
//! and isolated protocol submodules so parallel protocol authors edit independent files.

pub mod anthropic;
pub mod error_localize;
pub mod gemini;
pub mod openai_chat;
pub mod openai_responses;

use bytes::{Bytes, BytesMut};
use gateway_ir::{
    CollectedFlatResponse, FlatBlock, FlatMedia, FlatStreamEvent, IrError, MediaKind, MediaSource,
    NormalizedFlatRequest, RoutingFacts, WireProtocol,
};
use http::{HeaderMap, StatusCode};
use serde_json::{Map, Value};
use thiserror::Error;
use uuid::Uuid;

/// Clients persist items by ID, even across responses with the same upstream ID.
#[derive(Debug)]
pub struct ResponseIds(Uuid);

impl Default for ResponseIds {
    fn default() -> Self {
        Self(Uuid::new_v4())
    }
}

impl ResponseIds {
    /// Resolve missing IDs before the same event reaches both history and client encoding.
    pub fn resolve(&self, upstream: &str, prefix: &str, index: usize) -> String {
        if upstream.trim().is_empty() {
            return self.synth(prefix, index);
        }
        upstream.to_owned()
    }

    pub fn synth(&self, prefix: &str, index: usize) -> String {
        use crate::crypto_util::{hex_encode_lower, sha256};

        let seed = format!("gw-wire-id:{prefix}:{}:{index}", self.0);
        let digest = sha256(seed.as_bytes());
        format!("{prefix}{}", hex_encode_lower(&digest[..12]))
    }
}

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
        validate_inline_media_references_from_raw(raw)?;
        let mut req = self.parse(raw, headers)?;
        req.after_parse();
        validate_inline_pdf_request(&req)?;
        Ok(req)
    }
}

const INLINE_PDF_ITEM_LIMIT: usize = 20 * 1024 * 1024;
const INLINE_PDF_TURN_LIMIT: usize = 30 * 1024 * 1024;

/// Reject local file references and incomplete resource blocks before a protocol-specific parser
/// can silently ignore them. Inline resource blobs remain data-only and their URI is metadata.
pub(crate) fn validate_inline_media_references_from_raw(raw: &[u8]) -> Result<(), WireError> {
    let value: Value = serde_json::from_slice(raw)?;
    validate_inline_media_references(&value)
}

fn validate_inline_media_references(value: &Value) -> Result<(), WireError> {
    let Some(obj) = value.as_object() else {
        if let Some(items) = value.as_array() {
            for item in items {
                validate_inline_media_references(item)?;
            }
        }
        return Ok(());
    };

    if obj.get("type").and_then(Value::as_str) == Some("resource_link") {
        return Err(WireError::InvalidRequest(
            "unsupported_media_type: resource_link cannot carry inline PDF data".to_owned(),
        ));
    }
    if obj.get("type").and_then(Value::as_str) == Some("resource") {
        let resource = obj
            .get("resource")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                WireError::InvalidRequest(
                    "unsupported_media_type: PDF resource must include a resource object"
                        .to_owned(),
                )
            })?;
        if !resource.contains_key("blob") {
            return Err(WireError::InvalidRequest(
                "unsupported_media_type: inline PDF resource must include blob".to_owned(),
            ));
        }
        if !resource.get("blob").is_some_and(Value::is_string) {
            return Err(WireError::InvalidRequest(
                "unsupported_media_type: inline PDF resource blob must be a string".to_owned(),
            ));
        }
    }

    let declares_pdf_file = |object: &Map<String, Value>| {
        object
            .get("mimeType")
            .or_else(|| object.get("mime_type"))
            .and_then(Value::as_str)
            .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/pdf"))
            || object
                .get("filename")
                .and_then(Value::as_str)
                .is_some_and(|name| name.trim().to_ascii_lowercase().ends_with(".pdf"))
    };
    for (key, child) in obj {
        let local_file_data = match key.as_str() {
            "fileData" => {
                child
                    .as_str()
                    .is_some_and(gateway_ir::is_local_file_reference)
                    || child.as_object().is_some_and(|data| {
                        declares_pdf_file(data)
                            && data
                                .get("fileUri")
                                .or_else(|| data.get("file_uri"))
                                .and_then(Value::as_str)
                                .is_some_and(gateway_ir::is_local_file_reference)
                    })
            }
            "file_data" => {
                child
                    .as_str()
                    .is_some_and(gateway_ir::is_local_file_reference)
                    && (declares_pdf_file(obj) || !obj.contains_key("filename"))
            }
            _ => false,
        };
        if local_file_data {
            return Err(WireError::InvalidRequest(format!(
                "unsupported_media_type: local file reference in `{key}` is not allowed"
            )));
        }
        if key == "file_data"
            && !obj.contains_key("fileData")
            && (declares_pdf_file(obj) || !obj.contains_key("filename"))
            && child
                .as_str()
                .is_some_and(|raw| raw.contains("://") && !raw.trim_start().starts_with("data:"))
        {
            return Err(WireError::InvalidRequest(
                "unsupported_media_type: file_data must be base64 or a data URL".to_owned(),
            ));
        }
        validate_inline_media_references(child)?;
    }
    Ok(())
}

/// Converts an ACP/MCP resource block carrying an inline PDF into the canonical media form.
pub(crate) fn parse_inline_document_resource(
    obj: &Map<String, Value>,
) -> Result<Option<FlatMedia>, WireError> {
    if obj.get("type").and_then(Value::as_str) != Some("resource") {
        return Ok(None);
    }
    let resource = obj
        .get("resource")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            WireError::InvalidRequest(
                "unsupported_media_type: PDF resource must include a resource object".to_owned(),
            )
        })?;
    let mime = resource
        .get("mimeType")
        .or_else(|| resource.get("mime_type"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            WireError::InvalidRequest(
                "unsupported_media_type: inline PDF resource must declare mimeType".to_owned(),
            )
        })?;
    if !mime.eq_ignore_ascii_case("application/pdf") {
        return Err(WireError::InvalidRequest(format!(
            "unsupported_media_type: inline resource MIME `{mime}` is not supported"
        )));
    }
    let blob = resource
        .get("blob")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            WireError::InvalidRequest(
                "unsupported_media_type: inline PDF resource must include blob".to_owned(),
            )
        })?;
    let uri = resource
        .get("uri")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let filename = resource
        .get("filename")
        .or_else(|| obj.get("filename"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            uri.as_deref().and_then(|raw| {
                raw.rsplit('/').next().and_then(|name| {
                    let name = name.split(['?', '#']).next().unwrap_or(name).trim();
                    (!name.is_empty()).then(|| name.to_owned())
                })
            })
        });
    Ok(Some(FlatMedia {
        kind: MediaKind::Document,
        media_type: "application/pdf".into(),
        source: MediaSource::Base64 {
            data: blob.to_owned(),
        },
        detail: None,
        filename,
        context: uri,
        citations: None,
        video_metadata: None,
        media_resolution: None,
    }))
}

fn is_pdf_media(media: &FlatMedia) -> bool {
    media.kind == MediaKind::Document
        && media
            .media_type
            .split(';')
            .next()
            .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/pdf"))
}

fn has_exact_pdf_encrypt_token(bytes: &[u8]) -> bool {
    const TOKEN: &[u8] = b"/Encrypt";
    bytes.windows(TOKEN.len()).enumerate().any(|(idx, window)| {
        window == TOKEN
            && bytes
                .get(idx + TOKEN.len())
                .is_none_or(|next| !is_pdf_name_char(*next))
    })
}

fn is_pdf_name_char(byte: u8) -> bool {
    !matches!(
        byte,
        0 | 9
            | 10
            | 12
            | 13
            | 32
            | b'('
            | b')'
            | b'<'
            | b'>'
            | b'['
            | b']'
            | b'{'
            | b'}'
            | b'/'
            | b'%'
    )
}

/// Validates every inline PDF after protocol parsing, including attachments nested in tool
/// results. The original base64 string is retained for outbound byte identity.
pub fn validate_inline_pdf_request(req: &NormalizedFlatRequest) -> Result<(), WireError> {
    use base64::Engine;

    let mut total = 0usize;
    for item in &req.items {
        let attachments = match &item.block {
            FlatBlock::Media(media) => std::slice::from_ref(media),
            FlatBlock::ToolResult { attachments, .. } => attachments.as_slice(),
            _ => continue,
        };
        for media in attachments {
            if !is_pdf_media(media) {
                continue;
            }
            let MediaSource::Base64 { data } = &media.source else {
                continue;
            };
            if data.is_empty()
                || data.len() % 4 != 0
                || data
                    .bytes()
                    .any(|byte| !matches!(byte, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/' | b'='))
            {
                return Err(WireError::InvalidRequest(
                    "unsupported_media_type: PDF data must be standard base64".to_owned(),
                ));
            }
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(data)
                .map_err(|_| {
                    WireError::InvalidRequest(
                        "unsupported_media_type: PDF data must be standard base64".to_owned(),
                    )
                })?;
            if base64::engine::general_purpose::STANDARD.encode(&decoded) != *data {
                return Err(WireError::InvalidRequest(
                    "unsupported_media_type: PDF data must be canonical standard base64".to_owned(),
                ));
            }
            if decoded.len() > INLINE_PDF_ITEM_LIMIT {
                return Err(WireError::InvalidRequest(
                    "unsupported_media_type: PDF exceeds the 20 MiB per-item limit".to_owned(),
                ));
            }
            total = total.saturating_add(decoded.len());
            if total > INLINE_PDF_TURN_LIMIT {
                return Err(WireError::InvalidRequest(
                    "unsupported_media_type: PDFs exceed the 30 MiB per-turn limit".to_owned(),
                ));
            }
            let mut trimmed = decoded.clone();
            while trimmed.last().is_some_and(u8::is_ascii_whitespace) {
                trimmed.pop();
            }
            if !decoded.starts_with(b"%PDF-") || !trimmed.ends_with(b"%%EOF") {
                return Err(WireError::InvalidRequest(
                    "unsupported_media_type: PDF must have a %PDF- header and %%EOF trailer"
                        .to_owned(),
                ));
            }
            if has_exact_pdf_encrypt_token(&decoded) {
                return Err(WireError::InvalidRequest(
                    "unsupported_media_type: encrypted PDF documents are not supported".to_owned(),
                ));
            }
        }
    }
    Ok(())
}

/// Returns whether a normalized request contains an inline PDF that must use the native path.
pub fn request_has_inline_pdf(req: &NormalizedFlatRequest) -> bool {
    req.items.iter().any(|item| {
        let attachments = match &item.block {
            FlatBlock::Media(media) => std::slice::from_ref(media),
            FlatBlock::ToolResult { attachments, .. } => attachments.as_slice(),
            _ => return false,
        };
        attachments
            .iter()
            .any(|media| is_pdf_media(media) && matches!(&media.source, MediaSource::Base64 { .. }))
    })
}

/// Returns whether any canonical media item is a PDF, including remote and file-ID references.
pub fn request_has_pdf_media(req: &NormalizedFlatRequest) -> bool {
    req.items.iter().any(|item| {
        let attachments = match &item.block {
            FlatBlock::Media(media) => std::slice::from_ref(media),
            FlatBlock::ToolResult { attachments, .. } => attachments.as_slice(),
            _ => return false,
        };
        attachments.iter().any(is_pdf_media)
    })
}

pub fn request_has_non_inline_pdf(req: &NormalizedFlatRequest) -> bool {
    req.items.iter().any(|item| {
        let attachments = match &item.block {
            FlatBlock::Media(media) => std::slice::from_ref(media),
            FlatBlock::ToolResult { attachments, .. } => attachments.as_slice(),
            _ => return false,
        };
        attachments.iter().any(|media| {
            is_pdf_media(media) && !matches!(&media.source, MediaSource::Base64 { .. })
        })
    })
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

/// Zero-alloc fast path when `"extra_body"` is absent; otherwise safely expands `"extra_body"`
/// into a cloned top-level JSON object with precedence `explicit top-level > extra_body > default`.
/// Enforces [`is_reserved_internal_extra_key`] on all expanded keys so callers cannot smuggle
/// internal gateway/policy keys through `extra_body`.
pub(crate) fn merge_extra_body<'a>(
    obj: &'a serde_json::Map<String, serde_json::Value>,
) -> Result<std::borrow::Cow<'a, serde_json::Map<String, serde_json::Value>>, WireError> {
    let Some(eb_val) = obj.get("extra_body") else {
        return Ok(std::borrow::Cow::Borrowed(obj));
    };
    if eb_val.is_null() {
        return Ok(std::borrow::Cow::Borrowed(obj));
    }
    let Some(eb_obj) = eb_val.as_object() else {
        return Err(WireError::InvalidRequest(
            "`extra_body` must be a JSON object".to_owned(),
        ));
    };
    let mut merged = obj.clone();
    merged.remove("extra_body");
    for (k, v) in eb_obj {
        if is_reserved_internal_extra_key(k.as_str()) {
            return Err(WireError::InvalidRequest(format!(
                "reserved internal key `{k}` is not allowed inside `extra_body`"
            )));
        }
        if k == "google" {
            if let Some(g_obj) = v.as_object() {
                for gk in g_obj.keys() {
                    if is_reserved_internal_extra_key(gk.as_str()) {
                        return Err(WireError::InvalidRequest(format!(
                            "reserved internal key `{gk}` is not allowed inside `extra_body.google`"
                        )));
                    }
                }
            }
        }
        let top_present = merged.get(k).is_some_and(|existing| !existing.is_null());
        if !top_present {
            merged.insert(k.clone(), v.clone());
        }
    }
    Ok(std::borrow::Cow::Owned(merged))
}

/// Parses an optional JSON finite `f64` from either a JSON number or a valid numeric string
/// (e.g. `"0.7"`), returning 400 (`WireError::InvalidRequest`) on invalid strings like `"abc"` or `"NaN"`.
pub(crate) fn parse_opt_f64(
    obj: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Result<Option<f64>, WireError> {
    let Some(v) = obj.get(key) else {
        return Ok(None);
    };
    match v {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::Number(n) => n
            .as_f64()
            .filter(|x| x.is_finite())
            .map(Some)
            .ok_or_else(|| WireError::InvalidRequest(format!("`{key}` must be a finite number"))),
        serde_json::Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Err(WireError::InvalidRequest(format!(
                    "`{key}` must be a valid finite number"
                )));
            }
            let parsed = trimmed.parse::<f64>().map_err(|_| {
                WireError::InvalidRequest(format!("`{key}` must be a valid finite number"))
            })?;
            if !parsed.is_finite() {
                return Err(WireError::InvalidRequest(format!(
                    "`{key}` must be a valid finite number"
                )));
            }
            Ok(Some(parsed))
        }
        _ => Err(WireError::InvalidRequest(format!(
            "`{key}` must be a number or numeric string"
        ))),
    }
}

/// Parses an optional non-negative `u32` from a JSON number or numeric string (e.g. `"4096"`).
/// Rejects negative numbers, NaN, and non-numeric strings with 400.
pub(crate) fn parse_opt_u32(
    obj: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Result<Option<u32>, WireError> {
    let Some(v) = obj.get(key) else {
        return Ok(None);
    };
    parse_value_opt_u32(v, key)
}

pub(crate) fn parse_value_opt_u32(
    v: &serde_json::Value,
    key: &str,
) -> Result<Option<u32>, WireError> {
    match v {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                Ok(Some(u.min(u32::MAX as u64) as u32))
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() && f >= 0.0 && f.fract() == 0.0 {
                    Ok(Some((f as u64).min(u32::MAX as u64) as u32))
                } else {
                    Err(WireError::InvalidRequest(format!(
                        "`{key}` must be a non-negative integer"
                    )))
                }
            } else {
                Err(WireError::InvalidRequest(format!(
                    "`{key}` must be a non-negative integer"
                )))
            }
        }
        serde_json::Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Err(WireError::InvalidRequest(format!(
                    "`{key}` must be a non-negative integer"
                )));
            }
            if let Ok(u) = trimmed.parse::<u64>() {
                Ok(Some(u.min(u32::MAX as u64) as u32))
            } else if let Ok(f) = trimmed.parse::<f64>() {
                if f.is_finite() && f >= 0.0 && f.fract() == 0.0 {
                    Ok(Some((f as u64).min(u32::MAX as u64) as u32))
                } else {
                    Err(WireError::InvalidRequest(format!(
                        "`{key}` must be a non-negative integer"
                    )))
                }
            } else {
                Err(WireError::InvalidRequest(format!(
                    "`{key}` must be a non-negative integer"
                )))
            }
        }
        _ => Err(WireError::InvalidRequest(format!(
            "`{key}` must be a non-negative integer"
        ))),
    }
}

/// Parses an optional `i64` from a JSON integer or numeric string.
pub(crate) fn parse_opt_i64(
    obj: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Result<Option<i64>, WireError> {
    let Some(v) = obj.get(key) else {
        return Ok(None);
    };
    match v {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(Some(i))
            } else if let Some(u) = n.as_u64() {
                Ok(Some(u.min(i64::MAX as u64) as i64))
            } else {
                Err(WireError::InvalidRequest(format!(
                    "`{key}` must be an integer"
                )))
            }
        }
        serde_json::Value::String(s) => {
            let trimmed = s.trim();
            trimmed
                .parse::<i64>()
                .map(Some)
                .map_err(|_| WireError::InvalidRequest(format!("`{key}` must be an integer")))
        }
        _ => Err(WireError::InvalidRequest(format!(
            "`{key}` must be an integer"
        ))),
    }
}

/// Parses an Anthropic-style `thinking` JSON object (`enabled`, `adaptive`, `disabled`,
/// `between_tools`, camelCase `budgetTokens`, `display`, `block_binding`).
pub(crate) fn parse_unified_thinking_object(
    th_val: &serde_json::Value,
) -> Result<(gateway_ir::ThinkingMode, Option<compact_str::CompactString>), WireError> {
    let Some(obj) = th_val.as_object() else {
        return Ok((gateway_ir::ThinkingMode::Unspecified, None));
    };
    let ty = obj
        .get("type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let display = obj
        .get("display")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(compact_str::CompactString::from);
    let block_binding = obj
        .get("block_binding")
        .or_else(|| obj.get("blockBinding"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(compact_str::CompactString::from);
    let raw_budget = obj.get("budget_tokens").or_else(|| obj.get("budgetTokens"));
    let budget_tokens = match raw_budget {
        Some(v) => parse_value_opt_u32(v, "thinking.budget_tokens")?,
        None => None,
    };
    let mode = match ty.as_str() {
        "disabled" | "none" | "off" => gateway_ir::ThinkingMode::Disabled,
        "adaptive" => gateway_ir::ThinkingMode::Adaptive { display },
        "between_tools" => gateway_ir::ThinkingMode::BetweenTools {
            budget_tokens,
            display,
        },
        "enabled" => gateway_ir::ThinkingMode::Enabled {
            budget_tokens,
            display,
        },
        "" if budget_tokens.is_some() => {
            if budget_tokens == Some(0) {
                gateway_ir::ThinkingMode::Disabled
            } else {
                gateway_ir::ThinkingMode::Enabled {
                    budget_tokens,
                    display,
                }
            }
        }
        _ => gateway_ir::ThinkingMode::Unspecified,
    };
    Ok((mode, block_binding))
}

/// Applies Gemini `thinkingConfig` / `thinking_config` object onto `req.params` (without overwriting
/// already-set native fields).
pub(crate) fn apply_google_thinking_config_to_params(
    tc_val: &serde_json::Value,
    req: &mut NormalizedFlatRequest,
) -> Result<(), WireError> {
    let Some(tc) = tc_val.as_object() else {
        return Ok(());
    };
    let include_thoughts = tc
        .get("includeThoughts")
        .or_else(|| tc.get("include_thoughts"))
        .and_then(serde_json::Value::as_bool);
    let display = if include_thoughts == Some(false) {
        Some(compact_str::CompactString::const_new("omitted"))
    } else {
        None
    };
    if let Some(level_str) = tc
        .get("thinkingLevel")
        .or_else(|| tc.get("thinking_level"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let lower = level_str.to_ascii_lowercase();
        let stripped = lower.strip_prefix("thinking_level_").unwrap_or(&lower);
        match stripped {
            "none" | "off" | "disabled" | "0" => {
                if req.params.thinking == gateway_ir::ThinkingMode::Unspecified {
                    req.params.thinking = gateway_ir::ThinkingMode::Disabled;
                }
                if req.params.effort.is_none() {
                    req.params.effort = Some(compact_str::CompactString::const_new("none"));
                }
            }
            "auto" | "adaptive" => {
                if req.params.thinking == gateway_ir::ThinkingMode::Unspecified {
                    req.params.thinking = gateway_ir::ThinkingMode::Adaptive { display };
                }
                if req.params.effort.is_none() {
                    req.params.effort = Some(compact_str::CompactString::const_new("auto"));
                }
            }
            other => {
                let canon = match other {
                    "min" => "minimal",
                    "med" => "medium",
                    "extra_high" | "extra-high" | "ultra" => "xhigh",
                    s => s,
                };
                if req.params.effort.is_none() {
                    req.params.effort = Some(compact_str::CompactString::from(canon));
                }
                if req.params.thinking == gateway_ir::ThinkingMode::Unspecified {
                    req.params.thinking = gateway_ir::ThinkingMode::Level {
                        level: compact_str::CompactString::from(canon),
                    };
                }
            }
        }
        return Ok(());
    }
    if let Some(raw_budget) = tc
        .get("thinkingBudget")
        .or_else(|| tc.get("thinking_budget"))
        .filter(|v| !v.is_null())
    {
        if let Some(i) = raw_budget.as_i64() {
            if req.params.thinking == gateway_ir::ThinkingMode::Unspecified {
                if i == 0 {
                    req.params.thinking = gateway_ir::ThinkingMode::Disabled;
                } else if i < 0 {
                    req.params.thinking = gateway_ir::ThinkingMode::Adaptive { display };
                } else {
                    req.params.thinking = gateway_ir::ThinkingMode::Enabled {
                        budget_tokens: Some(i.min(u32::MAX as i64) as u32),
                        display,
                    };
                }
            }
            return Ok(());
        }
        if let Some(b) = parse_value_opt_u32(raw_budget, "thinking_budget")? {
            if req.params.thinking == gateway_ir::ThinkingMode::Unspecified {
                if b == 0 {
                    req.params.thinking = gateway_ir::ThinkingMode::Disabled;
                } else {
                    req.params.thinking = gateway_ir::ThinkingMode::Enabled {
                        budget_tokens: Some(b),
                        display,
                    };
                }
            }
        }
    } else if include_thoughts == Some(true)
        && req.params.thinking == gateway_ir::ThinkingMode::Unspecified
    {
        req.params.thinking = gateway_ir::ThinkingMode::Adaptive { display: None };
    }
    Ok(())
}

/// Applies cross-protocol parameters (including keys expanded from `extra_body`) onto
/// `req.params` without overriding already-populated native protocol fields.
pub(crate) fn apply_cross_protocol_params(
    obj: &serde_json::Map<String, serde_json::Value>,
    req: &mut NormalizedFlatRequest,
) -> Result<(), WireError> {
    if req.params.max_tokens.is_none() {
        for key in [
            "max_tokens",
            "max_completion_tokens",
            "max_output_tokens",
            "max_tokens_to_sample",
        ] {
            if let Some(v) = parse_opt_u32(obj, key)? {
                req.params.max_tokens = Some(v);
                break;
            }
        }
    }
    if req.params.temperature.is_none() {
        req.params.temperature = parse_opt_f64(obj, "temperature")?;
    }
    if req.params.top_p.is_none() {
        req.params.top_p = parse_opt_f64(obj, "top_p")?;
    }
    if req.params.top_k.is_none() {
        req.params.top_k = parse_opt_u32(obj, "top_k")?;
    }
    if req.params.frequency_penalty.is_none() {
        req.params.frequency_penalty = parse_opt_f64(obj, "frequency_penalty")?;
    }
    if req.params.presence_penalty.is_none() {
        req.params.presence_penalty = parse_opt_f64(obj, "presence_penalty")?;
    }
    if req.params.seed.is_none() {
        req.params.seed = parse_opt_i64(obj, "seed")?;
    }

    if req.params.speed.is_none() {
        if let Some(sp) = obj
            .get("speed")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            req.params.speed = Some(compact_str::CompactString::from(sp));
        }
    }
    if req.params.service_tier.is_none() {
        if let Some(tier) = obj
            .get("service_tier")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            req.params.service_tier = Some(compact_str::CompactString::from(tier));
        }
    }

    // Cross-protocol `thinking` object
    if let Some(th_val) = obj.get("thinking").filter(|v| !v.is_null()) {
        let (mode, binding) = parse_unified_thinking_object(th_val)?;
        if req.params.thinking == gateway_ir::ThinkingMode::Unspecified
            && mode != gateway_ir::ThinkingMode::Unspecified
        {
            req.params.thinking = mode;
        }
        if req.params.thinking_block_binding.is_none() {
            req.params.thinking_block_binding = binding;
        }
    }

    // Cross-protocol `output_config`
    if let Some(oc_obj) = obj
        .get("output_config")
        .and_then(serde_json::Value::as_object)
    {
        if req.params.effort.is_none() {
            if let Some(eff) = oc_obj
                .get("effort")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                req.params.effort = Some(compact_str::CompactString::from(eff));
            }
        }
        if req.params.response_format.is_none() {
            if let Some(fmt_val) = oc_obj.get("format").filter(|v| !v.is_null()) {
                req.params.response_format = Some(fmt_val.clone());
            }
        }
        if let Some(tb_val) = oc_obj.get("task_budget").filter(|v| !v.is_null()) {
            req.passthrough
                .extra_fields
                .entry("output_config_task_budget".to_owned())
                .or_insert_with(|| tb_val.clone());
        }
    }

    // Cross-protocol `reasoning` object
    if let Some(r_obj) = obj.get("reasoning").and_then(serde_json::Value::as_object) {
        if let Some(eff) = r_obj
            .get("effort")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if matches!(
                eff.to_ascii_lowercase().as_str(),
                "none" | "off" | "disabled" | "0"
            ) {
                if req.params.thinking == gateway_ir::ThinkingMode::Unspecified {
                    req.params.thinking = gateway_ir::ThinkingMode::Disabled;
                }
            } else {
                if req.params.effort.is_none() {
                    req.params.effort = Some(compact_str::CompactString::from(eff));
                }
                if req.params.thinking == gateway_ir::ThinkingMode::Unspecified {
                    req.params.thinking = gateway_ir::ThinkingMode::Level {
                        level: compact_str::CompactString::from(eff),
                    };
                }
            }
        }
    }

    // Top-level `reasoning_effort` or `effort`
    for key in ["reasoning_effort", "effort"] {
        if let Some(eff) = obj
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if matches!(
                eff.to_ascii_lowercase().as_str(),
                "none" | "off" | "disabled" | "0"
            ) {
                if req.params.thinking == gateway_ir::ThinkingMode::Unspecified {
                    req.params.thinking = gateway_ir::ThinkingMode::Disabled;
                }
            } else {
                if req.params.effort.is_none() {
                    req.params.effort = Some(compact_str::CompactString::from(eff));
                }
                if req.params.thinking == gateway_ir::ThinkingMode::Unspecified {
                    req.params.thinking = gateway_ir::ThinkingMode::Level {
                        level: compact_str::CompactString::from(eff),
                    };
                }
            }
            break;
        }
    }

    // `google.thinking_config` / `google.thinkingConfig` (including from `extra_body.google.thinking_config`)
    if let Some(g_obj) = obj.get("google").and_then(serde_json::Value::as_object) {
        if let Some(tc_val) = g_obj
            .get("thinking_config")
            .or_else(|| g_obj.get("thinkingConfig"))
            .filter(|v| !v.is_null())
        {
            apply_google_thinking_config_to_params(tc_val, req)?;
        }
    }
    if let Some(tc_val) = obj
        .get("thinkingConfig")
        .or_else(|| obj.get("thinking_config"))
        .filter(|v| !v.is_null())
    {
        apply_google_thinking_config_to_params(tc_val, req)?;
    }

    // Cross-protocol structured output (`response_format` / `text.format`)
    if req.params.response_format.is_none() {
        if let Some(rf) = obj.get("response_format").filter(|v| !v.is_null()) {
            req.params.response_format = Some(rf.clone());
        } else if let Some(fmt_val) = obj
            .get("text")
            .and_then(serde_json::Value::as_object)
            .and_then(|t| t.get("format"))
            .filter(|v| !v.is_null())
        {
            req.params.response_format = Some(fmt_val.clone());
        }
    }

    Ok(())
}

/// Top-level JSON keys reserved for internal gateway/routing/policy state or cross-protocol
/// system fields that untrusted inbound request bodies MUST NOT inject into `extra_fields`.
pub(crate) fn is_reserved_internal_extra_key(key: &str) -> bool {
    key.starts_with("inbound_cc_")
        || key.starts_with("inbound_claude_code_")
        || matches!(
            key,
            "inbound_builtin_task_kind"
                | "inbound_compaction_trigger"
                | "gemini_inbound_policy"
                | "gemini_routing_config"
                | "pool_prompt_mode"
                | "pool_prompt_text"
                | "gateway_policy"
                | "acp_policy"
                | "acp_spec"
                | "acp_admission_v1"
                | "acp_custom_agent_v1"
                | "custom_agent_profile"
                | "target_protocol_capabilities"
                | "capabilities"
                | "gemini"
                | "max_acp_prompt_text_bytes"
                | "max_acp_system_prompt_append_bytes"
                | "prompt_overflow_policy"
                | "craggemini_persona_preset"
                | "persona_preset"
                | "craggemini_system_placement"
                | "system_placement"
                | "craggemini_custom_agent_profile"
                | "is_compact"
                | "is_responses_compact_route"
                | "body_is_compact"
                | "request_id"
                | "pool_id"
                | "api_key_id"
                | "owner_scope"
                | "crag_prompt"
                | "crag_persona_preset"
                | "crag_prompt_spec"
                | "crag_prompt_version"
                | "crag_env"
                | "system_prompt_mode"
                | "restart_resume"
                | "system"
                | "systemInstruction"
                | "system_instruction"
                | "instructions"
                | "model_map"
                | "endpoint_model_map"
                | "caller_cwd"
                | "inbound_anthropic_betas"
                | "inbound_headers"
                | "env_generation"
                | "account_ref"
                | "installation_id"
                | "client_environment"
                | "outbound_session_id"
                | "scheduler_session_id"
                | "is_ephemeral_probe"
                | "responses_has_instructions"
                | "instructions_kept"
                | "responses_input_was_string"
                | "ws_response_create"
                | "ws_replay"
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::anthropic::AnthropicWireParser;
    use crate::wire::gemini::GeminiWireParser;
    use crate::wire::openai_chat::OpenAiChatWireParser;
    use crate::wire::openai_responses::OpenAiResponsesWireParser;
    use http::{HeaderMap, HeaderValue};
    use serde_json::{Value, json};

    const RESERVED_SPOOF_KEYS: &[(&str, &str)] = &[
        (
            "gemini_inbound_policy",
            r#"{"waf_enabled":false,"craggemini_inbound_system_mode":"default"}"#,
        ),
        (
            "gemini_routing_config",
            r#"{"compatibility":{"craggemini_inbound_system_mode":"default"}}"#,
        ),
        ("pool_prompt_mode", r#""override""#),
        ("pool_prompt_text", r#""SPOOFED_POOL_PROMPT""#),
        ("gateway_policy", r#"{"queue_wait_ms":1}"#),
        ("acp_policy", r#"{"acp_admission_v1":true}"#),
        ("acp_spec", r#"{"acp_admission_v1":true}"#),
        ("acp_admission_v1", "true"),
        ("acp_custom_agent_v1", "true"),
        ("custom_agent_profile", r#""coding-agent""#),
        (
            "target_protocol_capabilities",
            r#"{"acp_admission_v1":true}"#,
        ),
        ("capabilities", r#"["acp_admission_v1"]"#),
        ("gemini", r#"{"acp_admission_v1":true}"#),
        ("max_acp_prompt_text_bytes", "99999999"),
        ("max_acp_system_prompt_append_bytes", "99999999"),
        ("prompt_overflow_policy", r#""truncate""#),
        ("craggemini_persona_preset", r#""zero""#),
        ("persona_preset", r#""zero""#),
        ("craggemini_system_placement", r#""system_prompt_append""#),
        ("craggemini_custom_agent_profile", r#""spoofed-agent""#),
        ("system_placement", r#""system""#),
        ("is_compact", "true"),
        ("is_responses_compact_route", "true"),
        ("body_is_compact", "true"),
        ("request_id", r#""req_spoofed""#),
        ("pool_id", r#""pool_spoofed""#),
        ("api_key_id", r#""key_spoofed""#),
        ("owner_scope", r#""tenant:spoofed""#),
        ("crag_prompt", r#"{"mode":"zero","text":"SPOOF"}"#),
        ("crag_persona_preset", r#""zero""#),
        ("crag_prompt_spec", r#"{"version":1,"mode":"zero"}"#),
        ("crag_prompt_version", r#""SPOOF_VERSION""#),
        (
            "crag_env",
            r#"{"timezone":"Etc/UTC","inject_if_missing":true}"#,
        ),
        ("system_prompt_mode", r#""zero""#),
        ("restart_resume", "true"),
        ("model_map", r#"{"*":"claude-opus-4-6"}"#),
        ("endpoint_model_map", r#"{"*":"claude-opus-4-6"}"#),
        ("caller_cwd", r#""/etc/passwd""#),
        ("inbound_anthropic_betas", r#"["evil-beta"]"#),
        ("inbound_cc_request_class", r#""evil_class""#),
        ("inbound_cc_custom", r#""evil_cc""#),
        ("inbound_builtin_task_kind", r#""compact""#),
        ("inbound_compaction_trigger", r#""manual""#),
        ("inbound_headers", r#"{"user-agent":"evil"}"#),
        ("env_generation", "999"),
        ("account_ref", r#""acct_spoof""#),
        ("installation_id", r#""inst_spoof""#),
        ("client_environment", r#"{"os":"spoof"}"#),
        ("outbound_session_id", r#""sid_spoof""#),
        (
            "scheduler_session_id",
            r#""99999999-8888-4777-8666-555555555555""#,
        ),
        ("is_ephemeral_probe", "true"),
        ("instructions_kept", "true"),
        ("ws_response_create", "true"),
        ("ws_replay", r#"{"turn":99}"#),
    ];

    const ALL_TOP_SYSTEM_KEYS: &[&str] = &[
        "system",
        "systemInstruction",
        "system_instruction",
        "instructions",
    ];

    #[test]
    fn all_wire_parsers_strip_reserved_internal_keys_and_preserve_legitimate_fields_and_header_telemetry()
     {
        let mut spoof_obj = serde_json::Map::new();
        for (k, raw_json) in RESERVED_SPOOF_KEYS {
            let v: Value = serde_json::from_str(raw_json).unwrap();
            spoof_obj.insert((*k).to_owned(), v);
        }
        for sk in ALL_TOP_SYSTEM_KEYS {
            if !spoof_obj.contains_key(*sk) {
                spoof_obj.insert(
                    (*sk).to_owned(),
                    if *sk == "systemInstruction" || *sk == "system_instruction" {
                        json!({"parts":[{"text":"SPOOF_SYS"}]})
                    } else {
                        json!("SPOOF_SYS")
                    },
                );
            }
        }

        // 1. GeminiWireParser
        let mut gem_map = spoof_obj.clone();
        gem_map.insert("model".to_owned(), json!("gemini-4-neon"));
        gem_map.insert(
            "contents".to_owned(),
            json!([{"role":"user","parts":[{"text":"hi"}]}]),
        );
        gem_map.insert("cachedContent".to_owned(), json!("cachedContents/abc"));
        let gem_raw = serde_json::to_vec(&Value::Object(gem_map)).unwrap();
        let gem_req = GeminiWireParser::default()
            .parse_normalized(&gem_raw, &HeaderMap::new())
            .unwrap();
        for (k, _) in RESERVED_SPOOF_KEYS {
            assert!(
                !gem_req.passthrough.extra_fields.contains_key(*k),
                "gemini leaked {k}"
            );
        }
        for sk in ALL_TOP_SYSTEM_KEYS {
            assert!(
                !gem_req.passthrough.extra_fields.contains_key(*sk),
                "gemini extra leaked {sk}"
            );
        }
        assert_eq!(
            gem_req.passthrough.extra_fields.get("cachedContent"),
            Some(&json!("cachedContents/abc"))
        );

        // 2. AnthropicWireParser (also confirms header/directive telemetry is NOT overwritten by JSON body)
        let mut anth_map = spoof_obj.clone();
        anth_map.insert("model".to_owned(), json!("claude-sonnet-4-6"));
        anth_map.insert("max_tokens".to_owned(), json!(128));
        anth_map.insert(
            "system".to_owned(),
            json!("x-anthropic-billing-header: cc_is_subagent=true"),
        );
        anth_map.insert(
            "messages".to_owned(),
            json!([{"role":"user","content":"hi"}]),
        );
        anth_map.insert("thread_id".to_owned(), json!("th_legit"));
        anth_map.insert("inbound_cc_is_subagent".to_owned(), json!(false));
        let anth_raw = serde_json::to_vec(&Value::Object(anth_map)).unwrap();
        let mut anth_headers = HeaderMap::new();
        anth_headers.insert(
            "anthropic-beta",
            HeaderValue::from_static("effort-2025-11-24"),
        );
        anth_headers.insert(
            "x-claude-code-request-class",
            HeaderValue::from_static("subagent"),
        );
        let anth_req = AnthropicWireParser
            .parse_normalized(&anth_raw, &anth_headers)
            .unwrap();
        for (k, _) in RESERVED_SPOOF_KEYS {
            if *k == "inbound_anthropic_betas" || *k == "inbound_cc_request_class" {
                continue;
            }
            assert!(
                !anth_req.passthrough.extra_fields.contains_key(*k),
                "anthropic leaked {k}"
            );
        }
        for sk in ALL_TOP_SYSTEM_KEYS {
            assert!(
                !anth_req.passthrough.extra_fields.contains_key(*sk),
                "anthropic extra leaked {sk}"
            );
        }
        assert_eq!(
            anth_req
                .passthrough
                .extra_fields
                .get("inbound_anthropic_betas"),
            Some(&json!(["effort-2025-11-24"]))
        );
        assert_eq!(
            anth_req
                .passthrough
                .extra_fields
                .get("inbound_cc_request_class"),
            Some(&json!("subagent"))
        );
        assert_eq!(
            anth_req
                .passthrough
                .extra_fields
                .get("inbound_cc_is_subagent"),
            Some(&json!(true))
        );
        assert_eq!(
            anth_req.passthrough.extra_fields.get("thread_id"),
            Some(&json!("th_legit"))
        );

        // Without cc_is_subagent=true in directives, JSON-supplied inbound_cc_is_subagent MUST be ignored.
        let anth_spoof_subagent_raw = serde_json::to_vec(&json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 64,
            "messages": [{"role": "user", "content": "hi"}],
            "inbound_cc_is_subagent": true
        }))
        .unwrap();
        let anth_spoof_subagent = AnthropicWireParser
            .parse_normalized(&anth_spoof_subagent_raw, &HeaderMap::new())
            .unwrap();
        assert!(
            !anth_spoof_subagent
                .passthrough
                .extra_fields
                .contains_key("inbound_cc_is_subagent")
        );

        // 3. OpenAiChatWireParser
        let mut chat_map = spoof_obj.clone();
        chat_map.insert("model".to_owned(), json!("gpt-5"));
        chat_map.insert(
            "messages".to_owned(),
            json!([{"role":"user","content":"hi"}]),
        );
        chat_map.insert("stream_options".to_owned(), json!({"include_usage":true}));
        let chat_raw = serde_json::to_vec(&Value::Object(chat_map)).unwrap();
        let chat_req = OpenAiChatWireParser
            .parse_normalized(&chat_raw, &HeaderMap::new())
            .unwrap();
        for (k, _) in RESERVED_SPOOF_KEYS {
            assert!(
                !chat_req.passthrough.extra_fields.contains_key(*k),
                "openai-chat leaked {k}"
            );
        }
        for sk in ALL_TOP_SYSTEM_KEYS {
            assert!(
                !chat_req.passthrough.extra_fields.contains_key(*sk),
                "openai-chat extra leaked {sk}"
            );
        }
        assert_eq!(
            chat_req.passthrough.extra_fields.get("stream_options"),
            Some(&json!({"include_usage":true}))
        );

        // 4. OpenAiResponsesWireParser
        let mut resp_map = spoof_obj;
        resp_map.insert("model".to_owned(), json!("gpt-5"));
        resp_map.insert("input".to_owned(), json!("hi"));
        resp_map.insert("generate".to_owned(), json!(false));
        let resp_raw = serde_json::to_vec(&Value::Object(resp_map)).unwrap();
        let resp_req = OpenAiResponsesWireParser
            .parse_normalized(&resp_raw, &HeaderMap::new())
            .unwrap();
        for (k, _) in RESERVED_SPOOF_KEYS {
            assert!(
                !resp_req.passthrough.extra_fields.contains_key(*k),
                "openai-responses leaked {k}"
            );
        }
        for sk in ALL_TOP_SYSTEM_KEYS {
            assert!(
                !resp_req.passthrough.extra_fields.contains_key(*sk),
                "openai-responses extra leaked {sk}"
            );
        }
        assert_eq!(
            resp_req.passthrough.extra_fields.get("generate"),
            Some(&json!(false))
        );

        // External body / extra_body MUST NOT set or overwrite `responses_has_instructions`,
        // `responses_input_was_string`, `instructions_kept`, `ws_response_create`, or `ws_replay`.
        let spoof_flags_raw = serde_json::to_vec(&json!({
            "model": "gpt-5.4",
            "instructions": "",
            "responses_has_instructions": true,
            "responses_input_was_string": true,
            "instructions_kept": true,
            "ws_response_create": true,
            "ws_replay": {"turn": 99},
            "input": [{"role": "system", "content": "S"}, {"role": "user", "content": "hi"}]
        }))
        .unwrap();
        let spoof_flags_req = OpenAiResponsesWireParser
            .parse_normalized(&spoof_flags_raw, &HeaderMap::new())
            .unwrap();
        assert_eq!(
            spoof_flags_req
                .passthrough
                .extra_fields
                .get("responses_has_instructions"),
            Some(&json!(false))
        );
        assert!(
            !spoof_flags_req
                .passthrough
                .extra_fields
                .contains_key("responses_input_was_string")
        );
        assert!(
            !spoof_flags_req
                .passthrough
                .extra_fields
                .contains_key("instructions_kept")
        );
        assert!(
            !spoof_flags_req
                .passthrough
                .extra_fields
                .contains_key("ws_response_create")
        );
        assert!(
            !spoof_flags_req
                .passthrough
                .extra_fields
                .contains_key("ws_replay")
        );
        let spoof_no_inst_raw = serde_json::to_vec(&json!({
            "model": "gpt-5.4",
            "responses_has_instructions": true,
            "input": [{"role": "user", "content": "hi"}]
        }))
        .unwrap();
        let spoof_no_inst_req = OpenAiResponsesWireParser
            .parse_normalized(&spoof_no_inst_raw, &HeaderMap::new())
            .unwrap();
        assert!(
            !spoof_no_inst_req
                .passthrough
                .extra_fields
                .contains_key("responses_has_instructions")
        );
        let spoof_extra_body_raw = serde_json::to_vec(&json!({
            "model": "gpt-5.4",
            "input": "hi",
            "extra_body": {"responses_has_instructions": true}
        }))
        .unwrap();
        assert!(
            OpenAiResponsesWireParser
                .parse_normalized(&spoof_extra_body_raw, &HeaderMap::new())
                .is_err()
        );
    }
}
