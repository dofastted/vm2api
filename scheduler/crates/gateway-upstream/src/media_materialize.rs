//! C4 Async Remote Image Materialization & Dimension Validation (`gateway-upstream`).
//!
//! Keeps `gateway-ir` and `gateway-sanitize` 100% pure in-memory / zero-IO while allowing
//! outbound channels that require inline base64 images (or enforce dimension caps) to
//! materialize `http://` / `https://` image URLs asynchronously before `AttemptDraft` creation.

use crate::error::GatewayError;
use base64::Engine;
use compact_str::CompactString;
use futures_util::StreamExt;
use gateway_ir::{FlatBlock, FlatMedia, MediaKind, MediaSource, NormalizedFlatRequest};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::Duration;

pub const DEFAULT_MAX_REMOTE_IMAGE_BYTES: usize = 20 * 1024 * 1024;
pub const DEFAULT_MAX_IMAGE_DIMENSION_PX: u32 = 8_000;
pub const DEFAULT_REMOTE_IMAGE_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ImageMetadata {
    pub media_type: &'static str,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug)]
pub struct RemoteImageMaterializeOptions {
    pub max_bytes: usize,
    pub max_dimension_px: u32,
    pub fetch_timeout: Duration,
    /// SSRF guard: rejects `localhost`, `.local`/`.internal` hostnames, loopback, RFC1918 private,
    /// link-local (`169.254.0.0/16` / `fe80::/10`), CGNAT (`100.64.0.0/10`), and ULA (`fc00::/7`) IPs.
    pub block_private_ips: bool,
}

impl Default for RemoteImageMaterializeOptions {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_MAX_REMOTE_IMAGE_BYTES,
            max_dimension_px: DEFAULT_MAX_IMAGE_DIMENSION_PX,
            fetch_timeout: DEFAULT_REMOTE_IMAGE_TIMEOUT,
            block_private_ips: true,
        }
    }
}

pub fn is_disallowed_remote_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_disallowed_ipv4(v4),
        IpAddr::V6(v6) => is_disallowed_ipv6(v6),
    }
}

fn is_disallowed_ipv4(v4: Ipv4Addr) -> bool {
    let oct = v4.octets();
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_unspecified()
        || v4.is_broadcast()
        || v4.is_multicast()
        || v4.is_documentation()
        // 0.0.0.0/8 ("this network")
        || oct[0] == 0
        // 100.64.0.0/10 (Shared Address Space / CGNAT)
        || (oct[0] == 100 && (oct[1] & 0xC0) == 64)
        // 198.18.0.0/15 (Benchmarking)
        || (oct[0] == 198 && (oct[1] == 18 || oct[1] == 19))
}

fn is_disallowed_ipv6(v6: Ipv6Addr) -> bool {
    if let Some(mapped_v4) = v6.to_ipv4_mapped() {
        return is_disallowed_ipv4(mapped_v4);
    }
    let segs = v6.segments();
    v6.is_loopback()
        || v6.is_unspecified()
        || v6.is_multicast()
        // fc00::/7 (Unique Local Address)
        || (segs[0] & 0xFE00) == 0xFC00
        // fe80::/10 (Link-Local Unicast)
        || (segs[0] & 0xFFC0) == 0xFE80
        // 2001:db8::/32 (Documentation)
        || (segs[0] == 0x2001 && segs[1] == 0x0DB8)
}

async fn validate_remote_image_url_ssrf(
    url_str: &str,
    block_private_ips: bool,
) -> Result<(), GatewayError> {
    let parsed = reqwest::Url::parse(url_str).map_err(|e| {
        GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(format!(
            "invalid remote image URL `{url_str}`: {e}"
        )))
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(GatewayError::Proto(
            gateway_proto::ProtoError::InvalidRequest(format!(
                "unsupported remote image URL scheme `{}`",
                parsed.scheme()
            )),
        ));
    }
    let Some(host_str) = parsed.host_str() else {
        return Err(GatewayError::Proto(
            gateway_proto::ProtoError::InvalidRequest(format!(
                "remote image URL `{url_str}` missing host"
            )),
        ));
    };

    if !block_private_ips {
        return Ok(());
    }

    let clean_host = host_str
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if clean_host.is_empty()
        || clean_host == "localhost"
        || clean_host.ends_with(".localhost")
        || clean_host.ends_with(".local")
        || clean_host.ends_with(".internal")
        || clean_host == "metadata.google.internal"
    {
        return Err(GatewayError::Proto(
            gateway_proto::ProtoError::InvalidRequest(format!(
                "SSRF guard blocked private/local image host `{host_str}`"
            )),
        ));
    }

    if let Ok(literal_ip) = clean_host.parse::<IpAddr>() {
        if is_disallowed_remote_ip(literal_ip) {
            return Err(GatewayError::Proto(
                gateway_proto::ProtoError::InvalidRequest(format!(
                    "SSRF guard blocked non-public IP `{literal_ip}` in remote image URL"
                )),
            ));
        }
        return Ok(());
    }

    let port = parsed.port_or_known_default().unwrap_or(443);
    let addrs = tokio::net::lookup_host((clean_host.as_str(), port))
        .await
        .map_err(|e| {
            GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(format!(
                "failed resolving remote image host `{host_str}`: {e}"
            )))
        })?;

    let mut resolved_any = false;
    for sa in addrs {
        resolved_any = true;
        if is_disallowed_remote_ip(sa.ip()) {
            return Err(GatewayError::Proto(
                gateway_proto::ProtoError::InvalidRequest(format!(
                    "SSRF guard blocked host `{host_str}` resolving to non-public IP `{}`",
                    sa.ip()
                )),
            ));
        }
    }
    if !resolved_any {
        return Err(GatewayError::Proto(
            gateway_proto::ProtoError::InvalidRequest(format!(
                "remote image host `{host_str}` resolved to zero addresses"
            )),
        ));
    }
    Ok(())
}

/// Validates PNG, JPEG, GIF, and WebP headers & dimensions without external C image libraries.
pub fn validate_image_dimensions(
    bytes: &[u8],
    max_dimension_px: u32,
) -> Result<ImageMetadata, String> {
    let info = inspect_image_header(bytes)?;
    if info.width == 0 || info.height == 0 {
        return Err(format!(
            "invalid zero image dimensions ({}x{})",
            info.width, info.height
        ));
    }
    if max_dimension_px > 0 && (info.width > max_dimension_px || info.height > max_dimension_px) {
        return Err(format!(
            "image dimensions {}x{} exceed maximum allowed {}px",
            info.width, info.height, max_dimension_px
        ));
    }
    Ok(info)
}

fn inspect_image_header(bytes: &[u8]) -> Result<ImageMetadata, String> {
    // 1. PNG: 8-byte signature + IHDR chunk at offset 8..24
    if bytes.len() >= 24 && bytes.starts_with(b"\x89PNG\r\n\x1a\n") && &bytes[12..16] == b"IHDR" {
        let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        return Ok(ImageMetadata {
            media_type: "image/png",
            width,
            height,
        });
    }

    // 2. GIF87a / GIF89a: logical screen width/height at offset 6..10 (little-endian)
    if bytes.len() >= 10 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        let width = u16::from_le_bytes([bytes[6], bytes[7]]) as u32;
        let height = u16::from_le_bytes([bytes[8], bytes[9]]) as u32;
        return Ok(ImageMetadata {
            media_type: "image/gif",
            width,
            height,
        });
    }

    // 3. WebP: RIFF....WEBP
    if bytes.len() >= 30 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        let chunk = &bytes[12..16];
        if chunk == b"VP8X" {
            let width = 1 + u32::from_le_bytes([bytes[24], bytes[25], bytes[26], 0]);
            let height = 1 + u32::from_le_bytes([bytes[27], bytes[28], bytes[29], 0]);
            return Ok(ImageMetadata {
                media_type: "image/webp",
                width,
                height,
            });
        } else if chunk == b"VP8 " && bytes.len() >= 30 {
            let width = (u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3fff) as u32;
            let height = (u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3fff) as u32;
            return Ok(ImageMetadata {
                media_type: "image/webp",
                width,
                height,
            });
        } else if chunk == b"VP8L" && bytes.len() >= 25 {
            let b0 = bytes[21] as u32;
            let b1 = bytes[22] as u32;
            let b2 = bytes[23] as u32;
            let b3 = bytes[24] as u32;
            let width = 1 + (b0 | ((b1 & 0x3f) << 8));
            let height = 1 + ((b1 >> 6) | (b2 << 2) | ((b3 & 0x0f) << 10));
            return Ok(ImageMetadata {
                media_type: "image/webp",
                width,
                height,
            });
        }
    }

    // 4. JPEG: FF D8 ... scan for SOF0..SOF3/SOF5..SOF7/SOF9..SOF11/SOF13..SOF15
    if bytes.len() >= 4 && bytes[0] == 0xff && bytes[1] == 0xd8 {
        let mut i = 2usize;
        while i + 8 < bytes.len() {
            if bytes[i] != 0xff {
                i += 1;
                continue;
            }
            while i < bytes.len() && bytes[i] == 0xff {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            let marker = bytes[i];
            i += 1;
            if marker == 0xd9 || marker == 0xda {
                break;
            }
            if matches!(marker, 0x01 | 0xd0..=0xd7) {
                continue;
            }
            if i + 2 > bytes.len() {
                break;
            }
            let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
            if seg_len < 2 || i + seg_len > bytes.len() {
                break;
            }
            let is_sof = matches!(
                marker,
                0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf
            );
            if is_sof && seg_len >= 7 {
                let height = u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]) as u32;
                let width = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
                return Ok(ImageMetadata {
                    media_type: "image/jpeg",
                    width,
                    height,
                });
            }
            i += seg_len;
        }
    }

    Err(
        "unrecognized or truncated image binary header (expected PNG, JPEG, GIF, or WebP)"
            .to_owned(),
    )
}

/// Fetches and validates remote HTTP(S) image URLs in `req.items`, replacing them in-place with
/// base64 `MediaSource::Base64` payloads.
pub async fn materialize_remote_image_sources(
    req: &mut NormalizedFlatRequest,
    client: &reqwest::Client,
    opts: &RemoteImageMaterializeOptions,
) -> Result<usize, GatewayError> {
    if !req.facts.has_remote_images {
        return Ok(0);
    }

    let mut count = 0usize;
    for item in &mut req.items {
        match &mut item.block {
            FlatBlock::Media(media) => {
                if materialize_one_media(media, client, opts).await? {
                    count += 1;
                }
            }
            FlatBlock::ToolResult { attachments, .. } => {
                for media in attachments {
                    if materialize_one_media(media, client, opts).await? {
                        count += 1;
                    }
                }
            }
            _ => {}
        }
    }
    req.facts.has_remote_images = false;
    Ok(count)
}

async fn materialize_one_media(
    media: &mut FlatMedia,
    client: &reqwest::Client,
    opts: &RemoteImageMaterializeOptions,
) -> Result<bool, GatewayError> {
    if media.kind != MediaKind::Image {
        return Ok(false);
    }
    let url = match &media.source {
        MediaSource::Url { url } if url.starts_with("http://") || url.starts_with("https://") => {
            url.clone()
        }
        _ => return Ok(false),
    };

    validate_remote_image_url_ssrf(&url, opts.block_private_ips).await?;

    let resp = client
        .get(&url)
        .timeout(opts.fetch_timeout)
        .send()
        .await
        .map_err(|e| {
            GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(format!(
                "failed to fetch remote image `{url}`: {e}"
            )))
        })?;

    if !resp.status().is_success() {
        return Err(GatewayError::Proto(
            gateway_proto::ProtoError::InvalidRequest(format!(
                "remote image `{url}` returned HTTP {}",
                resp.status().as_u16()
            )),
        ));
    }

    let mut raw = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.map_err(|e| {
            GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(format!(
                "failed reading remote image `{url}`: {e}"
            )))
        })?;
        if raw.len().saturating_add(chunk.len()) > opts.max_bytes {
            return Err(GatewayError::Proto(
                gateway_proto::ProtoError::InvalidRequest(format!(
                    "remote image `{url}` exceeds maximum size of {} bytes",
                    opts.max_bytes
                )),
            ));
        }
        raw.extend_from_slice(&chunk);
    }

    let meta = validate_image_dimensions(&raw, opts.max_dimension_px).map_err(|msg| {
        GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(format!(
            "invalid remote image `{url}`: {msg}"
        )))
    })?;

    let b64 = base64::engine::general_purpose::STANDARD.encode(&raw);
    media.media_type = CompactString::const_new(meta.media_type);
    media.source = MediaSource::Base64 { data: b64 };
    Ok(true)
}
