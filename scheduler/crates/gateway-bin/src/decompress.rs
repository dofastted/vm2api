//! Bounded inbound HTTP request body decompression (`zstd`, `gzip`, `deflate`, `br`).
//!
//! Required by `#22` Iron Law 6: Codex CLI 0.173 sends `Content-Encoding: zstd` on HTTP
//! `/v1/responses` requests. Enforces a strict uncompressed byte limit via `Read::take`
//! to prevent zip/zstd decompression bombs.

use bytes::Bytes;
use http::HeaderMap;
use http::header::{CONTENT_ENCODING, CONTENT_LENGTH, HeaderValue};
use std::fmt;
use std::io::Read;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DecompressError {
    UnsupportedEncoding(String),
    PayloadTooLarge(usize),
    CorruptPayload {
        encoding: &'static str,
        detail: String,
    },
}

impl fmt::Display for DecompressError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedEncoding(enc) => write!(f, "unsupported Content-Encoding `{enc}`"),
            Self::PayloadTooLarge(limit) => {
                write!(
                    f,
                    "decompressed request body exceeds limit of {limit} bytes"
                )
            }
            Self::CorruptPayload { encoding, detail } => {
                write!(f, "corrupt `{encoding}` compressed request body: {detail}")
            }
        }
    }
}

impl std::error::Error for DecompressError {}

impl DecompressError {
    pub fn status_code(&self) -> http::StatusCode {
        match self {
            Self::UnsupportedEncoding(_) => http::StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Self::PayloadTooLarge(_) => http::StatusCode::PAYLOAD_TOO_LARGE,
            Self::CorruptPayload { .. } => http::StatusCode::BAD_REQUEST,
        }
    }
}

pub const MAX_CONTENT_ENCODING_LAYERS: usize = 4;

/// Decompresses `raw` according to all `headers["content-encoding"]` values (if present and
/// non-identity), enforcing `max_uncompressed_bytes` and `MAX_CONTENT_ENCODING_LAYERS`. When
/// decompression occurs, strips `content-encoding` and updates `content-length` on `headers` so
/// downstream handlers or Node fallback proxies see a self-consistent uncompressed HTTP request.
pub fn decompress_request_body_if_encoded(
    headers: &mut HeaderMap,
    raw: Bytes,
    max_uncompressed_bytes: usize,
) -> Result<Bytes, DecompressError> {
    if !headers.contains_key(CONTENT_ENCODING) {
        return Ok(raw);
    }

    let mut encodings: Vec<String> = Vec::new();
    for enc_val in headers.get_all(CONTENT_ENCODING) {
        let enc_raw = enc_val.to_str().map_err(|_| {
            DecompressError::UnsupportedEncoding("<non-ascii content-encoding>".to_owned())
        })?;
        for token in enc_raw.split(',') {
            let norm = token.trim().to_ascii_lowercase();
            if !norm.is_empty() && norm != "identity" {
                encodings.push(norm);
            }
        }
    }

    if encodings.is_empty() {
        headers.remove(CONTENT_ENCODING);
        return Ok(raw);
    }
    if encodings.len() > MAX_CONTENT_ENCODING_LAYERS {
        return Err(DecompressError::UnsupportedEncoding(format!(
            "too many stacked Content-Encoding layers ({} > {MAX_CONTENT_ENCODING_LAYERS})",
            encodings.len()
        )));
    }
    let mut current = raw;
    // RFC 9110 §8.4: multiple Content-Encoding layers are decoded in reverse order of application.
    for enc in encodings.iter().rev() {
        current = decode_single_layer(enc, &current, max_uncompressed_bytes)?;
    }

    headers.remove(CONTENT_ENCODING);
    if let Ok(len_hdr) = HeaderValue::from_str(&current.len().to_string()) {
        headers.insert(CONTENT_LENGTH, len_hdr);
    } else {
        headers.remove(CONTENT_LENGTH);
    }

    Ok(current)
}

fn decode_single_layer(
    enc: &str,
    input: &[u8],
    max_bytes: usize,
) -> Result<Bytes, DecompressError> {
    match enc {
        "zstd" | "x-zstd" => {
            let decoder = zstd::stream::read::Decoder::new(input).map_err(|e| {
                DecompressError::CorruptPayload {
                    encoding: "zstd",
                    detail: e.to_string(),
                }
            })?;
            read_bounded(decoder, "zstd", max_bytes)
        }
        "gzip" | "x-gzip" => {
            let decoder = flate2::read::MultiGzDecoder::new(input);
            read_bounded(decoder, "gzip", max_bytes)
        }
        "deflate" => {
            let decoder = flate2::read::ZlibDecoder::new(input);
            match read_bounded(decoder, "deflate", max_bytes) {
                Ok(out) => Ok(out),
                Err(DecompressError::PayloadTooLarge(lim)) => {
                    Err(DecompressError::PayloadTooLarge(lim))
                }
                Err(_) => {
                    // Fallback to raw RFC 1951 deflate stream when zlib header is absent.
                    let raw_def = flate2::read::DeflateDecoder::new(input);
                    read_bounded(raw_def, "deflate", max_bytes)
                }
            }
        }
        "br" => {
            let decoder = brotli::Decompressor::new(input, 16 * 1024);
            read_bounded(decoder, "br", max_bytes)
        }
        other => Err(DecompressError::UnsupportedEncoding(other.to_owned())),
    }
}

fn read_bounded<R: Read>(
    reader: R,
    encoding_name: &'static str,
    max_bytes: usize,
) -> Result<Bytes, DecompressError> {
    let cap = max_bytes.saturating_add(1);
    let mut limited = reader.take(cap as u64);
    let mut out = Vec::with_capacity(max_bytes.min(64 * 1024));
    limited
        .read_to_end(&mut out)
        .map_err(|e| DecompressError::CorruptPayload {
            encoding: encoding_name,
            detail: e.to_string(),
        })?;
    if out.len() > max_bytes {
        return Err(DecompressError::PayloadTooLarge(max_bytes));
    }
    Ok(Bytes::from(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn decompresses_zstd_gzip_br_and_enforces_bomb_limit() {
        let original = br#"{"model":"gpt-5.2-codex","input":"hello from zstd codex cli"}"#;

        // 1. zstd
        let zstd_bytes = zstd::stream::encode_all(&original[..], 1).unwrap();
        let mut h_zstd = HeaderMap::new();
        h_zstd.insert(CONTENT_ENCODING, HeaderValue::from_static("zstd"));
        let out_zstd =
            decompress_request_body_if_encoded(&mut h_zstd, Bytes::from(zstd_bytes), 4096).unwrap();
        assert_eq!(out_zstd.as_ref(), original);
        assert!(h_zstd.get(CONTENT_ENCODING).is_none());

        // 2. gzip
        let mut gz_enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz_enc.write_all(original).unwrap();
        let gz_bytes = gz_enc.finish().unwrap();
        let mut h_gz = HeaderMap::new();
        h_gz.insert(CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        let out_gz =
            decompress_request_body_if_encoded(&mut h_gz, Bytes::from(gz_bytes), 4096).unwrap();
        assert_eq!(out_gz.as_ref(), original);

        // 3. brotli
        let mut br_bytes = Vec::new();
        {
            let mut br_enc = brotli::CompressorWriter::new(&mut br_bytes, 4096, 4, 20);
            br_enc.write_all(original).unwrap();
        }
        let mut h_br = HeaderMap::new();
        h_br.insert(CONTENT_ENCODING, HeaderValue::from_static("br"));
        let out_br =
            decompress_request_body_if_encoded(&mut h_br, Bytes::from(br_bytes), 4096).unwrap();
        assert_eq!(out_br.as_ref(), original);

        // 4. Zip bomb limit guard
        let big = vec![b'A'; 8192];
        let big_zstd = zstd::stream::encode_all(&big[..], 1).unwrap();
        let mut h_bomb = HeaderMap::new();
        h_bomb.insert(CONTENT_ENCODING, HeaderValue::from_static("zstd"));
        let err = decompress_request_body_if_encoded(&mut h_bomb, Bytes::from(big_zstd), 1024)
            .unwrap_err();
        assert_eq!(err, DecompressError::PayloadTooLarge(1024));
    }

    #[test]
    fn decodes_multiple_content_encoding_headers_and_caps_stacked_layers() {
        let original = br#"{"model":"gpt-5.2-codex","input":"multi-header content-encoding"}"#;

        // Applied in order: gzip first, then zstd on top -> two separate Content-Encoding headers.
        let mut gz_enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz_enc.write_all(original).unwrap();
        let gz_bytes = gz_enc.finish().unwrap();
        let gz_then_zstd = zstd::stream::encode_all(&gz_bytes[..], 1).unwrap();

        let mut headers = HeaderMap::new();
        headers.append(CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        headers.append(CONTENT_ENCODING, HeaderValue::from_static("zstd"));
        let decoded =
            decompress_request_body_if_encoded(&mut headers, Bytes::from(gz_then_zstd), 4096)
                .unwrap();
        assert_eq!(decoded.as_ref(), original);
        assert!(headers.get(CONTENT_ENCODING).is_none());
        assert_eq!(
            headers.get(CONTENT_LENGTH).unwrap().to_str().unwrap(),
            original.len().to_string()
        );

        // More than MAX_CONTENT_ENCODING_LAYERS stacked encodings is rejected as 415.
        let mut stacked = HeaderMap::new();
        stacked.insert(
            CONTENT_ENCODING,
            HeaderValue::from_static("gzip, gzip, gzip, gzip, gzip"),
        );
        let err = decompress_request_body_if_encoded(&mut stacked, Bytes::from_static(b"x"), 4096)
            .unwrap_err();
        assert_eq!(err.status_code(), http::StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
}
