//! Wire-layer traits (`InboundParser`, `ClientStreamEncoder`, `ClientResponseRenderer`)
//! and isolated protocol submodules so parallel protocol authors edit independent files.

pub mod anthropic;
pub mod error_localize;
pub mod gemini;
pub mod openai_chat;
pub mod openai_responses;

use bytes::{Bytes, BytesMut};
use flate2::read::DeflateDecoder;
use gateway_ir::{
    CollectedFlatResponse, FlatBlock, FlatMedia, FlatStreamEvent, IrError, MediaKind, MediaSource,
    NormalizedFlatRequest, RoutingFacts, WireProtocol,
};
use http::{HeaderMap, StatusCode};
use serde_json::{Map, Value};
use std::io::{Cursor, Read};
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
        let mut req = self.parse(raw, headers)?;
        req.after_parse();
        if self.wire_protocol() == WireProtocol::Gemini {
            validate_inline_pdf_request(&mut req)?;
        }
        Ok(req)
    }
}

const INLINE_PDF_ITEM_LIMIT: usize = 20 * 1024 * 1024;
const INLINE_PDF_TURN_LIMIT: usize = 30 * 1024 * 1024;
const OFFICE_ZIP_EXPANSION_LIMIT: usize = 64 * 1024 * 1024;
const OFFICE_ZIP_COMPRESSION_RATIO_LIMIT: usize = 100;
const OFFICE_ZIP_RATIO_MIN_UNCOMPRESSED_SIZE: usize = 8 * 1024 * 1024;

const NATIVE_OFFICE_MIMES: &[&str] = &[
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    "application/vnd.oasis.opendocument.text",
    "application/vnd.oasis.opendocument.spreadsheet",
    "application/vnd.oasis.opendocument.presentation",
];

fn normalized_mime(mime: &str) -> &str {
    mime.split(';').next().unwrap_or(mime).trim()
}

pub fn is_native_office_document_mime(mime: &str) -> bool {
    let mime = normalized_mime(mime);
    NATIVE_OFFICE_MIMES
        .iter()
        .any(|allowed| mime.eq_ignore_ascii_case(allowed))
}

fn is_legacy_office_mime(mime: &str) -> bool {
    matches!(
        normalized_mime(mime).to_ascii_lowercase().as_str(),
        "application/msword"
            | "application/vnd.ms-excel"
            | "application/vnd.ms-powerpoint"
            | "application/vnd.ms-word"
    )
}

fn is_macro_enabled_office_mime(mime: &str) -> bool {
    normalized_mime(mime)
        .to_ascii_lowercase()
        .contains("macroenabled")
}

fn is_office_family_mime(mime: &str) -> bool {
    let mime = normalized_mime(mime).to_ascii_lowercase();
    is_native_office_document_mime(&mime)
        || is_legacy_office_mime(&mime)
        || is_macro_enabled_office_mime(&mime)
        || mime.starts_with("application/vnd.oasis.opendocument.")
        || mime.starts_with("application/vnd.openxmlformats-officedocument.")
}

/// Converts a complete ACP/MCP resource block carrying inline document bytes into canonical media.
/// Unknown or incomplete resource blocks remain available to the caller's protocol parser.
pub(crate) fn parse_inline_document_resource(
    obj: &Map<String, Value>,
) -> Result<Option<FlatMedia>, WireError> {
    if obj.get("type").and_then(Value::as_str) != Some("resource") {
        return Ok(None);
    }
    let Some(resource) = obj.get("resource").and_then(Value::as_object) else {
        return Ok(None);
    };
    let mime = resource
        .get("mimeType")
        .or_else(|| resource.get("mime_type"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let Some(mime) = mime else {
        return Ok(None);
    };
    if !mime.eq_ignore_ascii_case("application/pdf") && !is_native_office_document_mime(mime) {
        return Ok(None);
    }
    let Some(blob) = resource.get("blob").and_then(Value::as_str) else {
        return Ok(None);
    };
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
    let mut media = FlatMedia {
        kind: MediaKind::Document,
        media_type: normalized_mime(mime).into(),
        source: MediaSource::Base64 {
            data: blob.to_owned(),
        },
        detail: None,
        filename,
        context: uri,
        citations: None,
        video_metadata: None,
        media_resolution: None,
        media_options: None,
    };
    crate::wire::gemini::apply_part_media_options(&mut media, obj);
    crate::wire::gemini::apply_part_media_options(&mut media, resource);
    Ok(Some(media))
}

fn resource_link_points_to_native_document(obj: &Map<String, Value>) -> bool {
    let mime = obj
        .get("mimeType")
        .or_else(|| obj.get("mime_type"))
        .and_then(Value::as_str)
        .map(str::trim);
    if mime.is_some_and(|value| {
        value.eq_ignore_ascii_case("application/pdf")
            || is_native_office_document_mime(value)
            || is_office_family_mime(value)
    }) {
        return true;
    }
    obj.get("uri")
        .and_then(Value::as_str)
        .map(str::trim)
        .and_then(|uri| uri.split(['?', '#']).next())
        .is_some_and(|uri| {
            let uri = uri.to_ascii_lowercase();
            [
                ".pdf", ".docx", ".xlsx", ".pptx", ".odt", ".ods", ".odp", ".doc", ".xls", ".ppt",
                ".docm", ".xlsm", ".pptm", ".dotx", ".dotm", ".xltx", ".xltm", ".potx", ".potm",
                ".ppsx", ".ppsm", ".odg", ".odf", ".odm", ".ott", ".ots", ".otp", ".otg",
            ]
            .iter()
            .any(|suffix| uri.ends_with(suffix))
        })
}

/// Applies the strict native-document rejection rules only to Gemini's native media path.
pub(crate) fn parse_gemini_inline_document_resource(
    obj: &Map<String, Value>,
) -> Result<Option<FlatMedia>, WireError> {
    match obj.get("type").and_then(Value::as_str) {
        Some("resource_link") => {
            if resource_link_points_to_native_document(obj) {
                return Err(WireError::InvalidRequest(
                    "unsupported_media_type: native document resource_link references are not supported"
                        .to_owned(),
                ));
            }
            Ok(None)
        }
        Some("resource") => {
            let Some(resource) = obj.get("resource").and_then(Value::as_object) else {
                return Ok(None);
            };
            let mime = resource
                .get("mimeType")
                .or_else(|| resource.get("mime_type"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty());
            let Some(mime) = mime else {
                if resource.contains_key("blob") {
                    return Err(WireError::InvalidRequest(
                        "unsupported_media_type: inline document resource must declare mimeType"
                            .to_owned(),
                    ));
                }
                return Ok(None);
            };
            if !mime.eq_ignore_ascii_case("application/pdf")
                && !is_native_office_document_mime(mime)
                && !is_office_family_mime(mime)
            {
                return Ok(None);
            }
            if resource.get("blob").and_then(Value::as_str).is_none() {
                return Err(WireError::InvalidRequest(
                    "unsupported_media_type: inline document resource must include blob".to_owned(),
                ));
            }
            if is_legacy_office_mime(mime) {
                return Err(WireError::InvalidRequest(
                    "unsupported_media_type: legacy Office formats are not supported".to_owned(),
                ));
            }
            if is_macro_enabled_office_mime(mime) {
                return Err(WireError::InvalidRequest(
                    "unsupported_media_type: macro-enabled Office formats are not supported"
                        .to_owned(),
                ));
            }
            if !mime.eq_ignore_ascii_case("application/pdf")
                && !is_native_office_document_mime(mime)
            {
                return Err(WireError::InvalidRequest(
                    "unsupported_media_type: this Office/OpenDocument MIME is not supported by the native document path; use DOCX, XLSX, PPTX, ODT, ODS, or ODP"
                        .to_owned(),
                ));
            }
            parse_inline_document_resource(obj)
        }
        _ => Ok(None),
    }
}

fn is_pdf_media(media: &FlatMedia) -> bool {
    media.kind == MediaKind::Document
        && media
            .media_type
            .split(';')
            .next()
            .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/pdf"))
}

fn is_native_office_media(media: &FlatMedia) -> bool {
    media.kind == MediaKind::Document && is_native_office_document_mime(media.media_type.as_str())
}

fn is_legacy_or_macro_office_media(media: &FlatMedia) -> bool {
    media.kind == MediaKind::Document
        && (is_legacy_office_mime(media.media_type.as_str())
            || is_macro_enabled_office_mime(media.media_type.as_str()))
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

fn zip_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    bytes
        .get(offset..offset.checked_add(2)?)
        .map(|value| u16::from_le_bytes([value[0], value[1]]))
}

fn zip_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    bytes
        .get(offset..offset.checked_add(4)?)
        .map(|value| u32::from_le_bytes([value[0], value[1], value[2], value[3]]))
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            let mask = 0u32.wrapping_sub(crc & 1);
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

fn zip_entry_path_is_safe(name: &[u8]) -> bool {
    let Ok(name) = std::str::from_utf8(name) else {
        return false;
    };
    if name.is_empty() || name.starts_with('/') || name.contains('\\') {
        return false;
    }
    let mut components = name.split('/').peekable();
    while let Some(component) = components.next() {
        let is_trailing_directory_marker = component.is_empty() && components.peek().is_none();
        if (!is_trailing_directory_marker && component.is_empty())
            || component == "."
            || component == ".."
        {
            return false;
        }
    }
    true
}

fn contains_ascii_case_insensitive(bytes: &[u8], needle: &[u8]) -> bool {
    bytes
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

fn is_ole2_container(bytes: &[u8]) -> bool {
    bytes.starts_with(b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1")
}

fn validate_office_zip(bytes: &[u8], mime: &str) -> Result<(), WireError> {
    let invalid_zip = || {
        WireError::InvalidRequest(
            "unsupported_media_type: Office/OpenDocument container is corrupt or unsupported"
                .to_owned(),
        )
    };
    if bytes.len() < 22 {
        return Err(invalid_zip());
    }
    let eocd_start = bytes.len().saturating_sub(65_557);
    let eocd = (eocd_start..=bytes.len() - 22)
        .rev()
        .find(|offset| {
            zip_u32(bytes, *offset) == Some(0x0605_4b50)
                && zip_u16(bytes, *offset + 20)
                    .and_then(|comment_len| offset.checked_add(22 + usize::from(comment_len)))
                    == Some(bytes.len())
        })
        .ok_or_else(invalid_zip)?;
    let entries = zip_u16(bytes, eocd + 10).ok_or_else(invalid_zip)?;
    let entries_on_disk = zip_u16(bytes, eocd + 8).ok_or_else(invalid_zip)?;
    let disk = zip_u16(bytes, eocd + 4).ok_or_else(invalid_zip)?;
    let central_disk = zip_u16(bytes, eocd + 6).ok_or_else(invalid_zip)?;
    let central_size = usize::try_from(zip_u32(bytes, eocd + 12).ok_or_else(invalid_zip)?)
        .map_err(|_| invalid_zip())?;
    let central_offset = usize::try_from(zip_u32(bytes, eocd + 16).ok_or_else(invalid_zip)?)
        .map_err(|_| invalid_zip())?;
    if disk != 0
        || central_disk != 0
        || entries != entries_on_disk
        || entries == u16::MAX
        || central_size == u32::MAX as usize
        || central_offset == u32::MAX as usize
        || central_offset.checked_add(central_size) != Some(eocd)
    {
        return Err(invalid_zip());
    }
    let mut central_cursor = central_offset;
    let mut expanded_total = 0usize;
    let mut saw_content_types = false;
    let mut saw_manifest = false;
    let mut saw_mimetype = false;
    let mut content_types = Vec::new();
    let mut manifest = Vec::new();
    let is_odf = normalized_mime(mime)
        .to_ascii_lowercase()
        .starts_with("application/vnd.oasis.opendocument.");

    for entry_index in 0..usize::from(entries) {
        if zip_u32(bytes, central_cursor) != Some(0x0201_4b50) {
            return Err(invalid_zip());
        }
        let flags = zip_u16(bytes, central_cursor + 8).ok_or_else(invalid_zip)?;
        let method = zip_u16(bytes, central_cursor + 10).ok_or_else(invalid_zip)?;
        let expected_crc = zip_u32(bytes, central_cursor + 16).ok_or_else(invalid_zip)?;
        let compressed_size =
            usize::try_from(zip_u32(bytes, central_cursor + 20).ok_or_else(invalid_zip)?)
                .map_err(|_| invalid_zip())?;
        let uncompressed_size =
            usize::try_from(zip_u32(bytes, central_cursor + 24).ok_or_else(invalid_zip)?)
                .map_err(|_| invalid_zip())?;
        let name_len = usize::from(zip_u16(bytes, central_cursor + 28).ok_or_else(invalid_zip)?);
        let extra_len = usize::from(zip_u16(bytes, central_cursor + 30).ok_or_else(invalid_zip)?);
        let comment_len = usize::from(zip_u16(bytes, central_cursor + 32).ok_or_else(invalid_zip)?);
        let local_offset =
            usize::try_from(zip_u32(bytes, central_cursor + 42).ok_or_else(invalid_zip)?)
                .map_err(|_| invalid_zip())?;
        let central_end = central_cursor
            .checked_add(46)
            .and_then(|offset| offset.checked_add(name_len))
            .and_then(|offset| offset.checked_add(extra_len))
            .and_then(|offset| offset.checked_add(comment_len))
            .ok_or_else(invalid_zip)?;
        if central_end > eocd || flags & 1 != 0 || !matches!(method, 0 | 8) {
            return Err(invalid_zip());
        }
        let name = bytes
            .get(central_cursor + 46..central_cursor + 46 + name_len)
            .ok_or_else(invalid_zip)?;
        if !zip_entry_path_is_safe(name) {
            return Err(WireError::InvalidRequest(
                "unsupported_media_type: Office/OpenDocument archive contains an unsafe path"
                    .to_owned(),
            ));
        }
        if uncompressed_size > OFFICE_ZIP_EXPANSION_LIMIT
            || (compressed_size == 0 && uncompressed_size > 0)
            || (compressed_size > 0
                && uncompressed_size >= OFFICE_ZIP_RATIO_MIN_UNCOMPRESSED_SIZE
                && uncompressed_size
                    > compressed_size.saturating_mul(OFFICE_ZIP_COMPRESSION_RATIO_LIMIT))
            || expanded_total.saturating_add(uncompressed_size) > OFFICE_ZIP_EXPANSION_LIMIT
        {
            return Err(WireError::InvalidRequest(
                "unsupported_media_type: Office/OpenDocument archive exceeds expansion limits"
                    .to_owned(),
            ));
        }
        let local_name_len =
            usize::from(zip_u16(bytes, local_offset + 26).ok_or_else(invalid_zip)?);
        let local_extra_len =
            usize::from(zip_u16(bytes, local_offset + 28).ok_or_else(invalid_zip)?);
        let local_flags = zip_u16(bytes, local_offset + 6).ok_or_else(invalid_zip)?;
        let local_crc = zip_u32(bytes, local_offset + 14).ok_or_else(invalid_zip)?;
        let local_compressed_size = zip_u32(bytes, local_offset + 18).ok_or_else(invalid_zip)?;
        let local_uncompressed_size = zip_u32(bytes, local_offset + 22).ok_or_else(invalid_zip)?;
        if zip_u32(bytes, local_offset) != Some(0x0403_4b50)
            || local_flags & 1 != 0
            || local_flags != flags
            || zip_u16(bytes, local_offset + 8).ok_or_else(invalid_zip)? != method
            || bytes.get(local_offset + 30..local_offset + 30 + local_name_len) != Some(name)
            || (local_flags & 0x08 == 0
                && (local_crc != expected_crc
                    || local_compressed_size != u32::try_from(compressed_size).unwrap_or(u32::MAX)
                    || local_uncompressed_size
                        != u32::try_from(uncompressed_size).unwrap_or(u32::MAX)))
        {
            return Err(invalid_zip());
        }
        let data_start = local_offset
            .checked_add(30)
            .and_then(|offset| offset.checked_add(local_name_len))
            .and_then(|offset| offset.checked_add(local_extra_len))
            .ok_or_else(invalid_zip)?;
        let data_end = data_start
            .checked_add(compressed_size)
            .ok_or_else(invalid_zip)?;
        let compressed = bytes.get(data_start..data_end).ok_or_else(invalid_zip)?;
        let mut decoded = Vec::with_capacity(uncompressed_size.min(8192));
        match method {
            0 => decoded.extend_from_slice(compressed),
            8 => {
                let mut decoder = DeflateDecoder::new(Cursor::new(compressed));
                let mut chunk = [0u8; 8192];
                loop {
                    let read = decoder.read(&mut chunk).map_err(|_| invalid_zip())?;
                    if read == 0 {
                        break;
                    }
                    if decoded.len().saturating_add(read) > OFFICE_ZIP_EXPANSION_LIMIT
                        || expanded_total
                            .saturating_add(decoded.len())
                            .saturating_add(read)
                            > OFFICE_ZIP_EXPANSION_LIMIT
                    {
                        return Err(WireError::InvalidRequest(
                            "unsupported_media_type: Office/OpenDocument archive exceeds expansion limits"
                                .to_owned(),
                        ));
                    }
                    decoded.extend_from_slice(&chunk[..read]);
                }
            }
            _ => unreachable!(),
        }
        if decoded.len() != uncompressed_size || crc32(&decoded) != expected_crc {
            return Err(WireError::InvalidRequest(
                "unsupported_media_type: Office/OpenDocument archive CRC or header mismatch"
                    .to_owned(),
            ));
        }
        let name_string = std::str::from_utf8(name).map_err(|_| invalid_zip())?;
        let name_lower = name_string.to_ascii_lowercase();
        if name_lower.ends_with("vbaproject.bin")
            || name_lower.contains("/basic/")
            || name_lower.contains("/scripts/")
            || name_lower.starts_with("basic/")
            || name_lower.starts_with("scripts/")
        {
            return Err(WireError::InvalidRequest(
                "unsupported_media_type: macro-enabled Office/OpenDocument files are not supported"
                    .to_owned(),
            ));
        }
        if name_string == "[Content_Types].xml" {
            saw_content_types = true;
            content_types = decoded.clone();
        }
        if name_string == "META-INF/manifest.xml" {
            saw_manifest = true;
            manifest = decoded.clone();
        }
        if name_string == "mimetype" {
            if entry_index != 0 || method != 0 || decoded != normalized_mime(mime).as_bytes() {
                return Err(invalid_zip());
            }
            saw_mimetype = true;
        }
        expanded_total = expanded_total.saturating_add(decoded.len());
        central_cursor = central_end;
    }
    if central_cursor != eocd {
        return Err(invalid_zip());
    }
    if is_odf {
        if !saw_mimetype
            || !saw_manifest
            || contains_ascii_case_insensitive(&manifest, b"encryption-data")
        {
            return Err(WireError::InvalidRequest(
                "unsupported_media_type: encrypted or malformed OpenDocument files are not supported"
                    .to_owned(),
            ));
        }
    } else if !saw_content_types {
        return Err(invalid_zip());
    }
    if contains_ascii_case_insensitive(&content_types, b"macroenabled")
        || contains_ascii_case_insensitive(&content_types, b"vbaproject")
    {
        return Err(WireError::InvalidRequest(
            "unsupported_media_type: macro-enabled Office files are not supported".to_owned(),
        ));
    }
    Ok(())
}

fn validate_inline_media(media: &mut FlatMedia, total: &mut usize) -> Result<(), WireError> {
    use base64::Engine;

    let mime = normalized_mime(media.media_type.as_str());
    let is_pdf = is_pdf_media(media);
    let is_office = is_native_office_media(media);
    if is_legacy_or_macro_office_media(media) {
        return Err(WireError::InvalidRequest(
            if is_macro_enabled_office_mime(mime) {
                "unsupported_media_type: macro-enabled Office formats are not supported".to_owned()
            } else {
                "unsupported_media_type: legacy Office formats are not supported".to_owned()
            },
        ));
    }
    if !is_pdf && !is_office {
        return Ok(());
    }
    let MediaSource::Base64 { data } = &mut media.source else {
        return Ok(());
    };
    const MAX_ENCODED_ITEM_LEN: usize = INLINE_PDF_ITEM_LIMIT.div_ceil(3) * 4;
    let has_ascii_whitespace = data.bytes().any(|byte| byte.is_ascii_whitespace());
    let compact = has_ascii_whitespace.then(|| {
        data.bytes()
            .filter(|byte| !byte.is_ascii_whitespace())
            .map(char::from)
            .collect::<String>()
    });
    let encoded = compact.as_deref().unwrap_or(data.as_str());
    if encoded.len() > MAX_ENCODED_ITEM_LEN {
        return Err(WireError::InvalidRequest(format!(
            "unsupported_media_type: {} exceeds the 20 MiB per-item limit",
            if is_pdf {
                "PDF"
            } else {
                "Office/OpenDocument document"
            }
        )));
    }
    if encoded.is_empty()
        || encoded.len() % 4 != 0
        || encoded.bytes().any(|byte| {
            !matches!(
                byte,
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/' | b'='
            )
        })
    {
        return Err(WireError::InvalidRequest(format!(
            "unsupported_media_type: {} data must be standard base64",
            if is_pdf {
                "PDF"
            } else {
                "Office/OpenDocument document"
            }
        )));
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| {
            WireError::InvalidRequest(format!(
                "unsupported_media_type: {} data must be standard base64",
                if is_pdf {
                    "PDF"
                } else {
                    "Office/OpenDocument document"
                }
            ))
        })?;
    if decoded.len() > INLINE_PDF_ITEM_LIMIT {
        return Err(WireError::InvalidRequest(format!(
            "unsupported_media_type: {} exceeds the 20 MiB per-item limit",
            if is_pdf {
                "PDF"
            } else {
                "Office/OpenDocument document"
            }
        )));
    }
    *total = total.saturating_add(decoded.len());
    if *total > INLINE_PDF_TURN_LIMIT {
        return Err(WireError::InvalidRequest(if is_pdf {
            "unsupported_media_type: PDFs exceed the 30 MiB per-turn limit".to_owned()
        } else {
            "unsupported_media_type: documents exceed the 30 MiB per-turn limit".to_owned()
        }));
    }
    if is_pdf {
        let trimmed_end = decoded
            .iter()
            .rposition(|byte| !byte.is_ascii_whitespace())
            .map_or(0, |idx| idx + 1);
        if !decoded.starts_with(b"%PDF-") || !decoded[..trimmed_end].ends_with(b"%%EOF") {
            return Err(WireError::InvalidRequest(
                "unsupported_media_type: PDF must have a %PDF- header and %%EOF trailer".to_owned(),
            ));
        }
        if has_exact_pdf_encrypt_token(&decoded) {
            return Err(WireError::InvalidRequest(
                "unsupported_media_type: encrypted PDF documents are not supported".to_owned(),
            ));
        }
    } else {
        if is_ole2_container(&decoded) {
            return Err(WireError::InvalidRequest(
                "unsupported_media_type: encrypted or legacy Office containers are not supported"
                    .to_owned(),
            ));
        }
        validate_office_zip(&decoded, mime)?;
    }
    if let Some(compact) = compact {
        *data = compact;
    }
    Ok(())
}

/// Validates and compacts every inline Gemini native document after protocol parsing, including
/// attachments nested in tool results. The compacted base64 remains byte-identical after decoding.
pub fn validate_inline_pdf_request(req: &mut NormalizedFlatRequest) -> Result<(), WireError> {
    let mut total = 0usize;
    for item in &mut req.items {
        let attachments = match &mut item.block {
            FlatBlock::Media(media) => std::slice::from_mut(media),
            FlatBlock::ToolResult { attachments, .. } => attachments.as_mut_slice(),
            _ => continue,
        };
        for media in attachments {
            validate_inline_media(media, &mut total)?;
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

/// Returns whether a normalized request contains an inline Office/OpenDocument item.
pub fn request_has_inline_office_documents(req: &NormalizedFlatRequest) -> bool {
    req.items.iter().any(|item| {
        let attachments = match &item.block {
            FlatBlock::Media(media) => std::slice::from_ref(media),
            FlatBlock::ToolResult { attachments, .. } => attachments.as_slice(),
            _ => return false,
        };
        attachments.iter().any(|media| {
            is_native_office_media(media) && matches!(&media.source, MediaSource::Base64 { .. })
        })
    })
}

/// Returns whether a normalized request contains any Office/OpenDocument item.
pub fn request_has_office_documents(req: &NormalizedFlatRequest) -> bool {
    req.items.iter().any(|item| {
        let attachments = match &item.block {
            FlatBlock::Media(media) => std::slice::from_ref(media),
            FlatBlock::ToolResult { attachments, .. } => attachments.as_slice(),
            _ => return false,
        };
        attachments.iter().any(is_native_office_media)
    })
}

/// Returns whether a normalized request contains a non-inline Office/OpenDocument reference.
pub fn request_has_non_inline_office_documents(req: &NormalizedFlatRequest) -> bool {
    req.items.iter().any(|item| {
        let attachments = match &item.block {
            FlatBlock::Media(media) => std::slice::from_ref(media),
            FlatBlock::ToolResult { attachments, .. } => attachments.as_slice(),
            _ => return false,
        };
        attachments.iter().any(|media| {
            is_native_office_media(media) && !matches!(&media.source, MediaSource::Base64 { .. })
        })
    })
}

/// Returns whether a request contains any explicit part-level agy media option.
///
/// This predicate controls capability negotiation. The document and spreadsheet subset has a
/// separate gate because older workers must reject those fields instead of silently dropping them.
pub fn request_has_native_media_options(req: &NormalizedFlatRequest) -> bool {
    req.items.iter().any(|item| {
        let attachments = match &item.block {
            FlatBlock::Media(media) => std::slice::from_ref(media),
            FlatBlock::ToolResult { attachments, .. } => attachments.as_slice(),
            _ => return false,
        };
        attachments.iter().any(|media| {
            media.video_metadata.is_some()
                || media.media_resolution.is_some()
                || media.media_options.as_ref().is_some_and(|options| {
                    options.document_metadata.is_some()
                        || options.spreadsheet_metadata.is_some()
                        || options.audio_metadata.is_some()
                        || options.media_processing.is_some()
                })
        })
    })
}

/// Returns whether a request contains the agy 1.6.1 document or spreadsheet metadata fields.
pub fn request_has_native_document_options(req: &NormalizedFlatRequest) -> bool {
    req.items.iter().any(|item| {
        let attachments = match &item.block {
            FlatBlock::Media(media) => std::slice::from_ref(media),
            FlatBlock::ToolResult { attachments, .. } => attachments.as_slice(),
            _ => return false,
        };
        attachments.iter().any(|media| {
            media.media_options.as_ref().is_some_and(|options| {
                options.document_metadata.is_some() || options.spreadsheet_metadata.is_some()
            })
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
