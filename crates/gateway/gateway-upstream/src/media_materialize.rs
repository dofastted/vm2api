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
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

pub const DEFAULT_MAX_REMOTE_IMAGE_BYTES: usize = 20 * 1024 * 1024;
pub const DEFAULT_MAX_IMAGE_DIMENSION_PX: u32 = 8_000;
pub const DEFAULT_REMOTE_IMAGE_TIMEOUT: Duration = Duration::from_secs(15);
pub const DEFAULT_MAX_REMOTE_IMAGE_REDIRECTS: usize = 3;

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
    pub max_redirects: usize,
    /// SSRF guard: rejects embedded credentials, zone IDs, `localhost`/`.local`/`.internal`/
    /// `metadata.goog`/`.home.arpa` hostnames, loopback, RFC1918 private, link-local
    /// (`169.254.0.0/16` / `fe80::/10`), site-local (`fec0::/10`), CGNAT (`100.64.0.0/10`),
    /// `192.0.0.0/24`, `240.0.0.0/4`, ULA (`fc00::/7`), IPv4-mapped/compatible (`::ffff:0:0/96`,
    /// `::/96`), NAT64 (`64:ff9b::/96`, `64:ff9b:1::/48`), and 6to4 (`2002::/16`) IPs, and pins
    /// the validated resolved `SocketAddr` on an isolated `no_proxy` + `Policy::none()` client.
    pub block_private_ips: bool,
}

impl Default for RemoteImageMaterializeOptions {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_MAX_REMOTE_IMAGE_BYTES,
            max_dimension_px: DEFAULT_MAX_IMAGE_DIMENSION_PX,
            fetch_timeout: DEFAULT_REMOTE_IMAGE_TIMEOUT,
            max_redirects: DEFAULT_MAX_REMOTE_IMAGE_REDIRECTS,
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
        // 192.0.0.0/24 (IETF protocol assignments)
        || (oct[0] == 192 && oct[1] == 0 && oct[2] == 0)
        // 198.18.0.0/15 (Benchmarking)
        || (oct[0] == 198 && (oct[1] == 18 || oct[1] == 19))
        // 240.0.0.0/4 (Reserved for future use)
        || oct[0] >= 240
}

fn embedded_ipv4(hi: u16, lo: u16) -> Ipv4Addr {
    Ipv4Addr::new((hi >> 8) as u8, hi as u8, (lo >> 8) as u8, lo as u8)
}

fn is_disallowed_ipv6(v6: Ipv6Addr) -> bool {
    if let Some(mapped_v4) = v6.to_ipv4_mapped() {
        return is_disallowed_ipv4(mapped_v4);
    }
    let segs = v6.segments();
    let lead_zero5 = segs[0] == 0 && segs[1] == 0 && segs[2] == 0 && segs[3] == 0 && segs[4] == 0;
    // ::/96 (unspecified ::, loopback ::1, and deprecated IPv4-compatible addresses)
    if lead_zero5 && segs[5] == 0 {
        if segs[6] == 0 && (segs[7] == 0 || segs[7] == 1) {
            return true;
        }
        return is_disallowed_ipv4(embedded_ipv4(segs[6], segs[7]));
    }
    // ::ffff:0:0:0/96 (RFC 2765 / RFC 6145 SIIT IPv4-translated addresses)
    if segs[0] == 0
        && segs[1] == 0
        && segs[2] == 0
        && segs[3] == 0
        && segs[4] == 0xFFFF
        && segs[5] == 0
    {
        return is_disallowed_ipv4(embedded_ipv4(segs[6], segs[7]));
    }
    // RFC 5214 ISATAP interface identifier (`::0:5efe:w.x.y.z` or `::200:5efe:w.x.y.z`)
    if (segs[4] & 0xFDFF) == 0
        && segs[5] == 0x5EFE
        && is_disallowed_ipv4(embedded_ipv4(segs[6], segs[7]))
    {
        return true;
    }
    // 64:ff9b::/96 (NAT64 well-known prefix)
    if segs[0] == 0x0064
        && segs[1] == 0xFF9B
        && segs[2] == 0
        && segs[3] == 0
        && segs[4] == 0
        && segs[5] == 0
    {
        return is_disallowed_ipv4(embedded_ipv4(segs[6], segs[7]));
    }
    // 64:ff9b:1::/48 (NAT64 local-use prefix)
    if segs[0] == 0x0064 && segs[1] == 0xFF9B && segs[2] == 0x0001 {
        return true;
    }
    // 2002::/16 (6to4 embedding IPv4 in segments 1..=2)
    if segs[0] == 0x2002 {
        return is_disallowed_ipv4(embedded_ipv4(segs[1], segs[2]));
    }
    // 2001:0000::/32 (RFC 4380 Teredo: server IPv4 in segments 2..=3, XOR-obfuscated client IPv4 in !segments 6..=7)
    if segs[0] == 0x2001 && segs[1] == 0x0000 {
        let server_v4 = embedded_ipv4(segs[2], segs[3]);
        let client_v4 = embedded_ipv4(!segs[6], !segs[7]);
        if is_disallowed_ipv4(server_v4) || is_disallowed_ipv4(client_v4) {
            return true;
        }
    }
    v6.is_loopback()
        || v6.is_unspecified()
        || v6.is_multicast()
        // 100::/64 (RFC 6666 Discard-Only Address Block)
        || (segs[0] == 0x0100 && segs[1] == 0 && segs[2] == 0 && segs[3] == 0)
        // 2001:2::/48 (RFC 5180 Benchmarking)
        || (segs[0] == 0x2001 && segs[1] == 0x0002 && segs[2] == 0)
        // fc00::/7 (Unique Local Address)
        || (segs[0] & 0xFE00) == 0xFC00
        // fe80::/10 (Link-Local Unicast)
        || (segs[0] & 0xFFC0) == 0xFE80
        // fec0::/10 (Deprecated Site-Local)
        || (segs[0] & 0xFFC0) == 0xFEC0
        // 2001:db8::/32 (Documentation)
        || (segs[0] == 0x2001 && segs[1] == 0x0DB8)
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct PinnedHost {
    raw_host: String,
    clean_host: String,
    addr: SocketAddr,
}

fn validate_resolved_addrs(
    host_str: &str,
    addrs: impl IntoIterator<Item = SocketAddr>,
) -> Result<SocketAddr, GatewayError> {
    let mut first_valid: Option<SocketAddr> = None;
    for sa in addrs {
        if is_disallowed_remote_ip(sa.ip()) {
            return Err(GatewayError::Proto(
                gateway_proto::ProtoError::InvalidRequest(format!(
                    "SSRF guard blocked host `{host_str}` resolving to non-public IP `{}`",
                    sa.ip()
                )),
            ));
        }
        if first_valid.is_none() {
            first_valid = Some(sa);
        }
    }
    first_valid.ok_or_else(|| {
        GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(format!(
            "remote image host `{host_str}` resolved to zero addresses"
        )))
    })
}

fn build_pinned_ssrf_client(
    pinned: Option<&PinnedHost>,
    timeout: Duration,
) -> Result<reqwest::Client, GatewayError> {
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(timeout);
    if let Some(p) = pinned {
        builder = builder.resolve(&p.raw_host, p.addr);
        if p.clean_host != p.raw_host {
            builder = builder.resolve(&p.clean_host, p.addr);
        }
    }
    builder.build().map_err(|e| {
        GatewayError::Upstream(format!("failed building SSRF-pinned HTTP client: {e}"))
    })
}

async fn validate_remote_image_url_ssrf_parsed(
    url_str: &str,
    block_private_ips: bool,
) -> Result<(reqwest::Url, Option<PinnedHost>), GatewayError> {
    let trimmed = url_str.trim();
    let parsed = reqwest::Url::parse(trimmed).map_err(|e| {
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
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(GatewayError::Proto(
            gateway_proto::ProtoError::InvalidRequest(
                "SSRF guard blocked embedded credentials in remote image URL".to_owned(),
            ),
        ));
    }
    let Some(host_str) = parsed.host_str() else {
        return Err(GatewayError::Proto(
            gateway_proto::ProtoError::InvalidRequest(format!(
                "remote image URL `{url_str}` missing host"
            )),
        ));
    };
    if host_str.contains('%') {
        return Err(GatewayError::Proto(
            gateway_proto::ProtoError::InvalidRequest(format!(
                "SSRF guard blocked zone identifier in remote image host `{host_str}`"
            )),
        ));
    }

    if !block_private_ips {
        return Ok((parsed, None));
    }

    let raw_host = host_str
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    let clean_host = raw_host.trim_end_matches('.').to_owned();
    if clean_host.is_empty()
        || clean_host == "localhost"
        || clean_host.ends_with(".localhost")
        || clean_host.ends_with(".local")
        || clean_host.ends_with(".internal")
        || clean_host == "metadata.google.internal"
        || clean_host == "metadata.goog"
        || clean_host.ends_with(".home.arpa")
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
        return Ok((parsed, None));
    }

    let port = parsed.port_or_known_default().unwrap_or(443);
    let addrs = tokio::net::lookup_host((clean_host.as_str(), port))
        .await
        .map_err(|e| {
            GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(format!(
                "failed resolving remote image host `{host_str}`: {e}"
            )))
        })?;

    let addr = validate_resolved_addrs(host_str, addrs)?;
    Ok((
        parsed,
        Some(PinnedHost {
            raw_host,
            clean_host,
            addr,
        }),
    ))
}

#[cfg(test)]
async fn validate_remote_image_url_ssrf(
    url_str: &str,
    block_private_ips: bool,
) -> Result<Option<PinnedHost>, GatewayError> {
    validate_remote_image_url_ssrf_parsed(url_str, block_private_ips)
        .await
        .map(|(_, pinned)| pinned)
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

    // 3. WebP: RIFF....WEBP (VP8L needs >= 25 bytes; VP8 / VP8X need >= 30 bytes)
    if bytes.len() >= 25 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        let chunk = &bytes[12..16];
        if chunk == b"VP8X" && bytes.len() >= 30 {
            let width = 1 + u32::from_le_bytes([bytes[24], bytes[25], bytes[26], 0]);
            let height = 1 + u32::from_le_bytes([bytes[27], bytes[28], bytes[29], 0]);
            return Ok(ImageMetadata {
                media_type: "image/webp",
                width,
                height,
            });
        } else if chunk == b"VP8 "
            && bytes.len() >= 30
            && bytes[23] == 0x9d
            && bytes[24] == 0x01
            && bytes[25] == 0x2a
        {
            let width = (u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3fff) as u32;
            let height = (u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3fff) as u32;
            return Ok(ImageMetadata {
                media_type: "image/webp",
                width,
                height,
            });
        } else if chunk == b"VP8L" && bytes.len() >= 25 && bytes[20] == 0x2f {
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
            if matches!(marker, 0x00 | 0x01 | 0xd0..=0xd7) {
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

fn is_allowed_remote_image_content_type(raw_ct: &str) -> bool {
    let mime = raw_ct
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    mime.is_empty()
        || matches!(
            mime.as_str(),
            "image/png"
                | "image/jpeg"
                | "image/jpg"
                | "image/webp"
                | "image/gif"
                | "application/octet-stream"
                | "binary/octet-stream"
        )
}

/// Fetches and validates a single remote HTTP(S) image URL using the SSRF-pinned client,
/// redirect/timeout/20 MiB caps, and binary dimension checks, returning `(media_type, base64_data)`.
pub async fn fetch_remote_image_base64(
    url: &str,
    opts: &RemoteImageMaterializeOptions,
) -> Result<(&'static str, String), GatewayError> {
    let initial_url = url.trim().to_owned();
    let deadline = tokio::time::Instant::now() + opts.fetch_timeout;
    let mut current_url = initial_url.clone();
    let mut final_resp = None;

    for hop in 0..=opts.max_redirects {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(GatewayError::UpstreamTimeout(format!(
                "timed out fetching remote image `{initial_url}`"
            )));
        }
        let (parsed_url, pinned) =
            validate_remote_image_url_ssrf_parsed(&current_url, opts.block_private_ips).await?;
        let hop_client = build_pinned_ssrf_client(pinned.as_ref(), remaining)?;
        let resp = hop_client
            .get(parsed_url.as_str())
            .timeout(remaining)
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    GatewayError::UpstreamTimeout(format!(
                        "timed out fetching remote image `{current_url}`: {e}"
                    ))
                } else {
                    GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(format!(
                        "failed to fetch remote image `{current_url}`: {e}"
                    )))
                }
            })?;

        let status_code = resp.status().as_u16();
        if matches!(status_code, 301 | 302 | 303 | 307 | 308) {
            let location = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(format!(
                        "remote image `{current_url}` redirect HTTP {status_code} missing Location header"
                    )))
                })?;
            if hop >= opts.max_redirects {
                return Err(GatewayError::Proto(
                    gateway_proto::ProtoError::InvalidRequest(format!(
                        "remote image `{initial_url}` exceeded maximum redirect hops ({})",
                        opts.max_redirects
                    )),
                ));
            }
            let next_url = parsed_url.join(location).map_err(|e| {
                GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(format!(
                    "invalid redirect Location `{location}` for remote image `{current_url}`: {e}"
                )))
            })?;
            current_url = next_url.to_string();
            continue;
        }

        if !resp.status().is_success() {
            return Err(GatewayError::Proto(
                gateway_proto::ProtoError::InvalidRequest(format!(
                    "remote image `{current_url}` returned HTTP {status_code}"
                )),
            ));
        }
        final_resp = Some(resp);
        break;
    }

    let resp = final_resp.ok_or_else(|| {
        GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(format!(
            "remote image `{initial_url}` exceeded maximum redirect hops ({})",
            opts.max_redirects
        )))
    })?;

    if let Some(raw_ct) = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    {
        if !is_allowed_remote_image_content_type(raw_ct) {
            return Err(GatewayError::Proto(
                gateway_proto::ProtoError::InvalidRequest(format!(
                    "unsupported remote image content-type `{raw_ct}` for `{current_url}`"
                )),
            ));
        }
    }

    if let Some(declared_len) = resp.content_length() {
        if declared_len > opts.max_bytes as u64 {
            return Err(GatewayError::Proto(
                gateway_proto::ProtoError::InvalidRequest(format!(
                    "remote image `{current_url}` declared Content-Length {declared_len} exceeds maximum size of {} bytes",
                    opts.max_bytes
                )),
            ));
        }
    }

    let mut raw = Vec::new();
    let mut stream = resp.bytes_stream();
    loop {
        let next = match tokio::time::timeout_at(deadline, stream.next()).await {
            Ok(Some(res)) => res,
            Ok(None) => break,
            Err(_) => {
                return Err(GatewayError::UpstreamTimeout(format!(
                    "timed out reading remote image `{current_url}`"
                )));
            }
        };
        let chunk = next.map_err(|e| {
            if e.is_timeout() {
                GatewayError::UpstreamTimeout(format!(
                    "timed out reading remote image `{current_url}`: {e}"
                ))
            } else {
                GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(format!(
                    "failed reading remote image `{current_url}`: {e}"
                )))
            }
        })?;
        if raw.len().saturating_add(chunk.len()) > opts.max_bytes {
            return Err(GatewayError::Proto(
                gateway_proto::ProtoError::InvalidRequest(format!(
                    "remote image `{current_url}` exceeds maximum size of {} bytes",
                    opts.max_bytes
                )),
            ));
        }
        raw.extend_from_slice(&chunk);
    }

    let meta = validate_image_dimensions(&raw, opts.max_dimension_px).map_err(|msg| {
        GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(format!(
            "invalid remote image `{current_url}`: {msg}"
        )))
    })?;

    let b64 = base64::engine::general_purpose::STANDARD.encode(&raw);
    Ok((meta.media_type, b64))
}

/// Fetches and validates a remote HTTP(S) image URL and returns a canonical `data:<mime>;base64,...` URI.
pub async fn fetch_remote_image_as_data_url(
    url: &str,
    opts: &RemoteImageMaterializeOptions,
) -> Result<String, GatewayError> {
    let (media_type, b64) = fetch_remote_image_base64(url, opts).await?;
    Ok(format!("data:{media_type};base64,{b64}"))
}

async fn materialize_one_media(
    media: &mut FlatMedia,
    _client: &reqwest::Client,
    opts: &RemoteImageMaterializeOptions,
) -> Result<bool, GatewayError> {
    if media.kind != MediaKind::Image {
        return Ok(false);
    }
    let initial_url = match &media.source {
        MediaSource::Url { url } if gateway_ir::is_remote_http_url_str(url) => {
            url.trim().to_owned()
        }
        _ => return Ok(false),
    };
    let (media_type, b64) = fetch_remote_image_base64(&initial_url, opts).await?;
    media.media_type = CompactString::const_new(media_type);
    media.source = MediaSource::Base64 { data: b64 };
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gateway_ir::{FlatItem, FlatRole, RoutingFacts, WireProtocol};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn rust_ssrf_single_violation_parity_and_dns_pinning() {
        // Public baseline (including public embedded IPv4 forms) must remain allowed.
        for pub_ip in [
            "93.184.216.34",
            "8.8.8.8",
            "2606:2800:220:1:248:1893:25c8:1946",
            "::ffff:93.184.216.34",
            "::93.184.216.34",
            "64:ff9b::93.184.216.34",
            "2002:5db8:d822::1",
        ] {
            let ip: IpAddr = pub_ip.parse().unwrap();
            assert!(!is_disallowed_remote_ip(ip), "expected public IP {pub_ip}");
        }

        // Single-violation disallowed IPv4 & IPv6 classes (parity with Node remote-image-materialize.mjs).
        for blocked_ip in [
            "0.0.0.0",
            "0.1.2.3",
            "10.0.0.1",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "192.0.0.1",
            "192.0.2.1",
            "192.168.1.1",
            "198.18.0.1",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::127.0.0.1",
            "::169.254.169.254",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "64:ff9b::169.254.169.254",
            "64:ff9b::10.0.0.1",
            "64:ff9b:1::93.184.216.34",
            "2002:7f00:1::1",
            "2002:a9fe:a9fe::1",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "fec0::1",
            "ff02::1",
            "2001:db8::1",
        ] {
            let ip: IpAddr = blocked_ip.parse().unwrap();
            assert!(
                is_disallowed_remote_ip(ip),
                "expected blocked IP {blocked_ip}"
            );
        }

        // Non-http(s) schemes.
        for bad_scheme in [
            "file:///etc/passwd",
            "ftp://93.184.216.34/a.png",
            "gopher://93.184.216.34/a.png",
        ] {
            let err = validate_remote_image_url_ssrf(bad_scheme, true)
                .await
                .unwrap_err();
            assert!(
                err.to_string()
                    .contains("unsupported remote image URL scheme")
            );
        }

        // Embedded credentials rejected regardless of block_private_ips.
        for cred_url in [
            "https://user:pass@93.184.216.34/a.png",
            "https://user@93.184.216.34/a.png",
            "https://:pass@93.184.216.34/a.png",
        ] {
            for block in [true, false] {
                let err = validate_remote_image_url_ssrf(cred_url, block)
                    .await
                    .unwrap_err();
                assert!(
                    err.to_string().contains("embedded credentials"),
                    "expected embedded credentials block for {cred_url} (block={block}), got: {err}"
                );
            }
        }

        // Disallowed hostnames (including metadata.goog, .home.arpa, trailing dot).
        for host in [
            "localhost",
            "sub.localhost",
            "printer.local",
            "metadata.google.internal",
            "service.internal",
            "metadata.goog",
            "metadata.goog.",
            "router.home.arpa",
        ] {
            let err = validate_remote_image_url_ssrf(&format!("https://{host}/a.png"), true)
                .await
                .unwrap_err();
            assert!(
                err.to_string()
                    .contains("SSRF guard blocked private/local image host"),
                "expected hostname block for {host}, got: {err}"
            );
        }

        // Literal public IP passes (returns None); newly-covered literal private/reserved IPs fail.
        assert_eq!(
            validate_remote_image_url_ssrf("https://93.184.216.34/a.png", true)
                .await
                .unwrap(),
            None
        );
        for lit in [
            "192.0.0.1",
            "240.0.0.1",
            "[::127.0.0.1]",
            "[64:ff9b::169.254.169.254]",
            "[64:ff9b:1::1]",
            "[2002:7f00:1::1]",
            "[fec0::1]",
        ] {
            let err = validate_remote_image_url_ssrf(&format!("https://{lit}/a.png"), true)
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("SSRF guard blocked non-public IP"),
                "expected literal IP block for {lit}, got: {err}"
            );
        }

        // Multi-record DNS validation checks EVERY returned address and returns first public addr.
        assert!(validate_resolved_addrs("empty.example", []).is_err());
        assert!(
            validate_resolved_addrs(
                "mixed.example",
                [
                    "93.184.216.34:443".parse().unwrap(),
                    "10.0.0.5:443".parse().unwrap(),
                ]
            )
            .is_err()
        );
        assert!(
            validate_resolved_addrs(
                "mixed-nat64.example",
                [
                    "93.184.216.34:443".parse().unwrap(),
                    "[64:ff9b::169.254.169.254]:443".parse().unwrap(),
                ]
            )
            .is_err()
        );
        let first: SocketAddr = "93.184.216.34:443".parse().unwrap();
        let second: SocketAddr = "1.1.1.1:443".parse().unwrap();
        assert_eq!(
            validate_resolved_addrs("ok.example", [first, second]).unwrap(),
            first
        );

        // End-to-end DNS pinning & Policy::none() redirect isolation against real loopback socket.
        // Uses RFC 6761 unresolvable `.invalid` hostname so success proves reqwest used the pinned
        // SocketAddr instead of performing a second DNS resolution.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req_text = String::from_utf8_lossy(&buf[..n]);
                let first_line = req_text.lines().next().unwrap_or("");
                let host_hdr = req_text
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("host:"))
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                if first_line.starts_with("GET /redir ") {
                    let resp = "HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest/meta-data/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else {
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        host_hdr.len(),
                        host_hdr
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            }
        });

        let pinned = PinnedHost {
            raw_host: "rebind.invalid".to_owned(),
            clean_host: "rebind.invalid".to_owned(),
            addr: local_addr,
        };
        let pinned_client =
            build_pinned_ssrf_client(Some(&pinned), Duration::from_secs(5)).unwrap();
        let ok_resp = pinned_client
            .get(format!(
                "http://rebind.invalid:{}/ok.png",
                local_addr.port()
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(ok_resp.status().as_u16(), 200);
        let echoed_host = ok_resp.text().await.unwrap();
        assert_eq!(
            echoed_host.to_ascii_lowercase(),
            format!("host: rebind.invalid:{}", local_addr.port())
        );

        // Trailing-dot hostname must also stay pinned to local_addr.
        let pinned_dot = PinnedHost {
            raw_host: "rebind.invalid.".to_owned(),
            clean_host: "rebind.invalid".to_owned(),
            addr: local_addr,
        };
        let pinned_dot_client =
            build_pinned_ssrf_client(Some(&pinned_dot), Duration::from_secs(5)).unwrap();
        let dot_resp = pinned_dot_client
            .get(format!(
                "http://rebind.invalid.:{}/ok.png",
                local_addr.port()
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(dot_resp.status().as_u16(), 200);

        // Redirects are NEVER followed (Policy::none() stays on 302 without touching 169.254.169.254).
        let redir_resp = pinned_client
            .get(format!("http://rebind.invalid:{}/redir", local_addr.port()))
            .send()
            .await
            .unwrap();
        assert_eq!(redir_resp.status().as_u16(), 302);
        srv.abort();

        // Public entrypoint rejects credentialed URL even with default reqwest::Client::new().
        let mut facts = RoutingFacts::new(WireProtocol::Gemini, "gemini-3.1-flash-image", false);
        facts.has_remote_images = true;
        let mut req = NormalizedFlatRequest::new(facts);
        req.items.push(FlatItem {
            turn_index: 0,
            role: FlatRole::User,
            block: FlatBlock::Media(FlatMedia {
                kind: MediaKind::Image,
                media_type: CompactString::const_new("image/png"),
                source: MediaSource::Url {
                    url: "https://user:pass@93.184.216.34/pic.png".to_owned(),
                },
                detail: None,
                filename: None,
                context: None,
                citations: None,
                video_metadata: None,
                media_resolution: None,
                media_options: None,
            }),
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: true,
        });
        let err = materialize_remote_image_sources(
            &mut req,
            &reqwest::Client::new(),
            &RemoteImageMaterializeOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("embedded credentials"));
    }

    #[tokio::test]
    async fn vp8l_short_webp_redirects_preflight_headers_and_case_insensitive_scheme() {
        // 1. Minimal 26-byte valid 1x1 lossless VP8L WebP (< 30 bytes) must parse cleanly.
        let minimal_vp8l: [u8; 26] = [
            b'R', b'I', b'F', b'F', 18, 0, 0, 0, b'W', b'E', b'B', b'P', b'V', b'P', b'8', b'L', 6,
            0, 0, 0, 0x2f, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        let meta = validate_image_dimensions(&minimal_vp8l, 8000).unwrap();
        assert_eq!(meta.media_type, "image/webp");
        assert_eq!((meta.width, meta.height), (1, 1));

        // VP8L without 0x2f signature byte must be rejected.
        let mut bad_vp8l = minimal_vp8l;
        bad_vp8l[20] = 0x00;
        assert!(validate_image_dimensions(&bad_vp8l, 8000).is_err());

        // 2. Local test server covering:
        //    - multi-hop relative redirect (/hop1 -> /hop2 -> 26B VP8L WebP)
        //    - SSRF redirect (/ssrf -> http://169.254.169.254/latest/meta-data/)
        //    - credentialed redirect (/cred -> http://user:pass@127.0.0.1/x.webp)
        //    - redirect loop (/loop -> /loop)
        //    - oversized Content-Length preflight (/oversize)
        //    - non-image Content-Type preflight (/html)
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let webp = minimal_vp8l;
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req_text = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req_text.lines().next().unwrap_or("");
                    if first_line.starts_with("GET /hop1 ") {
                        let _ = sock
                            .write_all(b"HTTP/1.1 302 Found\r\nLocation: /hop2\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    } else if first_line.starts_with("GET /hop2 ") {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: image/webp\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            webp.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(&webp).await;
                    } else if first_line.starts_with("GET /ssrf ") {
                        let _ = sock
                            .write_all(b"HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest/meta-data/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    } else if first_line.starts_with("GET /cred ") {
                        let hdr = format!(
                            "HTTP/1.1 302 Found\r\nLocation: http://user:pass@{addr}/hop2\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                    } else if first_line.starts_with("GET /loop ") {
                        let _ = sock
                            .write_all(b"HTTP/1.1 302 Found\r\nLocation: /loop\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    } else if first_line.starts_with("GET /oversize ") {
                        let _ = sock
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: image/webp\r\nContent-Length: 99999999\r\nConnection: close\r\n\r\n")
                            .await;
                    } else if first_line.starts_with("GET /html ") {
                        let _ = sock
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: 13\r\nConnection: close\r\n\r\n<html></html>")
                            .await;
                    } else if first_line.starts_with("GET /timeout-404 ") {
                        let _ = sock
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    } else if first_line.starts_with("GET /slow ") {
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        let _ = sock
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: image/webp\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    }
                });
            }
        });

        let make_req = |url: String| {
            let mut facts = RoutingFacts::new(WireProtocol::OpenAiChat, "gpt-5.4", false);
            facts.has_remote_images = true;
            let mut req = NormalizedFlatRequest::new(facts);
            req.items.push(FlatItem {
                turn_index: 0,
                role: FlatRole::User,
                block: FlatBlock::Media(FlatMedia {
                    kind: MediaKind::Image,
                    media_type: CompactString::const_new("application/octet-stream"),
                    source: MediaSource::Url { url },
                    detail: None,
                    filename: None,
                    context: None,
                    citations: None,
                    video_metadata: None,
                    media_resolution: None,
                    media_options: None,
                }),
                block_boundary: true,
                cache_ttl: None,
                cache_scope: None,
                is_system_context: false,
                readonly_protected: true,
            });
            req
        };

        let local_opts = RemoteImageMaterializeOptions {
            block_private_ips: false,
            max_bytes: 1024,
            ..RemoteImageMaterializeOptions::default()
        };
        let client = reqwest::Client::new();

        // Uppercase + whitespace-padded scheme + 2-hop redirect + 26B VP8L WebP succeeds.
        let mut ok_req = make_req(format!("  HTTP://{addr}/hop1  "));
        assert!(ok_req.items[0].block.has_readonly_asset());
        let count = materialize_remote_image_sources(&mut ok_req, &client, &local_opts)
            .await
            .unwrap();
        assert_eq!(count, 1);
        match &ok_req.items[0].block {
            FlatBlock::Media(m) => {
                assert_eq!(m.media_type.as_str(), "image/webp");
                assert_eq!(
                    m.source,
                    MediaSource::Base64 {
                        data: base64::engine::general_purpose::STANDARD.encode(minimal_vp8l),
                    }
                );
            }
            other => panic!("expected Media block, got {other:?}"),
        }

        // Credentialed redirect target is blocked even when block_private_ips=false!
        let mut cred_req = make_req(format!("http://{addr}/cred"));
        let cred_err = materialize_remote_image_sources(&mut cred_req, &client, &local_opts)
            .await
            .unwrap_err();
        assert!(cred_err.to_string().contains("embedded credentials"));

        // Redirect loop stops at max_redirects (3).
        let mut loop_req = make_req(format!("http://{addr}/loop"));
        let loop_err = materialize_remote_image_sources(&mut loop_req, &client, &local_opts)
            .await
            .unwrap_err();
        assert!(
            loop_err
                .to_string()
                .contains("exceeded maximum redirect hops")
        );

        // Oversized Content-Length and text/html Content-Type fail preflight immediately.
        let mut oversize_req = make_req(format!("http://{addr}/oversize"));
        let oversize_err =
            materialize_remote_image_sources(&mut oversize_req, &client, &local_opts)
                .await
                .unwrap_err();
        assert!(oversize_err.to_string().contains("Content-Length"));

        let mut html_req = make_req(format!("http://{addr}/html"));
        let html_err = materialize_remote_image_sources(&mut html_req, &client, &local_opts)
            .await
            .unwrap_err();
        assert!(
            html_err
                .to_string()
                .contains("unsupported remote image content-type")
        );

        let slow_opts = RemoteImageMaterializeOptions {
            block_private_ips: false,
            fetch_timeout: Duration::from_millis(120),
            ..RemoteImageMaterializeOptions::default()
        };
        let mut slow_req = make_req(format!("http://{addr}/slow"));
        let t_slow = std::time::Instant::now();
        let slow_err = materialize_remote_image_sources(&mut slow_req, &client, &slow_opts)
            .await
            .unwrap_err();
        assert!(
            t_slow.elapsed() < Duration::from_secs(1),
            "slow fetch took {:?}",
            t_slow.elapsed()
        );
        assert!(
            slow_err.is_timeout(),
            "expected UpstreamTimeout, got {slow_err:?}"
        );

        // A fast 404 whose URL happens to contain `"timeout"` MUST remain a client 400 Proto error,
        // never misclassified as `UpstreamTimeout` (504).
        let mut timeout_name_404 = make_req(format!("http://{addr}/timeout-404"));
        let err_404 = materialize_remote_image_sources(&mut timeout_name_404, &client, &slow_opts)
            .await
            .unwrap_err();
        assert!(
            !err_404.is_timeout() && matches!(err_404, GatewayError::Proto(_)),
            "URL containing 'timeout' returning HTTP 404 must not become UpstreamTimeout: {err_404:?}"
        );

        srv.abort();
    }

    #[test]
    fn ipv6_ssrf_guard_blocks_teredo_private_targets_and_rfc6666_rfc5180_blocks() {
        // Teredo XOR-obfuscated client IPv4 = 127.0.0.1 (~0x7f00 = 0x80ff, ~0x0001 = 0xfffe)
        let teredo_loopback: Ipv6Addr = "2001:0000:4136:e378:8000:63bf:80ff:fffe".parse().unwrap();
        assert!(is_disallowed_ipv6(teredo_loopback));

        // Teredo XOR-obfuscated client IPv4 = 169.254.169.254 (~0xa9fe = 0x5601)
        let teredo_imds: Ipv6Addr = "2001:0000:4136:e378:8000:63bf:5601:5601".parse().unwrap();
        assert!(is_disallowed_ipv6(teredo_imds));

        // Teredo server IPv4 = 10.0.0.1 (0x0a00:0x0001) with public XOR client 8.8.8.8 (~0x0808 = 0xf7f7)
        let teredo_priv_srv: Ipv6Addr = "2001:0000:0a00:0001:8000:63bf:f7f7:f7f7".parse().unwrap();
        assert!(is_disallowed_ipv6(teredo_priv_srv));

        // Teredo with public server 65.54.227.120 and public XOR client 8.8.8.8 remains allowed
        let teredo_public: Ipv6Addr = "2001:0000:4136:e378:8000:63bf:f7f7:f7f7".parse().unwrap();
        assert!(!is_disallowed_ipv6(teredo_public));

        // RFC 6666 discard-only (100::/64) & RFC 5180 benchmarking (2001:2::/48)
        assert!(is_disallowed_ipv6("100::1".parse().unwrap()));
        assert!(is_disallowed_ipv6("2001:2::1".parse().unwrap()));
        assert!(!is_disallowed_ipv6("2606:4700:4700::1111".parse().unwrap()));

        // SIIT IPv4-translated (`::ffff:0:w.x.y.z`) and ISATAP (`*:5efe:w.x.y.z`) private/loopback/IMDS targets
        assert!(is_disallowed_ipv6("::ffff:0:127.0.0.1".parse().unwrap()));
        assert!(is_disallowed_ipv6(
            "::ffff:0:169.254.169.254".parse().unwrap()
        ));
        assert!(!is_disallowed_ipv6(
            "::ffff:0:93.184.216.34".parse().unwrap()
        ));
        assert!(is_disallowed_ipv6(
            "2001:470:1f06::5efe:127.0.0.1".parse().unwrap()
        ));
        assert!(is_disallowed_ipv6(
            "2001:470:1f06::200:5efe:169.254.169.254".parse().unwrap()
        ));
        assert!(!is_disallowed_ipv6(
            "2001:470:1f06::200:5efe:93.184.216.34".parse().unwrap()
        ));

        // JPEG `FF 00` byte-stuffing before SOF0 must not desynchronize dimension inspection.
        let jpeg_with_stuffed_ff00 = [
            0xff, 0xd8, 0xff, 0x00, 0xff, 0xc0, 0x00, 0x0b, 0x08, 0x00, 0x20, 0x00, 0x40, 0x01,
            0x01, 0x11, 0x00, 0xff, 0xd9,
        ];
        let meta = validate_image_dimensions(&jpeg_with_stuffed_ff00, 8000).unwrap();
        assert_eq!(meta.media_type, "image/jpeg");
        assert_eq!((meta.width, meta.height), (64, 32));
    }
}
