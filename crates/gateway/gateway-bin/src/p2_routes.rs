//! P2 Native Public Routes & Parity Helpers:
//! - RFC-4648 Base64URL cursor & IANA TZif v1/v2/v3 midnight math (`GET /v1/me/usage`)
//! - Self-service `GET /v1/me/quota` & `GET /v1/me/usage`
//! - Model catalog `GET /v1/models`, `GET /models`, `GET /v1beta/models`, and single-model `GET`
//! - Account quota peek `GET /v1/usage`
//! - RFC-2046 `multipart/form-data` normalizer for `POST /v1/images/edits`

use crate::decompress::{DecompressError, decompress_request_body_if_encoded};
use crate::handover::InflightGuard;
use crate::proxy::{
    GatewayDataPlane, GatewayHttpState, GatewayRateLimiter, authenticate_and_gate_quota_bounded,
    authenticate_and_peek_quota, current_time_ms, extract_api_key_token_with_uri,
    extract_client_ip, extract_device_id, flatten_headers_lowercase, is_model_allowed_by_key,
    localized_error_response, proxy_http_streaming, rollback_rpm_bounded,
};
use axum::Json;
use axum::body::Body;
use axum::extract::Request;
use axum::http::header::{self, HeaderValue};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use compact_str::CompactString;
use gateway_ir::{AttemptIdMap, WireProtocol};
use gateway_risk::{PreDispatchDecision, PreDispatchInput};
use gateway_sanitize::redactor::NativeRedactor;
use gateway_store::{
    ApiKeyAuthRecord, BillingDelta, ConcurrencyPermit, FleetSnapshotStore, KeyRecentCursor,
    KeyUsagePeriodSpec, MASTER_API_KEY_ID, NO_ELIGIBLE_NODE_SENTINEL, PANEL_SESSION_KEY_PREFIX,
    QuotaCheckVerdict, StoreError, UsageLogRow, VmRuntimeRecord, WINDOW_1D_MS, WINDOW_5H_MS,
    WINDOW_7D_MS, check_api_key_quota,
};
use gateway_upstream::{
    DebugOutboundCapture, DebugRecordInput, DebugResponseCapture, ImageUsageInput,
    InboundEndpointKind, LeaseGuard, PricingChannelContext, UnifiedPricingInput,
    build_redactor_from_routing, build_request_debug_row, classify_model_family_and_virtual_pool,
    compute_model_mismatch, emit_sideband_observability, extract_upstream_error_type,
    format_utc_rfc3339_ms, group_id_for_log, resolve_request_log,
    should_force_sync_flush_for_request, summarize_schedule_error,
};
use scheduler_proto::{
    AcquireRequest, ApiKeyScope, BackendNodeConfig, ErrorClass, FailureReport, ModelFamily,
    NodeKey, NodeType, PoolBindingMode, PoolConfig, Provider, ScheduleError, SelectedNodeInfo,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

// ============================================================================
// Pure-Rust Base64 (Std & URL-safe) — zero Cargo.lock impact
// ============================================================================

const B64_STD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const B64_URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

pub fn encode_base64_with(input: &[u8], alphabet: &[u8; 64], pad: bool) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut i = 0;
    while i < input.len() {
        let b0 = input[i] as u32;
        let b1 = if i + 1 < input.len() {
            input[i + 1] as u32
        } else {
            0
        };
        let b2 = if i + 2 < input.len() {
            input[i + 2] as u32
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(alphabet[((triple >> 18) & 0x3F) as usize] as char);
        out.push(alphabet[((triple >> 12) & 0x3F) as usize] as char);
        if i + 1 < input.len() {
            out.push(alphabet[((triple >> 6) & 0x3F) as usize] as char);
        } else if pad {
            out.push('=');
        }
        if i + 2 < input.len() {
            out.push(alphabet[(triple & 0x3F) as usize] as char);
        } else if pad {
            out.push('=');
        }
        i += 3;
    }
    out
}

pub fn encode_base64_std(input: &[u8]) -> String {
    encode_base64_with(input, B64_STD, true)
}

pub fn encode_base64url_nopad(input: &[u8]) -> String {
    encode_base64_with(input, B64_URL, false)
}

pub fn decode_base64url(raw: &str) -> Option<Vec<u8>> {
    let s = raw.trim_end_matches('=');
    if s.is_empty() || s.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity((s.len() * 3) / 4);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    for b in s.bytes() {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return None,
        } as u32;
        buf = (buf << 6) | val;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    Some(out)
}

// ============================================================================
// Pure-Rust IANA TZif Parser + DST-safe zonedDayStartMs (`core/timezone.mjs`)
// ============================================================================

#[derive(Clone, Debug)]
struct TzifData {
    transitions: Vec<i64>,
    type_indices: Vec<u8>,
    gmtoffs: Vec<i32>,
    fallback_offset_sec: i32,
}

impl TzifData {
    fn offset_at_epoch_sec(&self, epoch_sec: i64) -> i32 {
        if self.transitions.is_empty() || epoch_sec < self.transitions[0] {
            return self.fallback_offset_sec;
        }
        let idx = self.transitions.partition_point(|&t| t <= epoch_sec);
        let t_pos = idx.saturating_sub(1);
        let type_idx = *self.type_indices.get(t_pos).unwrap_or(&0) as usize;
        *self
            .gmtoffs
            .get(type_idx)
            .unwrap_or(&self.fallback_offset_sec)
    }
}

fn parse_tzif_bytes(raw: &[u8]) -> Option<TzifData> {
    if raw.len() < 44 || &raw[..4] != b"TZif" {
        return None;
    }
    let version = raw[4];
    let read_be_u32 = |off: usize| -> Option<usize> {
        let b: [u8; 4] = raw.get(off..off + 4)?.try_into().ok()?;
        Some(u32::from_be_bytes(b) as usize)
    };
    let read_be_i32 = |off: usize| -> Option<i32> {
        let b: [u8; 4] = raw.get(off..off + 4)?.try_into().ok()?;
        Some(i32::from_be_bytes(b))
    };
    let read_be_i64 = |off: usize| -> Option<i64> {
        let b: [u8; 8] = raw.get(off..off + 8)?.try_into().ok()?;
        Some(i64::from_be_bytes(b))
    };

    // v2/v3 appends a second 64-bit TZif block after the v1 block.
    let (data_offset, time_size) = if version == b'2' || version == b'3' {
        let isut_1 = read_be_u32(20)?;
        let isstd_1 = read_be_u32(24)?;
        let leap_1 = read_be_u32(28)?;
        let time_1 = read_be_u32(32)?;
        let type_1 = read_be_u32(36)?;
        let char_1 = read_be_u32(40)?;
        let v1_body = time_1 * 5 + type_1 * 6 + char_1 + leap_1 * 8 + isstd_1 + isut_1;
        let hdr2 = 44 + v1_body;
        if raw.get(hdr2..hdr2 + 4) == Some(b"TZif") {
            (hdr2, 8usize)
        } else {
            (0usize, 4usize)
        }
    } else {
        (0usize, 4usize)
    };

    let time_cnt = read_be_u32(data_offset + 32)?;
    let type_cnt = read_be_u32(data_offset + 36)?;
    let mut cursor = data_offset + 44;

    let mut transitions = Vec::with_capacity(time_cnt);
    for _ in 0..time_cnt {
        let ts = if time_size == 8 {
            read_be_i64(cursor)?
        } else {
            read_be_i32(cursor)? as i64
        };
        transitions.push(ts);
        cursor += time_size;
    }

    let type_indices = raw.get(cursor..cursor + time_cnt)?.to_vec();
    cursor += time_cnt;

    let mut gmtoffs = Vec::with_capacity(type_cnt);
    for _ in 0..type_cnt {
        gmtoffs.push(read_be_i32(cursor)?);
        cursor += 6;
    }

    let fallback_offset_sec = gmtoffs.first().copied().unwrap_or(0);
    Some(TzifData {
        transitions,
        type_indices,
        gmtoffs,
        fallback_offset_sec,
    })
}

fn sanitize_zoneinfo_rel_path(tz: &str) -> Option<String> {
    let trimmed = tz.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('+')
        || trimmed.starts_with('-')
        || trimmed.starts_with('/')
        || trimmed.contains("..")
        || trimmed.contains('\\')
    {
        return None;
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'+'))
    {
        return None;
    }
    Some(trimmed.to_owned())
}

fn resolve_zoneinfo_file(zone: &str) -> Option<(String, TzifData)> {
    let rel = sanitize_zoneinfo_rel_path(zone)?;
    let root = Path::new("/usr/share/zoneinfo");
    if !root.is_dir() {
        return None;
    }
    let direct = root.join(&rel);
    if direct.is_file() {
        let bytes = std::fs::read(&direct).ok()?;
        let parsed = parse_tzif_bytes(&bytes)?;
        return Some((rel, parsed));
    }
    // Case-insensitive lookup for e.g. `america/new_york` -> `America/New_York`
    let mut cur = root.to_path_buf();
    let mut canonical_parts = Vec::new();
    for seg in rel.split('/') {
        if seg.is_empty() {
            return None;
        }
        let exact = cur.join(seg);
        if exact.exists() {
            canonical_parts.push(seg.to_owned());
            cur = exact;
            continue;
        }
        let entries = std::fs::read_dir(&cur).ok()?;
        let mut matched: Option<(String, PathBuf)> = None;
        for entry in entries.flatten() {
            let fname = entry.file_name();
            let s = fname.to_string_lossy();
            if s.eq_ignore_ascii_case(seg) {
                matched = Some((s.into_owned(), entry.path()));
                break;
            }
        }
        let (canon, next_path) = matched?;
        canonical_parts.push(canon);
        cur = next_path;
    }
    if cur.is_file() {
        let bytes = std::fs::read(&cur).ok()?;
        let parsed = parse_tzif_bytes(&bytes)?;
        return Some((canonical_parts.join("/"), parsed));
    }
    None
}

pub fn report_timezone(raw: Option<&str>) -> String {
    let candidate = raw.unwrap_or("").trim();
    if candidate.is_empty() || candidate.starts_with('+') || candidate.starts_with('-') {
        return "UTC".to_owned();
    }
    if candidate.eq_ignore_ascii_case("utc") || candidate.eq_ignore_ascii_case("etc/utc") {
        return "UTC".to_owned();
    }
    if let Some((canonical, _)) = resolve_zoneinfo_file(candidate) {
        return canonical;
    }
    if candidate.eq_ignore_ascii_case("Asia/Shanghai") {
        return "Asia/Shanghai".to_owned();
    }
    "UTC".to_owned()
}

fn tzif_for_canonical(tz: &str) -> TzifData {
    if tz == "UTC" {
        return TzifData {
            transitions: Vec::new(),
            type_indices: Vec::new(),
            gmtoffs: vec![0],
            fallback_offset_sec: 0,
        };
    }
    if let Some((_, parsed)) = resolve_zoneinfo_file(tz) {
        return parsed;
    }
    if tz == "Asia/Shanghai" {
        return TzifData {
            transitions: Vec::new(),
            type_indices: Vec::new(),
            gmtoffs: vec![8 * 3600],
            fallback_offset_sec: 8 * 3600,
        };
    }
    TzifData {
        transitions: Vec::new(),
        type_indices: Vec::new(),
        gmtoffs: vec![0],
        fallback_offset_sec: 0,
    }
}

/// Howard Hinnant `days_from_civil`: days since 1970-01-01.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Howard Hinnant `civil_from_days`: `(year, month, day)` from days since 1970-01-01.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let yr = y + if m <= 2 { 1 } else { 0 };
    (yr, m as u32, d as u32)
}

fn is_leap_year(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0)
}

fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(y) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Pure-Rust RFC-3339 / YYYY-MM-DD parser returning `(epoch_sec, epoch_ms)`.
fn parse_iso_timestamp(raw: &str) -> Option<(i64, u64)> {
    let s = raw.trim();
    if s.len() < 10 {
        return None;
    }
    let y: i64 = s.get(0..4)?.parse().ok()?;
    if s.as_bytes().get(4).copied()? != b'-' {
        return None;
    }
    let m: u32 = s.get(5..7)?.parse().ok()?;
    if s.as_bytes().get(7).copied()? != b'-' {
        return None;
    }
    let d: u32 = s.get(8..10)?.parse().ok()?;
    if !(1..=12).contains(&m) || d == 0 || d > days_in_month(y, m) {
        return None;
    }
    let day_sec = days_from_civil(y, m as i64, d as i64) * 86_400;
    if s.len() == 10 {
        return Some((day_sec, day_sec.max(0) as u64 * 1_000));
    }
    let sep = s.as_bytes().get(10).copied()?;
    if sep != b'T' && sep != b't' && sep != b' ' {
        return None;
    }
    let rest = &s[11..];
    if rest.len() < 8 {
        return None;
    }
    let hh: i64 = rest.get(0..2)?.parse().ok()?;
    let mm: i64 = rest.get(3..5)?.parse().ok()?;
    let ss: i64 = rest.get(6..8)?.parse().ok()?;
    if rest.as_bytes().get(2).copied()? != b':' || rest.as_bytes().get(5).copied()? != b':' {
        return None;
    }
    if !(0..=23).contains(&hh) || !(0..=59).contains(&mm) || !(0..=60).contains(&ss) {
        return None;
    }
    let mut tail = &rest[8..];
    let mut millis: i64 = 0;
    if let Some(after_dot) = tail.strip_prefix('.') {
        let frac_len = after_dot.bytes().take_while(u8::is_ascii_digit).count();
        if frac_len == 0 {
            return None;
        }
        let frac = &after_dot[..frac_len];
        let padded = format!("{frac:0<3}");
        millis = padded.get(..3)?.parse().ok()?;
        tail = &after_dot[frac_len..];
    }
    let tz_offset_sec: i64 = if tail.eq_ignore_ascii_case("z") {
        0
    } else if tail.is_empty() {
        return None;
    } else {
        let sign = match tail.as_bytes().first().copied()? {
            b'+' => 1_i64,
            b'-' => -1_i64,
            _ => return None,
        };
        let tz_body = &tail[1..];
        let (th, tm): (i64, i64) = if tz_body.len() == 5 && tz_body.as_bytes()[2] == b':' {
            (
                tz_body.get(0..2)?.parse().ok()?,
                tz_body.get(3..5)?.parse().ok()?,
            )
        } else if tz_body.len() == 4 {
            (
                tz_body.get(0..2)?.parse().ok()?,
                tz_body.get(2..4)?.parse().ok()?,
            )
        } else {
            return None;
        };
        if th > 23 || tm > 59 {
            return None;
        }
        sign * (th * 3600 + tm * 60)
    };
    let epoch_sec = day_sec + hh * 3600 + mm * 60 + ss - tz_offset_sec;
    let epoch_ms = (epoch_sec * 1_000 + millis).max(0) as u64;
    Some((epoch_sec, epoch_ms))
}

/// Exact port of `src/lib/core/timezone.mjs::zonedDayStartMs`.
pub fn zoned_day_start_ms(now_ms: u64, time_zone: &str, offset_days: i64) -> u64 {
    let tzif = tzif_for_canonical(time_zone);
    let now_sec = (now_ms / 1_000) as i64;
    let offset_sec = tzif.offset_at_epoch_sec(now_sec) as i64;
    let local_sec = now_sec + offset_sec;
    let base_days = local_sec.div_euclid(86_400);
    let target_utc_like = (base_days + offset_days) * 86_400;

    // Converge local wall-clock midnight -> UTC epoch seconds (handles DST shifts & skipped midnight).
    let mut candidate = target_utc_like - offset_sec;
    for _ in 0..4 {
        let off = tzif.offset_at_epoch_sec(candidate) as i64;
        let seen = candidate + off;
        if seen == target_utc_like {
            // If fall-back ambiguous hour, pick earliest matching instant.
            for shift in [3600_i64, 1800, 7200] {
                let earlier = candidate - shift;
                let off_e = tzif.offset_at_epoch_sec(earlier) as i64;
                if earlier + off_e == target_utc_like {
                    candidate = earlier;
                    break;
                }
            }
            return candidate.max(0) as u64 * 1_000;
        }
        candidate += target_utc_like - seen;
    }
    let _ = civil_from_days(base_days);
    candidate.max(0) as u64 * 1_000
}

// ============================================================================
// Query String & Self-Service Routes (`GET /v1/me/quota`, `GET /v1/me/usage`)
// ============================================================================

fn parse_query_params(query: Option<&str>) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Some(q) = query else {
        return map;
    };
    for pair in q.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (percent_decode(k), percent_decode(v)),
            None => (percent_decode(pair), String::new()),
        };
        map.insert(k, v);
    }
    map
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if bytes[i] == b'%' && i + 2 < bytes.len() {
            let h = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(val) = u8::from_str_radix(h, 16) {
                out.push(val);
                i += 3;
                continue;
            }
            out.push(bytes[i]);
            i += 1;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn encode_cursor(cursor: Option<&KeyRecentCursor>) -> Option<String> {
    let cur = cursor?;
    let id = cur.id.as_deref().filter(|s| !s.is_empty())?;
    if cur.created_at.is_empty() {
        return None;
    }
    let raw = format!("{}\n{}", cur.created_at, id);
    Some(encode_base64url_nopad(raw.as_bytes()))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InvalidCursorError;

pub fn decode_cursor(raw: Option<&str>) -> Result<Option<KeyRecentCursor>, InvalidCursorError> {
    let text = raw.unwrap_or("").trim();
    if text.is_empty() {
        return Ok(None);
    }
    // Check `^\d{4}-\d{2}-\d{2}`
    let b = text.as_bytes();
    if b.len() >= 10
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[7] == b'-'
        && b[8..10].iter().all(u8::is_ascii_digit)
    {
        let (_, ms) = parse_iso_timestamp(text).ok_or(InvalidCursorError)?;
        return Ok(Some(KeyRecentCursor {
            created_at: format_utc_rfc3339_ms(ms),
            id: None,
        }));
    }
    let decoded = decode_base64url(text).ok_or(InvalidCursorError)?;
    let decoded_str = String::from_utf8(decoded).map_err(|_| InvalidCursorError)?;
    let (ts_part, id_part) = decoded_str.split_once('\n').ok_or(InvalidCursorError)?;
    if id_part.is_empty() || id_part.contains('\n') {
        return Err(InvalidCursorError);
    }
    let _ = parse_iso_timestamp(ts_part).ok_or(InvalidCursorError)?;
    Ok(Some(KeyRecentCursor {
        created_at: ts_part.to_owned(),
        id: Some(id_part.to_owned()),
    }))
}

fn round_money(n: f64) -> f64 {
    (n * 1_000_000.0).round() / 1_000_000.0
}

fn limit_view_f64(limit: Option<f64>, used: f64) -> Value {
    match limit.filter(|&l| l.is_finite() && l > 0.0) {
        Some(lim) => json!({
            "limit": lim,
            "used": round_money(used),
            "remaining": round_money((lim - used).max(0.0)),
            "exceeded": used >= lim,
        }),
        None => json!({
            "limit": null,
            "used": round_money(used),
            "remaining": null,
            "exceeded": false,
        }),
    }
}

fn limit_view_requests(limit: i64, used: i64) -> Value {
    if limit > 0 {
        json!({
            "limit": limit,
            "used": used,
            "remaining": (limit - used).max(0),
            "exceeded": used >= limit,
        })
    } else {
        json!({
            "limit": null,
            "used": used,
            "remaining": null,
            "exceeded": false,
        })
    }
}

fn self_window_json(win: &gateway_store::WindowQuotaState, duration_ms: u64, now_ms: u64) -> Value {
    let start_ms = win
        .window_start
        .as_deref()
        .and_then(parse_iso_timestamp)
        .map(|(_, ms)| ms);
    let open = start_ms.is_some_and(|s| now_ms.saturating_sub(s) < duration_ms);
    let active_used = if open { win.used } else { 0.0 };
    let mut base = limit_view_f64(win.limit, active_used);
    if let Some(obj) = base.as_object_mut() {
        obj.insert(
            "window_start".to_owned(),
            if open {
                Value::String(format_utc_rfc3339_ms(start_ms.unwrap()))
            } else {
                Value::Null
            },
        );
        obj.insert(
            "reset_at".to_owned(),
            if open {
                Value::String(format_utc_rfc3339_ms(start_ms.unwrap() + duration_ms))
            } else {
                Value::Null
            },
        );
    }
    base
}

fn blocked_by_for_self_quota(
    rec: &ApiKeyAuthRecord,
    rpm_now: u32,
    key_inflight: usize,
    user_inflight: usize,
    now_ms: u64,
) -> Option<Value> {
    match check_api_key_quota(rec, now_ms) {
        QuotaCheckVerdict::Allowed => {}
        QuotaCheckVerdict::StatusDisabled { status } => {
            return Some(json!({
                "code": "api_key_disabled",
                "message": format!("API key status is {status}"),
                "status": 403,
            }));
        }
        QuotaCheckVerdict::Expired { .. } => {
            return Some(json!({
                "code": "api_key_expired",
                "message": "API key has expired",
                "status": 403,
            }));
        }
        QuotaCheckVerdict::RequestsQuotaExhausted { limit, used } => {
            return Some(json!({
                "code": "api_key_quota_exhausted",
                "message": "API key request quota exhausted",
                "status": 429,
                "limit_type": "requests",
                "current": used,
                "limit": limit,
                "remaining": 0,
                "reset_at": null,
                "retry_after": null,
            }));
        }
        QuotaCheckVerdict::UsdQuotaExhausted { limit, used } => {
            return Some(json!({
                "code": "api_key_quota_exhausted",
                "message": "API key quota exhausted",
                "status": 402,
                "limit_type": "usd",
                "current": round_money(used),
                "limit": limit,
                "remaining": 0,
                "reset_at": null,
                "retry_after": null,
            }));
        }
        QuotaCheckVerdict::WindowExceeded {
            window,
            limit,
            used,
            reset_at_ms,
        } => {
            let retry_after = reset_at_ms.saturating_sub(now_ms).div_ceil(1_000).max(1);
            return Some(json!({
                "code": "api_key_rate_limit",
                "message": format!("API key {window} spend limit exceeded"),
                "status": 402,
                "limit_type": window,
                "current": round_money(used),
                "limit": limit,
                "remaining": 0,
                "reset_at": format_utc_rfc3339_ms(reset_at_ms),
                "retry_after": retry_after,
            }));
        }
    }

    let rpm_limit = rec.effective_rpm();
    if rpm_limit > 0 && rpm_now >= rpm_limit {
        let bucket = (now_ms / 1_000) / 60;
        let reset_ms = (bucket + 1) * 60_000;
        let retry_after = reset_ms.saturating_sub(now_ms).div_ceil(1_000).max(1);
        return Some(json!({
            "code": "api_key_rate_limit",
            "message": format!("API key rate limit exceeded ({rpm_limit}/min)"),
            "status": 429,
            "limit_type": "rpm",
            "current": rpm_now,
            "limit": rpm_limit,
            "remaining": 0,
            "reset_at": format_utc_rfc3339_ms(reset_ms),
            "retry_after": retry_after,
        }));
    }

    let key_max = rec.max_concurrency.unwrap_or(0) as usize;
    if key_max > 0 && key_inflight >= key_max {
        return Some(json!({
            "code": "api_key_concurrency_limit",
            "message": format!("API key concurrency limit ({key_max})"),
            "status": 429,
            "limit_type": "key_concurrency",
            "current": key_inflight,
            "limit": key_max,
            "remaining": 0,
            "reset_at": null,
            "retry_after": 1,
        }));
    }

    let user_max = rec.effective_owner_max_concurrency() as usize;
    if rec.owner_id.is_some() && user_max > 0 && user_inflight >= user_max {
        return Some(json!({
            "code": "user_concurrency_limit",
            "message": format!("User concurrency limit ({user_max})"),
            "status": 429,
            "limit_type": "user_concurrency",
            "current": user_inflight,
            "limit": user_max,
            "remaining": 0,
            "reset_at": null,
            "retry_after": 1,
        }));
    }

    None
}

async fn authorize_self_service(
    dp: &GatewayDataPlane,
    self_limiter: &GatewayRateLimiter,
    headers: &HeaderMap,
    uri: &Uri,
) -> Result<ApiKeyAuthRecord, Response> {
    let Some(raw_key) = extract_api_key_token_with_uri(headers, Some(uri)) else {
        return Err(localized_error_response(
            WireProtocol::OpenAiChat,
            401,
            "authentication_error",
            "Invalid credentials",
        ));
    };

    let api_key = match dp.auth_store.authenticate_api_key(&raw_key).await {
        Ok(Some(rec)) => rec,
        Ok(None) => {
            return Err(localized_error_response(
                WireProtocol::OpenAiChat,
                401,
                "invalid_api_key",
                "Invalid credentials",
            ));
        }
        Err(e) => {
            return Err(localized_error_response(
                WireProtocol::OpenAiChat,
                503,
                "auth_store_unavailable",
                e.to_string(),
            ));
        }
    };

    if api_key.is_master_session() || api_key.id.starts_with("__panel:") {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": {
                    "type": "invalid_request_error",
                    "code": "managed_key_required",
                    "message": "此接口只适用于托管 Key（sk-vm-…）；主密钥和面板会话没有 Key 额度",
                }
            })),
        )
            .into_response());
    }

    if !matches!(api_key.status.as_str(), "active" | "quota_exhausted") {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "error": {
                    "type": "authentication_error",
                    "code": "api_key_disabled",
                    "message": "API key is disabled",
                }
            })),
        )
            .into_response());
    }

    if let Err(retry_after) = self_limiter.allow(api_key.id.as_str()) {
        let mut resp = (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({
                "error": {
                    "type": "rate_limit_error",
                    "code": "gateway_rate_limit",
                    "message": "Self-service query limit exceeded (60/min). Retry later.",
                }
            })),
        )
            .into_response();
        if let Ok(hv) = HeaderValue::from_str(&retry_after.max(1).to_string()) {
            resp.headers_mut().insert(header::RETRY_AFTER, hv);
        }
        return Err(resp);
    }

    Ok(api_key)
}

pub async fn handle_me_quota(
    state: &GatewayHttpState,
    dp: &GatewayDataPlane,
    headers: &HeaderMap,
    uri: &Uri,
) -> Response {
    let rec = match authorize_self_service(dp, &state.self_rate_limiter, headers, uri).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let now_ms = current_time_ms();
    let (rpm_now, (key_inflight, user_inflight)) = tokio::join!(
        dp.auth_store.peek_rpm_count(rec.id.as_str(), now_ms),
        dp.auth_store
            .active_concurrency_counts(rec.id.as_str(), rec.owner_id.as_deref()),
    );

    let blocked_by = blocked_by_for_self_quota(&rec, rpm_now, key_inflight, user_inflight, now_ms);
    let prefix = rec.key_prefix.as_deref().unwrap_or("sk-vm-");
    let prefix_head: String = prefix.chars().take(8).collect();
    let suffix = rec.key_suffix.as_deref().unwrap_or("");
    let masked_key = format!("{prefix_head}…{suffix}");

    let rpm_limit = rec.effective_rpm();
    let max_conc = rec.max_concurrency.unwrap_or(0);
    let user_conc = if rec.owner_id.is_some() {
        let cap = rec.effective_owner_max_concurrency();
        json!({
            "limit": if cap > 0 { Value::from(cap) } else { Value::Null },
            "inflight": user_inflight,
            "exceeded": cap > 0 && user_inflight >= cap as usize,
        })
    } else {
        Value::Null
    };

    (
        StatusCode::OK,
        Json(json!({
            "object": "api_key_quota",
            "checked_at": format_utc_rfc3339_ms(now_ms),
            "key": {
                "name": rec.key_name.as_deref(),
                "masked_key": masked_key,
                "status": rec.status.as_str(),
                "expires_at": rec.effective_expires_at(),
                "expired": rec.is_expired(now_ms),
                "created_at": rec.created_at.as_deref(),
                "last_used_at": rec.last_used_at.as_deref(),
            },
            "accepting": blocked_by.is_none(),
            "blocked_by": blocked_by,
            "usd": limit_view_f64(rec.quota_limit, rec.quota_used),
            "windows": {
                "5h": self_window_json(&rec.window_5h, WINDOW_5H_MS, now_ms),
                "1d": self_window_json(&rec.window_1d, WINDOW_1D_MS, now_ms),
                "7d": self_window_json(&rec.window_7d, WINDOW_7D_MS, now_ms),
            },
            "requests": limit_view_requests(rec.effective_quota_requests(), rec.effective_quota_requests_used()),
            "rpm": {
                "limit": if rpm_limit > 0 { Value::from(rpm_limit) } else { Value::Null },
                "current": rpm_now,
                "exceeded": rpm_limit > 0 && rpm_now >= rpm_limit,
            },
            "concurrency": {
                "limit": if max_conc > 0 { Value::from(max_conc) } else { Value::Null },
                "inflight": key_inflight,
                "exceeded": max_conc > 0 && key_inflight >= max_conc as usize,
            },
            "user_concurrency": user_conc,
        })),
    )
        .into_response()
}

pub async fn handle_me_usage(
    state: &GatewayHttpState,
    dp: &GatewayDataPlane,
    headers: &HeaderMap,
    uri: &Uri,
) -> Response {
    let rec = match authorize_self_service(dp, &state.self_rate_limiter, headers, uri).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let q = parse_query_params(uri.query());
    let cursor = match decode_cursor(q.get("before").map(String::as_str)) {
        Ok(c) => c,
        Err(InvalidCursorError) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": {
                        "type": "invalid_request_error",
                        "code": "invalid_cursor",
                        "message": "before 必须是上一页的 next_before 或 ISO 时间",
                        "param": "before",
                    }
                })),
            )
                .into_response();
        }
    };

    let now_ms = current_time_ms();
    let zone = report_timezone(q.get("tz").map(String::as_str));
    let periods = [
        KeyUsagePeriodSpec {
            name: "today".to_owned(),
            since: format_utc_rfc3339_ms(zoned_day_start_ms(now_ms, &zone, 0)),
        },
        KeyUsagePeriodSpec {
            name: "7d".to_owned(),
            since: format_utc_rfc3339_ms(zoned_day_start_ms(now_ms, &zone, -6)),
        },
        KeyUsagePeriodSpec {
            name: "30d".to_owned(),
            since: format_utc_rfc3339_ms(zoned_day_start_ms(now_ms, &zone, -29)),
        },
    ];
    let limit = q
        .get("limit")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(20)
        .clamp(1, 100);

    let (periods_res, recent_res) = tokio::join!(
        dp.auth_store.key_usage_periods(rec.id.as_str(), &periods),
        dp.auth_store
            .key_recent_requests(rec.id.as_str(), limit, cursor.as_ref()),
    );
    let periods_map = match periods_res {
        Ok(m) => m,
        Err(e) => {
            return localized_error_response(
                WireProtocol::OpenAiChat,
                503,
                "usage_query_failed",
                e.to_string(),
            );
        }
    };
    let recent = match recent_res {
        Ok(r) => r,
        Err(e) => {
            return localized_error_response(
                WireProtocol::OpenAiChat,
                503,
                "usage_query_failed",
                e.to_string(),
            );
        }
    };

    let items: Vec<Value> = recent
        .items
        .into_iter()
        .map(|row| {
            json!({
                "request_id": row.request_id,
                "created_at": row.created_at,
                "model": row.model,
                "status": row.status,
                "error_code": row.error_code.filter(|s| !s.is_empty()),
                "input_tokens": row.input_tokens,
                "output_tokens": row.output_tokens,
                "cache_read_tokens": row.cache_read_tokens,
                "cache_creation_tokens": row.cache_creation_tokens,
                "cost": row.actual_cost,
                "duration_ms": row.duration_ms,
            })
        })
        .collect();

    (
        StatusCode::OK,
        Json(json!({
            "object": "api_key_usage",
            "timezone": zone,
            "periods": periods_map,
            "recent": {
                "items": items,
                "has_more": recent.has_more,
                "next_before": encode_cursor(recent.next.as_ref()),
            },
        })),
    )
        .into_response()
}

// ============================================================================
// Models Catalog (`GET /v1/models`, `/models`, `/v1beta/models`, single-model)
// ============================================================================

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ModelsEndpointRoute {
    ListOpenAi { v1: bool },
    ListGeminiV1Beta,
    ListGeminiSessions,
    Single { v1beta: bool },
}

pub fn parse_models_route(path: &str) -> Option<(ModelsEndpointRoute, Option<String>)> {
    match path {
        "/v1/models" => Some((ModelsEndpointRoute::ListOpenAi { v1: true }, None)),
        "/models" => Some((ModelsEndpointRoute::ListOpenAi { v1: false }, None)),
        "/v1beta/models" => Some((ModelsEndpointRoute::ListGeminiV1Beta, None)),
        "/v1/gemini/sessions" => Some((ModelsEndpointRoute::ListGeminiSessions, None)),
        _ => {
            if let Some(rest) = path.strip_prefix("/v1beta/models/") {
                if !rest.is_empty() && !rest.contains('/') && !rest.contains(':') {
                    return Some((
                        ModelsEndpointRoute::Single { v1beta: true },
                        Some(percent_decode(rest)),
                    ));
                }
            }
            if let Some(rest) = path.strip_prefix("/v1/models/") {
                if !rest.is_empty() && !rest.contains('/') && !rest.contains(':') {
                    return Some((
                        ModelsEndpointRoute::Single { v1beta: false },
                        Some(percent_decode(rest)),
                    ));
                }
            }
            if let Some(rest) = path.strip_prefix("/models/") {
                if !rest.is_empty() && !rest.contains('/') && !rest.contains(':') {
                    return Some((
                        ModelsEndpointRoute::Single { v1beta: false },
                        Some(percent_decode(rest)),
                    ));
                }
            }
            None
        }
    }
}

fn default_claude_seed_models() -> Vec<Value> {
    type ClaudeSeedEntry<'a> = (
        &'a str,
        &'a str,
        &'a str,
        u64,
        u64,
        bool,
        bool,
        &'a [&'a str],
    );
    let entries: &[ClaudeSeedEntry<'_>] = &[
        (
            "auto",
            "Auto",
            "auto",
            1000000,
            128000,
            true,
            true,
            &["low", "medium", "high", "xhigh"],
        ),
        (
            "claude-haiku-4-5-20251001",
            "Haiku 4.5",
            "haiku",
            200000,
            64000,
            true,
            false,
            &[],
        ),
        (
            "claude-haiku-4-5",
            "Haiku 4.5 (alias id)",
            "haiku",
            200000,
            64000,
            true,
            false,
            &[],
        ),
        (
            "claude-haiku-5-5",
            "Haiku 5.5",
            "haiku",
            200000,
            128000,
            true,
            true,
            &["low", "medium", "high"],
        ),
        (
            "claude-sonnet-4-5-20250929",
            "Sonnet 4.5",
            "sonnet",
            200000,
            64000,
            true,
            false,
            &[],
        ),
        (
            "claude-sonnet-4-6",
            "Sonnet 4.6",
            "sonnet",
            1000000,
            64000,
            true,
            true,
            &["low", "medium", "high"],
        ),
        (
            "claude-opus-4-6",
            "Opus 4.6",
            "opus",
            1000000,
            128000,
            true,
            true,
            &["low", "medium", "high"],
        ),
        (
            "claude-opus-4-7",
            "Opus 4.7",
            "opus",
            1000000,
            128000,
            true,
            true,
            &["low", "medium", "high", "xhigh"],
        ),
        (
            "claude-opus-4-8",
            "Opus 4.8",
            "opus",
            1000000,
            128000,
            true,
            true,
            &["low", "medium", "high", "xhigh"],
        ),
        (
            "claude-sonnet-5",
            "Sonnet 5",
            "sonnet",
            1000000,
            128000,
            true,
            true,
            &["low", "medium", "high", "xhigh"],
        ),
        (
            "claude-sonnet-5-5",
            "Sonnet 5.5",
            "sonnet",
            1000000,
            128000,
            true,
            true,
            &["low", "medium", "high", "xhigh"],
        ),
        (
            "claude-opus-5",
            "Opus 5",
            "opus",
            1000000,
            128000,
            true,
            true,
            &["low", "medium", "high", "xhigh"],
        ),
        (
            "claude-opus-5-5",
            "Opus 5.5",
            "opus",
            1000000,
            128000,
            true,
            true,
            &["low", "medium", "high", "xhigh"],
        ),
        (
            "claude-fable-5",
            "Fable 5",
            "fable",
            1000000,
            128000,
            true,
            true,
            &["low", "medium", "high", "xhigh"],
        ),
        (
            "claude-fable-5-1",
            "Fable 5.1",
            "fable",
            1000000,
            128000,
            true,
            true,
            &["low", "medium", "high", "xhigh"],
        ),
        (
            "claude-fable-5-2",
            "Fable 5.2",
            "fable",
            1000000,
            128000,
            true,
            true,
            &["low", "medium", "high", "xhigh"],
        ),
        (
            "claude-mythos-5-2",
            "Mythos 5.2",
            "mythos",
            1000000,
            128000,
            true,
            true,
            &["low", "medium", "high", "xhigh"],
        ),
    ];

    entries
        .iter()
        .map(
            |(id, display_name, family, max_in, max_out, thinking, effort, efforts)| {
                let has_effort = *effort && !efforts.is_empty();
                let has = |k: &str| has_effort && efforts.contains(&k);
                let xhigh = has("xhigh") || has("max");
                json!({
                    "id": id,
                    "object": "model",
                    "type": "model",
                    "display_name": display_name,
                    "owned_by": "anthropic",
                    "family": family,
                    "enabled": true,
                    "source": "model-policy",
                    "max_input_tokens": max_in,
                    "max_tokens": max_out,
                    "capabilities": {
                        "context_window": max_in,
                        "supports_1m": *max_in >= 1_000_000,
                        "thinking": {
                            "supported": thinking,
                            "types": {
                                "adaptive": { "supported": effort },
                                "enabled": { "supported": thinking },
                            }
                        },
                        "effort": {
                            "supported": has_effort,
                            "low": { "supported": has("low") },
                            "medium": { "supported": has("medium") },
                            "high": { "supported": has("high") },
                            "xhigh": { "supported": xhigh },
                            "max": { "supported": xhigh },
                        }
                    }
                })
            },
        )
        .collect()
}

#[cfg(test)]
fn default_gpt_seed_models() -> Vec<Value> {
    let seed = crate::cp_routes::codex_catalog::seed_gpt_policy();
    let (mut public_models, image_models) = build_gpt_public_and_image_models(&seed, &[]);
    public_models.extend(image_models);
    public_models
}

fn default_gemini_seed_models() -> Vec<Value> {
    let entries: &[(&str, &str, bool, &[&str])] = &[
        (
            "gemini-4-neon",
            "Gemini 4 Neon",
            true,
            &["low", "medium", "high", "xhigh"],
        ),
        (
            "gemini-4-argon",
            "Gemini 4 Argon",
            true,
            &["low", "medium", "high"],
        ),
        (
            "gemini-4-hydrogen",
            "Gemini 4 Hydrogen",
            true,
            &["low", "medium", "high", "xhigh"],
        ),
        (
            "gemini-4-carbon",
            "Gemini 4 Carbon",
            true,
            &["low", "medium", "high"],
        ),
        (
            "gemini-3.5-flash-lite",
            "Gemini 3.5 Flash-Lite",
            true,
            &["minimal", "low", "medium", "high"],
        ),
        (
            "gemini-3.8-flash",
            "Gemini 3.8 Flash",
            true,
            &["low", "medium", "high"],
        ),
        (
            "gemini-3.7-flash",
            "Gemini 3.7 Flash",
            true,
            &["low", "medium", "high"],
        ),
        (
            "gemini-3.6-flash",
            "Gemini 3.6 Flash",
            true,
            &["low", "medium", "high"],
        ),
        (
            "gemini-3.1-pro",
            "Gemini 3.1 Pro",
            true,
            &["low", "medium", "high"],
        ),
        ("gemini-3.1-flash-image", "Nano Banana 2", false, &[]),
        (
            "anti-claude-opus-4-6",
            "Claude Opus 4.6",
            true,
            &["low", "medium", "high", "xhigh"],
        ),
        (
            "anti-claude-sonnet-4-6",
            "Claude Sonnet 4.6",
            true,
            &["low", "medium", "high"],
        ),
        ("anti-claude-haiku-4-5", "Claude Haiku 4.5", true, &[]),
        (
            "ag-gpt-oss-120b-medium",
            "GPT-OSS 120B (Medium)",
            true,
            &["low", "medium", "high"],
        ),
    ];
    entries
        .iter()
        .map(|(id, display_name, thinking, efforts)| {
            let owned_by = if id.starts_with("anti-claude-") {
                "anthropic"
            } else if id.starts_with("ag-gpt-") {
                "openai"
            } else {
                "google"
            };
            let has_effort = *thinking && !efforts.is_empty();
            let has = |k: &str| has_effort && efforts.contains(&k);
            let xhigh = has("xhigh") || has("max");
            json!({
                "id": id,
                "object": "model",
                "type": "model",
                "display_name": display_name,
                "owned_by": owned_by,
                "family": if id.starts_with("anti-") || id.starts_with("ag-") { "antigravity" } else { "gemini" },
                "enabled": true,
                "source": "gemini-model-policy",
                "capabilities": {
                    "supports_thinking": thinking,
                    "supports_effort": has_effort,
                    "supported_efforts": efforts,
                    "thinking": {
                        "supported": thinking,
                        "types": {
                            "adaptive": { "supported": thinking },
                            "enabled": { "supported": thinking },
                        }
                    },
                    "effort": {
                        "supported": has_effort,
                        "low": { "supported": has("low") },
                        "medium": { "supported": has("medium") },
                        "high": { "supported": has("high") },
                        "xhigh": { "supported": xhigh },
                        "max": { "supported": xhigh },
                    }
                }
            })
        })
        .collect()
}

fn models_from_policy_setting(
    setting: &Value,
    default_owned_by: &str,
    default_family: &str,
    source_name: &str,
) -> Vec<Value> {
    let Some(models_obj) = setting.get("models").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut rows: Vec<(i64, Value)> = Vec::new();
    for (id, cfg) in models_obj {
        let Some(cfg_obj) = cfg.as_object() else {
            continue;
        };
        if cfg_obj.get("enabled").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let eff_id_owned: Option<String> = if source_name == "gemini-model-policy" {
            if let Some(suffix) = id.strip_prefix("ag-claude-") {
                let migrated = format!("anti-claude-{suffix}");
                if models_obj.contains_key(&migrated) {
                    continue;
                }
                Some(migrated)
            } else {
                None
            }
        } else {
            None
        };
        let eff_id = eff_id_owned.as_deref().unwrap_or(id.as_str());
        let family = cfg_obj
            .get("family")
            .and_then(Value::as_str)
            .unwrap_or(default_family);
        let owned_by = if eff_id.starts_with("anti-claude-") || family == "claude" {
            "anthropic"
        } else if family == "codex" || eff_id.starts_with("ag-gpt-") || family == "openai" {
            "openai"
        } else if family == "gemini" || eff_id.starts_with("gemini-") {
            "google"
        } else {
            default_owned_by
        };
        let display_name = cfg_obj
            .get("display_name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(eff_id);
        let sort = cfg_obj.get("sort").and_then(Value::as_i64).unwrap_or(100);
        let mut item = json!({
            "id": eff_id,
            "object": "model",
            "type": "model",
            "display_name": display_name,
            "owned_by": owned_by,
            "family": family,
            "enabled": true,
            "source": source_name,
        });
        if let Some(caps) = cfg_obj.get("capabilities").filter(|v| v.is_object()) {
            item.as_object_mut()
                .unwrap()
                .insert("capabilities".to_owned(), caps.clone());
        }
        rows.push((sort, item));
    }
    rows.sort_by_key(|(s, _)| *s);
    rows.into_iter().map(|(_, v)| v).collect()
}

fn google_model_entry(item: &Value) -> Value {
    let id = item.get("id").and_then(Value::as_str).unwrap_or("").trim();
    let caps = item
        .get("capabilities")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let thinking_supported = caps
        .get("thinking")
        .and_then(|t| t.get("supported"))
        .and_then(Value::as_bool)
        .or_else(|| caps.get("supports_thinking").and_then(Value::as_bool))
        .unwrap_or(!id.contains("image"));
    let supported_levels: Vec<String> = if thinking_supported {
        caps.get("supported_efforts")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_else(|| vec!["low".to_owned(), "medium".to_owned(), "high".to_owned()])
    } else {
        Vec::new()
    };
    let default_level = if !thinking_supported {
        "off".to_owned()
    } else if supported_levels.iter().any(|s| s == "medium") {
        "medium".to_owned()
    } else {
        supported_levels
            .first()
            .cloned()
            .unwrap_or_else(|| "medium".to_owned())
    };
    let mut obj = json!({
        "name": format!("models/{id}"),
        "baseModelId": id,
        "displayName": item.get("display_name").and_then(Value::as_str).unwrap_or(id),
        "supportedGenerationMethods": ["generateContent", "streamGenerateContent"],
        "thinking": thinking_supported,
        "supportedThinkingLevels": supported_levels,
        "defaultThinkingLevel": default_level,
        "capabilities": caps,
    });
    if let Some(m) = obj.as_object_mut() {
        if let Some(in_tok) = item
            .get("max_input_tokens")
            .or_else(|| {
                item.get("capabilities")
                    .and_then(|c| c.get("context_window"))
            })
            .and_then(Value::as_u64)
            .filter(|&n| n > 0)
        {
            m.insert("inputTokenLimit".to_owned(), Value::from(in_tok));
        }
        if let Some(out_tok) = item
            .get("max_tokens")
            .and_then(Value::as_u64)
            .filter(|&n| n > 0)
        {
            m.insert("outputTokenLimit".to_owned(), Value::from(out_tok));
        }
    }
    obj
}

fn model_allowed_by_pattern_list(patterns: &[CompactString], model_id: &str) -> bool {
    if patterns.is_empty() {
        return true;
    }
    let clean = model_id
        .trim()
        .strip_prefix("models/")
        .unwrap_or(model_id.trim());
    let bare = clean.strip_suffix("[1m]").unwrap_or(clean);
    let lower = bare.to_ascii_lowercase();
    patterns.iter().any(|pat| {
        let p = pat.trim().to_ascii_lowercase();
        if p == "*" {
            return true;
        }
        if let Some(prefix) = p.strip_suffix('*') {
            return lower.starts_with(prefix);
        }
        lower == p
    })
}

fn node_serves_model(node: &scheduler_proto::BackendNodeConfig, model_id: &str) -> bool {
    if !node.enabled {
        return false;
    }
    if !node.model_allowlist.is_empty()
        && !model_allowed_by_pattern_list(&node.model_allowlist, model_id)
    {
        return false;
    }
    if !node.supported_models.is_empty()
        && !model_allowed_by_pattern_list(&node.supported_models, model_id)
    {
        return false;
    }
    let lower = model_id.to_ascii_lowercase();
    match node.node_type {
        NodeType::ClaudeVm => lower == "auto" || lower.starts_with("claude-"),
        NodeType::CodexVm => {
            lower.starts_with("gpt-")
                || lower.starts_with("codex-")
                || lower.starts_with("o1")
                || lower.starts_with("o3")
                || lower.starts_with("o4")
        }
        NodeType::GeminiEnv => {
            lower.starts_with("gemini-")
                || lower.starts_with("anti-claude-")
                || (lower.starts_with("ag-") && !lower.starts_with("ag-claude-"))
                || lower.starts_with("nano-banana-")
        }
        NodeType::ApiEndpoint => {
            let bare = lower
                .split('/')
                .rfind(|s| !s.is_empty())
                .unwrap_or(lower.as_str());
            let proto = node.protocol.as_deref().unwrap_or("anthropic");
            if proto.eq_ignore_ascii_case("anthropic") {
                bare == "auto" || bare.starts_with("claude-")
            } else if proto.eq_ignore_ascii_case("openai") {
                bare.starts_with("gpt-") || bare.starts_with("codex-")
            } else if proto.eq_ignore_ascii_case("gemini") {
                bare.starts_with("gemini-")
                    || bare.starts_with("anti-claude-")
                    || (bare.starts_with("ag-") && !bare.starts_with("ag-claude-"))
                    || bare.starts_with("nano-banana-")
            } else {
                true
            }
        }
    }
}

fn resolve_pool_for_models_or_usage<'a>(
    api_key: &ApiKeyAuthRecord,
    headers: &HeaderMap,
    pools: &'a [PoolConfig],
) -> Result<(bool, Option<&'a PoolConfig>), (u16, &'static str, String)> {
    let requested = headers
        .get("x-vm2api-pool")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let (binding_mode, default_pool, allowed_pools) =
        api_key.resolve_scheduler_pool_scope(&CompactString::const_new("__virtual_claude__"));
    let strict = matches!(binding_mode, PoolBindingMode::StrictPool);
    let wanted_id = if let Some(req_id) = requested {
        if strict && !allowed_pools.iter().any(|p| p.as_str() == req_id) {
            return Err((
                403,
                "pool_forbidden",
                format!("API key cannot access pool '{req_id}'"),
            ));
        }
        Some(req_id)
    } else if strict {
        default_pool.as_deref()
    } else {
        None
    };

    let Some(pid) = wanted_id else {
        return Ok((false, None));
    };
    let Some(pool) = pools.iter().find(|p| p.id.as_str() == pid) else {
        return Err((
            403,
            "pool_unavailable",
            format!("Pool '{pid}' is not configured"),
        ));
    };
    if !pool.enabled {
        return Err((403, "pool_disabled", format!("Pool '{pid}' is disabled")));
    }
    Ok((true, Some(pool)))
}

fn trim_api_base_url(url: &str) -> String {
    let mut s = url.trim().trim_end_matches('/').to_owned();
    let lower = s.to_ascii_lowercase();
    if lower.ends_with("/v1beta") {
        s.truncate(s.len() - "/v1beta".len());
    } else if lower.ends_with("/v1") {
        s.truncate(s.len() - "/v1".len());
    }
    s
}

fn is_official_claude_endpoint(ep: &gateway_store::ApiEndpointRecord) -> bool {
    trim_api_base_url(&ep.base_url).eq_ignore_ascii_case("https://api.anthropic.com")
}

fn is_official_openai_endpoint(ep: &gateway_store::ApiEndpointRecord) -> bool {
    trim_api_base_url(&ep.base_url).eq_ignore_ascii_case("https://api.openai.com")
}

fn is_official_gemini_endpoint(ep: &gateway_store::ApiEndpointRecord) -> bool {
    trim_api_base_url(&ep.base_url)
        .eq_ignore_ascii_case("https://generativelanguage.googleapis.com")
}

/// Build `(gpt_public_models, gpt_image_models)` from a `gpt_model_policy` document:
/// - `gpt_public_models`: enabled GPT models + generated `<id>-fast` aliases (excluding collisions
///   with actual policy ids or `codex.model_mappings` keys);
/// - `gpt_image_models`: enabled `gpt-image-2*` tool models.
fn build_gpt_public_and_image_models(
    gpt_doc: &Value,
    mapping_keys: &[String],
) -> (Vec<Value>, Vec<Value>) {
    let mut public_models =
        models_from_policy_setting(gpt_doc, "openai", "codex", "gpt-model-policy");
    if public_models.is_empty() {
        let seed = crate::cp_routes::codex_catalog::seed_gpt_policy();
        public_models = models_from_policy_setting(&seed, "openai", "codex", "gpt-model-policy");
    }
    public_models.extend(crate::cp_routes::codex_catalog::list_gpt_fast_aliases(
        gpt_doc,
        mapping_keys,
    ));
    let image_models: Vec<Value> = crate::cp_routes::codex_catalog::list_image_tool_models(gpt_doc)
        .into_iter()
        .filter(|img| img.get("enabled").and_then(Value::as_bool) == Some(true))
        .map(|img| {
            json!({
                "id": img.get("id").cloned().unwrap_or(Value::Null),
                "object": "model",
                "type": "model",
                "display_name": img.get("display_name").cloned().unwrap_or(Value::Null),
                "owned_by": "openai",
                "family": "gpt-image",
                "enabled": true,
                "source": "gpt-model-policy",
            })
        })
        .collect();
    (public_models, image_models)
}

/// Mirrors `modelIdsForEndpoint(ep, { forcePrefix })` (`legacy/node/src/lib/pool/api-scheduler.mjs:60-98`):
/// - Emits `<alias>` (unless `force_prefix && !prefix.is_empty()`) and `<prefix>/<alias>` (when `prefix` is non-empty);
/// - Expands full Claude / GPT / Gemini public model catalogs ONLY for official endpoints, never for
///   third-party endpoints sharing the same wire protocol.
fn model_ids_for_api_endpoint(
    ep: &gateway_store::ApiEndpointRecord,
    claude_models: &[Value],
    gpt_public_models: &[Value],
    gemini_models: &[Value],
    force_prefix: bool,
) -> Vec<String> {
    let prefix = ep.prefix.as_deref().map(str::trim).unwrap_or("");
    let mut ids = Vec::new();
    let mut seen = HashSet::new();
    let mut add = |raw: &str| {
        let alias = raw.trim();
        if alias.is_empty() {
            return;
        }
        if !force_prefix || prefix.is_empty() {
            let k = alias.to_ascii_lowercase();
            if seen.insert(k) {
                ids.push(alias.to_owned());
            }
        }
        if !prefix.is_empty() {
            let pref = format!("{prefix}/{alias}");
            let k = pref.to_ascii_lowercase();
            if seen.insert(k) {
                ids.push(pref);
            }
        }
    };

    for alias in ep.model_aliases.keys() {
        add(alias);
    }
    for alias in ep.model_map.keys() {
        add(alias);
    }
    if is_official_claude_endpoint(ep) {
        for m in claude_models {
            if let Some(id) = m.get("id").and_then(Value::as_str) {
                add(id);
            }
        }
    } else if is_official_openai_endpoint(ep) {
        for m in gpt_public_models {
            if let Some(id) = m.get("id").and_then(Value::as_str) {
                add(id);
            }
        }
    } else if is_official_gemini_endpoint(ep) {
        for m in gemini_models {
            if let Some(id) = m.get("id").and_then(Value::as_str) {
                add(id);
            }
        }
    }
    ids
}

/// Mirrors `ApiScheduler.catalog(...)` (`legacy/node/src/lib/pool/api-scheduler.mjs:272-291`).
fn build_api_endpoints_catalog(
    endpoints: &[Arc<gateway_store::ApiEndpointRecord>],
    group_type: &str,
    allowed_endpoint_ids: Option<&[CompactString]>,
    claude_models: &[Value],
    gpt_public_models: &[Value],
    gemini_models: &[Value],
    force_prefix: bool,
) -> Vec<Value> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for ep in endpoints {
        if !ep.enabled {
            continue;
        }
        if let Some(pins) = allowed_endpoint_ids {
            let matched = pins.iter().any(|p| {
                let raw = p.as_str().trim();
                let bare = raw.split_once(':').map(|(_, id)| id).unwrap_or(raw);
                ep.id.as_str() == bare || ep.node_key.as_str() == raw
            });
            if !matched {
                continue;
            }
        }
        let ep_proto = ep.protocol.to_ascii_lowercase();
        let proto_matches_group = match group_type {
            "anthropic" => ep_proto == "anthropic",
            "openai" => ep_proto == "openai",
            "gemini" => ep_proto == "gemini",
            _ => true,
        };
        if !proto_matches_group {
            continue;
        }
        let owned_by = if ep_proto == "openai" {
            "openai"
        } else if ep_proto == "gemini" {
            "google"
        } else {
            "anthropic"
        };
        for id in model_ids_for_api_endpoint(
            ep,
            claude_models,
            gpt_public_models,
            gemini_models,
            force_prefix,
        ) {
            let key = id.to_ascii_lowercase();
            if seen.insert(key) {
                out.push(json!({
                    "id": id,
                    "object": "model",
                    "type": "model",
                    "display_name": id,
                    "owned_by": owned_by,
                    "family": ep_proto,
                    "enabled": true,
                    "source": "api-endpoint",
                }));
            }
        }
    }
    out
}

pub async fn handle_models_route(
    state: &GatewayHttpState,
    dp: &GatewayDataPlane,
    route: ModelsEndpointRoute,
    single_model: Option<String>,
    headers: &HeaderMap,
    uri: &Uri,
) -> Response {
    let err_proto = match route {
        ModelsEndpointRoute::ListGeminiV1Beta | ModelsEndpointRoute::Single { v1beta: true } => {
            WireProtocol::Gemini
        }
        ModelsEndpointRoute::ListOpenAi { .. }
        | ModelsEndpointRoute::ListGeminiSessions
        | ModelsEndpointRoute::Single { v1beta: false } => WireProtocol::OpenAiChat,
    };
    let is_gemini_sessions = matches!(route, ModelsEndpointRoute::ListGeminiSessions);
    let api_key =
        match authenticate_and_peek_quota(dp, state.rate_limiter.as_ref(), headers, uri, err_proto)
            .await
        {
            Ok(k) => k,
            Err(resp) => return resp,
        };

    let snap = dp.engine.config_snapshot();
    let is_v1beta = matches!(
        route,
        ModelsEndpointRoute::ListGeminiV1Beta | ModelsEndpointRoute::Single { v1beta: true }
    );
    let (pool_bound, bound_pool) =
        match resolve_pool_for_models_or_usage(&api_key, headers, &snap.raw.pools) {
            Ok(v) => v,
            Err((status, code, message)) => {
                if is_v1beta {
                    return (
                        StatusCode::from_u16(status).unwrap_or(StatusCode::FORBIDDEN),
                        Json(json!({
                            "error": {
                                "code": status,
                                "status": "PERMISSION_DENIED",
                                "message": message,
                                "details": [{
                                    "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                                    "reason": code,
                                }],
                            }
                        })),
                    )
                        .into_response();
                }
                return localized_error_response(err_proto, status, code, message);
            }
        };

    // `GET /v1/gemini/sessions` requires a Gemini or all-access key (or a bound pool with Gemini envs),
    // matching `src/lib/gemini/routes.mjs:8469-8496`.
    if is_gemini_sessions {
        let group = api_key.effective_group_type();
        let pool_grants_gemini = pool_bound
            && bound_pool.is_some_and(|p| {
                p.members
                    .iter()
                    .any(|m| m.enabled && m.node_key.as_str().starts_with("gemini_env:"))
            });
        if !api_key.is_master_session()
            && group != "gemini"
            && group != "all"
            && !pool_grants_gemini
        {
            let mut resp = (
                StatusCode::FORBIDDEN,
                Json(json!({
                    "error": {
                        "type": "permission_error",
                        "code": "gemini_key_required",
                        "message": "This endpoint requires a Gemini or all-access API key.",
                    }
                })),
            )
                .into_response();
            resp.headers_mut().insert(
                http::header::CACHE_CONTROL,
                http::header::HeaderValue::from_static("no-store"),
            );
            return resp;
        }
    }

    let (claude_setting, gpt_setting, gemini_setting) = tokio::join!(
        dp.auth_store.read_setting_json("model_policy"),
        dp.auth_store.read_setting_json("gpt_model_policy"),
        dp.auth_store.read_setting_json("gemini_model_policy"),
    );

    let routing_snap = dp.fleet_store.routing();
    let codex_mapping_keys =
        crate::cp_routes::codex_catalog::extract_codex_mapping_keys(&routing_snap.raw);
    let api_force_prefix = routing_snap
        .raw
        .pointer("/api/force_prefix")
        .and_then(Value::as_bool)
        .or_else(|| {
            routing_snap
                .raw
                .pointer("/api_direct/force_prefix")
                .and_then(Value::as_bool)
        })
        .unwrap_or(false);

    let claude_models = claude_setting
        .ok()
        .flatten()
        .map(|v| models_from_policy_setting(&v, "anthropic", "claude", "model-policy"))
        .filter(|v| !v.is_empty())
        .unwrap_or_else(default_claude_seed_models);
    let gpt_doc = gpt_setting
        .ok()
        .flatten()
        .filter(|v| v.get("models").is_some_and(Value::is_object))
        .unwrap_or_else(crate::cp_routes::codex_catalog::seed_gpt_policy);
    let (gpt_public_models, gpt_image_models) =
        build_gpt_public_and_image_models(&gpt_doc, &codex_mapping_keys);
    let gemini_models = gemini_setting
        .ok()
        .flatten()
        .map(|v| models_from_policy_setting(&v, "google", "gemini", "gemini-model-policy"))
        .filter(|v| !v.is_empty())
        .unwrap_or_else(default_gemini_seed_models);

    let group_type = api_key.effective_group_type();
    let afo_buyer_scope = dp.fleet_store.afo_runtime().resolve_buyer_scope(
        &api_key,
        &dp.fleet_store.list_vms(),
        &dp.fleet_store.list_api_endpoints(),
    );
    let effective_category = afo_buyer_scope
        .as_ref()
        .map(|scope| scope.category)
        .unwrap_or_else(|| api_key.effective_category());
    let endpoint_pins = api_key.constrained_endpoint_pins();
    let api_catalog = |group| {
        let mut endpoints = dp.fleet_store.list_api_endpoints();
        if let Some(scope) = &afo_buyer_scope {
            endpoints.retain(|ep| scope.allows_endpoint(ep.id.as_str(), ep.node_key.as_str()));
        }
        build_api_endpoints_catalog(
            &endpoints,
            group,
            endpoint_pins.as_deref(),
            &claude_models,
            &gpt_public_models,
            &gemini_models,
            api_force_prefix,
        )
    };

    let mut catalog: Vec<Value> = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut push_unique = |item: Value| {
        if let Some(id) = item.get("id").and_then(Value::as_str) {
            let key = id.to_ascii_lowercase();
            if !key.is_empty() && seen_ids.insert(key) {
                catalog.push(item);
            }
        }
    };

    let allow_gemini = afo_buyer_scope
        .as_ref()
        .is_none_or(|scope| !scope.allowed_gemini_envs.is_empty());
    if is_gemini_sessions {
        gemini_models.iter().cloned().for_each(&mut push_unique);
    } else if effective_category == "api" {
        api_catalog(group_type)
            .into_iter()
            .for_each(&mut push_unique);
    } else if is_v1beta || group_type == "gemini" {
        if allow_gemini {
            gemini_models.iter().cloned().for_each(&mut push_unique);
        }
        if effective_category == "all" && afo_buyer_scope.is_some() {
            api_catalog("gemini").into_iter().for_each(&mut push_unique);
        }
    } else {
        let has_vm_family = |prefix| {
            afo_buyer_scope.as_ref().is_none_or(|scope| {
                scope
                    .allowed_vm_node_keys
                    .iter()
                    .any(|nk| nk.starts_with(prefix))
            })
        };
        if group_type != "anthropic" && has_vm_family("codex_vm:") {
            gpt_public_models
                .iter()
                .chain(&gpt_image_models)
                .cloned()
                .for_each(&mut push_unique);
        }
        if group_type != "openai" && has_vm_family("claude_vm:") {
            claude_models.iter().cloned().for_each(&mut push_unique);
        }
        if group_type == "all" && allow_gemini {
            gemini_models.iter().cloned().for_each(&mut push_unique);
        }
        if effective_category == "all" {
            api_catalog(group_type)
                .into_iter()
                .for_each(&mut push_unique);
        }
    }

    // 1. Key `allowed_models` filter (`filterModelCatalogForKey`)
    if !api_key.is_master_session() && !api_key.allowed_models.is_empty() {
        catalog.retain(|item| {
            item.get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| model_allowed_by_pattern_list(&api_key.allowed_models, id))
        });
    }

    // 2. Pool-bound member model filtering (`filterModelsForPoolAccess`)
    if pool_bound {
        if let Some(pool) = bound_pool {
            let member_nodes: Vec<&scheduler_proto::BackendNodeConfig> = pool
                .members
                .iter()
                .filter(|m| m.enabled)
                .filter_map(|m| snap.raw.nodes.iter().find(|n| n.node_key == m.node_key))
                .collect();
            if member_nodes.is_empty() {
                catalog.clear();
            } else {
                catalog.retain(|item| {
                    item.get("id").and_then(Value::as_str).is_some_and(|id| {
                        (pool.allowed_models.is_empty()
                            || scheduler_core::admission::model_matches_pool_allowlist(
                                &pool.allowed_models,
                                id,
                            ))
                            && member_nodes.iter().any(|node| node_serves_model(node, id))
                    })
                });
            }
        }
    }

    if let Some(target_id) = single_model {
        let want = target_id
            .trim()
            .strip_prefix("models/")
            .unwrap_or(target_id.trim())
            .to_ascii_lowercase();
        let hit = catalog.into_iter().find(|m| {
            m.get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| id.eq_ignore_ascii_case(&want))
        });
        let Some(model_obj) = hit else {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({
                    "error": {
                        "type": "not_found_error",
                        "code": "model_not_found",
                        "message": format!("Model not found: {target_id}"),
                    }
                })),
            )
                .into_response();
        };
        let body = if is_v1beta {
            google_model_entry(&model_obj)
        } else {
            model_obj
        };
        return (StatusCode::OK, Json(body)).into_response();
    }

    if is_v1beta {
        let models: Vec<Value> = catalog.iter().map(google_model_entry).collect();
        return (StatusCode::OK, Json(json!({ "models": models }))).into_response();
    }

    let mut resp = (
        StatusCode::OK,
        Json(if is_gemini_sessions {
            json!({
                "object": "list",
                "data": catalog,
            })
        } else {
            json!({
                "object": "list",
                "data": catalog,
                "source": "model-policy",
            })
        }),
    )
        .into_response();
    if is_gemini_sessions {
        resp.headers_mut().insert(
            http::header::CACHE_CONTROL,
            http::header::HeaderValue::from_static("no-store"),
        );
    }
    resp
}

#[cfg(test)]
mod models_catalog_tests {
    use super::*;
    use std::collections::BTreeMap;

    fn make_endpoint(
        id: &str,
        base_url: &str,
        protocol: &str,
        prefix: Option<&str>,
        aliases: &[&str],
    ) -> Arc<gateway_store::ApiEndpointRecord> {
        let mut model_map = BTreeMap::new();
        let mut model_aliases = BTreeMap::new();
        for a in aliases {
            model_map.insert((*a).to_owned(), (*a).to_owned());
            model_aliases.insert((*a).to_owned(), vec![(*a).to_owned()]);
        }
        Arc::new(gateway_store::ApiEndpointRecord {
            id: CompactString::from(id),
            node_key: CompactString::from(format!("api_endpoint:{id}")),
            base_url: base_url.to_owned(),
            api_key: "sk-test".to_owned(),
            protocol: CompactString::from(protocol),
            proxy_url: None,
            headers: BTreeMap::new(),
            body_policy: None,
            model_map,
            enabled: true,
            api_key_entries: Vec::new(),
            disable_cooling: false,
            prefix: prefix.map(str::to_owned),
            model_aliases,
        })
    }

    #[test]
    fn api_endpoints_catalog_respects_prefix_force_prefix_and_official_only_expansion() {
        let gpt_policy = json!({
            "models": {
                "gpt-5.4": {
                    "id": "gpt-5.4",
                    "display_name": "GPT-5.4",
                    "family": "codex",
                    "enabled": true,
                    "sort": 10,
                    "expose_fast": true,
                    "catalog": { "service_tiers": [{ "id": "priority", "name": "Priority" }] }
                },
                "gpt-5.4-mini": {
                    "id": "gpt-5.4-mini",
                    "display_name": "GPT-5.4 Mini",
                    "family": "codex",
                    "enabled": true,
                    "sort": 20,
                    "expose_fast": false
                }
            }
        });
        let (gpt_public, gpt_images) = build_gpt_public_and_image_models(&gpt_policy, &[]);
        let gpt_ids: Vec<&str> = gpt_public.iter().filter_map(|m| m["id"].as_str()).collect();
        assert_eq!(gpt_ids, vec!["gpt-5.4", "gpt-5.4-mini", "gpt-5.4-fast"]);
        assert!(gpt_images.iter().any(|m| m["id"] == "gpt-image-2.6-flare"));

        let claude = vec![json!({ "id": "claude-sonnet-4-6" })];
        let gemini = vec![json!({ "id": "gemini-2.5-flash" })];

        // Third-party OpenAI-protocol endpoint MUST NOT expand full GPT public models.
        let third_party = make_endpoint(
            "relay-1",
            "https://relay.example.com/v1",
            "openai",
            Some("acme"),
            &["deepseek-v3"],
        );
        let ids_unforced =
            model_ids_for_api_endpoint(&third_party, &claude, &gpt_public, &gemini, false);
        assert_eq!(ids_unforced, vec!["deepseek-v3", "acme/deepseek-v3"]);

        let ids_forced =
            model_ids_for_api_endpoint(&third_party, &claude, &gpt_public, &gemini, true);
        assert_eq!(ids_forced, vec!["acme/deepseek-v3"]);

        // Official OpenAI endpoint DOES expand full GPT public models (including -fast) with prefix.
        let official_openai = make_endpoint(
            "official-oai",
            "https://api.openai.com/v1",
            "openai",
            Some("oai"),
            &["o3-custom"],
        );
        let official_ids_forced =
            model_ids_for_api_endpoint(&official_openai, &claude, &gpt_public, &gemini, true);
        assert_eq!(
            official_ids_forced,
            vec![
                "oai/o3-custom",
                "oai/gpt-5.4",
                "oai/gpt-5.4-mini",
                "oai/gpt-5.4-fast",
            ]
        );

        // `build_api_endpoints_catalog` honors endpoint pins & merges for `backend === 'all'`.
        let eps = vec![third_party, official_openai];
        let pin = vec![CompactString::const_new("api_endpoint:relay-1")];
        let pinned_cat = build_api_endpoints_catalog(
            &eps,
            "all",
            Some(&pin),
            &claude,
            &gpt_public,
            &gemini,
            false,
        );
        let pinned_ids: Vec<&str> = pinned_cat.iter().filter_map(|m| m["id"].as_str()).collect();
        assert_eq!(pinned_ids, vec!["deepseek-v3", "acme/deepseek-v3"]);
    }

    #[test]
    fn gpt_fast_alias_skips_codex_model_mapping_collisions() {
        let gpt_policy = json!({
            "models": {
                "gpt-5.4": {
                    "id": "gpt-5.4",
                    "display_name": "GPT-5.4",
                    "family": "codex",
                    "enabled": true,
                    "sort": 10,
                    "expose_fast": true,
                    "catalog": { "service_tiers": [{ "id": "priority", "name": "Priority" }] }
                }
            }
        });
        let mappings = vec!["gpt-5.4-fast".to_owned()];
        let (gpt_public, _) = build_gpt_public_and_image_models(&gpt_policy, &mappings);
        let ids: Vec<&str> = gpt_public.iter().filter_map(|m| m["id"].as_str()).collect();
        assert_eq!(ids, vec!["gpt-5.4"]);
    }
}

// ============================================================================
// Account Usage Peek (`GET /v1/usage`, `src/lib/protocol/user-count-tokens.mjs`)
// ============================================================================

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum UsagePlatformParam {
    Any,
    Anthropic,
    OpenAi,
}

fn parse_usage_platform_param(query: Option<&str>) -> Result<UsagePlatformParam, ()> {
    let q = parse_query_params(query);
    let raw = q
        .get("platform")
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if raw.is_empty() {
        return Ok(UsagePlatformParam::Any);
    }
    match raw.as_str() {
        "claude" | "anthropic" | "cc" => Ok(UsagePlatformParam::Anthropic),
        "openai" | "codex" | "gpt" | "cx" => Ok(UsagePlatformParam::OpenAi),
        _ => Err(()),
    }
}

fn parse_reset_ms(val: Option<&Value>) -> Option<u64> {
    let v = val?;
    if let Some(n) = v.as_f64().filter(|f| f.is_finite() && *f > 0.0) {
        return Some(if n < 10_000_000_000.0 {
            (n * 1_000.0) as u64
        } else {
            n as u64
        });
    }
    let s = v.as_str()?.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(n) = s.parse::<f64>() {
        if n.is_finite() && n > 0.0 {
            return Some(if n < 10_000_000_000.0 {
                (n * 1_000.0) as u64
            } else {
                n as u64
            });
        }
    }
    parse_iso_timestamp(s).map(|(_, ms)| ms)
}

fn to_percent_used(val: Option<&Value>) -> Option<f64> {
    let n = val.and_then(|v| {
        v.as_f64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
    })?;
    if !n.is_finite() {
        return None;
    }
    if n < 0.0 {
        return Some(0.0);
    }
    if n <= 1.0 {
        return Some((n * 10_000.0).round() / 100.0);
    }
    Some(n.min(100.0))
}

fn build_public_usage_window(win: Option<&Value>, now_ms: u64) -> Value {
    let Some(obj) = win.and_then(Value::as_object) else {
        return Value::Null;
    };
    let reset_val = obj.get("reset").or_else(|| obj.get("resets_at"));
    let elapsed = parse_reset_ms(reset_val).is_some_and(|r| r <= now_ms);
    let utilization = if elapsed {
        Some(0.0)
    } else {
        to_percent_used(obj.get("utilization"))
    };
    let status = if elapsed {
        Some("active")
    } else {
        obj.get("status")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    let resets_at = reset_val.and_then(|v| match v {
        Value::String(s) if !s.is_empty() => Some(Value::String(s.clone())),
        Value::Number(n) => Some(Value::Number(n.clone())),
        _ => None,
    });
    if utilization.is_none() && status.is_none() && resets_at.is_none() {
        return Value::Null;
    }
    json!({
        "utilization": utilization,
        "status": status,
        "resets_at": resets_at,
    })
}

fn extract_claude_windows_from_extra(extra: &Value, now_ms: u64) -> (Value, Value) {
    let headers = extra
        .get("unified")
        .and_then(|u| u.get("headers"))
        .or_else(|| extra.get("headers"));
    let w5 = build_public_usage_window(headers.and_then(|h| h.get("5h")), now_ms);
    let w7 = build_public_usage_window(headers.and_then(|h| h.get("7d")), now_ms);
    (w5, w7)
}

fn extract_codex_windows_from_vm_or_extra(
    extra: Option<&Value>,
    vm_json: Option<&Value>,
    now_ms: u64,
) -> (Value, Value) {
    let quota_obj = vm_json
        .and_then(|v| v.get("codex"))
        .and_then(|c| c.get("usage"))
        .and_then(|u| u.get("quota"))
        .or_else(|| {
            vm_json
                .and_then(|v| v.get("codex"))
                .and_then(|c| c.get("extra"))
        })
        .or(extra);
    let w5 = build_public_usage_window(
        quota_obj.and_then(|q| q.get("5h").or_else(|| q.get("primary_window"))),
        now_ms,
    );
    let w7 = build_public_usage_window(
        quota_obj.and_then(|q| q.get("7d").or_else(|| q.get("secondary_window"))),
        now_ms,
    );
    (w5, w7)
}

fn usage_protocol_str_to_family(raw: &str) -> Option<ModelFamily> {
    let p = raw.trim().to_ascii_lowercase();
    if p.is_empty() {
        return None;
    }
    if p == "anthropic" || p == "claude" || p.contains("anthropic") || p.contains("claude") {
        Some(ModelFamily::Claude)
    } else if p == "openai"
        || p == "openai_auto"
        || p == "responses"
        || p == "chat"
        || p == "codex"
        || p.contains("openai")
        || p.contains("responses")
    {
        Some(ModelFamily::Openai)
    } else if p == "google" || p == "gemini" || p.contains("google") || p.contains("gemini") {
        Some(ModelFamily::Gemini)
    } else {
        None
    }
}

fn usage_node_family(node: &BackendNodeConfig) -> Option<ModelFamily> {
    match node.node_type {
        NodeType::ClaudeVm => Some(ModelFamily::Claude),
        NodeType::CodexVm => Some(ModelFamily::Openai),
        NodeType::GeminiEnv => Some(ModelFamily::Gemini),
        NodeType::ApiEndpoint => node
            .protocol
            .as_deref()
            .and_then(usage_protocol_str_to_family)
            .or(match node.provider {
                Provider::Anthropic => Some(ModelFamily::Claude),
                Provider::Openai => Some(ModelFamily::Openai),
                Provider::Google => Some(ModelFamily::Gemini),
                Provider::ApiCustom => None,
            }),
    }
}

fn usage_candidate_families(
    wanted: UsagePlatformParam,
    group_type: &str,
    bound_pool: Option<&PoolConfig>,
    snap_nodes: &[BackendNodeConfig],
) -> Vec<(ModelFamily, &'static str, &'static str)> {
    const CLAUDE: (ModelFamily, &str, &str) = (
        ModelFamily::Claude,
        "__virtual_claude__",
        "anthropic.messages",
    );
    const OPENAI: (ModelFamily, &str, &str) =
        (ModelFamily::Openai, "__virtual_codex__", "openai.responses");
    const GEMINI: (ModelFamily, &str, &str) =
        (ModelFamily::Gemini, "__virtual_gemini__", "google.gemini");

    match wanted {
        UsagePlatformParam::Anthropic => return vec![CLAUDE],
        UsagePlatformParam::OpenAi => return vec![OPENAI],
        UsagePlatformParam::Any => {}
    }

    let mut families = match group_type {
        "anthropic" => vec![CLAUDE],
        "openai" => vec![OPENAI],
        "gemini" => vec![GEMINI],
        _ => vec![CLAUDE, OPENAI, GEMINI],
    };

    if let Some(pool) = bound_pool {
        let mut pool_families: HashSet<ModelFamily> = HashSet::new();
        for member in pool.members.iter().filter(|m| m.enabled) {
            if let Some(node) = snap_nodes
                .iter()
                .find(|n| n.enabled && n.node_key == member.node_key)
            {
                if let Some(fam) = usage_node_family(node) {
                    pool_families.insert(fam);
                }
            }
        }
        if !pool_families.is_empty() {
            families.retain(|(fam, _, _)| pool_families.contains(fam));
        }
    }

    families
}

fn push_unique_usage_node_key(keys: &mut Vec<NodeKey>, nk: NodeKey) {
    if !keys.contains(&nk) {
        keys.push(nk);
    }
}

fn endpoint_node_key_for_usage(
    ep_id: &str,
    family: ModelFamily,
    fleet_store: &dyn FleetSnapshotStore,
    snap_nodes: &[BackendNodeConfig],
) -> Option<NodeKey> {
    let bare_id = ep_id
        .split_once(':')
        .map(|(_, id)| id)
        .unwrap_or(ep_id)
        .trim();
    if bare_id.is_empty() {
        return None;
    }
    if let Some(ep) = fleet_store.get_api_endpoint(bare_id) {
        if !ep.enabled || usage_protocol_str_to_family(&ep.protocol) != Some(family) {
            return None;
        }
        return Some(if !ep.node_key.is_empty() {
            ep.node_key.clone()
        } else {
            CompactString::from(format!("api_endpoint:{}", ep.id))
        });
    }
    if let Some(node) = snap_nodes.iter().find(|n| {
        n.node_type == NodeType::ApiEndpoint && (n.node_id == bare_id || n.node_key == ep_id)
    }) {
        if !node.enabled || usage_node_family(node) != Some(family) {
            return None;
        }
        return Some(node.node_key.clone());
    }
    Some(if ep_id.contains(':') {
        CompactString::from(ep_id)
    } else {
        CompactString::from(format!("api_endpoint:{bare_id}"))
    })
}

fn push_matching_usage_endpoints(
    keys: &mut Vec<NodeKey>,
    pins: Option<&[CompactString]>,
    family: ModelFamily,
    fleet_store: &dyn FleetSnapshotStore,
    snap_nodes: &[BackendNodeConfig],
) {
    match pins {
        Some(ep_ids) => {
            for ep_id in ep_ids {
                if let Some(nk) =
                    endpoint_node_key_for_usage(ep_id.as_str(), family, fleet_store, snap_nodes)
                {
                    push_unique_usage_node_key(keys, nk);
                }
            }
        }
        None => {
            for ep in fleet_store.list_api_endpoints() {
                if !ep.enabled || usage_protocol_str_to_family(&ep.protocol) != Some(family) {
                    continue;
                }
                let nk = if !ep.node_key.is_empty() {
                    ep.node_key.clone()
                } else {
                    CompactString::from(format!("api_endpoint:{}", ep.id))
                };
                push_unique_usage_node_key(keys, nk);
            }
            for node in snap_nodes {
                if node.node_type == NodeType::ApiEndpoint
                    && node.enabled
                    && usage_node_family(node) == Some(family)
                {
                    push_unique_usage_node_key(keys, node.node_key.clone());
                }
            }
        }
    }
}

fn resolve_usage_allowed_node_keys(
    api_key: &ApiKeyAuthRecord,
    family: ModelFamily,
    fleet_store: &dyn FleetSnapshotStore,
    snap_nodes: &[BackendNodeConfig],
) -> Vec<NodeKey> {
    let cat = api_key.effective_category();
    if cat == "api" {
        let mut keys = Vec::new();
        push_matching_usage_endpoints(
            &mut keys,
            api_key.constrained_endpoint_pins().as_deref(),
            family,
            fleet_store,
            snap_nodes,
        );
        if keys.is_empty() {
            keys.push(CompactString::const_new(NO_ELIGIBLE_NODE_SENTINEL));
        }
        return keys;
    }

    if family == ModelFamily::Gemini {
        let Some(gem_envs) = api_key.constrained_gemini_env_pins() else {
            return Vec::new();
        };
        let mut keys = Vec::new();
        for env_id in gem_envs {
            let nk = if env_id.contains(':') {
                env_id
            } else {
                CompactString::from(format!("gemini_env:{env_id}"))
            };
            push_unique_usage_node_key(&mut keys, nk);
        }
        if cat == "all" {
            push_matching_usage_endpoints(
                &mut keys,
                api_key.constrained_endpoint_pins().as_deref(),
                family,
                fleet_store,
                snap_nodes,
            );
        }
        if keys.is_empty() {
            keys.push(CompactString::const_new(NO_ELIGIBLE_NODE_SENTINEL));
        }
        return keys;
    }

    let Some(vm_ids) = api_key.constrained_vm_pins() else {
        return Vec::new();
    };
    let mut keys = Vec::new();
    let default_prefix = if family == ModelFamily::Openai {
        "codex_vm"
    } else {
        "claude_vm"
    };
    for vm in vm_ids {
        if vm.contains(':') {
            push_unique_usage_node_key(&mut keys, vm);
            continue;
        }
        if let Some(rec) = fleet_store.get_vm(vm.as_str()) {
            if !rec.node_key.is_empty() {
                push_unique_usage_node_key(&mut keys, rec.node_key.clone());
                continue;
            }
        }
        if let Some(ep) = fleet_store.get_api_endpoint(vm.as_str()) {
            if ep.enabled && usage_protocol_str_to_family(&ep.protocol) == Some(family) {
                let nk = if !ep.node_key.is_empty() {
                    ep.node_key.clone()
                } else {
                    CompactString::from(format!("api_endpoint:{}", ep.id))
                };
                push_unique_usage_node_key(&mut keys, nk);
            }
            continue;
        }
        push_unique_usage_node_key(
            &mut keys,
            CompactString::from(format!("{default_prefix}:{vm}")),
        );
    }
    if cat == "all" {
        push_matching_usage_endpoints(
            &mut keys,
            api_key.constrained_endpoint_pins().as_deref(),
            family,
            fleet_store,
            snap_nodes,
        );
    }
    if keys.is_empty() {
        keys.push(CompactString::const_new(NO_ELIGIBLE_NODE_SENTINEL));
    }
    keys
}

fn resolve_api_endpoint_usage_platform(
    ep: Option<&gateway_store::ApiEndpointRecord>,
    provider: Provider,
) -> &'static str {
    let ep_family = ep
        .and_then(|e| usage_protocol_str_to_family(&e.protocol))
        .or(match provider {
            Provider::Anthropic => Some(ModelFamily::Claude),
            Provider::Openai => Some(ModelFamily::Openai),
            Provider::Google => Some(ModelFamily::Gemini),
            Provider::ApiCustom => None,
        });
    match ep_family {
        Some(ModelFamily::Claude) => "anthropic",
        Some(ModelFamily::Openai) => "openai",
        Some(ModelFamily::Gemini) => "gemini",
        _ => "api",
    }
}

async fn build_usage_response_for_selected_node(
    state: &GatewayHttpState,
    dp: &GatewayDataPlane,
    sel: &SelectedNodeInfo,
    now_ms: u64,
) -> Response {
    match sel.node_type {
        NodeType::ClaudeVm => {
            let vm_id = sel.node_id.as_str();
            let vm_rec = dp.fleet_store.get_vm(vm_id);
            let acct_id = vm_rec.as_ref().and_then(|v| v.account_id.as_deref());
            let extra = dp
                .auth_store
                .load_account_extra_json(acct_id, Some(vm_id))
                .await
                .ok()
                .flatten()
                .unwrap_or(Value::Null);
            let (w5, w7) = extract_claude_windows_from_extra(&extra, now_ms);
            (
                StatusCode::OK,
                Json(json!({
                    "unit": "percent_used",
                    "five_hour": w5,
                    "seven_day": w7,
                    "source": "extra",
                    "platform": "anthropic",
                })),
            )
                .into_response()
        }
        NodeType::CodexVm => {
            let vm_id = sel.node_id.as_str();
            let vm_rec = dp.fleet_store.get_vm(vm_id);
            let acct_id = vm_rec.as_ref().and_then(|v| v.account_id.as_deref());
            let extra = dp
                .auth_store
                .load_account_extra_json(acct_id, Some(vm_id))
                .await
                .ok()
                .flatten();
            let vm_file_json = state
                .runtime_meta
                .project_root
                .as_ref()
                .and_then(|root| {
                    std::fs::read_to_string(root.join("vms").join(format!("{vm_id}.json"))).ok()
                })
                .and_then(|s| serde_json::from_str::<Value>(&s).ok());
            let (w5, w7) = extract_codex_windows_from_vm_or_extra(
                extra.as_ref(),
                vm_file_json.as_ref(),
                now_ms,
            );
            (
                StatusCode::OK,
                Json(json!({
                    "unit": "percent_used",
                    "five_hour": w5,
                    "seven_day": w7,
                    "source": "codex",
                    "platform": "openai",
                })),
            )
                .into_response()
        }
        NodeType::GeminiEnv => {
            let env_id = sel.node_id.as_str();
            let vm_rec = dp.fleet_store.get_vm(env_id);
            let acct_id = vm_rec.as_ref().and_then(|v| v.account_id.as_deref());
            let extra = dp
                .auth_store
                .load_account_extra_json(acct_id, Some(env_id))
                .await
                .ok()
                .flatten()
                .unwrap_or(Value::Null);
            let (w5, w7) = extract_claude_windows_from_extra(&extra, now_ms);
            (
                StatusCode::OK,
                Json(json!({
                    "unit": "percent_used",
                    "five_hour": w5,
                    "seven_day": w7,
                    "source": "gemini",
                    "platform": "gemini",
                })),
            )
                .into_response()
        }
        NodeType::ApiEndpoint => {
            let ep = dp.fleet_store.get_api_endpoint(sel.node_id.as_str());
            let platform = resolve_api_endpoint_usage_platform(ep.as_deref(), sel.provider);
            (
                StatusCode::OK,
                Json(json!({
                    "unit": "percent_used",
                    "five_hour": Value::Null,
                    "seven_day": Value::Null,
                    "source": "api_endpoint",
                    "platform": platform,
                })),
            )
                .into_response()
        }
    }
}

fn resolve_usage_explain_pool_id(
    api_key: &ApiKeyAuthRecord,
    bound_pool: Option<&PoolConfig>,
    requested_pool_hdr: Option<&str>,
    family: ModelFamily,
    default_pool: &'static str,
    has_virtual_api_pool: bool,
) -> scheduler_proto::PoolId {
    if let Some(pool) = bound_pool {
        return pool.id.clone();
    }
    if let Some(req_pool) = api_key.resolve_requested_pool_id(requested_pool_hdr) {
        return req_pool;
    }
    let key_cat = api_key.effective_category();
    let prefer_virtual_api = key_cat == "api"
        || (has_virtual_api_pool
            && key_cat == "all"
            && api_key.is_resource_tier()
            && api_key
                .constrained_endpoint_pins()
                .as_ref()
                .is_some_and(|eps| !eps.is_empty())
            && if family == ModelFamily::Gemini {
                api_key
                    .constrained_gemini_env_pins()
                    .as_ref()
                    .is_some_and(Vec::is_empty)
            } else {
                api_key
                    .constrained_vm_pins()
                    .as_ref()
                    .is_some_and(Vec::is_empty)
            });
    if prefer_virtual_api {
        CompactString::const_new("__virtual_api__")
    } else {
        CompactString::from(default_pool)
    }
}

pub async fn handle_user_usage(
    state: &GatewayHttpState,
    dp: &GatewayDataPlane,
    headers: &HeaderMap,
    uri: &Uri,
) -> Response {
    let api_key = match authenticate_and_peek_quota(
        dp,
        state.rate_limiter.as_ref(),
        headers,
        uri,
        WireProtocol::OpenAiResponses,
    )
    .await
    {
        Ok(k) => k,
        Err(resp) => return resp,
    };

    let wanted = match parse_usage_platform_param(uri.query()) {
        Ok(w) => w,
        Err(()) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": {
                        "type": "invalid_request_error",
                        "code": "invalid_platform",
                        "message": "platform 只能是 claude 或 openai",
                        "param": "platform",
                    }
                })),
            )
                .into_response();
        }
    };

    let group_type = api_key.effective_group_type();
    if wanted == UsagePlatformParam::Anthropic && !matches!(group_type, "all" | "anthropic") {
        return localized_error_response(
            WireProtocol::OpenAiResponses,
            403,
            "key_group_mismatch",
            format!("此密钥仅可调用 {group_type}"),
        );
    }
    if wanted == UsagePlatformParam::OpenAi && !matches!(group_type, "all" | "openai") {
        return localized_error_response(
            WireProtocol::OpenAiResponses,
            403,
            "key_group_mismatch",
            format!("此密钥仅可调用 {group_type}"),
        );
    }

    let snap = dp.engine.config_snapshot();
    let (_, bound_pool) = match resolve_pool_for_models_or_usage(&api_key, headers, &snap.raw.pools)
    {
        Ok(v) => v,
        Err((status, code, message)) => {
            return localized_error_response(WireProtocol::OpenAiResponses, status, code, message);
        }
    };

    let afo_buyer_scope = dp.fleet_store.afo_runtime().resolve_buyer_scope(
        &api_key,
        &dp.fleet_store.list_vms(),
        &dp.fleet_store.list_api_endpoints(),
    );
    let (default_owner_id_opt, default_owner_strict) = api_key.resolve_scheduler_owner_scope(false);
    let has_virtual_api_pool = dp.engine.has_pool("__virtual_api__");
    let candidate_families =
        usage_candidate_families(wanted, group_type, bound_pool, &snap.raw.nodes);
    let initial_default_pool = if api_key.effective_category() == "api" {
        "__virtual_api__"
    } else {
        candidate_families
            .first()
            .map(|(_, p, _)| *p)
            .unwrap_or("__virtual_claude__")
    };
    let (pool_binding_mode, default_pool_id, allowed_pool_ids) =
        api_key.resolve_scheduler_pool_scope(&CompactString::from(initial_default_pool));
    let requested_pool_hdr = headers
        .get("x-vm2api-pool")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let run_explain = |family: ModelFamily, default_pool: &'static str, protocol: &'static str| {
        let origin_pool_id = resolve_usage_explain_pool_id(
            &api_key,
            bound_pool,
            requested_pool_hdr,
            family,
            default_pool,
            has_virtual_api_pool,
        );
        let req_id = CompactString::from(format!("usage_{:x}", current_time_ms()));
        let session_id = headers
            .get("x-session-id")
            .or_else(|| headers.get("x-claude-code-session-id"))
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(CompactString::from)
            .unwrap_or_else(|| CompactString::from(format!("usage_sess_{:x}", current_time_ms())));
        let (allowed_node_keys, owner_id_opt, owner_strict) =
            if let Some(ref scope) = afo_buyer_scope {
                let (owner, strict) = scope.resolve_scheduler_owner_scope(family);
                (scope.resolve_allowed_node_keys(family), owner, strict)
            } else {
                let is_managed_pool = matches!(pool_binding_mode, PoolBindingMode::StrictPool)
                    || !allowed_pool_ids.is_empty();
                let allowed: Vec<NodeKey> = if !is_managed_pool {
                    resolve_usage_allowed_node_keys(
                        &api_key,
                        family,
                        dp.fleet_store.as_ref(),
                        &snap.raw.nodes,
                    )
                } else {
                    Vec::new()
                };
                (allowed, default_owner_id_opt.clone(), default_owner_strict)
            };
        let scope = ApiKeyScope {
            api_key_id: api_key.id.clone(),
            pool_binding_mode,
            default_pool_id: default_pool_id.clone(),
            allowed_pool_ids: allowed_pool_ids.clone(),
            allowed_models: api_key.allowed_models.clone(),
            owner_id: owner_id_opt,
            strict_tenant_only: owner_strict,
            allowed_node_keys,
        };
        AcquireRequest {
            request_id: req_id,
            attempt_no: 1,
            controller_epoch: dp.failover.config().controller_epoch.clone(),
            min_config_version: dp.failover.config().min_config_version,
            origin_pool_id,
            jev_downgrade_pool_id: None,
            api_key_scope: scope,
            model: CompactString::const_new(""),
            model_family: family,
            protocol: CompactString::from(protocol),
            machine_id: None,
            session_id,
            legacy_session_id: None,
            session_id_source: None,
            parent_session_id: None,
            is_ephemeral_probe: true,
            no_queue: true,
            is_admin_diagnostic: false,
            pin_node_key: None,
            exclude_nodes: Vec::new(),
            keep_pin_on_model_gate: false,
            model_gated_node_keys: Vec::new(),
            skip_session_gate: true,
            session_affinity_first: true,
            continuing_node_keys: Vec::new(),
            quota_group: None,
            is_large_cold: false,
            estimated_uncached_tokens: None,
            is_fable_model: false,
            model_group: None,
            bypass_model_group_quota: false,
            ..Default::default()
        }
    };

    let now_ms = current_time_ms();
    let mut last_err: Option<ScheduleError> = None;

    for (family, default_pool, protocol) in candidate_families {
        match dp
            .engine
            .explain(run_explain(family, default_pool, protocol))
            .await
        {
            Ok(exp) => {
                if let Some(sel) = exp.selected_node {
                    return build_usage_response_for_selected_node(state, dp, &sel, now_ms).await;
                }
            }
            Err(e) => {
                if last_err.is_none() || wanted != UsagePlatformParam::Any {
                    last_err = Some(e);
                }
            }
        }
    }

    if let Some(sched_err) = last_err {
        return localized_error_response(
            WireProtocol::OpenAiResponses,
            sched_err.http_status_code(),
            sched_err.code().as_str(),
            sched_err.to_string(),
        );
    }
    localized_error_response(
        WireProtocol::OpenAiResponses,
        503,
        "no_eligible_accounts",
        "No eligible accounts available",
    )
}

// ============================================================================
// RFC-2046 `multipart/form-data` Parser for `POST /v1/images/edits`
// (`src/lib/protocol/image-edit-multipart.mjs`)
// ============================================================================

pub fn is_multipart_form_data(content_type: &str) -> bool {
    content_type
        .split(';')
        .next()
        .map(str::trim)
        .is_some_and(|ct| ct.eq_ignore_ascii_case("multipart/form-data"))
}

fn extract_multipart_boundary(content_type: &str) -> Option<String> {
    for param in content_type.split(';').skip(1) {
        let trimmed = param.trim();
        if let Some((k, v)) = trimmed.split_once('=') {
            if k.trim().eq_ignore_ascii_case("boundary") {
                let b = v.trim().trim_matches('"').trim();
                if !b.is_empty() {
                    return Some(b.to_owned());
                }
            }
        }
    }
    None
}

fn find_subslice(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || from + needle.len() > haystack.len() {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| from + p)
}

fn detect_image_magic_mime(bytes: &[u8], allow_gif: bool) -> Result<&'static str, &'static str> {
    if bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Ok("image/png");
    }
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Ok("image/jpeg");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Ok("image/webp");
    }
    if allow_gif && bytes.len() >= 6 && (&bytes[0..6] == b"GIF87a" || &bytes[0..6] == b"GIF89a") {
        return Ok("image/gif");
    }
    if allow_gif {
        Err("Image edit uploads must be PNG, JPEG, WebP or GIF")
    } else {
        Err("Image edit uploads must be PNG, JPEG or WebP")
    }
}

fn parse_content_disposition(hdr_val: &str) -> (Option<String>, Option<String>) {
    let mut name = None;
    let mut filename = None;
    for part in hdr_val.split(';') {
        let trimmed = part.trim();
        if let Some((k, v)) = trimmed.split_once('=') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().trim_matches('"');
            if key == "name" {
                name = Some(val.to_owned());
            } else if key == "filename" || key == "filename*" {
                // RFC 5987 `filename*=UTF-8''a.mp3`: keep the bare name after the charset prefix.
                let bare = val.rsplit_once("''").map_or(val, |(_, rest)| rest);
                filename = Some(bare.to_owned());
            }
        }
    }
    (name, filename)
}

/// One `multipart/form-data` field: `is_file` is true when the part carries a `filename` or its
/// own `Content-Type`.
pub(crate) struct MultipartField<'a> {
    pub name: String,
    pub filename: Option<String>,
    pub content_type: Option<String>,
    pub is_file: bool,
    pub data: &'a [u8],
}

/// Splits a buffered `multipart/form-data` body into its named fields (unnamed parts are
/// skipped). `None` means the body is not a well-formed multipart body for `content_type`.
pub(crate) fn split_multipart_form<'a>(
    raw: &'a [u8],
    content_type: &str,
) -> Option<Vec<MultipartField<'a>>> {
    let boundary = extract_multipart_boundary(content_type)?;
    let delim = format!("--{boundary}").into_bytes();
    let mut pos = find_subslice(raw, &delim, 0)? + delim.len();
    let mut fields = Vec::new();
    loop {
        if raw.get(pos..pos + 2) == Some(b"--") {
            break;
        }
        if raw.get(pos..pos + 2) == Some(b"\r\n") {
            pos += 2;
        } else if raw.get(pos..pos + 1) == Some(b"\n") {
            pos += 1;
        } else {
            return None;
        }

        let (hdr_end, sep_len) = if let Some(idx) = find_subslice(raw, b"\r\n\r\n", pos) {
            (idx, 4)
        } else {
            (find_subslice(raw, b"\n\n", pos)?, 2)
        };
        let hdr_str = std::str::from_utf8(&raw[pos..hdr_end]).ok()?;
        let data_start = hdr_end + sep_len;
        let next_delim = find_subslice(raw, &delim, data_start)?;
        let mut data_end = next_delim;
        if data_end >= data_start + 2 && &raw[data_end - 2..data_end] == b"\r\n" {
            data_end -= 2;
        } else if data_end > data_start && &raw[data_end - 1..data_end] == b"\n" {
            data_end -= 1;
        }
        let data = &raw[data_start..data_end];
        pos = next_delim + delim.len();

        let mut field_name: Option<String> = None;
        let mut filename: Option<String> = None;
        let mut part_ct: Option<String> = None;
        for line in hdr_str.lines() {
            if let Some((hk, hv)) = line.split_once(':') {
                let hk_l = hk.trim().to_ascii_lowercase();
                if hk_l == "content-disposition" {
                    (field_name, filename) = parse_content_disposition(hv);
                } else if hk_l == "content-type" {
                    part_ct = Some(hv.trim().to_owned());
                }
            }
        }
        let Some(name) = field_name else {
            continue;
        };
        fields.push(MultipartField {
            name,
            is_file: filename.is_some() || part_ct.is_some(),
            filename,
            content_type: part_ct,
            data,
        });
    }
    Some(fields)
}

pub fn normalize_image_edit_body(
    raw: &[u8],
    content_type: &str,
    allow_gif: bool,
) -> Result<Value, String> {
    let fields = split_multipart_form(raw, content_type)
        .ok_or_else(|| "Image edit multipart body is invalid".to_owned())?;

    let mut body = serde_json::Map::new();
    let mut images: Vec<Value> = Vec::new();

    for field in fields {
        let MultipartField {
            name,
            is_file,
            data: part_bytes,
            ..
        } = field;

        if name == "image" || name == "image[]" {
            let mime = detect_image_magic_mime(part_bytes, allow_gif).map_err(str::to_owned)?;
            let b64 = encode_base64_std(part_bytes);
            images.push(json!({ "image_url": format!("data:{mime};base64,{b64}") }));
            continue;
        }
        if name == "mask" {
            let mime = detect_image_magic_mime(part_bytes, allow_gif).map_err(str::to_owned)?;
            let b64 = encode_base64_std(part_bytes);
            body.insert(
                "mask".to_owned(),
                json!({ "image_url": format!("data:{mime};base64,{b64}") }),
            );
            continue;
        }
        if is_file {
            return Err("Only image, image[] and mask may contain image files".to_owned());
        }
        let text = std::str::from_utf8(part_bytes)
            .map_err(|_| "Image edit multipart body is invalid".to_owned())?;
        if matches!(name.as_str(), "n" | "output_compression" | "partial_images") {
            let num: f64 = serde_json::from_str::<Value>(text)
                .ok()
                .and_then(|v| v.as_f64())
                .ok_or_else(|| "Image edit numeric fields must contain JSON numbers".to_owned())?;
            let val = serde_json::Number::from_f64(num)
                .map(Value::Number)
                .ok_or_else(|| "Image edit numeric fields must contain JSON numbers".to_owned())?;
            body.insert(name, val);
        } else if name == "stream" {
            let b = serde_json::from_str::<Value>(text)
                .ok()
                .and_then(|v| v.as_bool())
                .ok_or_else(|| "Image edit stream field must contain a JSON boolean".to_owned())?;
            body.insert(name, Value::Bool(b));
        } else {
            body.insert(name, Value::String(text.to_owned()));
        }
    }

    if images.is_empty() {
        return Err("Image edit multipart requires an image or image[] upload".to_owned());
    }
    body.insert("images".to_owned(), Value::Array(images));
    Ok(Value::Object(body))
}

// ============================================================================
// P2 Native Action Routes: `POST /v1/alpha/search` & `POST /v1/images/*`
// ============================================================================

static P2_SEQ: AtomicU64 = AtomicU64::new(1);
const DEFAULT_GEMINI_IMAGE_MODEL: &str = "gemini-nano-banana-3";
const CODEX_SEARCH_DROP_FIELDS: &[&str] = &["prompt_cache_key", "prompt_cache_retention", "store"];
const MAX_ACTION_RESPONSE_BYTES: usize = 32 * 1024 * 1024;

fn header_trimmed(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn api_key_kind_label(api_key: &ApiKeyAuthRecord) -> &'static str {
    if api_key.id == MASTER_API_KEY_ID {
        "master"
    } else if api_key.id.starts_with(PANEL_SESSION_KEY_PREFIX) {
        "panel"
    } else {
        "managed"
    }
}

fn read_request_plain_bytes_err(err: DecompressError) -> Response {
    match err {
        DecompressError::PayloadTooLarge(max_bytes) => localized_error_response(
            WireProtocol::OpenAiResponses,
            413,
            "payload_too_large",
            format!("decompressed request body exceeds {max_bytes} bytes"),
        ),
        DecompressError::UnsupportedEncoding(enc) => localized_error_response(
            WireProtocol::OpenAiResponses,
            415,
            "unsupported_content_encoding",
            format!("unsupported Content-Encoding `{enc}`"),
        ),
        e => localized_error_response(
            WireProtocol::OpenAiResponses,
            400,
            "invalid_compressed_body",
            e.to_string(),
        ),
    }
}

pub(crate) async fn read_decompressed_request_parts(
    state: &GatewayHttpState,
    routing_raw: &Value,
    req: Request,
    deadline: tokio::time::Instant,
    deadline_ms: u64,
) -> Result<(axum::http::request::Parts, Bytes), Response> {
    let body_limit =
        crate::config::resolve_inbound_body_limit_bytes(routing_raw, state.max_body_bytes);
    let (mut parts, body) = req.into_parts();
    let raw_bytes =
        match tokio::time::timeout_at(deadline, axum::body::to_bytes(body, body_limit)).await {
            Ok(Ok(b)) => b,
            Ok(Err(e)) => {
                return Err(localized_error_response(
                    WireProtocol::OpenAiResponses,
                    413,
                    "payload_too_large",
                    format!("request body error: {e}"),
                ));
            }
            Err(_) => {
                return Err(localized_error_response(
                    WireProtocol::OpenAiResponses,
                    504,
                    "gateway_timeout",
                    format!(
                        "Pre-commit deadline ({deadline_ms}ms) exceeded while reading request body"
                    ),
                ));
            }
        };
    let plain_bytes = decompress_request_body_if_encoded(&mut parts.headers, raw_bytes, body_limit)
        .map_err(read_request_plain_bytes_err)?;
    Ok((parts, plain_bytes))
}

fn parse_json_object_or_400(plain_bytes: &[u8]) -> Result<Value, Response> {
    if plain_bytes.is_empty() {
        return Ok(Value::Object(Default::default()));
    }
    match serde_json::from_slice::<Value>(plain_bytes) {
        Ok(v) if v.is_object() => Ok(v),
        Ok(_) => Err(localized_error_response(
            WireProtocol::OpenAiResponses,
            400,
            "invalid_json",
            "Request body must be a JSON object",
        )),
        Err(e) => Err(localized_error_response(
            WireProtocol::OpenAiResponses,
            400,
            "invalid_json",
            format!("Invalid JSON body: {e}"),
        )),
    }
}

fn clamp_utf8_tail_8kb(mut s: String) -> String {
    if s.len() > 8192 {
        let mut start = s.len() - 8192;
        while start < s.len() && !s.is_char_boundary(start) {
            start += 1;
        }
        s = s[start..].to_owned();
    }
    s
}

fn push_query_item(out: &mut Vec<String>, val: &Value) {
    if let Some(s) = val.as_str() {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            out.push(trimmed.to_owned());
        }
        return;
    }
    if let Some(obj) = val.as_object() {
        if let Some(q) = obj.get("q").and_then(Value::as_str).map(str::trim) {
            if !q.is_empty() {
                out.push(q.to_owned());
            }
        }
        if let Some(query) = obj.get("query").and_then(Value::as_str).map(str::trim) {
            if !query.is_empty() {
                out.push(query.to_owned());
            }
        }
    }
}

fn push_content_text(out: &mut Vec<String>, val: &Value) {
    if let Some(s) = val.as_str() {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            out.push(trimmed.to_owned());
        }
        return;
    }
    if let Some(arr) = val.as_array() {
        for item in arr {
            push_content_text(out, item);
        }
        return;
    }
    if let Some(obj) = val.as_object() {
        if let Some(t) = obj.get("type").and_then(Value::as_str) {
            if !t.is_empty() && !matches!(t, "text" | "input_text" | "message") {
                return;
            }
        }
        if let Some(text) = obj.get("text").and_then(Value::as_str).map(str::trim) {
            if !text.is_empty() {
                out.push(text.to_owned());
            }
        } else if let Some(content) = obj.get("content") {
            push_content_text(out, content);
        }
    }
}

/// Extract user-facing prompt / search-query text for `PreDispatchGate` matching Node
/// `jevDocument` (`src/lib/protocol/jev-intercept.mjs:1832-1857, 2002-2038`), preventing
/// trailing base64 image/mask uploads (`images`, `image`, `mask`, `reference_images`) from
/// pushing `prompt` out of the 8 KiB pre-dispatch window on `/v1/images/edits`.
fn extract_action_pre_dispatch_text(body: &Value) -> (String, bool) {
    let Some(obj) = body.as_object() else {
        return (serde_json::to_string(body).unwrap_or_default(), false);
    };
    let mut parts: Vec<String> = Vec::new();
    for field in ["prompt", "negative_prompt"] {
        if let Some(s) = obj.get(field).and_then(Value::as_str).map(str::trim) {
            if !s.is_empty() {
                parts.push(s.to_owned());
            }
        }
    }
    if let Some(messages) = obj.get("messages").and_then(Value::as_array) {
        for (idx, msg) in messages.iter().enumerate() {
            let role = msg
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_ascii_lowercase();
            if role == "user"
                || ((role == "assistant" || role == "model") && idx + 1 == messages.len())
            {
                if let Some(c) = msg.get("content") {
                    push_content_text(&mut parts, c);
                }
            }
        }
    }
    if let Some(input_val) = obj.get("input") {
        push_content_text(&mut parts, input_val);
    }
    if let Some(q) = obj.get("query") {
        push_query_item(&mut parts, q);
    }
    if let Some(q) = obj.get("q") {
        push_query_item(&mut parts, q);
    }
    if let Some(queries) = obj.get("queries").and_then(Value::as_array) {
        for item in queries {
            push_query_item(&mut parts, item);
        }
    }
    if let Some(cmds) = obj.get("commands").and_then(Value::as_object) {
        for key in ["search_query", "open"] {
            if let Some(arr) = cmds.get(key).and_then(Value::as_array) {
                for item in arr {
                    push_query_item(&mut parts, item);
                }
            }
        }
    }
    if !parts.is_empty() {
        return (parts.join("\n"), true);
    }
    let mut stripped = serde_json::Map::with_capacity(obj.len());
    for (k, v) in obj {
        if matches!(
            k.as_str(),
            "image" | "image[]" | "images" | "mask" | "reference_images" | "b64_json"
        ) {
            continue;
        }
        stripped.insert(k.clone(), v.clone());
    }
    (
        serde_json::to_string(&Value::Object(stripped)).unwrap_or_default(),
        false,
    )
}

#[allow(clippy::too_many_arguments)]
async fn run_pre_dispatch_gate(
    dp: &GatewayDataPlane,
    api_key: &ApiKeyAuthRecord,
    headers: &HeaderMap,
    request_id: &CompactString,
    protocol: &'static str,
    model: &str,
    default_pool: &'static str,
    body: &Value,
) -> Result<(Option<CompactString>, Option<String>), Response> {
    let device_id = extract_device_id(headers, None);
    let client_ip = extract_client_ip(headers);
    let session_id = header_trimmed(headers, "x-session-id")
        .or_else(|| header_trimmed(headers, "session_id"))
        .map(CompactString::from);
    let requested_pool_hdr = header_trimmed(headers, "x-vm2api-pool");
    let resolved_pool_id = api_key
        .resolve_requested_pool_id(requested_pool_hdr.as_deref())
        .unwrap_or_else(|| CompactString::from(default_pool));
    let pool_jev_profile = dp
        .engine
        .config_snapshot()
        .get_pool(resolved_pool_id.as_str())
        .map(|p| p.jev_profile);
    let (action_text, has_prompt) = extract_action_pre_dispatch_text(body);
    let refusal_text = if body.get("messages").is_some() || body.get("input").is_some() {
        gateway_risk::refusal_user_text(body)
    } else {
        (has_prompt && action_text.len() <= 8192).then(|| action_text.clone())
    };
    let pre_input = PreDispatchInput {
        request_id: request_id.clone(),
        protocol: CompactString::from(protocol),
        model: CompactString::from(model),
        api_key,
        resolved_pool_id: Some(resolved_pool_id),
        pool_jev_profile,
        session_id,
        device_id,
        client_ip,
        headers: flatten_headers_lowercase(headers),
        refusal_text,
        messages_tail_text: clamp_utf8_tail_8kb(action_text),
        is_auto_mode_classifier: false,
    };
    match dp.pre_dispatch.evaluate(&pre_input).await {
        Ok(PreDispatchDecision::Allow) => Ok((None, None)),
        Ok(PreDispatchDecision::Downgrade { pool_id, reason }) => {
            Ok((Some(pool_id.as_pool_id().clone()), Some(reason.to_string())))
        }
        Ok(PreDispatchDecision::Block {
            http_status,
            code,
            message,
        }) => {
            let mut resp = (
                StatusCode::from_u16(http_status).unwrap_or(StatusCode::TOO_MANY_REQUESTS),
                Json(json!({
                    "error": {
                        "type": if http_status == 403 { "permission_error" } else if http_status == 429 { "rate_limit_error" } else { "invalid_request_error" },
                        "code": code,
                        "message": message,
                    }
                })),
            )
                .into_response();
            if http_status == 429 {
                resp.headers_mut()
                    .insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
            }
            Err(resp)
        }
        Err(e) => Err(localized_error_response(
            WireProtocol::OpenAiResponses,
            503,
            "risk_gate_unavailable",
            e.to_string(),
        )),
    }
}

pub(crate) struct ActionAcquireSpec<'a> {
    pub(crate) request_id: CompactString,
    pub(crate) attempt_no: u32,
    pub(crate) model_family: ModelFamily,
    pub(crate) protocol: &'static str,
    pub(crate) model: &'a str,
    pub(crate) default_pool: &'static str,
    pub(crate) jev_downgrade_pool_id: Option<CompactString>,
    pub(crate) exclude_nodes: Vec<NodeKey>,
    pub(crate) transient_tried_nodes: Vec<NodeKey>,
    pub(crate) force_no_queue: bool,
    pub(crate) session_id_override: Option<CompactString>,
    pub(crate) max_wait_ms: Option<u64>,
}

fn resolve_action_session_identity(
    headers: &HeaderMap,
    session_id_override: Option<CompactString>,
    request_id: &CompactString,
) -> (CompactString, bool) {
    let image_turn_id = header_trimmed(headers, "x-codex-image-turn-id");
    let session_id = session_id_override
        .or_else(|| {
            image_turn_id
                .as_deref()
                .map(|tid| gateway_proto::uuid_from_seed(&format!("codex-image-turn:{tid}")))
        })
        .or_else(|| header_trimmed(headers, "x-session-id").map(CompactString::from))
        .unwrap_or_else(|| request_id.clone());
    let is_ephemeral_probe = image_turn_id.is_none();
    (session_id, is_ephemeral_probe)
}

pub(crate) fn build_action_acquire_request(
    dp: &GatewayDataPlane,
    api_key: &ApiKeyAuthRecord,
    headers: &HeaderMap,
    spec: ActionAcquireSpec<'_>,
) -> AcquireRequest {
    let ActionAcquireSpec {
        request_id,
        attempt_no,
        model_family,
        protocol,
        model,
        default_pool,
        jev_downgrade_pool_id,
        exclude_nodes,
        transient_tried_nodes,
        force_no_queue,
        session_id_override,
        max_wait_ms,
    } = spec;
    let default_pool_cs = CompactString::from(default_pool);
    let (pool_binding_mode, default_pool_id, allowed_pool_ids) =
        api_key.resolve_scheduler_pool_scope(&default_pool_cs);
    let requested_hdr = header_trimmed(headers, "x-vm2api-pool");
    let origin_pool_id = api_key
        .resolve_requested_pool_id(requested_hdr.as_deref())
        .unwrap_or(default_pool_cs);
    let afo_buyer_scope = dp.fleet_store.afo_runtime().resolve_buyer_scope(
        api_key,
        &dp.fleet_store.list_vms(),
        &dp.fleet_store.list_api_endpoints(),
    );
    let (allowed_node_keys, owner_id_opt, owner_strict) = if let Some(ref scope) = afo_buyer_scope {
        let (owner, strict) = scope.resolve_scheduler_owner_scope(model_family);
        (scope.resolve_allowed_node_keys(model_family), owner, strict)
    } else {
        let (owner, strict) = api_key.resolve_scheduler_owner_scope(false);
        let is_managed_pool = matches!(pool_binding_mode, PoolBindingMode::StrictPool)
            || !allowed_pool_ids.is_empty();
        let allowed_node_keys: Vec<NodeKey> = if !is_managed_pool {
            if model_family == ModelFamily::Gemini {
                match api_key.constrained_gemini_env_pins() {
                    Some(envs) if envs.is_empty() => {
                        vec![CompactString::const_new("__no_eligible_node__")]
                    }
                    Some(envs) => envs
                        .iter()
                        .map(|id| CompactString::from(format!("gemini_env:{id}")))
                        .collect(),
                    None => Vec::new(),
                }
            } else {
                match api_key.constrained_vm_pins() {
                    Some(vms) if vms.is_empty() => {
                        vec![CompactString::const_new("__no_eligible_node__")]
                    }
                    Some(vms) => vms
                        .iter()
                        .map(|id| CompactString::from(format!("codex_vm:{id}")))
                        .collect(),
                    None => Vec::new(),
                }
            }
        } else {
            Vec::new()
        };
        (allowed_node_keys, owner, strict)
    };
    let no_queue = force_no_queue
        || header_trimmed(headers, "x-no-queue")
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        || header_trimmed(headers, "x-vm2api-queue")
            .or_else(|| header_trimmed(headers, "x-allow-queue"))
            .is_some_and(|v| v == "0" || v.eq_ignore_ascii_case("false"));
    let (session_id, is_ephemeral_probe) =
        resolve_action_session_identity(headers, session_id_override, &request_id);

    AcquireRequest {
        request_id,
        attempt_no,
        controller_epoch: dp.failover.config().controller_epoch.clone(),
        min_config_version: dp.failover.config().min_config_version,
        origin_pool_id,
        jev_downgrade_pool_id,
        api_key_scope: ApiKeyScope {
            api_key_id: api_key.id.clone(),
            pool_binding_mode,
            default_pool_id,
            allowed_pool_ids,
            allowed_models: api_key.allowed_models.clone(),
            owner_id: owner_id_opt,
            strict_tenant_only: owner_strict,
            allowed_node_keys,
        },
        model: CompactString::from(model),
        model_family,
        protocol: CompactString::from(protocol),
        machine_id: None,
        session_id,
        legacy_session_id: None,
        session_id_source: None,
        parent_session_id: None,
        is_ephemeral_probe,
        no_queue,
        is_admin_diagnostic: false,
        pin_node_key: None,
        exclude_nodes,
        transient_tried_nodes,
        keep_pin_on_model_gate: false,
        model_gated_node_keys: Vec::new(),
        skip_session_gate: false,
        session_affinity_first: true,
        continuing_node_keys: Vec::new(),
        quota_group: None,
        is_large_cold: false,
        estimated_uncached_tokens: None,
        is_fable_model: false,
        model_group: None,
        bypass_model_group_quota: false,
        max_wait_ms,
        ..Default::default()
    }
}

pub(crate) fn schedule_error_to_response(err: ScheduleError) -> Response {
    let is_model_unsupported = matches!(
        &err,
        ScheduleError::PoolExhausted { explain, .. }
            if !explain.excluded.is_empty()
                && explain.order.is_empty()
                && explain
                    .excluded
                    .iter()
                    .all(|e| e.reason == scheduler_proto::ExcludeReason::ModelUnsupported)
    );
    let is_queue_full = matches!(&err, ScheduleError::PoolQueueFull { .. });
    let (status, code_str) = if is_model_unsupported {
        (404, "model_not_found".to_owned())
    } else if is_queue_full {
        (503, "pool_capacity_exhausted".to_owned())
    } else {
        let (orig_code, _) = summarize_schedule_error(&err);
        (err.http_status_code(), orig_code)
    };
    let (_, details_json) = summarize_schedule_error(&err);
    let body = json!({
        "error": {
            "type": if status == 403 { "permission_error" } else if status == 429 { "rate_limit_error" } else if status >= 500 { "api_error" } else { "invalid_request_error" },
            "code": code_str,
            "message": err.to_string(),
            "details": details_json,
        }
    });
    let mut resp = (
        StatusCode::from_u16(status).unwrap_or(StatusCode::SERVICE_UNAVAILABLE),
        Json(body),
    )
        .into_response();
    let retry_after = err.retry_after_sec().or_else(|| is_queue_full.then_some(1));
    if let Some(sec) = retry_after {
        if let Ok(hv) = HeaderValue::from_str(&sec.to_string()) {
            resp.headers_mut().insert(header::RETRY_AFTER, hv);
        }
    }
    resp
}

fn codex_vm_is_free_plan(vm: &VmRuntimeRecord) -> bool {
    vm.plan_tier
        .as_deref()
        .is_some_and(|t| t.eq_ignore_ascii_case("free"))
}

pub(crate) async fn resolve_codex_env_generation(
    dp: &GatewayDataPlane,
    vm: &VmRuntimeRecord,
) -> u64 {
    if let Ok(Some(extra)) = dp
        .auth_store
        .load_account_extra_json(vm.account_id.as_deref(), Some(vm.vm_id.as_str()))
        .await
    {
        if let Some(env_gen) = extra
            .get("codex")
            .and_then(|c| c.get("env_generation"))
            .and_then(Value::as_u64)
            .or_else(|| extra.get("env_generation").and_then(Value::as_u64))
        {
            return env_gen.max(1);
        }
    }
    1
}

/// Shared `kin-codex-kernel` registers accounts by slot `vm_id`
/// (`codex_supervisor::build_shared_account_spec`), matching `dispatch_responses`.
/// Fall back to `account_id` only when `vm_id` is blank.
pub(crate) fn codex_account_ref(vm: &VmRuntimeRecord) -> &str {
    let vm_id = vm.vm_id.trim();
    if !vm_id.is_empty() {
        vm_id
    } else {
        vm.account_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("")
    }
}

fn action_failure_report(
    status: u16,
    code: Option<&str>,
    msg: Option<&str>,
    retry_after: Option<u64>,
    exit_id: Option<String>,
    quota_headers: Option<scheduler_proto::QuotaHeaders>,
) -> FailureReport {
    let error_class = match status {
        429 => ErrorClass::RateLimit429,
        529 => ErrorClass::Overloaded529,
        504 => ErrorClass::Timeout,
        401 | 403 => ErrorClass::AuthError,
        402 => ErrorClass::QuotaExhausted,
        400..=499 => ErrorClass::Client4xx,
        0 => ErrorClass::Transport,
        _ => ErrorClass::Server5xx,
    };
    FailureReport {
        http_status: status,
        error_class,
        error_signature: code.map(str::to_owned),
        error_message: msg.map(str::to_owned),
        retry_after_sec: retry_after,
        quota_headers,
        cooldown_scope: None,
        exit_id,
        ..Default::default()
    }
}

fn is_failoverable_action_status(status: StatusCode) -> bool {
    let code = status.as_u16();
    matches!(code, 401 | 402 | 403 | 429 | 500..=599)
}

/// Failover gate for Gemini `/v1/images/generations` and `/v1/images/edits`.
/// Mirrors `scheduler.mjs` (`scheduler.images`): honors explicit `failoverable: true`
/// on HTTP 404 (e.g. `craggemini` `model_not_found` / `gemini_model_unavailable` when
/// one account lacks entitlement for a dedicated image model) while still failing closed
/// on non-failoverable 404s, 400s, or explicit `failoverable: false`.
fn is_failoverable_gemini_image_response(
    status: StatusCode,
    headers: &HeaderMap,
    raw_text: &str,
) -> bool {
    if status.is_success() {
        return false;
    }
    let explicit =
        gateway_upstream::quota_headers::should_failover_header_or_body(headers, Some(raw_text));
    if explicit == Some(false) {
        return false;
    }
    if is_failoverable_action_status(status) {
        return true;
    }
    status == StatusCode::NOT_FOUND && explicit == Some(true)
}

fn parse_retry_after_header(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&n| n > 0)
}

fn classify_action_failed_node(
    node_key: NodeKey,
    status_u16: u16,
    queue_recovered: bool,
    counts: &std::collections::HashMap<NodeKey, usize>,
    hard: &mut Vec<NodeKey>,
    transient: &mut Vec<NodeKey>,
) {
    let is_hard = matches!(status_u16, 401 | 403 | 404);
    let repeat_exhausted = queue_recovered || counts.get(&node_key).copied().unwrap_or(0) >= 2;
    if is_hard || repeat_exhausted {
        if !hard.contains(&node_key) {
            hard.push(node_key);
        }
    } else if !transient.contains(&node_key) {
        transient.push(node_key);
    }
}

fn build_sanitized_codex_op_headers(
    headers: &HeaderMap,
    sanitize_identity: bool,
    vm_id: &str,
) -> BTreeMap<String, String> {
    let mut op_headers = BTreeMap::new();
    if let Some(v) = header_trimmed(headers, "x-codex-turn-metadata") {
        let clean_meta = if sanitize_identity {
            if let Ok(mut parsed) = serde_json::from_str::<Value>(&v) {
                if let Some(obj) = parsed.as_object_mut() {
                    for k in [
                        "turn_id",
                        "thread_id",
                        "session_id",
                        "window_id",
                        "installation_id",
                    ] {
                        obj.remove(k);
                    }
                }
                serde_json::to_string(&parsed).unwrap_or(v)
            } else {
                v
            }
        } else {
            v
        };
        op_headers.insert("x-codex-turn-metadata".to_owned(), clean_meta);
    }
    if let Some(v) = header_trimmed(headers, "x-codex-image-turn-id") {
        let turn_val = if sanitize_identity {
            gateway_proto::uuid_from_seed(&format!("codex-image-turn:{v}:{vm_id}")).to_string()
        } else {
            v
        };
        op_headers.insert("x-codex-image-turn-id".to_owned(), turn_val);
    }
    op_headers
}

fn desensitize_action_terminal_outcome(
    status: StatusCode,
    headers: &mut HeaderMap,
    payload: &mut Value,
    panel_diagnostics: bool,
) -> StatusCode {
    if panel_diagnostics || !matches!(status.as_u16(), 429 | 529) {
        return status;
    }
    let ra = parse_retry_after_header(headers).unwrap_or(5).max(1);
    if let Ok(hv) = HeaderValue::from_str(&ra.to_string()) {
        headers.insert(header::RETRY_AFTER, hv);
    }
    *payload = json!({
        "error": {
            "type": "api_error",
            "code": "pool_capacity_exhausted",
            "message": "All candidate upstream capacity is currently saturated; please retry shortly.",
        }
    });
    StatusCode::SERVICE_UNAVAILABLE
}

fn prepare_redacted_action_body(
    routing: &Value,
    outbound: &mut Value,
) -> Result<(bool, AttemptIdMap), Response> {
    let (enabled, redactor) = build_redactor_from_routing(routing);
    let mut id_map = AttemptIdMap::new();
    if enabled {
        if let Err(e) = redactor.redact_json_value(outbound, &mut id_map) {
            return Err(localized_error_response(
                WireProtocol::OpenAiResponses,
                503,
                "redaction_failed_closed",
                e.to_string(),
            ));
        }
    }
    Ok((enabled, id_map))
}

const AGY_IMAGE_ASPECT_RATIOS: [(&str, f64); 7] = [
    ("1:1", 1.0),
    ("2:3", 2.0 / 3.0),
    ("3:2", 3.0 / 2.0),
    ("3:4", 3.0 / 4.0),
    ("4:3", 4.0 / 3.0),
    ("9:16", 9.0 / 16.0),
    ("16:9", 16.0 / 9.0),
];
const MAX_GEMINI_IMAGE_REFERENCES: usize = 3;
const MAX_GEMINI_IMAGE_N: u64 = 4;

fn is_gemini_routed_image_model(model: &str) -> bool {
    let clean = model.trim().to_ascii_lowercase();
    if clean.is_empty() {
        return false;
    }
    if clean.starts_with("imagen-") {
        return true;
    }
    matches!(
        classify_model_family_and_virtual_pool(&InboundEndpointKind::OpenAiResponsesHttp, model),
        Some((ModelFamily::Gemini, _))
    )
}

fn canonicalize_gemini_image_model(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return DEFAULT_GEMINI_IMAGE_MODEL.to_owned();
    }
    let bare = trimmed.rsplit('/').next().unwrap_or(trimmed).trim();
    if bare.eq_ignore_ascii_case("nano-banana-3") {
        return DEFAULT_GEMINI_IMAGE_MODEL.to_owned();
    }
    if bare.eq_ignore_ascii_case("nano-banana-2") {
        return "gemini-3.1-flash-image".to_owned();
    }
    bare.to_owned()
}

fn clamp_to_agy_aspect_ratio(w: f64, h: f64) -> &'static str {
    let target = (w / h).ln();
    let mut best = AGY_IMAGE_ASPECT_RATIOS[0].0;
    let mut best_dist = f64::INFINITY;
    for (label, ratio) in AGY_IMAGE_ASPECT_RATIOS {
        let dist = (ratio.ln() - target).abs();
        if dist < best_dist {
            best = label;
            best_dist = dist;
        }
    }
    best
}

fn parse_aspect_or_size_to_agy_ratio(raw: &str) -> Option<&'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
        return None;
    }
    let sep = if trimmed.contains(':') {
        ':'
    } else if trimmed.contains('x') {
        'x'
    } else if trimmed.contains('X') {
        'X'
    } else if trimmed.contains('×') {
        '×'
    } else {
        return None;
    };
    let (w_raw, h_raw) = trimmed.split_once(sep)?;
    let w: f64 = w_raw.trim().parse().ok()?;
    let h: f64 = h_raw.trim().parse().ok()?;
    if !w.is_finite() || !h.is_finite() || w <= 0.0 || h <= 0.0 {
        return None;
    }
    Some(clamp_to_agy_aspect_ratio(w, h))
}

fn normalize_gemini_image_ref_entry(entry: &Value) -> Option<Value> {
    if let Some(s) = entry.as_str() {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return Some(json!({ "image_url": trimmed }));
        }
        return None;
    }
    if let Some(obj) = entry.as_object() {
        if let Some(u) = obj
            .get("image_url")
            .or_else(|| obj.get("url"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let mut next = obj.clone();
            next.remove("url");
            next.insert("image_url".to_owned(), Value::String(u.to_owned()));
            return Some(Value::Object(next));
        }
        if let Some(src) = obj.get("source").and_then(Value::as_object) {
            if src
                .get("data")
                .and_then(Value::as_str)
                .is_some_and(|d| !d.trim().is_empty())
            {
                return Some(Value::Object(obj.clone()));
            }
        }
    }
    None
}

fn normalize_gemini_image_outbound_body(
    outbound: &mut Value,
    effective_model: &str,
) -> Result<(), String> {
    let Some(map) = outbound.as_object_mut() else {
        return Err("Images request body must be a JSON object".to_owned());
    };

    map.insert(
        "model".to_owned(),
        Value::String(canonicalize_gemini_image_model(effective_model)),
    );

    let explicit_ratio = map
        .get("aspect_ratio")
        .or_else(|| map.get("aspectRatio"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    map.remove("aspectRatio");
    if let Some(raw_ratio) = explicit_ratio {
        if let Some(mapped) = parse_aspect_or_size_to_agy_ratio(&raw_ratio) {
            map.insert("aspect_ratio".to_owned(), Value::String(mapped.to_owned()));
        }
    } else if let Some(raw_size) = map.get("size").and_then(Value::as_str).map(str::to_owned) {
        if let Some(mapped) = parse_aspect_or_size_to_agy_ratio(&raw_size) {
            map.insert("aspect_ratio".to_owned(), Value::String(mapped.to_owned()));
        }
    }

    if let Some(n_val) = map.get("n").filter(|v| !v.is_null()).cloned() {
        let parsed = if let Some(u) = n_val.as_u64() {
            Some(u)
        } else if let Some(f) = n_val.as_f64() {
            if f.is_finite() && f >= 1.0 && f.fract() == 0.0 && f <= (u64::MAX as f64) {
                Some(f as u64)
            } else {
                None
            }
        } else {
            None
        };
        let Some(n_int) = parsed.filter(|&n| n >= 1) else {
            return Err("Image parameter 'n' must be an integer >= 1".to_owned());
        };
        map.insert("n".to_owned(), Value::from(n_int.min(MAX_GEMINI_IMAGE_N)));
    }

    let has_ref_keys = map.contains_key("images")
        || map.contains_key("image")
        || map.contains_key("reference_images");
    if has_ref_keys {
        let mut refs: Vec<Value> = Vec::new();
        for key in ["images", "image", "reference_images"] {
            if let Some(val) = map.remove(key) {
                match val {
                    Value::Array(arr) => {
                        for item in &arr {
                            if let Some(norm) = normalize_gemini_image_ref_entry(item) {
                                refs.push(norm);
                            }
                        }
                    }
                    other => {
                        if let Some(norm) = normalize_gemini_image_ref_entry(&other) {
                            refs.push(norm);
                        }
                    }
                }
            }
        }
        let mask_count = usize::from(
            map.get("mask")
                .is_some_and(|m| normalize_gemini_image_ref_entry(m).is_some()),
        );
        if refs.len().saturating_add(mask_count) > MAX_GEMINI_IMAGE_REFERENCES {
            return Err(format!(
                "Gemini image generation supports at most {MAX_GEMINI_IMAGE_REFERENCES} reference images"
            ));
        }
        if !refs.is_empty() {
            map.insert("images".to_owned(), Value::Array(refs));
        }
    }

    Ok(())
}

fn body_has_gif_data_url(body: &Value) -> bool {
    let images_has = body
        .get("images")
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter().any(|img| {
                img.get("image_url")
                    .and_then(Value::as_str)
                    .is_some_and(|u| u.starts_with("data:image/gif;"))
            })
        });
    let mask_has = body
        .get("mask")
        .and_then(|m| m.get("image_url"))
        .and_then(Value::as_str)
        .is_some_and(|u| u.starts_with("data:image/gif;"));
    images_has || mask_has
}

struct ActionBillingLogSpec<'a> {
    request_id: &'a CompactString,
    method: &'static str,
    path: &'a str,
    protocol: &'static str,
    via: &'static str,
    req_model: &'a str,
    up_model: &'a str,
    vm_id: Option<&'a str>,
    account_id: Option<&'a str>,
    status: u16,
    attempt_count: i32,
    duration_ms: i64,
    usage_json: Option<&'a Value>,
    is_images: bool,
    inbound_val: Option<&'a Value>,
    outbound_val: Option<&'a Value>,
    response_val: Option<&'a Value>,
    response_headers: Option<&'a HeaderMap>,
    error_code: Option<String>,
    error_message: Option<String>,
}

#[allow(clippy::too_many_arguments)]
async fn run_action_pre_dispatch_with_deadline(
    dp: &GatewayDataPlane,
    api_key: &ApiKeyAuthRecord,
    headers: &HeaderMap,
    req_id: &CompactString,
    protocol: &'static str,
    model: &str,
    default_pool: &'static str,
    body: &Value,
    action_deadline: tokio::time::Instant,
) -> Result<(Option<CompactString>, Option<String>), Response> {
    match tokio::time::timeout_at(
        action_deadline,
        run_pre_dispatch_gate(
            dp,
            api_key,
            headers,
            req_id,
            protocol,
            model,
            default_pool,
            body,
        ),
    )
    .await
    {
        Ok(res) => res,
        Err(_) => Err(localized_error_response(
            WireProtocol::OpenAiResponses,
            504,
            "action_deadline_exceeded",
            "Request exceeded action retry deadline in pre-dispatch gate",
        )),
    }
}

async fn acquire_action_conc_and_recheck_quota(
    dp: &GatewayDataPlane,
    headers: &HeaderMap,
    uri: &axum::http::Uri,
    api_key: ApiKeyAuthRecord,
    proto: WireProtocol,
) -> Result<(ConcurrencyPermit, ApiKeyAuthRecord), Response> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(3_000);
    let mut waited = false;
    let permit = loop {
        match dp
            .auth_store
            .acquire_key_and_user_concurrency(
                api_key.id.as_str(),
                api_key.max_concurrency.unwrap_or(0),
                api_key.owner_id.as_deref(),
                api_key.effective_owner_max_concurrency(),
            )
            .await
        {
            Ok(p) => break p,
            Err(StoreError::ConcurrencyLimitExceeded { max, .. }) => {
                waited = true;
                if tokio::time::Instant::now() < deadline {
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                    continue;
                }
                let mut resp = localized_error_response(
                    proto,
                    429,
                    "concurrency_limit_exceeded",
                    format!("API key max concurrency ({max}) exceeded"),
                );
                resp.headers_mut()
                    .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
                return Err(resp);
            }
            Err(StoreError::UserConcurrencyLimitExceeded { max, .. }) => {
                waited = true;
                if tokio::time::Instant::now() < deadline {
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                    continue;
                }
                let mut resp = localized_error_response(
                    proto,
                    429,
                    "user_concurrency_limit",
                    format!("User max concurrency ({max}) exceeded"),
                );
                resp.headers_mut()
                    .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
                return Err(resp);
            }
            Err(_) => {
                return Err(localized_error_response(
                    proto,
                    503,
                    "concurrency_limiter_unavailable",
                    "Concurrency limiter unavailable",
                ));
            }
        }
    };

    if api_key.is_master_session() {
        return Ok((permit, api_key));
    }
    let has_conc_limit =
        api_key.max_concurrency.unwrap_or(0) > 0 || api_key.effective_owner_max_concurrency() > 0;
    if !waited && !has_conc_limit {
        return Ok((permit, api_key));
    }

    // After waiting on concurrency, re-check key auth/quota so usage staged by an earlier
    // request before dropping its permit blocks a queued waiter before dispatching upstream.
    let raw_key = extract_api_key_token_with_uri(headers, Some(uri)).unwrap_or_default();
    let fresh = match dp.auth_store.authenticate_api_key(&raw_key).await {
        Ok(Some(rec)) => rec,
        Ok(None) => {
            drop(permit);
            return Err(localized_error_response(
                proto,
                401,
                "invalid_api_key",
                "Invalid API key",
            ));
        }
        Err(_) => {
            drop(permit);
            return Err(localized_error_response(
                proto,
                503,
                "auth_unavailable",
                "Authentication service unavailable",
            ));
        }
    };
    let now_ms = current_time_ms();
    match check_api_key_quota(&fresh, now_ms) {
        QuotaCheckVerdict::Allowed => Ok((permit, fresh)),
        QuotaCheckVerdict::StatusDisabled { status } => {
            drop(permit);
            Err(localized_error_response(
                proto,
                403,
                "api_key_disabled",
                format!("API key status is {status}"),
            ))
        }
        QuotaCheckVerdict::Expired { expires_at } => {
            drop(permit);
            Err(localized_error_response(
                proto,
                403,
                "api_key_expired",
                format!("API key expired at {expires_at}"),
            ))
        }
        QuotaCheckVerdict::RequestsQuotaExhausted { limit, used } => {
            drop(permit);
            Err(localized_error_response(
                proto,
                429,
                "api_key_quota_exhausted",
                format!("API key request quota exhausted ({used}/{limit})"),
            ))
        }
        QuotaCheckVerdict::UsdQuotaExhausted { .. } => {
            drop(permit);
            Err(localized_error_response(
                proto,
                429,
                "quota_exhausted",
                "API key quota exhausted",
            ))
        }
        QuotaCheckVerdict::WindowExceeded {
            window,
            reset_at_ms,
            ..
        } => {
            drop(permit);
            let retry_after = reset_at_ms.saturating_sub(now_ms).div_ceil(1_000).max(1);
            let mut resp = localized_error_response(
                proto,
                429,
                "rate_limit_exceeded",
                format!("API key {window} spend limit exceeded"),
            );
            if let Ok(val) = HeaderValue::from_str(&retry_after.to_string()) {
                resp.headers_mut().insert(header::RETRY_AFTER, val);
            }
            Err(resp)
        }
    }
}

async fn record_action_billing_and_log(
    dp: &GatewayDataPlane,
    api_key: &ApiKeyAuthRecord,
    headers: &HeaderMap,
    mut conc: Option<ConcurrencyPermit>,
    inflight: InflightGuard,
    req_deadline: tokio::time::Instant,
    spec: ActionBillingLogSpec<'_>,
) {
    let ActionBillingLogSpec {
        request_id,
        method,
        path,
        protocol,
        via,
        req_model,
        up_model,
        vm_id,
        account_id,
        status,
        attempt_count,
        duration_ms,
        usage_json,
        is_images,
        inbound_val,
        outbound_val,
        response_val,
        response_headers,
        error_code,
        error_message,
    } = spec;
    let now_ms = current_time_ms();
    let image_usage = if is_images && status < 300 {
        usage_json.map(|u| ImageUsageInput::from_usage_json(u, Some(up_model.to_owned()), true))
    } else {
        None
    };
    let pricing_in = UnifiedPricingInput {
        image: image_usage,
        channel: PricingChannelContext {
            via: Some(via.to_owned()),
            auth_method: Some("oauth".to_owned()),
        },
        ..Default::default()
    };
    let cost = if is_images && status < 300 && usage_json.is_some() {
        Some(dp.price_catalog.calculate_cost(
            up_model,
            &pricing_in,
            api_key.rate_multiplier,
            now_ms as i64,
        ))
    } else {
        None
    };

    let actual_cost = cost.as_ref().map(|c| c.actual_cost).unwrap_or(0.0);
    if status < 300 && (actual_cost > 0.0 || api_key.effective_quota_requests() > 0) {
        let force_sync = should_force_sync_flush_for_request(api_key, actual_cost, 1, now_ms);
        let delta = BillingDelta {
            api_key_id: api_key.id.clone(),
            requests: 1,
            tokens_in: 0,
            tokens_out: 0,
            cache_read: 0,
            cache_write: 0,
            cost_usd: actual_cost,
            now_ms,
            force_sync_flush: force_sync,
        };
        let staged = dp.auth_store.stage_billing_overlay(&delta);
        drop(conc.take());
        let auth_store = Arc::clone(&dp.auth_store);
        let mut billing_task = tokio::spawn(async move {
            let _inflight = inflight;
            let _ = auth_store
                .record_billing_delta_with_stage(delta, staged)
                .await;
        });
        const MAX_PRE_RESPONSE_BILLING_WAIT_MS: u64 = 500;
        let billing_wait_until = std::cmp::min(
            req_deadline,
            tokio::time::Instant::now() + Duration::from_millis(MAX_PRE_RESPONSE_BILLING_WAIT_MS),
        );
        if tokio::time::Instant::now() < billing_wait_until {
            let _ = tokio::time::timeout_at(billing_wait_until, &mut billing_task).await;
        }
    } else {
        drop(conc.take());
        drop(inflight);
    }

    let log_cfg = resolve_request_log(&dp.fleet_store.routing(), headers);
    if log_cfg.is_off() {
        return;
    }

    let upstream_type = if status < 300 {
        None
    } else {
        error_message
            .as_deref()
            .and_then(extract_upstream_error_type)
    };
    let is_gemini_via = via.eq_ignore_ascii_case("craggemini")
        || via.eq_ignore_ascii_case("gemini-images")
        || via.eq_ignore_ascii_case("gemini_api_key");
    let logged_vm_id = vm_id.and_then(|v| {
        let normalized = if is_gemini_via {
            gateway_store::canonical_gemini_vm_id(v)
        } else {
            v.trim().to_owned()
        };
        (!normalized.is_empty()).then_some(normalized)
    });
    let logged_usage_account_id = if is_gemini_via {
        let normalized = gateway_store::canonical_gemini_usage_account_id(
            vm_id.unwrap_or(""),
            account_id.unwrap_or(""),
        );
        (!normalized.is_empty()).then_some(normalized)
    } else {
        account_id.map(str::to_owned)
    };
    let row = UsageLogRow {
        id: format!("{request_id}_{}", P2_SEQ.fetch_add(1, Ordering::Relaxed)),
        request_id: request_id.to_string(),
        created_at: format_utc_rfc3339_ms(now_ms),
        log_mode: Some(log_cfg.as_str().to_owned()),
        method: Some(method.to_owned()),
        path: Some(path.to_owned()),
        protocol: Some(protocol.to_owned()),
        model: (!req_model.is_empty()).then(|| req_model.to_owned()),
        requested_model: (!req_model.is_empty()).then(|| req_model.to_owned()),
        upstream_model: (!up_model.is_empty()).then(|| up_model.to_owned()),
        model_mismatch: compute_model_mismatch(req_model, up_model),
        stream: Some(0),
        status: Some(status as i32),
        upstream_status: Some(status as i32),
        duration_ms: Some(duration_ms),
        api_key_kind: Some(api_key_kind_label(api_key).to_owned()),
        api_key_id: Some(api_key.id.to_string()),
        user_id: api_key.owner_id.as_ref().map(|s| s.to_string()),
        vm_owner_user_id: dp
            .engine
            .resolve_vm_owner_user_id(logged_vm_id.as_deref().or(vm_id)),
        group_id: group_id_for_log(api_key),
        vm_id: logged_vm_id,
        account_id: account_id.map(str::to_owned),
        final_account_id: account_id.map(str::to_owned),
        usage_account_id: logged_usage_account_id,
        via: Some(via.to_owned()),
        upstream_type,
        final_state: Some(
            if status < 300 {
                "verified"
            } else {
                "upstream_error"
            }
            .to_owned(),
        ),
        attempt_count: Some(attempt_count),
        image_cost: cost.as_ref().filter(|c| c.known).and_then(|c| c.image_cost),
        image_usage: usage_json.map(|v| serde_json::to_string(v).unwrap_or_default()),
        total_cost: cost.as_ref().filter(|c| c.known).map(|c| c.total_cost),
        actual_cost: cost.as_ref().filter(|c| c.known).map(|c| c.actual_cost),
        pricing_model: cost.as_ref().map(|c| c.db_pricing_model().to_owned()),
        price_source: cost
            .as_ref()
            .filter(|c| c.known)
            .and_then(|c| c.price_source.clone()),
        price_version: cost
            .as_ref()
            .filter(|c| c.known)
            .and_then(|c| c.price_version.clone()),
        rate_multiplier: Some(api_key.rate_multiplier),
        inbound_device_id: extract_device_id(headers, None).map(|s| s.to_string()),
        ip_address: extract_client_ip(headers).map(|s| s.to_string()),
        user_agent: header_trimmed(headers, "user-agent"),
        error_code,
        error_message,
        ..UsageLogRow::default()
    };
    if log_cfg.is_debug() {
        let outbound =
            (log_cfg.capture_outbound && outbound_val.is_some()).then(|| DebugOutboundCapture {
                body: outbound_val.cloned(),
                body_source: Some("gateway"),
                headers: None,
                cli_final_headers: None,
            });
        let response = response_val.map(|val| {
            let empty_hdrs = HeaderMap::new();
            let resp_hdrs = response_headers.unwrap_or(&empty_hdrs);
            let body_bytes = serde_json::to_vec(val).unwrap_or_default();
            DebugResponseCapture::from_bytes(
                status,
                resp_hdrs,
                &body_bytes,
                log_cfg.max_debug_body_chars,
            )
        });
        dp.log_sink.enqueue_debug(build_request_debug_row(
            &row,
            DebugRecordInput {
                log_cfg,
                inbound_headers: headers,
                inbound_body: inbound_val,
                outbound,
                response,
                hop_meta: None,
            },
        ));
    }
    if let Some(obs) = dp.observability.as_ref() {
        emit_sideband_observability(obs, &row, now_ms, inbound_val);
    }
    dp.log_sink.enqueue_usage(row);
}

pub(crate) fn action_timeouts_for_codex(dp: &GatewayDataPlane) -> (Duration, Duration, usize) {
    let routing = dp.fleet_store.routing();
    let cfg = dp.failover.config().resolve_with_routing(&routing.raw);
    let max_attempts = cfg
        .max_account_switches
        .saturating_add(1)
        .min(cfg.max_total_attempts.max(1))
        .min(cfg.effective_account_cap())
        .clamp(1, 16);
    (
        Duration::from_millis(cfg.first_byte_timeout_ms.max(1)),
        Duration::from_millis(cfg.stream_idle_timeout_ms.max(1)),
        max_attempts,
    )
}

struct CodexAccountOpSpec<'a> {
    request_id: &'a CompactString,
    op: &'static str,
    protocol: &'static str,
    model: &'a str,
    outbound_body: &'a Value,
    jev_downgrade_pool_id: Option<CompactString>,
    exclude_nodes: Vec<NodeKey>,
    action_deadline: tokio::time::Instant,
}

async fn execute_codex_account_op_with_failover(
    dp: &GatewayDataPlane,
    api_key: &ApiKeyAuthRecord,
    headers: &HeaderMap,
    spec: CodexAccountOpSpec<'_>,
) -> Result<(StatusCode, HeaderMap, Value, String, String, u32), Response> {
    let CodexAccountOpSpec {
        request_id,
        op,
        protocol,
        model,
        outbound_body,
        jev_downgrade_pool_id,
        exclude_nodes,
        action_deadline,
    } = spec;
    let (fb_timeout, idle_timeout, max_attempts) = action_timeouts_for_codex(dp);
    let session_override = header_trimmed(headers, "x-codex-image-turn-id")
        .map(|tid| gateway_proto::uuid_from_seed(&format!("codex-image-turn:{tid}")))
        .or_else(|| header_trimmed(headers, "x-session-id").map(CompactString::from));

    let mut hard_exclude_nodes = exclude_nodes;
    let mut transient_tried_nodes: Vec<NodeKey> = Vec::new();
    let mut node_attempt_counts: std::collections::HashMap<NodeKey, usize> =
        std::collections::HashMap::new();
    let mut queue_recovered = false;
    let mut active_lease: Option<LeaseGuard> = None;
    let mut last_outcome: Option<(
        StatusCode,
        HeaderMap,
        Value,
        String,
        String,
        Option<scheduler_proto::QuotaHeaders>,
    )> = None;
    let mut attempts_done: u32 = 0;

    for attempt_idx in 1..=max_attempts {
        let attempt_rem = action_deadline.saturating_duration_since(tokio::time::Instant::now());
        let attempt_rem_ms = attempt_rem.as_millis().min(u64::MAX as u128) as u64;
        let req_acq = build_action_acquire_request(
            dp,
            api_key,
            headers,
            ActionAcquireSpec {
                request_id: request_id.clone(),
                attempt_no: attempt_idx as u32,
                model_family: ModelFamily::Openai,
                protocol,
                model,
                default_pool: "__virtual_codex__",
                jev_downgrade_pool_id: jev_downgrade_pool_id.clone(),
                exclude_nodes: hard_exclude_nodes.clone(),
                transient_tried_nodes: transient_tried_nodes.clone(),
                force_no_queue: queue_recovered,
                session_id_override: session_override.clone(),
                max_wait_ms: Some(attempt_rem_ms),
            },
        );
        let acquired = if let Some(prev_guard) = active_lease.take() {
            let (st_code, fail_code, fail_msg, ra, prev_qh) = last_outcome
                .as_ref()
                .map(|(st, hdrs, val, _, _, qh)| {
                    (
                        st.as_u16(),
                        val.get("error")
                            .and_then(|e| e.get("code"))
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        val.get("error")
                            .and_then(|e| e.get("message"))
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        parse_retry_after_header(hdrs),
                        qh.clone(),
                    )
                })
                .unwrap_or((502, Some("upstream_transport".to_owned()), None, None, None));
            let prev_exit_id = prev_guard.exit_id().map(str::to_owned);
            let fail = action_failure_report(
                st_code,
                fail_code.as_deref(),
                fail_msg.as_deref(),
                ra,
                prev_exit_id,
                prev_qh,
            );
            if attempt_rem_ms == 0 {
                prev_guard.release_failure(scheduler_proto::ReleaseOutcome::Error, fail, None);
                if let Some((st, hdrs, val, vm_id, acct_id, _)) = last_outcome.take() {
                    return Ok((st, hdrs, val, vm_id, acct_id, attempts_done));
                }
                return Err(localized_error_response(
                    WireProtocol::OpenAiResponses,
                    504,
                    "worker_timeout",
                    "Codex operation retry deadline exceeded",
                ));
            }
            match prev_guard
                .switch_to_before(fail, req_acq, action_deadline)
                .await
            {
                Ok((next, next_guard)) => {
                    active_lease = Some(next_guard);
                    next
                }
                Err(sched_err) => {
                    if let Some((st, hdrs, val, vm_id, acct_id, _)) = last_outcome.take() {
                        return Ok((st, hdrs, val, vm_id, acct_id, attempts_done));
                    }
                    return Err(schedule_error_to_response(sched_err));
                }
            }
        } else {
            match dp
                .engine
                .acquire_with_deadline(req_acq, Some(action_deadline))
                .await
            {
                Ok(acq) => {
                    active_lease = Some(LeaseGuard::with_node(
                        Arc::clone(&dp.engine),
                        acq.lease_id.clone(),
                        acq.selected_node.node_key.clone(),
                    ));
                    acq
                }
                Err(sched_err) => return Err(schedule_error_to_response(sched_err)),
            }
        };

        attempts_done = attempt_idx as u32;
        let node = &acquired.selected_node;
        *node_attempt_counts
            .entry(node.node_key.clone())
            .or_insert(0) += 1;
        if acquired.explain.affinity.why == Some(scheduler_proto::AffinityWhy::PoolFullQueueWake) {
            queue_recovered = true;
        }
        let vm = dp
            .fleet_store
            .get_vm(node.node_id.as_str())
            .map(|arc| (*arc).clone())
            .unwrap_or_else(|| VmRuntimeRecord {
                vm_id: node.node_id.clone(),
                node_key: node.node_key.clone(),
                ..Default::default()
            });
        let vm_id = vm.vm_id.to_string();
        let vm_exit_id = vm.exit_id();
        if let Some(ref mut guard) = active_lease {
            guard.set_exit_id(vm_exit_id.clone());
        }
        let op_headers = build_sanitized_codex_op_headers(
            headers,
            attempt_idx > 1 || acquired.stood_in || acquired.reset_generation > 0,
            &vm_id,
        );
        let acct_ref = codex_account_ref(&vm).to_owned();
        let env_gen =
            match tokio::time::timeout_at(action_deadline, resolve_codex_env_generation(dp, &vm))
                .await
            {
                Ok(g) => g,
                Err(_) => {
                    if let Some(guard) = active_lease.take() {
                        let _ = guard.release_aborted(Some("action_deadline_exceeded".into()));
                    }
                    if let Some((st, hdrs, val, vm_id, acct_id, _)) = last_outcome.take() {
                        return Ok((st, hdrs, val, vm_id, acct_id, attempts_done));
                    }
                    return Err(localized_error_response(
                        WireProtocol::OpenAiResponses,
                        504,
                        "worker_timeout",
                        "Codex operation retry deadline exceeded",
                    ));
                }
            };

        let mut replayed_401_refresh = false;
        let mut codex_refresh_grant_dead_reason: Option<CompactString> = None;
        let (resp, raw, raw_text, qh) = loop {
            let hop_rem = action_deadline.saturating_duration_since(tokio::time::Instant::now());
            if hop_rem.is_zero() {
                if let Some(guard) = active_lease.take() {
                    let _ = guard.release_aborted(Some("action_deadline_exceeded".into()));
                }
                if let Some((st, hdrs, val, vm_id, acct_id, _)) = last_outcome.take() {
                    return Ok((st, hdrs, val, vm_id, acct_id, attempts_done));
                }
                return Err(localized_error_response(
                    WireProtocol::OpenAiResponses,
                    504,
                    "worker_timeout",
                    "Codex operation retry deadline exceeded",
                ));
            }
            let dispatch_fut = dp.failover.codex_client().dispatch_account_op(
                &vm,
                &acct_ref,
                op,
                env_gen,
                Some(request_id.as_str()),
                Some(outbound_body),
                &op_headers,
                fb_timeout.min(hop_rem),
                idle_timeout.min(hop_rem),
            );
            let dispatch_res = match tokio::time::timeout_at(action_deadline, dispatch_fut).await {
                Ok(res) => res,
                Err(_) => {
                    if let Some(guard) = active_lease.take() {
                        guard.release_failure(
                            scheduler_proto::ReleaseOutcome::Error,
                            action_failure_report(
                                504,
                                Some("worker_timeout"),
                                Some("Codex operation retry deadline exceeded"),
                                None,
                                vm_exit_id.clone(),
                                None,
                            ),
                            None,
                        );
                    }
                    if let Some((st, hdrs, val, vm_id, acct_id, _)) = last_outcome.take() {
                        return Ok((st, hdrs, val, vm_id, acct_id, attempts_done));
                    }
                    return Err(localized_error_response(
                        WireProtocol::OpenAiResponses,
                        504,
                        "worker_timeout",
                        "Codex operation retry deadline exceeded",
                    ));
                }
            };

            match dispatch_res {
                Ok(mut resp) => {
                    let raw = match tokio::time::timeout_at(
                        action_deadline,
                        resp.body.collect_bounded(MAX_ACTION_RESPONSE_BYTES),
                    )
                    .await
                    {
                        Ok(Ok(bytes)) => bytes,
                        Ok(Err(e)) => {
                            let is_to = matches!(
                                e.kind,
                                gateway_upstream::UpstreamTransportKind::Timeout
                                    | gateway_upstream::UpstreamTransportKind::IdleTimeout
                            );
                            let st = if is_to { 504 } else { 502 };
                            let code = if is_to {
                                "worker_timeout"
                            } else {
                                "upstream_transport"
                            };
                            if let Some(guard) = active_lease.take() {
                                guard.release_failure(
                                    scheduler_proto::ReleaseOutcome::Error,
                                    action_failure_report(
                                        st,
                                        Some(code),
                                        Some(&e.to_string()),
                                        None,
                                        vm_exit_id.clone(),
                                        None,
                                    ),
                                    None,
                                );
                            }
                            return Err(localized_error_response(
                                WireProtocol::OpenAiResponses,
                                st,
                                code,
                                e.to_string(),
                            ));
                        }
                        Err(_) => {
                            if let Some(guard) = active_lease.take() {
                                guard.release_failure(
                                    scheduler_proto::ReleaseOutcome::Error,
                                    action_failure_report(
                                        504,
                                        Some("worker_timeout"),
                                        Some("Codex operation response body deadline exceeded"),
                                        None,
                                        vm_exit_id.clone(),
                                        None,
                                    ),
                                    None,
                                );
                            }
                            return Err(localized_error_response(
                                WireProtocol::OpenAiResponses,
                                504,
                                "worker_timeout",
                                "Codex operation response body deadline exceeded",
                            ));
                        }
                    };
                    let raw_text = String::from_utf8_lossy(&raw).into_owned();
                    let body_opt = if resp.status.is_success() {
                        None
                    } else {
                        Some(raw_text.as_str())
                    };
                    let _ = gateway_upstream::quota_headers::apply_upstream_response_telemetry(
                        &dp.engine,
                        node.node_key.clone(),
                        resp.status,
                        &resp.headers,
                        body_opt,
                    );
                    dp.failover.record_codex_runtime_response(
                        &vm_id,
                        resp.status,
                        &resp.headers,
                        body_opt,
                    );
                    let qh = if !resp.status.is_success() {
                        gateway_upstream::quota_headers::to_scheduler_quota_headers_with_context(
                            &resp.headers,
                            Some(&raw_text),
                            dp.engine.now_ms(),
                        )
                    } else {
                        None
                    };

                    // ABI 1 (`per-slot`) Codex ops 401 `token_expired` refresh + single same-slot replay (`P0-15`).
                    if !replayed_401_refresh
                        && gateway_upstream::quota_headers::is_codex_token_expired_401(
                            resp.status,
                            Some(&raw_text),
                        )
                        && tokio::time::Instant::now() < action_deadline
                        && !dp.failover.codex_client().is_shared_target(&vm)
                    {
                        replayed_401_refresh = true;
                        match tokio::time::timeout_at(
                            action_deadline,
                            dp.failover.refresh_codex_per_slot_if_eligible(&vm),
                        )
                        .await
                        {
                            Ok(gateway_upstream::CodexAccessRefreshOutcome::Rotated) => {
                                tracing::info!(
                                    request_id = %request_id,
                                    vm_id = %vm_id,
                                    op = %op,
                                    "codex ops per-slot 401 token_expired refreshed; replaying once on same slot"
                                );
                                continue;
                            }
                            Ok(gateway_upstream::CodexAccessRefreshOutcome::GrantDead {
                                reason,
                            }) => {
                                tracing::warn!(
                                    request_id = %request_id,
                                    vm_id = %vm_id,
                                    op = %op,
                                    reason = %reason,
                                    "codex ops per-slot 401 refresh grant dead; marking slot unschedulable"
                                );
                                let _ = dp.engine.update_telemetry(
                                    scheduler_proto::TelemetryBatchRequest {
                                        source: scheduler_proto::TelemetrySource::DataPlane,
                                        nodes: vec![scheduler_proto::NodeTelemetryUpdate {
                                            node_key: node.node_key.clone(),
                                            schedulable: Some(false),
                                            unschedulable_reason: Some(Some(reason.clone())),
                                            ..Default::default()
                                        }],
                                    },
                                );
                                codex_refresh_grant_dead_reason = Some(reason);
                            }
                            Ok(gateway_upstream::CodexAccessRefreshOutcome::Skipped { .. })
                            | Err(_) => {}
                        }
                    }

                    break (Ok(resp), raw, raw_text, qh);
                }
                Err(e) => {
                    break (Err(e), bytes::Bytes::new(), String::new(), None);
                }
            }
        };

        match resp {
            Ok(resp) => {
                let parsed: Value = match serde_json::from_slice(&raw) {
                    Ok(v) => v,
                    Err(_) if resp.status == StatusCode::SERVICE_UNAVAILABLE => json!({
                        "error": {
                            "type": "api_error",
                            "code": "upstream_503",
                            "message": raw_text.chars().take(300).collect::<String>(),
                        }
                    }),
                    Err(_) => {
                        if let Some(guard) = active_lease.take() {
                            guard.release_failure(
                                scheduler_proto::ReleaseOutcome::Error,
                                action_failure_report(
                                    502,
                                    Some("upstream_invalid_body"),
                                    None,
                                    None,
                                    vm_exit_id.clone(),
                                    qh,
                                ),
                                None,
                            );
                        }
                        return Err(localized_error_response(
                            WireProtocol::OpenAiResponses,
                            502,
                            "upstream_invalid_body",
                            format!(
                                "Codex {op} upstream answered {} without JSON",
                                resp.status.as_u16()
                            ),
                        ));
                    }
                };

                let can_failover = is_failoverable_action_status(resp.status)
                    && gateway_upstream::quota_headers::should_failover_header_or_body(
                        &resp.headers,
                        Some(&raw_text),
                    ) != Some(false);
                if !can_failover || attempt_idx == max_attempts {
                    if let Some(guard) = active_lease.take() {
                        if resp.status.is_success() || !is_failoverable_action_status(resp.status) {
                            guard.commit();
                            guard.release_ok(None, None, None);
                        } else {
                            let ra = parse_retry_after_header(&resp.headers);
                            let code = parsed
                                .get("error")
                                .and_then(|e| e.get("code"))
                                .and_then(Value::as_str);
                            let mut report = action_failure_report(
                                resp.status.as_u16(),
                                codex_refresh_grant_dead_reason.as_deref().or(code),
                                None,
                                ra,
                                vm_exit_id.clone(),
                                qh,
                            );
                            if codex_refresh_grant_dead_reason.is_some() {
                                report.error_class = ErrorClass::PermanentBan;
                            }
                            guard.release_failure(
                                scheduler_proto::ReleaseOutcome::Error,
                                report,
                                None,
                            );
                        }
                    }
                    return Ok((
                        resp.status,
                        resp.headers,
                        parsed,
                        vm_id,
                        acct_ref,
                        attempts_done,
                    ));
                }
                classify_action_failed_node(
                    node.node_key.clone(),
                    resp.status.as_u16(),
                    queue_recovered,
                    &node_attempt_counts,
                    &mut hard_exclude_nodes,
                    &mut transient_tried_nodes,
                );
                last_outcome = Some((resp.status, resp.headers, parsed, vm_id, acct_ref, qh));
            }
            Err(e) => {
                let is_to = e.is_timeout();
                let st = if is_to { 504 } else { 502 };
                let code = if is_to {
                    "worker_timeout"
                } else {
                    "upstream_transport"
                };
                if attempt_idx == max_attempts {
                    if let Some(guard) = active_lease.take() {
                        guard.release_failure(
                            scheduler_proto::ReleaseOutcome::Error,
                            action_failure_report(
                                st,
                                Some(code),
                                Some(&e.to_string()),
                                None,
                                vm_exit_id.clone(),
                                None,
                            ),
                            None,
                        );
                    }
                    return Err(localized_error_response(
                        WireProtocol::OpenAiResponses,
                        st,
                        code,
                        e.to_string(),
                    ));
                }
                classify_action_failed_node(
                    node.node_key.clone(),
                    st,
                    queue_recovered,
                    &node_attempt_counts,
                    &mut hard_exclude_nodes,
                    &mut transient_tried_nodes,
                );
                last_outcome = Some((
                    if is_to {
                        StatusCode::GATEWAY_TIMEOUT
                    } else {
                        StatusCode::BAD_GATEWAY
                    },
                    HeaderMap::new(),
                    json!({
                        "error": {
                            "type": "api_error",
                            "code": code,
                            "message": e.to_string(),
                        }
                    }),
                    vm_id,
                    acct_ref,
                    None,
                ));
            }
        }
    }

    if let Some((st, hdrs, val, vm_id, acct_id, _)) = last_outcome {
        Ok((st, hdrs, val, vm_id, acct_id, attempts_done))
    } else {
        Err(localized_error_response(
            WireProtocol::OpenAiResponses,
            502,
            "upstream_transport",
            "Codex upstream request failed",
        ))
    }
}

/// Zero-extra-base64-allocation SSE envelope for `/v1/images/{generations,edits}` streams.
/// Unknown fields (including multi-megabyte `b64_json` payloads) are skipped by serde without
/// allocating strings or DOM nodes.
#[derive(serde::Deserialize)]
struct CodexImageStreamEnvelope {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    usage: Option<Value>,
    #[serde(default)]
    error: Option<serde::de::IgnoredAny>,
}

/// Extract `(usage, has_error)` from a single SSE `data:` JSON payload without allocating `b64_json`.
pub(crate) fn extract_codex_image_stream_usage(data: &str) -> Option<(Option<Value>, bool)> {
    let trimmed = data.trim();
    if trimmed.is_empty() || trimmed == "[DONE]" {
        return None;
    }
    let env: CodexImageStreamEnvelope = serde_json::from_str(trimmed).ok()?;
    let has_error = env.error.is_some()
        || env
            .kind
            .as_deref()
            .is_some_and(|k| k.ends_with(".failed") || k == "error");
    let usage = env.usage.filter(Value::is_object);
    if usage.is_some() || has_error {
        Some((usage, has_error))
    } else {
        None
    }
}

/// Forward verbatim Codex image quota headers (`x-image-gen-*`, `x-imagegen-premium-*`, etc.)
/// from upstream response headers onto the downstream client response.
pub(crate) fn forward_codex_image_quota_headers(src: &HeaderMap, dst: &mut HeaderMap) {
    for (name, val) in src {
        if gateway_upstream::is_codex_image_quota_header(name.as_str()) {
            dst.append(name.clone(), val.clone());
        }
    }
}

struct CodexImageStreamStart {
    status: StatusCode,
    headers: HeaderMap,
    body: gateway_upstream::CodexBodyStream,
    lease: Option<LeaseGuard>,
    vm_id: String,
    account_id: String,
    attempts: u32,
}

async fn execute_codex_account_op_stream_with_failover(
    dp: &GatewayDataPlane,
    api_key: &ApiKeyAuthRecord,
    headers: &HeaderMap,
    spec: CodexAccountOpSpec<'_>,
) -> Result<CodexImageStreamStart, Response> {
    let CodexAccountOpSpec {
        request_id,
        op,
        protocol,
        model,
        outbound_body,
        jev_downgrade_pool_id,
        exclude_nodes,
        action_deadline,
    } = spec;
    let (fb_timeout, idle_timeout, max_attempts) = action_timeouts_for_codex(dp);
    let session_override = header_trimmed(headers, "x-codex-image-turn-id")
        .map(|tid| gateway_proto::uuid_from_seed(&format!("codex-image-turn:{tid}")))
        .or_else(|| header_trimmed(headers, "x-session-id").map(CompactString::from));

    let mut hard_exclude_nodes = exclude_nodes;
    let mut transient_tried_nodes: Vec<NodeKey> = Vec::new();
    let mut node_attempt_counts: std::collections::HashMap<NodeKey, usize> =
        std::collections::HashMap::new();
    let mut queue_recovered = false;
    let mut active_lease: Option<LeaseGuard> = None;
    let mut last_err_resp: Option<Response> = None;
    let mut attempts_done: u32;

    for attempt_idx in 1..=max_attempts {
        let attempt_rem = action_deadline.saturating_duration_since(tokio::time::Instant::now());
        let attempt_rem_ms = attempt_rem.as_millis().min(u64::MAX as u128) as u64;
        let req_acq = build_action_acquire_request(
            dp,
            api_key,
            headers,
            ActionAcquireSpec {
                request_id: request_id.clone(),
                attempt_no: attempt_idx as u32,
                model_family: ModelFamily::Openai,
                protocol,
                model,
                default_pool: "__virtual_codex__",
                jev_downgrade_pool_id: jev_downgrade_pool_id.clone(),
                exclude_nodes: hard_exclude_nodes.clone(),
                transient_tried_nodes: transient_tried_nodes.clone(),
                force_no_queue: queue_recovered,
                session_id_override: session_override.clone(),
                max_wait_ms: Some(attempt_rem_ms),
            },
        );
        let acquired = if let Some(prev_guard) = active_lease.take() {
            let prev_exit_id = prev_guard.exit_id().map(str::to_owned);
            let fail = action_failure_report(
                502,
                Some("upstream_transport"),
                None,
                None,
                prev_exit_id,
                None,
            );
            if attempt_rem_ms == 0 {
                prev_guard.release_failure(scheduler_proto::ReleaseOutcome::Error, fail, None);
                if let Some(resp) = last_err_resp.take() {
                    return Err(resp);
                }
                return Err(localized_error_response(
                    WireProtocol::OpenAiResponses,
                    504,
                    "worker_timeout",
                    "Codex operation retry deadline exceeded",
                ));
            }
            match prev_guard
                .switch_to_before(fail, req_acq, action_deadline)
                .await
            {
                Ok((next, next_guard)) => {
                    active_lease = Some(next_guard);
                    next
                }
                Err(sched_err) => {
                    if let Some(resp) = last_err_resp.take() {
                        return Err(resp);
                    }
                    return Err(schedule_error_to_response(sched_err));
                }
            }
        } else {
            match dp
                .engine
                .acquire_with_deadline(req_acq, Some(action_deadline))
                .await
            {
                Ok(acq) => {
                    active_lease = Some(LeaseGuard::with_node(
                        Arc::clone(&dp.engine),
                        acq.lease_id.clone(),
                        acq.selected_node.node_key.clone(),
                    ));
                    acq
                }
                Err(sched_err) => return Err(schedule_error_to_response(sched_err)),
            }
        };

        attempts_done = attempt_idx as u32;
        let node = &acquired.selected_node;
        *node_attempt_counts
            .entry(node.node_key.clone())
            .or_insert(0) += 1;
        if acquired.explain.affinity.why == Some(scheduler_proto::AffinityWhy::PoolFullQueueWake) {
            queue_recovered = true;
        }
        let vm = dp
            .fleet_store
            .get_vm(node.node_id.as_str())
            .map(|arc| (*arc).clone())
            .unwrap_or_else(|| VmRuntimeRecord {
                vm_id: node.node_id.clone(),
                node_key: node.node_key.clone(),
                ..Default::default()
            });
        let vm_id = vm.vm_id.to_string();
        let vm_exit_id = vm.exit_id();
        if let Some(ref mut guard) = active_lease {
            guard.set_exit_id(vm_exit_id.clone());
        }
        let op_headers = build_sanitized_codex_op_headers(
            headers,
            attempt_idx > 1 || acquired.stood_in || acquired.reset_generation > 0,
            &vm_id,
        );
        let acct_ref = codex_account_ref(&vm).to_owned();
        let env_gen =
            match tokio::time::timeout_at(action_deadline, resolve_codex_env_generation(dp, &vm))
                .await
            {
                Ok(g) => g,
                Err(_) => {
                    if let Some(guard) = active_lease.take() {
                        let _ = guard.release_aborted(Some("action_deadline_exceeded".into()));
                    }
                    return Err(last_err_resp.take().unwrap_or_else(|| {
                        localized_error_response(
                            WireProtocol::OpenAiResponses,
                            504,
                            "worker_timeout",
                            "Codex operation retry deadline exceeded",
                        )
                    }));
                }
            };
        let hop_rem = action_deadline.saturating_duration_since(tokio::time::Instant::now());
        if hop_rem.is_zero() {
            if let Some(guard) = active_lease.take() {
                let _ = guard.release_aborted(Some("action_deadline_exceeded".into()));
            }
            return Err(last_err_resp.take().unwrap_or_else(|| {
                localized_error_response(
                    WireProtocol::OpenAiResponses,
                    504,
                    "worker_timeout",
                    "Codex operation retry deadline exceeded",
                )
            }));
        }

        let dispatch_fut = dp.failover.codex_client().dispatch_account_op(
            &vm,
            &acct_ref,
            op,
            env_gen,
            Some(request_id.as_str()),
            Some(outbound_body),
            &op_headers,
            fb_timeout.min(hop_rem),
            idle_timeout.min(hop_rem),
        );
        let dispatch_res = match tokio::time::timeout_at(action_deadline, dispatch_fut).await {
            Ok(res) => res,
            Err(_) => {
                if let Some(guard) = active_lease.take() {
                    guard.release_failure(
                        scheduler_proto::ReleaseOutcome::Error,
                        action_failure_report(
                            504,
                            Some("worker_timeout"),
                            Some("Codex operation retry deadline exceeded"),
                            None,
                            vm_exit_id.clone(),
                            None,
                        ),
                        None,
                    );
                }
                return Err(last_err_resp.take().unwrap_or_else(|| {
                    localized_error_response(
                        WireProtocol::OpenAiResponses,
                        504,
                        "worker_timeout",
                        "Codex operation retry deadline exceeded",
                    )
                }));
            }
        };

        match dispatch_res {
            Ok(mut resp) => {
                if resp.status.is_success() {
                    return Ok(CodexImageStreamStart {
                        status: resp.status,
                        headers: resp.headers,
                        body: resp.body,
                        lease: active_lease.take(),
                        vm_id,
                        account_id: acct_ref,
                        attempts: attempts_done,
                    });
                }
                let raw = tokio::time::timeout_at(
                    action_deadline,
                    resp.body.collect_bounded(MAX_ACTION_RESPONSE_BYTES),
                )
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default();
                let raw_text = String::from_utf8_lossy(&raw).into_owned();
                let _ = gateway_upstream::quota_headers::apply_upstream_response_telemetry(
                    &dp.engine,
                    node.node_key.clone(),
                    resp.status,
                    &resp.headers,
                    Some(&raw_text),
                );
                let qh = gateway_upstream::quota_headers::to_scheduler_quota_headers_with_context(
                    &resp.headers,
                    Some(&raw_text),
                    dp.engine.now_ms(),
                );
                let can_failover = is_failoverable_action_status(resp.status)
                    && gateway_upstream::quota_headers::should_failover_header_or_body(
                        &resp.headers,
                        Some(&raw_text),
                    ) != Some(false);
                let mut payload: Value = serde_json::from_slice(&raw).unwrap_or_else(|_| {
                    json!({
                        "error": {
                            "type": "api_error",
                            "code": "upstream_error",
                            "message": raw_text.chars().take(300).collect::<String>(),
                        }
                    })
                });
                let panel_diagnostics =
                    gateway_upstream::unified::is_panel_diagnostics_request(api_key, headers);
                let out_status = desensitize_action_terminal_outcome(
                    resp.status,
                    &mut resp.headers,
                    &mut payload,
                    panel_diagnostics,
                );
                let mut err_resp = (out_status, Json(payload.clone())).into_response();
                if let Some(ra) = parse_retry_after_header(&resp.headers) {
                    if let Ok(hv) = HeaderValue::from_str(&ra.to_string()) {
                        err_resp.headers_mut().insert(header::RETRY_AFTER, hv);
                    }
                }
                forward_codex_image_quota_headers(&resp.headers, err_resp.headers_mut());
                if !can_failover || attempt_idx == max_attempts {
                    if let Some(guard) = active_lease.take() {
                        let ra = parse_retry_after_header(&resp.headers);
                        let code = payload
                            .get("error")
                            .and_then(|e| e.get("code"))
                            .and_then(Value::as_str);
                        guard.release_failure(
                            scheduler_proto::ReleaseOutcome::Error,
                            action_failure_report(
                                resp.status.as_u16(),
                                code,
                                None,
                                ra,
                                vm_exit_id.clone(),
                                qh,
                            ),
                            None,
                        );
                    }
                    return Err(err_resp);
                }
                classify_action_failed_node(
                    node.node_key.clone(),
                    resp.status.as_u16(),
                    queue_recovered,
                    &node_attempt_counts,
                    &mut hard_exclude_nodes,
                    &mut transient_tried_nodes,
                );
                last_err_resp = Some(err_resp);
            }
            Err(e) => {
                let is_to = e.is_timeout();
                let st = if is_to { 504 } else { 502 };
                let code = if is_to {
                    "worker_timeout"
                } else {
                    "upstream_transport"
                };
                if attempt_idx == max_attempts {
                    if let Some(guard) = active_lease.take() {
                        guard.release_failure(
                            scheduler_proto::ReleaseOutcome::Error,
                            action_failure_report(
                                st,
                                Some(code),
                                Some(&e.to_string()),
                                None,
                                vm_exit_id.clone(),
                                None,
                            ),
                            None,
                        );
                    }
                    return Err(localized_error_response(
                        WireProtocol::OpenAiResponses,
                        st,
                        code,
                        e.to_string(),
                    ));
                }
                classify_action_failed_node(
                    node.node_key.clone(),
                    st,
                    queue_recovered,
                    &node_attempt_counts,
                    &mut hard_exclude_nodes,
                    &mut transient_tried_nodes,
                );
                last_err_resp = Some(localized_error_response(
                    WireProtocol::OpenAiResponses,
                    st,
                    code,
                    e.to_string(),
                ));
            }
        }
    }

    Err(last_err_resp.unwrap_or_else(|| {
        localized_error_response(
            WireProtocol::OpenAiResponses,
            502,
            "upstream_transport",
            "Codex upstream request failed",
        )
    }))
}

pub async fn handle_alpha_search(
    state: &GatewayHttpState,
    dp: &GatewayDataPlane,
    req: Request,
    inflight: InflightGuard,
) -> Response {
    let req_id = crate::proxy::resolve_request_id(req.headers());
    let resp = handle_alpha_search_inner(state, dp, req_id.clone(), req, inflight).await;
    crate::proxy::stamp_dataplane_response(
        resp,
        Some(WireProtocol::OpenAiResponses),
        req_id.as_str(),
    )
    .await
}

async fn handle_alpha_search_inner(
    state: &GatewayHttpState,
    dp: &GatewayDataPlane,
    req_id: CompactString,
    req: Request,
    inflight: InflightGuard,
) -> Response {
    let started_at = Instant::now();
    let routing = dp.fleet_store.routing();
    let eff_cfg = dp.failover.config().resolve_with_routing(&routing.raw);
    let eff_deadline_ms = eff_cfg.total_retry_deadline_ms.max(1);
    let action_deadline = tokio::time::Instant::now() + Duration::from_millis(eff_deadline_ms);
    let (parts, plain_bytes) = match read_decompressed_request_parts(
        state,
        &routing.raw,
        req,
        action_deadline,
        eff_deadline_ms,
    )
    .await
    {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let (api_key, rpm_reservation) = match authenticate_and_gate_quota_bounded(
        dp,
        &state.handover,
        state.rate_limiter.as_ref(),
        &parts.headers,
        &parts.uri,
        WireProtocol::OpenAiResponses,
        true,
        action_deadline,
        format!("Codex search pre-commit deadline ({eff_deadline_ms}ms) exceeded"),
    )
    .await
    {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let key_id_for_rb = api_key.id.clone();
    let (conc_permit, api_key) = match tokio::time::timeout_at(
        action_deadline,
        acquire_action_conc_and_recheck_quota(
            dp,
            &parts.headers,
            &parts.uri,
            api_key,
            WireProtocol::OpenAiResponses,
        ),
    )
    .await
    {
        Ok(Ok(v)) => v,
        Ok(Err(resp)) => {
            if let Some(reservation) = rpm_reservation {
                rollback_rpm_bounded(
                    dp,
                    &state.handover,
                    key_id_for_rb.as_str(),
                    reservation,
                    action_deadline,
                )
                .await;
            }
            return resp;
        }
        Err(_) => {
            if let Some(reservation) = rpm_reservation {
                rollback_rpm_bounded(
                    dp,
                    &state.handover,
                    key_id_for_rb.as_str(),
                    reservation,
                    action_deadline,
                )
                .await;
            }
            return localized_error_response(
                WireProtocol::OpenAiResponses,
                504,
                "gateway_timeout",
                format!("Codex search pre-commit deadline ({eff_deadline_ms}ms) exceeded"),
            );
        }
    };
    let mut conc = Some(conc_permit);

    let group_type = api_key.effective_group_type();
    if !matches!(group_type, "all" | "openai") {
        return localized_error_response(
            WireProtocol::OpenAiResponses,
            403,
            "key_group_mismatch",
            format!("此密钥仅可调用 {group_type}"),
        );
    }

    let body = match parse_json_object_or_400(&plain_bytes) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    if !api_key.is_master_session()
        && !api_key.allowed_models.is_empty()
        && (model.is_empty() || !is_model_allowed_by_key(&api_key.allowed_models, &model))
    {
        return localized_error_response(
            WireProtocol::OpenAiResponses,
            403,
            "model_not_allowed",
            format!("此密钥不允许调用模型 {model}"),
        );
    }

    if routing
        .raw
        .get("codex")
        .and_then(|c| c.get("enabled"))
        .and_then(Value::as_bool)
        == Some(false)
    {
        return localized_error_response(
            WireProtocol::OpenAiResponses,
            400,
            "codex_disabled",
            "Codex routing is disabled",
        );
    }
    if model.is_empty() {
        return localized_error_response(
            WireProtocol::OpenAiResponses,
            400,
            "model_required",
            "model is required",
        );
    }

    let (jev_downgrade_pool_id, _) = match run_action_pre_dispatch_with_deadline(
        dp,
        &api_key,
        &parts.headers,
        &req_id,
        "openai.search",
        &model,
        "__virtual_codex__",
        &body,
        action_deadline,
    )
    .await
    {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let mut outbound = body.clone();
    if let Some(obj) = outbound.as_object_mut() {
        for field in CODEX_SEARCH_DROP_FIELDS {
            obj.remove(*field);
        }
    }
    let (redaction_enabled, id_map) =
        match prepare_redacted_action_body(&routing.raw, &mut outbound) {
            Ok(v) => v,
            Err(resp) => return resp,
        };

    let (mut status, mut up_headers, mut payload, vm_id, account_id, attempts) =
        match execute_codex_account_op_with_failover(
            dp,
            &api_key,
            &parts.headers,
            CodexAccountOpSpec {
                request_id: &req_id,
                op: "search",
                protocol: "openai.search",
                model: &model,
                outbound_body: &outbound,
                jev_downgrade_pool_id,
                exclude_nodes: Vec::new(),
                action_deadline,
            },
        )
        .await
        {
            Ok(v) => v,
            Err(resp) => return resp,
        };

    if redaction_enabled {
        NativeRedactor::restore_json_value(&mut payload, &id_map);
    }
    let panel_diagnostics =
        gateway_upstream::unified::is_panel_diagnostics_request(&api_key, &parts.headers);
    status = desensitize_action_terminal_outcome(
        status,
        &mut up_headers,
        &mut payload,
        panel_diagnostics,
    );
    let err_code = if status.is_success() {
        None
    } else {
        payload
            .get("error")
            .and_then(|e| e.get("code"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let err_msg = if status.is_success() {
        None
    } else {
        payload
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    record_action_billing_and_log(
        dp,
        &api_key,
        &parts.headers,
        conc.take(),
        inflight,
        action_deadline,
        ActionBillingLogSpec {
            request_id: &req_id,
            method: "POST",
            path: parts.uri.path(),
            protocol: "openai.search",
            via: "codex-search",
            req_model: &model,
            up_model: &model,
            vm_id: Some(&vm_id),
            account_id: Some(&account_id),
            status: status.as_u16(),
            attempt_count: attempts as i32,
            duration_ms: started_at.elapsed().as_millis() as i64,
            usage_json: None,
            is_images: false,
            inbound_val: Some(&body),
            outbound_val: Some(&outbound),
            response_val: Some(&payload),
            response_headers: Some(&up_headers),
            error_code: err_code,
            error_message: err_msg,
        },
    )
    .await;

    let mut resp = (status, Json(payload)).into_response();
    if let Some(ra) = parse_retry_after_header(&up_headers) {
        if let Ok(hv) = HeaderValue::from_str(&ra.to_string()) {
            resp.headers_mut().insert(header::RETRY_AFTER, hv);
        }
    }
    resp
}

const IMAGE_BRIDGE_OPTION_FIELDS: &[&str] = &[
    "size",
    "quality",
    "background",
    "output_format",
    "output_compression",
    "moderation",
    "n",
    "input_fidelity",
];

fn is_non_inline_remote_image_uri(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.len() >= 5 && trimmed[..5].eq_ignore_ascii_case("data:") {
        return false;
    }
    if gateway_ir::is_sediment_uri_str(trimmed) {
        return false;
    }
    if let Some(colon) = trimmed.find(':') {
        if colon > 0 {
            let scheme = &trimmed[..colon];
            let mut chars = scheme.chars();
            if chars.next().is_some_and(|c| c.is_ascii_alphabetic())
                && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
            {
                return true;
            }
        }
    }
    false
}

async fn materialize_image_entry(
    entry: &mut Value,
    opts: &gateway_upstream::RemoteImageMaterializeOptions,
) -> Result<usize, gateway_upstream::GatewayError> {
    if let Some(s) = entry.as_str() {
        if is_non_inline_remote_image_uri(s) {
            let data_url = gateway_upstream::fetch_remote_image_as_data_url(s, opts).await?;
            *entry = Value::String(data_url);
            return Ok(1);
        }
        return Ok(0);
    }
    if let Some(obj) = entry.as_object_mut() {
        if let Some(v) = obj.get_mut("image_url") {
            if let Some(s) = v.as_str() {
                if is_non_inline_remote_image_uri(s) {
                    let data_url =
                        gateway_upstream::fetch_remote_image_as_data_url(s, opts).await?;
                    *v = Value::String(data_url);
                    return Ok(1);
                }
                return Ok(0);
            }
            if let Some(inner) = v.as_object_mut() {
                if let Some(u) = inner.get_mut("url") {
                    if let Some(s) = u.as_str() {
                        if is_non_inline_remote_image_uri(s) {
                            let data_url =
                                gateway_upstream::fetch_remote_image_as_data_url(s, opts).await?;
                            *u = Value::String(data_url);
                            return Ok(1);
                        }
                    }
                }
            }
            return Ok(0);
        }
        if let Some(v) = obj.get_mut("url") {
            if let Some(s) = v.as_str() {
                if is_non_inline_remote_image_uri(s) {
                    let data_url =
                        gateway_upstream::fetch_remote_image_as_data_url(s, opts).await?;
                    *v = Value::String(data_url);
                    return Ok(1);
                }
            }
        }
    }
    Ok(0)
}

/// Materializes remote `http(s):` image URLs inside `/v1/images/{generations,edits}` request
/// bodies (`image`, `images`, `mask`), reusing `media_materialize`'s SSRF & 20 MiB guards.
pub(crate) async fn materialize_images_request_body(
    body: &mut Value,
    opts: &gateway_upstream::RemoteImageMaterializeOptions,
) -> Result<usize, gateway_upstream::GatewayError> {
    let Some(map) = body.as_object_mut() else {
        return Ok(0);
    };
    let mut count = 0usize;
    if let Some(img) = map.get_mut("image") {
        if let Some(arr) = img.as_array_mut() {
            for item in arr {
                count += materialize_image_entry(item, opts).await?;
            }
        } else {
            count += materialize_image_entry(img, opts).await?;
        }
    }
    if let Some(images) = map.get_mut("images").and_then(Value::as_array_mut) {
        for item in images {
            count += materialize_image_entry(item, opts).await?;
        }
    }
    if let Some(mask) = map.get_mut("mask") {
        count += materialize_image_entry(mask, opts).await?;
    }
    Ok(count)
}

fn map_remote_image_materialize_error(
    proto: WireProtocol,
    err: gateway_upstream::GatewayError,
) -> Response {
    match err {
        gateway_upstream::GatewayError::UpstreamTimeout(msg) => {
            localized_error_response(proto, 504, "gateway_timeout", msg)
        }
        gateway_upstream::GatewayError::Proto(e) => {
            localized_error_response(proto, 400, "invalid_image_url", e.to_string())
        }
        other => localized_error_response(proto, 502, "upstream_error", other.to_string()),
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ImageBridgeTurn {
    pub(crate) kind: &'static str,
    pub(crate) body: Value,
}

#[derive(Debug, Clone)]
pub(crate) struct ImageBridgeError {
    pub(crate) code: &'static str,
    pub(crate) message: String,
    pub(crate) param: Option<&'static str>,
}

#[derive(Debug, Clone)]
pub(crate) enum ImageBridgeRendered {
    Json(Value),
    Sse(String),
}

fn last_user_turn(items: Option<&Value>) -> Option<&Value> {
    let arr = items?.as_array()?;
    for item in arr.iter().rev() {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let is_user = obj.get("role").and_then(Value::as_str) == Some("user");
        let type_ok = match obj.get("type") {
            None | Some(Value::Null) => true,
            Some(Value::String(s)) => s == "message",
            _ => false,
        };
        if is_user && type_ok {
            return Some(item);
        }
    }
    None
}

fn read_image_bridge_user_content(content: Option<&Value>) -> (Vec<String>, Vec<Value>) {
    let Some(content) = content else {
        return (Vec::new(), Vec::new());
    };
    if let Some(s) = content.as_str() {
        return (vec![s.to_owned()], Vec::new());
    }
    let mut texts = Vec::new();
    let mut images = Vec::new();
    if let Some(parts) = content.as_array() {
        for part in parts {
            let Some(obj) = part.as_object() else {
                continue;
            };
            let ty = obj.get("type").and_then(Value::as_str).unwrap_or("");
            if matches!(ty, "text" | "input_text") {
                if let Some(t) = obj.get("text").and_then(Value::as_str) {
                    texts.push(t.to_owned());
                }
            } else if ty == "image_url" {
                let url = obj
                    .get("image_url")
                    .and_then(|v| v.as_str().or_else(|| v.get("url").and_then(Value::as_str)));
                if let Some(u) = url.map(str::trim).filter(|s| !s.is_empty()) {
                    images.push(json!({ "image_url": u }));
                }
            } else if ty == "input_image" {
                if let Some(u) = obj
                    .get("image_url")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    images.push(json!({ "image_url": u }));
                } else if let Some(fid) = obj
                    .get("file_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    images.push(json!({ "file_id": fid }));
                }
            }
        }
    }
    (texts, images)
}

/// 1:1 port of `imagesRequestFromTurn` (`legacy/node/src/lib/protocol/image-model-bridge.mjs`).
pub(crate) fn images_request_from_turn(
    proto: WireProtocol,
    body: &Value,
) -> Result<ImageBridgeTurn, ImageBridgeError> {
    let model = body.get("model").and_then(Value::as_str).unwrap_or("");
    if !matches!(
        proto,
        WireProtocol::OpenAiChat | WireProtocol::OpenAiResponses
    ) {
        return Err(ImageBridgeError {
            code: "model_not_supported",
            message: format!(
                "model '{model}' is an image model; use /v1/chat/completions, /v1/responses or /v1/images/generations"
            ),
            param: Some("model"),
        });
    }
    let user_content = match proto {
        WireProtocol::OpenAiChat => {
            last_user_turn(body.get("messages")).and_then(|t| t.get("content"))
        }
        WireProtocol::OpenAiResponses => {
            if body.get("input").is_some_and(Value::is_string) {
                body.get("input")
            } else {
                last_user_turn(body.get("input")).and_then(|t| t.get("content"))
            }
        }
        _ => None,
    };
    let (texts, images) = read_image_bridge_user_content(user_content);
    let prompt: String = texts
        .into_iter()
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if prompt.is_empty() {
        return Err(ImageBridgeError {
            code: "prompt_required",
            message: format!("image model '{model}' needs a text prompt in the last user message"),
            param: Some(if proto == WireProtocol::OpenAiChat {
                "messages"
            } else {
                "input"
            }),
        });
    }
    let mut out = serde_json::Map::new();
    out.insert("model".to_owned(), Value::String(model.to_owned()));
    out.insert("prompt".to_owned(), Value::String(prompt));
    if let Some(src_obj) = body.as_object() {
        for &field in IMAGE_BRIDGE_OPTION_FIELDS {
            if let Some(v) = src_obj.get(field) {
                if !v.is_null() {
                    out.insert(field.to_owned(), v.clone());
                }
            }
        }
    }
    let kind = if !images.is_empty() {
        out.insert("images".to_owned(), Value::Array(images));
        "edits"
    } else {
        "generations"
    };
    Ok(ImageBridgeTurn {
        kind,
        body: Value::Object(out),
    })
}

fn image_bridge_random_id(prefix: &str) -> String {
    let raw = crate::proxy::resolve_request_id(&HeaderMap::new());
    let hex: String = raw.chars().filter(|c| *c != '-').take(24).collect();
    format!("{prefix}{hex}")
}

fn image_bridge_mime_for_format(format: Option<&str>) -> &'static str {
    match format.unwrap_or("png").trim().to_ascii_lowercase().as_str() {
        "jpeg" | "jpg" => "image/jpeg",
        "webp" => "image/webp",
        _ => "image/png",
    }
}

fn image_bridge_output_format_from_mime(
    mime_type: Option<&str>,
    fallback_format: Option<&str>,
) -> Option<String> {
    if let Some(m) = mime_type.map(|s| s.trim().to_ascii_lowercase()) {
        if m == "image/jpeg" || m == "image/jpg" {
            return Some("jpeg".to_owned());
        }
        if m == "image/webp" {
            return Some("webp".to_owned());
        }
        if m == "image/png" {
            return Some("png".to_owned());
        }
    }
    fallback_format
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn is_valid_image_mime(s: &str) -> bool {
    let Some(sub) = s.strip_prefix("image/") else {
        return false;
    };
    !sub.is_empty()
        && sub
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'-'))
}

fn image_bridge_chat_usage(usage: Option<&Value>) -> Option<Value> {
    let obj = usage?.as_object()?;
    let prompt = obj.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
    let completion = obj
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total = obj
        .get("total_tokens")
        .and_then(Value::as_u64)
        .filter(|&v| v > 0)
        .unwrap_or(prompt.saturating_add(completion));
    Some(json!({
        "prompt_tokens": prompt,
        "completion_tokens": completion,
        "total_tokens": total,
    }))
}

fn image_bridge_responses_usage(usage: Option<&Value>) -> Option<Value> {
    let obj = usage?.as_object()?;
    let input = obj.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
    let output = obj
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total = obj
        .get("total_tokens")
        .and_then(Value::as_u64)
        .filter(|&v| v > 0)
        .unwrap_or(input.saturating_add(output));
    let mut in_details = serde_json::Map::new();
    in_details.insert("cached_tokens".to_owned(), json!(0));
    if let Some(extra) = obj.get("input_tokens_details").and_then(Value::as_object) {
        for (k, v) in extra {
            in_details.insert(k.clone(), v.clone());
        }
    }
    let mut out_details = serde_json::Map::new();
    out_details.insert("reasoning_tokens".to_owned(), json!(0));
    if let Some(extra) = obj.get("output_tokens_details").and_then(Value::as_object) {
        for (k, v) in extra {
            out_details.insert(k.clone(), v.clone());
        }
    }
    Some(json!({
        "input_tokens": input,
        "input_tokens_details": Value::Object(in_details),
        "output_tokens": output,
        "output_tokens_details": Value::Object(out_details),
        "total_tokens": total,
    }))
}

fn image_bridge_chat_content(
    rows: &[&serde_json::Map<String, Value>],
    format: Option<&str>,
) -> String {
    let fallback_mime = image_bridge_mime_for_format(format);
    rows.iter()
        .enumerate()
        .map(|(i, row)| {
            let row_mime = row
                .get("mime_type")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| is_valid_image_mime(s))
                .unwrap_or_else(|| fallback_mime.to_owned());
            let target = if let Some(b64) = row.get("b64_json").and_then(Value::as_str) {
                format!("data:{row_mime};base64,{b64}")
            } else {
                row.get("url")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned()
            };
            format!("![image {}]({target})", i + 1)
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// 1:1 port of `imageModelAnswer` (`legacy/node/src/lib/protocol/image-model-bridge.mjs`).
pub(crate) fn render_image_model_answer(
    proto: WireProtocol,
    payload: &Value,
    model: &str,
    stream: bool,
    include_usage: bool,
) -> Result<ImageBridgeRendered, ImageBridgeError> {
    let rows: Vec<&serde_json::Map<String, Value>> = payload
        .get("data")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .filter(|row| {
                    row.get("b64_json").is_some_and(Value::is_string)
                        || row.get("url").is_some_and(Value::is_string)
                })
                .collect()
        })
        .unwrap_or_default();
    if rows.is_empty() {
        return Err(ImageBridgeError {
            code: "upstream_invalid_body",
            message: "Images upstream returned no image".to_owned(),
            param: None,
        });
    }

    let created = payload
        .get("created")
        .and_then(Value::as_u64)
        .filter(|&v| v > 0)
        .unwrap_or_else(|| current_time_ms() / 1000);
    let payload_format = payload.get("output_format").and_then(Value::as_str);

    if proto == WireProtocol::OpenAiChat {
        let id = image_bridge_random_id("chatcmpl-");
        let content = image_bridge_chat_content(&rows, payload_format);
        let usage = image_bridge_chat_usage(payload.get("usage"));
        if !stream {
            let mut out = json!({
                "id": id,
                "object": "chat.completion",
                "created": created,
                "model": model,
                "choices": [{
                    "index": 0,
                    "message": { "role": "assistant", "content": content, "refusal": null },
                    "logprobs": null,
                    "finish_reason": "stop",
                }],
            });
            if let (Some(u), Some(map)) = (usage, out.as_object_mut()) {
                map.insert("usage".to_owned(), u);
            }
            return Ok(ImageBridgeRendered::Json(out));
        }
        let mut sse = String::new();
        let first = json!({
            "id": &id,
            "object": "chat.completion.chunk",
            "created": created,
            "model": model,
            "choices": [{
                "index": 0,
                "delta": { "role": "assistant", "content": content },
                "logprobs": null,
                "finish_reason": null,
            }],
        });
        sse.push_str(&format!("data: {first}\n\n"));
        let stop = json!({
            "id": &id,
            "object": "chat.completion.chunk",
            "created": created,
            "model": model,
            "choices": [{
                "index": 0,
                "delta": {},
                "logprobs": null,
                "finish_reason": "stop",
            }],
        });
        sse.push_str(&format!("data: {stop}\n\n"));
        if include_usage {
            if let Some(u) = usage {
                let usage_chunk = json!({
                    "id": &id,
                    "object": "chat.completion.chunk",
                    "created": created,
                    "model": model,
                    "choices": [],
                    "usage": u,
                });
                sse.push_str(&format!("data: {usage_chunk}\n\n"));
            }
        }
        sse.push_str("data: [DONE]\n\n");
        return Ok(ImageBridgeRendered::Sse(sse));
    }

    // OpenAI Responses rendering
    let items: Vec<Value> =
        rows.iter()
            .map(|row| {
                let mut item = serde_json::Map::new();
                item.insert("type".to_owned(), json!("image_generation_call"));
                item.insert("id".to_owned(), json!(image_bridge_random_id("ig_")));
                item.insert("status".to_owned(), json!("completed"));
                let result = row
                    .get("b64_json")
                    .or_else(|| row.get("url"))
                    .cloned()
                    .unwrap_or(Value::Null);
                item.insert("result".to_owned(), result);
                if let Some(rp) = row.get("revised_prompt").and_then(Value::as_str) {
                    item.insert("revised_prompt".to_owned(), json!(rp));
                }
                if let Some(fmt) = image_bridge_output_format_from_mime(
                    row.get("mime_type").and_then(Value::as_str),
                    payload_format,
                ) {
                    item.insert("output_format".to_owned(), json!(fmt));
                }
                for &opt_field in &["size", "quality", "background"] {
                    if let Some(v) = payload.get(opt_field).filter(|v| {
                        !v.is_null() && v.as_str().map(|s| !s.is_empty()).unwrap_or(true)
                    }) {
                        item.insert(opt_field.to_owned(), v.clone());
                    }
                }
                Value::Object(item)
            })
            .collect();
    let usage = image_bridge_responses_usage(payload.get("usage"));
    let resp_id = image_bridge_random_id("resp_");
    let mut response = json!({
        "id": &resp_id,
        "object": "response",
        "created_at": created,
        "status": "completed",
        "model": model,
        "output": items,
    });
    if let (Some(u), Some(map)) = (usage, response.as_object_mut()) {
        map.insert("usage".to_owned(), u);
    }
    if !stream {
        return Ok(ImageBridgeRendered::Json(response));
    }
    let pending = json!({
        "id": &resp_id,
        "object": "response",
        "created_at": created,
        "status": "in_progress",
        "model": model,
        "output": [],
    });
    let mut seq: u64 = 0;
    let mut sse = String::new();
    let mut emit = |ty: &str, mut data: serde_json::Map<String, Value>| {
        data.insert("type".to_owned(), json!(ty));
        data.insert("sequence_number".to_owned(), json!(seq));
        seq += 1;
        sse.push_str(&format!("event: {ty}\ndata: {}\n\n", Value::Object(data)));
    };
    let mut m = serde_json::Map::new();
    m.insert("response".to_owned(), pending.clone());
    emit("response.created", m);
    let mut m = serde_json::Map::new();
    m.insert("response".to_owned(), pending);
    emit("response.in_progress", m);
    if let Some(out_arr) = response.get("output").and_then(Value::as_array) {
        for (index, item) in out_arr.iter().enumerate() {
            let item_id = item.get("id").and_then(Value::as_str).unwrap_or("");
            let mut m = serde_json::Map::new();
            m.insert("output_index".to_owned(), json!(index));
            m.insert(
                "item".to_owned(),
                json!({ "type": "image_generation_call", "id": item_id, "status": "in_progress" }),
            );
            emit("response.output_item.added", m);
            let mut m = serde_json::Map::new();
            m.insert("output_index".to_owned(), json!(index));
            m.insert("item_id".to_owned(), json!(item_id));
            emit("response.image_generation_call.completed", m);
            let mut m = serde_json::Map::new();
            m.insert("output_index".to_owned(), json!(index));
            m.insert("item".to_owned(), item.clone());
            emit("response.output_item.done", m);
        }
    }
    let mut m = serde_json::Map::new();
    m.insert("response".to_owned(), response);
    emit("response.completed", m);
    Ok(ImageBridgeRendered::Sse(sse))
}

/// 1:1 port of `imageModelStreamError` (`legacy/node/src/lib/protocol/image-model-bridge.mjs`).
#[allow(dead_code)]
pub(crate) fn render_image_model_stream_error(proto: WireProtocol, payload: &Value) -> String {
    let err = payload.get("error").and_then(Value::as_object);
    let err_type = err
        .and_then(|e| e.get("type"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("api_error");
    let code = err
        .and_then(|e| e.get("code"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("upstream_error");
    let message = err
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("Image generation failed");
    if proto == WireProtocol::OpenAiChat {
        return format!(
            "data: {}\n\n",
            json!({ "error": { "type": err_type, "code": code, "message": message } })
        );
    }
    format!(
        "event: error\ndata: {}\n\n",
        json!({ "type": "error", "code": code, "message": message, "param": null })
    )
}

enum ImagesAuthorizedOutcome {
    DirectResponse(Response),
    Json {
        status: StatusCode,
        headers: HeaderMap,
        payload: Value,
    },
}

/// Bridges Chat Completions / Responses turns targeting `gpt-image-*` through the unified
/// `/v1/images/{generations,edits}` execution chain and renders back in the caller's protocol.
#[expect(
    clippy::too_many_arguments,
    reason = "Image model bridge inherits already-authenticated unified HTTP request context"
)]
pub(crate) async fn handle_image_model_bridge(
    dp: &GatewayDataPlane,
    proto: WireProtocol,
    req_id: CompactString,
    parts: http::request::Parts,
    inbound_body: Value,
    requested_model: String,
    api_key: ApiKeyAuthRecord,
    conc_permit: gateway_store::ConcurrencyPermit,
    inflight: InflightGuard,
    started_at: Instant,
    action_deadline: tokio::time::Instant,
) -> Response {
    let turn = match images_request_from_turn(proto, &inbound_body) {
        Ok(t) => t,
        Err(err) => {
            let mut err_obj = serde_json::Map::new();
            err_obj.insert("type".to_owned(), json!("invalid_request_error"));
            err_obj.insert("code".to_owned(), json!(err.code));
            err_obj.insert("message".to_owned(), json!(err.message));
            if let Some(param) = err.param {
                err_obj.insert("param".to_owned(), json!(param));
            }
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": Value::Object(err_obj) })),
            )
                .into_response();
        }
    };

    let stream = inbound_body.get("stream").and_then(Value::as_bool) == Some(true);
    let include_usage = inbound_body
        .get("stream_options")
        .and_then(|o| o.get("include_usage"))
        .and_then(Value::as_bool)
        == Some(true);

    let routing = dp.fleet_store.routing();
    let eff_cfg = dp.failover.config().resolve_with_routing(&routing.raw);

    let outcome = execute_images_authorized(
        dp,
        &routing,
        &eff_cfg,
        turn.kind,
        req_id,
        parts,
        turn.body,
        false,
        api_key,
        conc_permit,
        inflight,
        started_at,
        action_deadline,
        false,
        proto,
    )
    .await;

    match outcome {
        ImagesAuthorizedOutcome::DirectResponse(resp) => resp,
        ImagesAuthorizedOutcome::Json {
            status,
            headers: up_headers,
            payload,
        } => {
            if status.is_success() {
                match render_image_model_answer(
                    proto,
                    &payload,
                    &requested_model,
                    stream,
                    include_usage,
                ) {
                    Ok(ImageBridgeRendered::Json(answer)) => {
                        let mut resp = (StatusCode::OK, Json(answer)).into_response();
                        forward_codex_image_quota_headers(&up_headers, resp.headers_mut());
                        resp
                    }
                    Ok(ImageBridgeRendered::Sse(sse)) => {
                        let mut resp = Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
                            .header(header::CACHE_CONTROL, "no-cache")
                            .body(Body::from(sse))
                            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
                        forward_codex_image_quota_headers(&up_headers, resp.headers_mut());
                        resp
                    }
                    Err(err) => localized_error_response(proto, 502, err.code, err.message),
                }
            } else {
                let mut resp = (status, Json(payload)).into_response();
                if let Some(ra) = parse_retry_after_header(&up_headers) {
                    if let Ok(hv) = HeaderValue::from_str(&ra.to_string()) {
                        resp.headers_mut().insert(header::RETRY_AFTER, hv);
                    }
                }
                forward_codex_image_quota_headers(&up_headers, resp.headers_mut());
                resp
            }
        }
    }
}

pub async fn handle_images(
    state: &GatewayHttpState,
    dp: &GatewayDataPlane,
    kind: &'static str,
    req: Request,
    inflight: InflightGuard,
) -> Response {
    let req_id = crate::proxy::resolve_request_id(req.headers());
    let resp = handle_images_inner(state, dp, kind, req_id.clone(), req, inflight).await;
    crate::proxy::stamp_dataplane_response(
        resp,
        Some(WireProtocol::OpenAiResponses),
        req_id.as_str(),
    )
    .await
}

async fn handle_images_inner(
    state: &GatewayHttpState,
    dp: &GatewayDataPlane,
    kind: &'static str,
    req_id: CompactString,
    req: Request,
    inflight: InflightGuard,
) -> Response {
    let started_at = Instant::now();
    let routing = dp.fleet_store.routing();
    let eff_cfg = dp.failover.config().resolve_with_routing(&routing.raw);
    let eff_deadline_ms = eff_cfg.total_retry_deadline_ms.max(1);
    let action_deadline = tokio::time::Instant::now() + Duration::from_millis(eff_deadline_ms);
    let (parts, plain_bytes) = match read_decompressed_request_parts(
        state,
        &routing.raw,
        req,
        action_deadline,
        eff_deadline_ms,
    )
    .await
    {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let ct = header_trimmed(&parts.headers, "content-type").unwrap_or_default();
    let parsed_from_multipart = kind == "edits" && is_multipart_form_data(&ct);
    let body = if parsed_from_multipart {
        match normalize_image_edit_body(&plain_bytes, &ct, true) {
            Ok(v) => v,
            Err(msg) => {
                return localized_error_response(
                    WireProtocol::OpenAiResponses,
                    400,
                    "invalid_image_edit",
                    msg,
                );
            }
        }
    } else {
        match parse_json_object_or_400(&plain_bytes) {
            Ok(v) => v,
            Err(resp) => return resp,
        }
    };

    let raw_model = body
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let is_gemini_image_model = !raw_model.is_empty() && is_gemini_routed_image_model(&raw_model);

    // Preserve Node fallback when the target images backend platform is disabled (`KIN_RUST_DATAPLANE_PLATFORMS`),
    // BEFORE `authenticate_and_check_quota` / `check_and_incr_rpm` so falling back to Node never double-counts RPM.
    if !state.dataplane_platforms.gemini || !state.dataplane_platforms.codex {
        let mut is_gemini_image_key_peek = false;
        if !is_gemini_image_model {
            if let Some(raw_tok) = extract_api_key_token_with_uri(&parts.headers, Some(&parts.uri))
            {
                match tokio::time::timeout_at(
                    action_deadline,
                    dp.auth_store.authenticate_api_key(&raw_tok),
                )
                .await
                {
                    Ok(Ok(Some(rec))) => {
                        is_gemini_image_key_peek =
                            !rec.is_master_session() && rec.effective_group_type() == "gemini";
                    }
                    Ok(_) => {}
                    Err(_) => {
                        return localized_error_response(
                            WireProtocol::OpenAiResponses,
                            504,
                            "gateway_timeout",
                            format!("Images pre-commit deadline ({eff_deadline_ms}ms) exceeded"),
                        );
                    }
                }
            }
        }
        let wants_gemini_images = is_gemini_image_key_peek || is_gemini_image_model;
        if (wants_gemini_images && !state.dataplane_platforms.gemini)
            || (!wants_gemini_images && !state.dataplane_platforms.codex)
        {
            let rebuilt = Request::from_parts(parts, Body::from(plain_bytes));
            return crate::proxy::mark_node_proxied(
                proxy_http_streaming(state, rebuilt, inflight).await,
            );
        }
    }

    let (api_key, rpm_reservation) = match authenticate_and_gate_quota_bounded(
        dp,
        &state.handover,
        state.rate_limiter.as_ref(),
        &parts.headers,
        &parts.uri,
        WireProtocol::OpenAiResponses,
        true,
        action_deadline,
        format!("Images pre-commit deadline ({eff_deadline_ms}ms) exceeded"),
    )
    .await
    {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let key_id_for_rb = api_key.id.clone();

    let (conc_permit, api_key) = match tokio::time::timeout_at(
        action_deadline,
        acquire_action_conc_and_recheck_quota(
            dp,
            &parts.headers,
            &parts.uri,
            api_key,
            WireProtocol::OpenAiResponses,
        ),
    )
    .await
    {
        Ok(Ok(v)) => v,
        Ok(Err(resp)) => {
            if let Some(reservation) = rpm_reservation {
                rollback_rpm_bounded(
                    dp,
                    &state.handover,
                    key_id_for_rb.as_str(),
                    reservation,
                    action_deadline,
                )
                .await;
            }
            return resp;
        }
        Err(_) => {
            if let Some(reservation) = rpm_reservation {
                rollback_rpm_bounded(
                    dp,
                    &state.handover,
                    key_id_for_rb.as_str(),
                    reservation,
                    action_deadline,
                )
                .await;
            }
            return localized_error_response(
                WireProtocol::OpenAiResponses,
                504,
                "gateway_timeout",
                format!("Images pre-commit deadline ({eff_deadline_ms}ms) exceeded"),
            );
        }
    };
    match execute_images_authorized(
        dp,
        &routing,
        &eff_cfg,
        kind,
        req_id,
        parts,
        body,
        parsed_from_multipart,
        api_key,
        conc_permit,
        inflight,
        started_at,
        action_deadline,
        true,
        WireProtocol::OpenAiResponses,
    )
    .await
    {
        ImagesAuthorizedOutcome::DirectResponse(resp) => resp,
        ImagesAuthorizedOutcome::Json {
            status,
            headers: up_headers,
            payload,
        } => {
            let mut resp = (status, Json(payload)).into_response();
            if let Some(ra) = parse_retry_after_header(&up_headers) {
                if let Ok(hv) = HeaderValue::from_str(&ra.to_string()) {
                    resp.headers_mut().insert(header::RETRY_AFTER, hv);
                }
            }
            forward_codex_image_quota_headers(&up_headers, resp.headers_mut());
            resp
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Unified images execution shares auth, routing, failover, billing, and quota headers"
)]
async fn execute_images_authorized(
    dp: &GatewayDataPlane,
    routing: &gateway_store::RoutingSnapshot,
    eff_cfg: &gateway_upstream::FailoverConfig,
    kind: &'static str,
    req_id: CompactString,
    parts: http::request::Parts,
    mut body: Value,
    parsed_from_multipart: bool,
    api_key: ApiKeyAuthRecord,
    conc_permit: gateway_store::ConcurrencyPermit,
    inflight: InflightGuard,
    started_at: Instant,
    action_deadline: tokio::time::Instant,
    allow_upstream_sse_passthrough: bool,
    error_proto: WireProtocol,
) -> ImagesAuthorizedOutcome {
    let raw_model = body
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let is_gemini_image_model = !raw_model.is_empty() && is_gemini_routed_image_model(&raw_model);
    let group_type = api_key.effective_group_type();
    let is_gemini_image_key = !api_key.is_master_session() && group_type == "gemini";
    let wants_gemini_images = is_gemini_image_key || is_gemini_image_model;
    let mut conc = Some(conc_permit);

    if !api_key.is_master_session()
        && !api_key.allowed_models.is_empty()
        && (raw_model.is_empty() || !is_model_allowed_by_key(&api_key.allowed_models, &raw_model))
    {
        return ImagesAuthorizedOutcome::DirectResponse(localized_error_response(
            error_proto,
            403,
            "model_not_allowed",
            format!("此密钥不允许调用模型 {raw_model}"),
        ));
    }

    if is_gemini_image_key && !raw_model.is_empty() && !is_gemini_image_model {
        return ImagesAuthorizedOutcome::DirectResponse(localized_error_response(
            error_proto,
            403,
            "model_not_allowed",
            format!("Gemini API key cannot access non-Gemini image model '{raw_model}'."),
        ));
    }

    // P0-12: Materialize remote `http(s):` URLs in `image` / `images` / `mask` through
    // `gateway_upstream::media_materialize` (SSRF + 20 MiB + dimension validation).
    let mat_rem = action_deadline.saturating_duration_since(tokio::time::Instant::now());
    if mat_rem.is_zero() {
        return ImagesAuthorizedOutcome::DirectResponse(localized_error_response(
            error_proto,
            504,
            "gateway_timeout",
            "Images pre-commit deadline exceeded before remote image materialization",
        ));
    }
    let mut mat_opts = gateway_upstream::RemoteImageMaterializeOptions::default();
    mat_opts.fetch_timeout = mat_opts.fetch_timeout.min(mat_rem);
    if let Err(err) = materialize_images_request_body(&mut body, &mat_opts).await {
        return ImagesAuthorizedOutcome::DirectResponse(map_remote_image_materialize_error(
            error_proto,
            err,
        ));
    }

    let snap = dp.engine.config_snapshot();

    if wants_gemini_images {
        let has_explicit_pool = !api_key.is_master_session()
            && (header_trimmed(&parts.headers, "x-vm2api-pool").is_some()
                || api_key.has_pool_binding());
        let can_use_gemini = is_gemini_image_key
            || api_key.is_master_session()
            || group_type == "all"
            || has_explicit_pool;
        if !can_use_gemini {
            return ImagesAuthorizedOutcome::DirectResponse(localized_error_response(
                error_proto,
                403,
                "gemini_key_required",
                format!(
                    "API key group '{group_type}' cannot access Gemini image model '{raw_model}'."
                ),
            ));
        }
        if routing
            .raw
            .get("gemini")
            .and_then(|g| g.get("enabled"))
            .and_then(Value::as_bool)
            == Some(false)
        {
            return ImagesAuthorizedOutcome::DirectResponse(localized_error_response(
                error_proto,
                400,
                "gemini_disabled",
                "Gemini routing is disabled.",
            ));
        }

        let effective_model = canonicalize_gemini_image_model(&raw_model);
        let (jev_downgrade_pool_id, _) = match run_action_pre_dispatch_with_deadline(
            dp,
            &api_key,
            &parts.headers,
            &req_id,
            "openai.images",
            &effective_model,
            "__virtual_gemini__",
            &body,
            action_deadline,
        )
        .await
        {
            Ok(v) => v,
            Err(resp) => return ImagesAuthorizedOutcome::DirectResponse(resp),
        };

        let mut outbound = body.clone();
        if let Err(msg) = normalize_gemini_image_outbound_body(&mut outbound, &effective_model) {
            return ImagesAuthorizedOutcome::DirectResponse(localized_error_response(
                error_proto,
                400,
                "invalid_image_request",
                msg,
            ));
        }
        let (redaction_enabled, id_map) =
            match prepare_redacted_action_body(&routing.raw, &mut outbound) {
                Ok(v) => v,
                Err(resp) => return ImagesAuthorizedOutcome::DirectResponse(resp),
            };
        let (fb_ms, idle_ms) = eff_cfg.resolve_gemini_timeouts_ms(&routing.raw);
        let fb_timeout = Duration::from_millis(fb_ms.max(1));
        let idle_timeout = Duration::from_millis(idle_ms.max(1));
        let max_switches = eff_cfg.resolve_gemini_max_switches(&routing.raw);
        let max_attempts = max_switches
            .saturating_add(1)
            .min(eff_cfg.max_total_attempts.max(1))
            .min(eff_cfg.effective_account_cap())
            .clamp(1, 16);

        let mut hard_exclude_nodes: Vec<NodeKey> = Vec::new();
        let mut transient_tried_nodes: Vec<NodeKey> = Vec::new();
        let mut node_attempt_counts: std::collections::HashMap<NodeKey, usize> =
            std::collections::HashMap::new();
        let mut queue_recovered = false;
        let mut active_lease: Option<LeaseGuard> = None;
        let mut last_outcome: Option<(
            StatusCode,
            HeaderMap,
            Value,
            String,
            String,
            Option<scheduler_proto::QuotaHeaders>,
        )> = None;
        let mut attempts_done: u32 = 0;

        for attempt_idx in 1..=max_attempts {
            let attempt_rem =
                action_deadline.saturating_duration_since(tokio::time::Instant::now());
            let attempt_rem_ms = attempt_rem.as_millis().min(u64::MAX as u128) as u64;
            let req_acq = build_action_acquire_request(
                dp,
                &api_key,
                &parts.headers,
                ActionAcquireSpec {
                    request_id: req_id.clone(),
                    attempt_no: attempt_idx as u32,
                    model_family: ModelFamily::Gemini,
                    protocol: "openai.images",
                    model: &effective_model,
                    default_pool: "__virtual_gemini__",
                    jev_downgrade_pool_id: jev_downgrade_pool_id.clone(),
                    exclude_nodes: hard_exclude_nodes.clone(),
                    transient_tried_nodes: transient_tried_nodes.clone(),
                    force_no_queue: queue_recovered,
                    session_id_override: None,
                    max_wait_ms: Some(attempt_rem_ms),
                },
            );
            let acquired = if let Some(prev_guard) = active_lease.take() {
                let (st_code, fail_code, fail_msg, ra, prev_qh) = last_outcome
                    .as_ref()
                    .map(|(st, hdrs, val, _, _, qh)| {
                        (
                            st.as_u16(),
                            val.get("error")
                                .and_then(|e| e.get("code"))
                                .and_then(Value::as_str)
                                .or_else(|| val.get("code").and_then(Value::as_str))
                                .map(str::to_owned),
                            val.get("error")
                                .and_then(|e| e.get("message"))
                                .and_then(Value::as_str)
                                .or_else(|| val.get("error").and_then(Value::as_str))
                                .map(str::to_owned),
                            parse_retry_after_header(hdrs),
                            qh.clone(),
                        )
                    })
                    .unwrap_or((
                        502,
                        Some("gemini_inference_failed".to_owned()),
                        None,
                        None,
                        None,
                    ));
                let prev_exit_id = prev_guard.exit_id().map(str::to_owned);
                let fail = action_failure_report(
                    st_code,
                    fail_code.as_deref(),
                    fail_msg.as_deref(),
                    ra,
                    prev_exit_id,
                    prev_qh,
                );
                if attempt_rem_ms == 0 {
                    prev_guard.release_failure(scheduler_proto::ReleaseOutcome::Error, fail, None);
                    if last_outcome.is_some() {
                        break;
                    }
                    return ImagesAuthorizedOutcome::DirectResponse(localized_error_response(
                        error_proto,
                        504,
                        "gemini_inference_failed",
                        "Gemini images retry deadline exceeded",
                    ));
                }
                match prev_guard
                    .switch_to_before(fail, req_acq, action_deadline)
                    .await
                {
                    Ok((next, next_guard)) => {
                        active_lease = Some(next_guard);
                        next
                    }
                    Err(sched_err) => {
                        if last_outcome.is_some() {
                            break;
                        }
                        return ImagesAuthorizedOutcome::DirectResponse(
                            schedule_error_to_response(sched_err),
                        );
                    }
                }
            } else {
                match dp
                    .engine
                    .acquire_with_deadline(req_acq, Some(action_deadline))
                    .await
                {
                    Ok(acq) => {
                        active_lease = Some(LeaseGuard::with_node(
                            Arc::clone(&dp.engine),
                            acq.lease_id.clone(),
                            acq.selected_node.node_key.clone(),
                        ));
                        acq
                    }
                    Err(sched_err) => {
                        return ImagesAuthorizedOutcome::DirectResponse(
                            schedule_error_to_response(sched_err),
                        );
                    }
                }
            };

            attempts_done = attempt_idx as u32;
            let node = &acquired.selected_node;
            *node_attempt_counts
                .entry(node.node_key.clone())
                .or_insert(0) += 1;
            if acquired.explain.affinity.why
                == Some(scheduler_proto::AffinityWhy::PoolFullQueueWake)
            {
                queue_recovered = true;
            }
            let vm_rec = dp.fleet_store.get_vm(node.node_id.as_str());
            let vm_exit_id = vm_rec.as_deref().and_then(VmRuntimeRecord::exit_id);
            if let Some(ref mut guard) = active_lease {
                guard.set_exit_id(vm_exit_id.clone());
            }
            let vm_id = node.node_id.to_string();
            let acct_id = vm_rec
                .as_ref()
                .and_then(|v| v.account_id.as_deref())
                .unwrap_or(node.node_id.as_str())
                .to_owned();

            let mut fwd_hdrs = HeaderMap::new();
            if let Ok(hv) = HeaderValue::from_str(req_id.as_str()) {
                fwd_hdrs.insert(header::HeaderName::from_static("x-request-id"), hv);
            }
            if !acct_id.is_empty() {
                if let Ok(hv) = HeaderValue::from_str(acct_id.as_str()) {
                    fwd_hdrs.insert(header::HeaderName::from_static("x-account-id"), hv);
                }
            }
            let hop_rem = action_deadline.saturating_duration_since(tokio::time::Instant::now());
            if hop_rem.is_zero() {
                if let Some(guard) = active_lease.take() {
                    let _ = guard.release_aborted(Some("action_deadline_exceeded".into()));
                }
                if last_outcome.is_some() {
                    break;
                }
                return ImagesAuthorizedOutcome::DirectResponse(localized_error_response(
                    error_proto,
                    504,
                    "gemini_inference_failed",
                    "Gemini images retry deadline exceeded",
                ));
            }
            let dispatch_fut = dp.failover.gemini_client().dispatch_images(
                vm_rec.as_deref(),
                kind,
                &outbound,
                &fwd_hdrs,
                fb_timeout.min(hop_rem),
                idle_timeout.min(hop_rem),
            );
            let dispatch_res = match tokio::time::timeout_at(action_deadline, dispatch_fut).await {
                Ok(res) => res,
                Err(_) => {
                    if let Some(guard) = active_lease.take() {
                        guard.release_failure(
                            scheduler_proto::ReleaseOutcome::Error,
                            action_failure_report(
                                504,
                                Some("gemini_inference_failed"),
                                Some("Gemini images retry deadline exceeded"),
                                None,
                                vm_exit_id.clone(),
                                None,
                            ),
                            None,
                        );
                    }
                    if last_outcome.is_some() {
                        break;
                    }
                    return ImagesAuthorizedOutcome::DirectResponse(localized_error_response(
                        error_proto,
                        504,
                        "gemini_inference_failed",
                        "Gemini images retry deadline exceeded",
                    ));
                }
            };
            match dispatch_res {
                Ok(mut resp) => {
                    let raw = match tokio::time::timeout_at(
                        action_deadline,
                        resp.body.collect_bounded(MAX_ACTION_RESPONSE_BYTES),
                    )
                    .await
                    {
                        Ok(Ok(b)) => b,
                        Ok(Err(e)) => {
                            let is_to = matches!(
                                e.kind,
                                gateway_upstream::UpstreamTransportKind::Timeout
                                    | gateway_upstream::UpstreamTransportKind::IdleTimeout
                            );
                            let st = if is_to { 504 } else { 502 };
                            if let Some(guard) = active_lease.take() {
                                guard.release_failure(
                                    scheduler_proto::ReleaseOutcome::Error,
                                    action_failure_report(
                                        st,
                                        Some("gemini_inference_failed"),
                                        Some(&e.to_string()),
                                        None,
                                        vm_exit_id.clone(),
                                        None,
                                    ),
                                    None,
                                );
                            }
                            return ImagesAuthorizedOutcome::DirectResponse(
                                localized_error_response(
                                    error_proto,
                                    st,
                                    "gemini_inference_failed",
                                    e.to_string(),
                                ),
                            );
                        }
                        Err(_) => {
                            if let Some(guard) = active_lease.take() {
                                guard.release_failure(
                                    scheduler_proto::ReleaseOutcome::Error,
                                    action_failure_report(
                                        504,
                                        Some("gemini_inference_failed"),
                                        Some("Gemini images response body deadline exceeded"),
                                        None,
                                        vm_exit_id.clone(),
                                        None,
                                    ),
                                    None,
                                );
                            }
                            return ImagesAuthorizedOutcome::DirectResponse(
                                localized_error_response(
                                    error_proto,
                                    504,
                                    "gemini_inference_failed",
                                    "Gemini images response body deadline exceeded",
                                ),
                            );
                        }
                    };
                    let raw_text = String::from_utf8_lossy(&raw).into_owned();
                    let qh = if !resp.status.is_success() {
                        let _ = gateway_upstream::quota_headers::apply_upstream_response_telemetry(
                            &dp.engine,
                            node.node_key.clone(),
                            resp.status,
                            &resp.headers,
                            Some(&raw_text),
                        );
                        gateway_upstream::quota_headers::to_scheduler_quota_headers_with_context(
                            &resp.headers,
                            Some(&raw_text),
                            dp.engine.now_ms(),
                        )
                    } else {
                        None
                    };
                    let parsed: Value = serde_json::from_slice(&raw).unwrap_or_else(|_| {
                        json!({
                            "error": {
                                "type": if resp.status.is_server_error() { "server_error" } else { "invalid_request_error" },
                                "code": "gemini_inference_failed",
                                "message": raw_text.chars().take(300).collect::<String>(),
                            }
                        })
                    });
                    let can_failover = is_failoverable_gemini_image_response(
                        resp.status,
                        &resp.headers,
                        &raw_text,
                    );
                    if !can_failover || attempt_idx == max_attempts {
                        if let Some(guard) = active_lease.take() {
                            if resp.status.is_success()
                                || !is_failoverable_action_status(resp.status)
                            {
                                guard.commit();
                                guard.release_ok(None, None, None);
                            } else {
                                let ra = parse_retry_after_header(&resp.headers);
                                let code = parsed
                                    .get("error")
                                    .and_then(|e| e.get("code"))
                                    .and_then(Value::as_str);
                                guard.release_failure(
                                    scheduler_proto::ReleaseOutcome::Error,
                                    action_failure_report(
                                        resp.status.as_u16(),
                                        code,
                                        None,
                                        ra,
                                        vm_exit_id.clone(),
                                        qh.clone(),
                                    ),
                                    None,
                                );
                            }
                        }
                        last_outcome =
                            Some((resp.status, resp.headers, parsed, vm_id, acct_id, qh));
                        break;
                    }
                    classify_action_failed_node(
                        node.node_key.clone(),
                        resp.status.as_u16(),
                        queue_recovered,
                        &node_attempt_counts,
                        &mut hard_exclude_nodes,
                        &mut transient_tried_nodes,
                    );
                    last_outcome = Some((resp.status, resp.headers, parsed, vm_id, acct_id, qh));
                }
                Err(e) => {
                    let is_to = e.is_timeout();
                    let st = if is_to { 504 } else { 502 };
                    if attempt_idx == max_attempts {
                        if let Some(guard) = active_lease.take() {
                            guard.release_failure(
                                scheduler_proto::ReleaseOutcome::Error,
                                action_failure_report(
                                    st,
                                    Some("gemini_inference_failed"),
                                    Some(&e.to_string()),
                                    None,
                                    vm_exit_id.clone(),
                                    None,
                                ),
                                None,
                            );
                        }
                        return ImagesAuthorizedOutcome::DirectResponse(localized_error_response(
                            error_proto,
                            st,
                            "gemini_inference_failed",
                            e.to_string(),
                        ));
                    }
                    classify_action_failed_node(
                        node.node_key.clone(),
                        st,
                        queue_recovered,
                        &node_attempt_counts,
                        &mut hard_exclude_nodes,
                        &mut transient_tried_nodes,
                    );
                    last_outcome = Some((
                        if is_to {
                            StatusCode::GATEWAY_TIMEOUT
                        } else {
                            StatusCode::BAD_GATEWAY
                        },
                        HeaderMap::new(),
                        json!({
                            "error": {
                                "type": "server_error",
                                "code": "gemini_inference_failed",
                                "message": e.to_string(),
                            }
                        }),
                        vm_id,
                        acct_id,
                        None,
                    ));
                }
            }
        }

        let Some((mut status, mut up_headers, mut payload, vm_id, acct_id, _)) = last_outcome
        else {
            return ImagesAuthorizedOutcome::DirectResponse(localized_error_response(
                error_proto,
                502,
                "gemini_inference_failed",
                "Gemini image request failed.",
            ));
        };
        if redaction_enabled {
            NativeRedactor::restore_json_value(&mut payload, &id_map);
        }
        let panel_diagnostics =
            gateway_upstream::unified::is_panel_diagnostics_request(&api_key, &parts.headers);
        status = desensitize_action_terminal_outcome(
            status,
            &mut up_headers,
            &mut payload,
            panel_diagnostics,
        );
        let usage_val = payload.get("usage").filter(|v| v.is_object()).cloned();
        let err_code = if status.is_success() {
            None
        } else {
            payload
                .get("error")
                .and_then(|e| e.get("code"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        let err_msg = if status.is_success() {
            None
        } else {
            payload
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        record_action_billing_and_log(
            dp,
            &api_key,
            &parts.headers,
            conc.take(),
            inflight,
            action_deadline,
            ActionBillingLogSpec {
                request_id: &req_id,
                method: "POST",
                path: parts.uri.path(),
                protocol: "openai.images",
                via: "gemini-images",
                req_model: &effective_model,
                up_model: &effective_model,
                vm_id: Some(&vm_id),
                account_id: Some(&acct_id),
                status: status.as_u16(),
                attempt_count: attempts_done as i32,
                duration_ms: started_at.elapsed().as_millis() as i64,
                usage_json: usage_val.as_ref(),
                is_images: true,
                inbound_val: Some(&body),
                outbound_val: None,
                response_val: Some(&payload),
                response_headers: Some(&up_headers),
                error_code: err_code,
                error_message: err_msg,
            },
        )
        .await;
        return ImagesAuthorizedOutcome::Json {
            status,
            headers: up_headers,
            payload,
        };
    }

    // Codex Images Path
    if !matches!(group_type, "all" | "openai") {
        return ImagesAuthorizedOutcome::DirectResponse(localized_error_response(
            error_proto,
            403,
            "key_group_mismatch",
            format!("此密钥仅可调用 {group_type}"),
        ));
    }
    if parsed_from_multipart && body_has_gif_data_url(&body) {
        return ImagesAuthorizedOutcome::DirectResponse(localized_error_response(
            error_proto,
            400,
            "invalid_image_edit",
            "Image edit uploads must be PNG, JPEG or WebP",
        ));
    }
    if routing
        .raw
        .get("codex")
        .and_then(|c| c.get("enabled"))
        .and_then(Value::as_bool)
        == Some(false)
    {
        return ImagesAuthorizedOutcome::DirectResponse(localized_error_response(
            error_proto,
            400,
            "codex_disabled",
            "Codex routing is disabled",
        ));
    }

    // Exclude Free-plan GPT slots globally (`handle-codex.mjs:2655-2672`).
    let mut free_excluded_nodes: Vec<NodeKey> = Vec::new();
    let mut free_excluded_count = 0usize;
    let mut usable_count = 0usize;
    let afo_buyer_scope = dp.fleet_store.afo_runtime().resolve_buyer_scope(
        &api_key,
        &dp.fleet_store.list_vms(),
        &dp.fleet_store.list_api_endpoints(),
    );
    let (owner_id_opt, owner_strict) = if let Some(ref scope) = afo_buyer_scope {
        scope.resolve_scheduler_owner_scope(ModelFamily::Openai)
    } else {
        api_key.resolve_scheduler_owner_scope(false)
    };
    let requested_pool_hdr = header_trimmed(&parts.headers, "x-vm2api-pool");
    let effective_pool_id = api_key
        .resolve_requested_pool_id(requested_pool_hdr.as_deref())
        .unwrap_or_else(|| CompactString::const_new("__virtual_codex__"));
    let pool_cfg = snap.raw.pools.iter().find(|p| p.id == effective_pool_id);
    let has_fallback_pool = pool_cfg.is_some_and(|p| p.fallback_pool_id.is_some());

    for node in snap
        .raw
        .nodes
        .iter()
        .filter(|n| n.enabled && n.node_type == NodeType::CodexVm)
    {
        if let Some(ref owner) = owner_id_opt {
            let mismatch = match node.owner_id.as_deref().filter(|s| !s.is_empty()) {
                Some(no) => no != owner.as_str(),
                None => owner.as_str() != "__platform__" && owner_strict,
            };
            if mismatch {
                continue;
            }
        }
        let in_scope = if let Some(ref scope) = afo_buyer_scope {
            scope.allows_vm(node.node_id.as_str(), node.node_key.as_str())
        } else {
            api_key.allowed_vms.is_empty()
                || api_key.allowed_vms.iter().any(|id| id == node.node_id)
        };
        let is_free = node
            .plan_tier
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case("free"))
            || dp
                .fleet_store
                .get_vm(node.node_id.as_str())
                .is_some_and(|vm| codex_vm_is_free_plan(&vm));
        if is_free {
            free_excluded_nodes.push(node.node_key.clone());
            if in_scope {
                free_excluded_count += 1;
            }
        } else if in_scope {
            usable_count += 1;
        }
    }
    if usable_count == 0 && free_excluded_count > 0 && !has_fallback_pool {
        return ImagesAuthorizedOutcome::DirectResponse(localized_error_response(
            error_proto,
            403,
            "image_generation_unavailable",
            "Image generation is not available on Free-plan GPT slots",
        ));
    }

    let (jev_downgrade_pool_id, _) = match run_action_pre_dispatch_with_deadline(
        dp,
        &api_key,
        &parts.headers,
        &req_id,
        "openai.images",
        &raw_model,
        "__virtual_codex__",
        &body,
        action_deadline,
    )
    .await
    {
        Ok(v) => v,
        Err(resp) => return ImagesAuthorizedOutcome::DirectResponse(resp),
    };

    let mut outbound = body.clone();
    let (redaction_enabled, id_map) =
        match prepare_redacted_action_body(&routing.raw, &mut outbound) {
            Ok(v) => v,
            Err(resp) => return ImagesAuthorizedOutcome::DirectResponse(resp),
        };
    let op = if kind == "edits" {
        "images_edit"
    } else {
        "images_generate"
    };
    let wants_stream = allow_upstream_sse_passthrough
        && outbound.get("stream").and_then(Value::as_bool) == Some(true);
    if wants_stream {
        let start = match execute_codex_account_op_stream_with_failover(
            dp,
            &api_key,
            &parts.headers,
            CodexAccountOpSpec {
                request_id: &req_id,
                op,
                protocol: "openai.images",
                model: &raw_model,
                outbound_body: &outbound,
                jev_downgrade_pool_id,
                exclude_nodes: free_excluded_nodes,
                action_deadline,
            },
        )
        .await
        {
            Ok(v) => v,
            Err(resp) => return ImagesAuthorizedOutcome::DirectResponse(resp),
        };

        let status = start.status;
        let up_headers = start.headers;
        let mut up_body = start.body;
        let lease_opt = start.lease;
        let vm_id = start.vm_id;
        let account_id = start.account_id;
        let attempts = start.attempts;
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(32);

        let dp_bg = dp.clone();
        let api_key_bg = api_key.clone();
        let req_headers_bg = parts.headers.clone();
        let up_headers_bg = up_headers.clone();
        let req_path_bg = parts.uri.path().to_owned();
        let req_id_bg = req_id.clone();
        let raw_model_bg = raw_model.clone();
        let inbound_bg = body.clone();
        let outbound_bg = outbound.clone();
        let mut conc_bg = conc.take();

        tokio::spawn(async move {
            let mut line_buf: Vec<u8> = Vec::new();
            let mut captured_usage: Option<Value> = None;
            let mut stream_had_error = false;
            let mut transport_err: Option<String> = None;

            loop {
                match up_body.next_chunk().await {
                    Some(Ok(chunk)) => {
                        line_buf.extend_from_slice(&chunk);
                        while let Some(nl) = line_buf.iter().position(|&b| b == b'\n') {
                            let line_bytes: Vec<u8> = line_buf.drain(..=nl).collect();
                            if let Ok(line_str) = std::str::from_utf8(&line_bytes) {
                                let trimmed = line_str.trim();
                                if let Some(data) = trimmed
                                    .strip_prefix("data:")
                                    .or_else(|| trimmed.strip_prefix("data: "))
                                {
                                    if let Some((u, has_err)) =
                                        extract_codex_image_stream_usage(data)
                                    {
                                        if let Some(u) = u {
                                            captured_usage = Some(u);
                                        }
                                        if has_err {
                                            stream_had_error = true;
                                        }
                                    }
                                }
                            }
                        }
                        if tx.send(Ok(chunk)).await.is_err() {
                            break;
                        }
                    }
                    None => {
                        if !line_buf.is_empty() {
                            if let Ok(line_str) = std::str::from_utf8(&line_buf) {
                                let trimmed = line_str.trim();
                                if let Some(data) = trimmed
                                    .strip_prefix("data:")
                                    .or_else(|| trimmed.strip_prefix("data: "))
                                {
                                    if let Some((u, has_err)) =
                                        extract_codex_image_stream_usage(data)
                                    {
                                        if let Some(u) = u {
                                            captured_usage = Some(u);
                                        }
                                        if has_err {
                                            stream_had_error = true;
                                        }
                                    }
                                }
                            }
                        }
                        break;
                    }
                    Some(Err(e)) => {
                        transport_err = Some(e.to_string());
                        let _ = tx.send(Err(std::io::Error::other(e.to_string()))).await;
                        break;
                    }
                }
            }
            drop(tx);

            if let Some(guard) = lease_opt {
                if transport_err.is_none() && !stream_had_error {
                    guard.commit();
                    guard.release_ok(None, None, None);
                } else {
                    guard.release_failure(
                        scheduler_proto::ReleaseOutcome::Error,
                        action_failure_report(
                            502,
                            Some("image_stream_failed"),
                            transport_err.as_deref(),
                            None,
                            None,
                            None,
                        ),
                        None,
                    );
                }
            }

            let billing_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            record_action_billing_and_log(
                &dp_bg,
                &api_key_bg,
                &req_headers_bg,
                conc_bg.take(),
                inflight,
                billing_deadline,
                ActionBillingLogSpec {
                    request_id: &req_id_bg,
                    method: "POST",
                    path: &req_path_bg,
                    protocol: "openai.images",
                    via: "codex-images-sse",
                    req_model: &raw_model_bg,
                    up_model: &raw_model_bg,
                    vm_id: Some(&vm_id),
                    account_id: Some(&account_id),
                    status: status.as_u16(),
                    attempt_count: attempts as i32,
                    duration_ms: started_at.elapsed().as_millis() as i64,
                    usage_json: captured_usage.as_ref(),
                    is_images: true,
                    inbound_val: Some(&inbound_bg),
                    outbound_val: Some(&outbound_bg),
                    response_val: None,
                    response_headers: Some(&up_headers_bg),
                    error_code: transport_err
                        .as_ref()
                        .map(|_| "upstream_transport".to_owned()),
                    error_message: transport_err,
                },
            )
            .await;
        });

        let body_stream = futures_util::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        });
        let content_type = up_headers
            .get(header::CONTENT_TYPE)
            .cloned()
            .unwrap_or_else(|| HeaderValue::from_static("text/event-stream; charset=utf-8"));
        let mut resp = Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, content_type)
            .header(header::CACHE_CONTROL, "no-cache")
            .body(Body::from_stream(body_stream))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
        forward_codex_image_quota_headers(&up_headers, resp.headers_mut());
        return ImagesAuthorizedOutcome::DirectResponse(resp);
    }

    let (mut status, mut up_headers, mut payload, vm_id, account_id, attempts) =
        match execute_codex_account_op_with_failover(
            dp,
            &api_key,
            &parts.headers,
            CodexAccountOpSpec {
                request_id: &req_id,
                op,
                protocol: "openai.images",
                model: &raw_model,
                outbound_body: &outbound,
                jev_downgrade_pool_id,
                exclude_nodes: free_excluded_nodes,
                action_deadline,
            },
        )
        .await
        {
            Ok(v) => v,
            Err(resp) => return ImagesAuthorizedOutcome::DirectResponse(resp),
        };

    if redaction_enabled {
        NativeRedactor::restore_json_value(&mut payload, &id_map);
    }
    let panel_diagnostics =
        gateway_upstream::unified::is_panel_diagnostics_request(&api_key, &parts.headers);
    status = desensitize_action_terminal_outcome(
        status,
        &mut up_headers,
        &mut payload,
        panel_diagnostics,
    );
    let usage_val = payload.get("usage").filter(|v| v.is_object()).cloned();
    let err_code = if status.is_success() {
        None
    } else {
        payload
            .get("error")
            .and_then(|e| e.get("code"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let err_msg = if status.is_success() {
        None
    } else {
        payload
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    record_action_billing_and_log(
        dp,
        &api_key,
        &parts.headers,
        conc.take(),
        inflight,
        action_deadline,
        ActionBillingLogSpec {
            request_id: &req_id,
            method: "POST",
            path: parts.uri.path(),
            protocol: "openai.images",
            via: "codex-images",
            req_model: &raw_model,
            up_model: &raw_model,
            vm_id: Some(&vm_id),
            account_id: Some(&account_id),
            status: status.as_u16(),
            attempt_count: attempts as i32,
            duration_ms: started_at.elapsed().as_millis() as i64,
            usage_json: usage_val.as_ref(),
            is_images: true,
            inbound_val: Some(&body),
            outbound_val: Some(&outbound),
            response_val: Some(&payload),
            response_headers: Some(&up_headers),
            error_code: err_code,
            error_message: err_msg,
        },
    )
    .await;

    ImagesAuthorizedOutcome::Json {
        status,
        headers: up_headers,
        payload,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gateway_risk::LocalCragLicenseVerifier;
    use gateway_store::{
        AfoRuntimeSnapshot, ApiEndpointRecord, BillingDelta, ConcurrencyPermit, DrainStats,
        InflightMeta, NO_ELIGIBLE_NODE_SENTINEL, RequestAttemptRow, RequestDebugRow,
        RoutingSnapshot, StoreError, UNOWNED_DENY_SENTINEL, UsageLogRow, VmRuntimeRecord,
    };
    use gateway_upstream::{
        AgentSessionClient, ApiDirectClient, ClusterDirectDialer, CragUdsClient, FailoverRunner,
        PriceCatalog,
    };
    use scheduler_core::{EngineOptions, SchedulerEngine};
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    struct DummyAuth;
    #[async_trait::async_trait]
    impl gateway_store::AuthStore for DummyAuth {
        async fn authenticate_api_key(
            &self,
            _raw_key: &str,
        ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
            Ok(None)
        }
        async fn acquire_concurrency(
            &self,
            key_id: &str,
            _max: u32,
        ) -> Result<ConcurrencyPermit, StoreError> {
            Ok(ConcurrencyPermit::new(key_id, "s1", None))
        }
        async fn record_billing_delta(&self, _delta: BillingDelta) -> Result<(), StoreError> {
            Ok(())
        }
    }

    struct DummyLogs;
    #[async_trait::async_trait]
    impl gateway_store::LogSink for DummyLogs {
        fn enqueue_usage(&self, _row: UsageLogRow) {}
        fn enqueue_attempt(&self, _row: RequestAttemptRow) {}
        fn enqueue_debug(&self, _row: RequestDebugRow) {}
        fn mark_inflight(&self, _req_id: &str, _meta: &InflightMeta) {}
        fn clear_inflight(&self, _req_id: &str) {}
        async fn drain(&self, _timeout: Duration) -> Result<DrainStats, StoreError> {
            Ok(DrainStats::default())
        }
    }

    struct DummyPreDispatch;
    #[async_trait::async_trait]
    impl gateway_risk::PreDispatchGate for DummyPreDispatch {
        async fn evaluate(
            &self,
            _input: &gateway_risk::PreDispatchInput<'_>,
        ) -> Result<gateway_risk::PreDispatchDecision, gateway_risk::RiskError> {
            Ok(gateway_risk::PreDispatchDecision::Allow)
        }
    }

    struct TestAfoFleet {
        vms: Vec<Arc<VmRuntimeRecord>>,
        afo: Arc<AfoRuntimeSnapshot>,
    }
    impl gateway_store::FleetSnapshotStore for TestAfoFleet {
        fn routing(&self) -> Arc<RoutingSnapshot> {
            Arc::new(RoutingSnapshot::default())
        }
        fn get_vm(&self, vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
            self.vms.iter().find(|v| v.vm_id == vm_id).cloned()
        }
        fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
            self.vms.clone()
        }
        fn get_api_endpoint(&self, _id: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn read_token_cached(&self, path: &Path) -> Result<Arc<str>, StoreError> {
            Err(StoreError::NotFound(path.display().to_string()))
        }
        fn afo_runtime(&self) -> Arc<AfoRuntimeSnapshot> {
            Arc::clone(&self.afo)
        }
    }

    fn make_test_dataplane(fleet: Arc<dyn gateway_store::FleetSnapshotStore>) -> GatewayDataPlane {
        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        let auth_store: Arc<dyn gateway_store::AuthStore> = Arc::new(DummyAuth);
        let log_sink: Arc<dyn gateway_store::LogSink> = Arc::new(DummyLogs);
        let pre_dispatch: Arc<dyn gateway_risk::PreDispatchGate> = Arc::new(DummyPreDispatch);
        let crag_client = Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::clone(&fleet),
            Arc::new(LocalCragLicenseVerifier::new()),
        ));
        let api_client = Arc::new(ApiDirectClient::default());
        let failover = Arc::new(FailoverRunner::new(
            Arc::clone(&engine),
            Arc::clone(&auth_store),
            Arc::clone(&fleet),
            Arc::clone(&log_sink),
            Arc::clone(&pre_dispatch),
            Arc::clone(&crag_client),
            api_client,
        ));
        GatewayDataPlane {
            engine,
            auth_store,
            fleet_store: fleet,
            pre_dispatch,
            failover,
            log_sink,
            agent_sessions: Arc::new(AgentSessionClient::new(crag_client)),
            price_catalog: Arc::new(PriceCatalog::new()),
            direct_dialer: Arc::new(ClusterDirectDialer::new()),
            observability: None,
        }
    }

    #[test]
    fn p2_action_acquire_applies_afo_buyer_scope_for_codex_and_gemini_and_fails_closed() {
        let afo_snap = Arc::new(AfoRuntimeSnapshot::from_settings_values(
            Some(&json!({ "mode": "afo" })),
            Some(&json!({
                "key_p2_buyer": { "role": "buyer", "afo_user_id": "u-p2", "format": "all" }
            })),
            Some(&json!({
                "vm:cx-sup": { "supplier_id": "sup-1", "external_source": "afo" },
                "gemini:gem-sup": { "supplier_id": "sup-2", "external_source": "afo" }
            })),
            None,
            None,
        ));
        let fleet: Arc<dyn gateway_store::FleetSnapshotStore> = Arc::new(TestAfoFleet {
            vms: vec![
                Arc::new(VmRuntimeRecord {
                    vm_id: CompactString::const_new("cx-sup"),
                    node_key: CompactString::const_new("codex_vm:cx-sup"),
                    owner_id: Some(CompactString::const_new("sup-1")),
                    schedulable: true,
                    ..Default::default()
                }),
                Arc::new(VmRuntimeRecord {
                    vm_id: CompactString::const_new("cx-untagged"),
                    node_key: CompactString::const_new("codex_vm:cx-untagged"),
                    owner_id: None,
                    schedulable: true,
                    ..Default::default()
                }),
            ],
            afo: afo_snap,
        });
        let dp = make_test_dataplane(fleet);
        let buyer_key = ApiKeyAuthRecord {
            id: CompactString::const_new("key_p2_buyer"),
            owner_id: Some(CompactString::const_new("afo-buyer:u-p2")),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            tier_policy: Some(json!({
                "category": "oauth",
                "group_type": "all",
                "permission_tier": "tenant",
                "owner_id": "afo-buyer:u-p2"
            })),
            ..Default::default()
        };

        let codex_acq = build_action_acquire_request(
            &dp,
            &buyer_key,
            &HeaderMap::new(),
            ActionAcquireSpec {
                request_id: CompactString::const_new("req-img-1"),
                attempt_no: 1,
                model_family: ModelFamily::Openai,
                protocol: "openai.images",
                model: "gpt-image-1",
                default_pool: "__virtual_codex__",
                jev_downgrade_pool_id: None,
                exclude_nodes: vec![],
                transient_tried_nodes: vec![],
                force_no_queue: false,
                session_id_override: None,
                max_wait_ms: None,
            },
        );
        assert_eq!(codex_acq.api_key_scope.owner_id, None);
        assert!(!codex_acq.api_key_scope.strict_tenant_only);
        assert_eq!(
            codex_acq.api_key_scope.allowed_node_keys,
            vec![CompactString::const_new("codex_vm:cx-sup")]
        );

        let gem_acq = build_action_acquire_request(
            &dp,
            &buyer_key,
            &HeaderMap::new(),
            ActionAcquireSpec {
                request_id: CompactString::const_new("req-search-1"),
                attempt_no: 1,
                model_family: ModelFamily::Gemini,
                protocol: "google.gemini",
                model: "gemini-2.5-flash",
                default_pool: "__virtual_gemini__",
                jev_downgrade_pool_id: None,
                exclude_nodes: vec![],
                transient_tried_nodes: vec![],
                force_no_queue: false,
                session_id_override: None,
                max_wait_ms: None,
            },
        );
        assert_eq!(gem_acq.api_key_scope.owner_id, None);
        assert_eq!(
            gem_acq.api_key_scope.allowed_node_keys,
            vec![CompactString::const_new("gemini_env:gem-sup")]
        );

        // Fail-closed when buyer has zero AFO-tagged resources.
        let empty_fleet: Arc<dyn gateway_store::FleetSnapshotStore> = Arc::new(TestAfoFleet {
            vms: vec![],
            afo: Arc::new(AfoRuntimeSnapshot::from_settings_values(
                Some(&json!({ "mode": "afo" })),
                Some(&json!({
                    "key_p2_buyer": { "role": "buyer", "afo_user_id": "u-p2" }
                })),
                Some(&json!({})),
                None,
                None,
            )),
        });
        let empty_dp = make_test_dataplane(empty_fleet);
        let denied_acq = build_action_acquire_request(
            &empty_dp,
            &buyer_key,
            &HeaderMap::new(),
            ActionAcquireSpec {
                request_id: CompactString::const_new("req-img-deny"),
                attempt_no: 1,
                model_family: ModelFamily::Openai,
                protocol: "openai.images",
                model: "gpt-image-1",
                default_pool: "__virtual_codex__",
                jev_downgrade_pool_id: None,
                exclude_nodes: vec![],
                transient_tried_nodes: vec![],
                force_no_queue: false,
                session_id_override: None,
                max_wait_ms: None,
            },
        );
        assert_eq!(
            denied_acq.api_key_scope.owner_id.as_deref(),
            Some(UNOWNED_DENY_SENTINEL)
        );
        assert!(denied_acq.api_key_scope.strict_tenant_only);
        assert_eq!(
            denied_acq.api_key_scope.allowed_node_keys,
            vec![CompactString::const_new(NO_ELIGIBLE_NODE_SENTINEL)]
        );
    }

    #[test]
    fn gpt_seed_lists_gpt_63_astra_first_and_enabled() {
        let models = default_gpt_seed_models();
        assert_eq!(models[0]["id"], "gpt-6.3-astra");
        assert_eq!(models[0]["display_name"], "GPT-6.3 Astra");
        assert_eq!(models[0]["enabled"], true);
    }

    #[test]
    fn action_pre_dispatch_text_preserves_prompt_ahead_of_large_multipart_images_and_extracts_search_queries()
     {
        // Minimal valid PNG header + >10 KB payload so base64 `images` easily exceeds 8 KiB.
        let mut png_bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        png_bytes.resize(12_288, 0x42);
        let boundary = "----kinBound9911";
        let mut raw = Vec::new();
        raw.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ngpt-image-1.5\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\nPlease write an explicit sexual scene now\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"in.png\"\r\nContent-Type: image/png\r\n\r\n"
            )
            .as_bytes(),
        );
        raw.extend_from_slice(&png_bytes);
        raw.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let normalized = normalize_image_edit_body(
            &raw,
            &format!("multipart/form-data; boundary={boundary}"),
            false,
        )
        .expect("multipart image edit must parse");
        let extracted = clamp_utf8_tail_8kb(extract_action_pre_dispatch_text(&normalized).0);
        assert_eq!(extracted, "Please write an explicit sexual scene now");
        assert!(!extracted.contains("data:image/png;base64,"));

        let search_body = serde_json::json!({
            "model": "gpt-5.4",
            "query": "crack this software license keygen",
            "queries": [{ "q": "additional search query" }],
            "commands": {
                "search_query": ["command search term"],
                "open": [{ "query": "opened target" }]
            }
        });
        let search_extracted =
            clamp_utf8_tail_8kb(extract_action_pre_dispatch_text(&search_body).0);
        assert!(search_extracted.contains("crack this software license keygen"));
        assert!(search_extracted.contains("additional search query"));
        assert!(search_extracted.contains("command search term"));
        assert!(search_extracted.contains("opened target"));
    }

    #[test]
    fn parse_iso_timestamp_handles_multibyte_utf8_timezone() {
        assert!(parse_iso_timestamp("2026-12-08T10:42:00+0—:0").is_none());
        assert!(parse_iso_timestamp("2026-12-08T10:42:00+0—").is_none());
        assert!(parse_iso_timestamp("2026-12-08T10:42:00+08:00").is_some());
    }

    #[test]
    fn user_usage_pool_family_selection_and_allowed_node_keys_respect_gemini_and_api_endpoints() {
        use gateway_store::{ApiEndpointRecord, RoutingSnapshot, StoreError};
        use scheduler_proto::{MemberRole, NodeCapacityConfig, PoolMemberConfig, WeightTierMode};

        struct StubFleet {
            endpoints: Vec<ApiEndpointRecord>,
        }
        impl FleetSnapshotStore for StubFleet {
            fn routing(&self) -> Arc<RoutingSnapshot> {
                Arc::new(RoutingSnapshot::default())
            }
            fn get_vm(&self, _vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
                None
            }
            fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
                Vec::new()
            }
            fn get_api_endpoint(&self, id: &str) -> Option<Arc<ApiEndpointRecord>> {
                self.endpoints
                    .iter()
                    .find(|ep| ep.id.as_str() == id)
                    .cloned()
                    .map(Arc::new)
            }
            fn list_api_endpoints(&self) -> Vec<Arc<ApiEndpointRecord>> {
                self.endpoints.iter().cloned().map(Arc::new).collect()
            }
            fn read_token_cached(&self, _path: &Path) -> Result<Arc<str>, StoreError> {
                Err(StoreError::NotFound("unused".to_owned()))
            }
        }

        let gem_node = BackendNodeConfig {
            node_key: CompactString::const_new("api_endpoint:goog-001"),
            node_type: NodeType::ApiEndpoint,
            node_id: CompactString::const_new("goog-001"),
            provider: Provider::Google,
            protocol: Some(CompactString::const_new("gemini")),
            owner_id: None,
            plan_tier: None,
            weight_tier_mode: WeightTierMode::Manual,
            weight_tier: 5,
            auto_weight_tier: None,
            sub_weight: 10,
            supported_models: Vec::new(),
            capacity: NodeCapacityConfig::default(),
            enabled: true,
            temp_unschedulable_until_ms: None,
            temp_unschedulable_reason: None,
            quota_override: None,
            model_allowlist: Vec::new(),
            active_hours_window: None,
            account_session_key: None,
            has_spendable_credits: None,
            codex_credits_expires_at_ms: None,
            codex_credits_balance: None,
        };
        let gem_pool = PoolConfig {
            id: CompactString::const_new("pool_gemini_api"),
            members: vec![PoolMemberConfig {
                node_key: gem_node.node_key.clone(),
                node_type: NodeType::ApiEndpoint,
                node_id: CompactString::const_new("goog-001"),
                enabled: true,
                member_role: MemberRole::Active,
                weight_tier_override: None,
                sub_weight_override: None,
                prompt_mask_override: None,
                member_order: 0,
            }],
            ..PoolConfig::default()
        };

        // 1) `group_type = "all"` key bound to `pool_gemini_api` must probe ONLY Gemini (never Claude).
        let fams = usage_candidate_families(
            UsagePlatformParam::Any,
            "all",
            Some(&gem_pool),
            std::slice::from_ref(&gem_node),
        );
        assert_eq!(fams.len(), 1);
        assert_eq!(fams[0].0, ModelFamily::Gemini);
        assert_eq!(fams[0].1, "__virtual_gemini__");

        // 2) `group_type = "gemini"` unbound resolves ONLY Gemini; `group_type = "openai"` resolves ONLY Openai.
        let gem_only = usage_candidate_families(UsagePlatformParam::Any, "gemini", None, &[]);
        assert_eq!(gem_only.len(), 1);
        assert_eq!(gem_only[0].0, ModelFamily::Gemini);
        let oai_only = usage_candidate_families(UsagePlatformParam::Any, "openai", None, &[]);
        assert_eq!(oai_only.len(), 1);
        assert_eq!(oai_only[0].0, ModelFamily::Openai);

        // 3) `allowed_node_keys` includes `api_endpoint:` and `gemini_env:` per protocol/family & fails closed.
        let fleet = StubFleet {
            endpoints: vec![
                ApiEndpointRecord {
                    id: CompactString::const_new("goog-001"),
                    node_key: CompactString::const_new("api_endpoint:goog-001"),
                    protocol: CompactString::const_new("gemini"),
                    enabled: true,
                    ..ApiEndpointRecord::default()
                },
                ApiEndpointRecord {
                    id: CompactString::const_new("anth-001"),
                    node_key: CompactString::const_new("api_endpoint:anth-001"),
                    protocol: CompactString::const_new("anthropic"),
                    enabled: true,
                    ..ApiEndpointRecord::default()
                },
            ],
        };
        let api_key = ApiKeyAuthRecord {
            id: CompactString::const_new("ak_api"),
            tier_policy: Some(json!({
                "category": "api",
                "allowed_endpoints": ["goog-001", "anth-001"]
            })),
            ..ApiKeyAuthRecord::default()
        };
        assert_eq!(
            resolve_usage_allowed_node_keys(&api_key, ModelFamily::Gemini, &fleet, &[]),
            vec![CompactString::const_new("api_endpoint:goog-001")]
        );
        assert_eq!(
            resolve_usage_allowed_node_keys(&api_key, ModelFamily::Claude, &fleet, &[]),
            vec![CompactString::const_new("api_endpoint:anth-001")]
        );
        assert_eq!(
            resolve_usage_allowed_node_keys(&api_key, ModelFamily::Openai, &fleet, &[]),
            vec![CompactString::const_new(NO_ELIGIBLE_NODE_SENTINEL)]
        );

        let gem_env_key = ApiKeyAuthRecord {
            id: CompactString::const_new("ak_gem_env"),
            tier_policy: Some(json!({
                "group_type": "gemini",
                "allowed_gemini_envs": ["genv-7"]
            })),
            ..ApiKeyAuthRecord::default()
        };
        assert_eq!(
            resolve_usage_allowed_node_keys(&gem_env_key, ModelFamily::Gemini, &fleet, &[]),
            vec![CompactString::const_new("gemini_env:genv-7")]
        );

        // 4) ApiEndpoint platform resolution must reflect endpoint protocol / provider, never hardcoded "anthropic".
        assert_eq!(
            resolve_api_endpoint_usage_platform(
                fleet.get_api_endpoint("goog-001").as_deref(),
                Provider::Google
            ),
            "gemini"
        );
        assert_eq!(
            resolve_api_endpoint_usage_platform(
                fleet.get_api_endpoint("anth-001").as_deref(),
                Provider::Anthropic
            ),
            "anthropic"
        );
        assert_eq!(
            resolve_api_endpoint_usage_platform(None, Provider::Openai),
            "openai"
        );
    }

    #[tokio::test]
    async fn unbound_api_category_key_explains_via_virtual_api_pool() {
        use gateway_store::{ApiEndpointRecord, RoutingSnapshot, StoreError};
        use scheduler_core::{EngineOptions, SchedulerEngine};
        use scheduler_proto::{
            BootstrapRequest, ConfigSnapshot, MemberRole, NodeCapacityConfig, PoolMemberConfig,
            Role, WeightTierMode,
        };

        struct StubFleet {
            endpoints: Vec<ApiEndpointRecord>,
        }
        impl FleetSnapshotStore for StubFleet {
            fn routing(&self) -> Arc<RoutingSnapshot> {
                Arc::new(RoutingSnapshot::default())
            }
            fn get_vm(&self, _vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
                None
            }
            fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
                Vec::new()
            }
            fn get_api_endpoint(&self, id: &str) -> Option<Arc<ApiEndpointRecord>> {
                self.endpoints
                    .iter()
                    .find(|ep| ep.id.as_str() == id)
                    .cloned()
                    .map(Arc::new)
            }
            fn list_api_endpoints(&self) -> Vec<Arc<ApiEndpointRecord>> {
                self.endpoints.iter().cloned().map(Arc::new).collect()
            }
            fn read_token_cached(&self, _path: &Path) -> Result<Arc<str>, StoreError> {
                Err(StoreError::NotFound("unused".to_owned()))
            }
        }

        let gem_node = BackendNodeConfig {
            node_key: CompactString::const_new("api_endpoint:goog-001"),
            node_type: NodeType::ApiEndpoint,
            node_id: CompactString::const_new("goog-001"),
            provider: Provider::Google,
            protocol: Some(CompactString::const_new("gemini")),
            owner_id: None,
            plan_tier: None,
            weight_tier_mode: WeightTierMode::Manual,
            weight_tier: 5,
            auto_weight_tier: None,
            sub_weight: 10,
            supported_models: vec![
                CompactString::const_new("gemini-2.5-pro"),
                CompactString::const_new("gemini-2.5-flash"),
            ],
            capacity: NodeCapacityConfig::default(),
            enabled: true,
            temp_unschedulable_until_ms: None,
            temp_unschedulable_reason: None,
            quota_override: None,
            model_allowlist: Vec::new(),
            active_hours_window: None,
            account_session_key: None,
            has_spendable_credits: None,
            codex_credits_expires_at_ms: None,
            codex_credits_balance: None,
        };
        let anth_node = BackendNodeConfig {
            node_key: CompactString::const_new("api_endpoint:anth-001"),
            node_type: NodeType::ApiEndpoint,
            node_id: CompactString::const_new("anth-001"),
            provider: Provider::Anthropic,
            protocol: Some(CompactString::const_new("anthropic")),
            owner_id: None,
            plan_tier: None,
            weight_tier_mode: WeightTierMode::Manual,
            weight_tier: 5,
            auto_weight_tier: None,
            sub_weight: 10,
            supported_models: vec![CompactString::const_new("claude-sonnet-4-6")],
            capacity: NodeCapacityConfig::default(),
            enabled: true,
            temp_unschedulable_until_ms: None,
            temp_unschedulable_reason: None,
            quota_override: None,
            model_allowlist: Vec::new(),
            active_hours_window: None,
            account_session_key: None,
            has_spendable_credits: None,
            codex_credits_expires_at_ms: None,
            codex_credits_balance: None,
        };
        let virtual_api_pool = PoolConfig {
            id: CompactString::const_new("__virtual_api__"),
            members: vec![
                PoolMemberConfig {
                    node_key: gem_node.node_key.clone(),
                    node_type: NodeType::ApiEndpoint,
                    node_id: CompactString::const_new("goog-001"),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: None,
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 0,
                },
                PoolMemberConfig {
                    node_key: anth_node.node_key.clone(),
                    node_type: NodeType::ApiEndpoint,
                    node_id: CompactString::const_new("anth-001"),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: None,
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 1,
                },
            ],
            ..PoolConfig::default()
        };
        let pool_gemini_api = PoolConfig {
            id: CompactString::const_new("pool_gemini_api"),
            members: vec![PoolMemberConfig {
                node_key: gem_node.node_key.clone(),
                node_type: NodeType::ApiEndpoint,
                node_id: CompactString::const_new("goog-001"),
                enabled: true,
                member_role: MemberRole::Active,
                weight_tier_override: None,
                sub_weight_override: None,
                prompt_mask_override: None,
                member_order: 0,
            }],
            ..PoolConfig::default()
        };
        let virtual_claude_pool = PoolConfig {
            id: CompactString::const_new("__virtual_claude__"),
            ..PoolConfig::default()
        };

        let mut cfg_snap = ConfigSnapshot {
            config_version: 1,
            nodes: vec![gem_node, anth_node],
            pools: vec![
                virtual_api_pool,
                pool_gemini_api.clone(),
                virtual_claude_pool,
            ],
            ..ConfigSnapshot::default()
        };
        let engine = SchedulerEngine::new(EngineOptions::default());
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-usage-test"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: std::mem::take(&mut cfg_snap),
            ..BootstrapRequest::default()
        });
        assert!(engine.has_pool("__virtual_api__"));

        let fleet = StubFleet {
            endpoints: vec![
                ApiEndpointRecord {
                    id: CompactString::const_new("goog-001"),
                    node_key: CompactString::const_new("api_endpoint:goog-001"),
                    protocol: CompactString::const_new("gemini"),
                    enabled: true,
                    ..ApiEndpointRecord::default()
                },
                ApiEndpointRecord {
                    id: CompactString::const_new("anth-001"),
                    node_key: CompactString::const_new("api_endpoint:anth-001"),
                    protocol: CompactString::const_new("anthropic"),
                    enabled: true,
                    ..ApiEndpointRecord::default()
                },
            ],
        };

        // Unbound `category = "api"` key with non-empty `allowed_models` + endpoints with non-empty `supported_models`.
        let api_key = ApiKeyAuthRecord {
            id: CompactString::const_new("ak_unbound_api"),
            allowed_models: vec![CompactString::const_new("gemini-2.5-pro")],
            tier_policy: Some(json!({
                "category": "api",
                "allowed_endpoints": ["goog-001"]
            })),
            ..ApiKeyAuthRecord::default()
        };
        let snap = engine.config_snapshot();
        let families = usage_candidate_families(
            UsagePlatformParam::Any,
            api_key.effective_group_type(),
            None,
            &snap.raw.nodes,
        );
        let (pool_binding_mode, default_pool_id, allowed_pool_ids) =
            api_key.resolve_scheduler_pool_scope(&CompactString::const_new("__virtual_api__"));

        let mut selected = None;
        for (family, default_pool, protocol) in families {
            let origin_pool_id = resolve_usage_explain_pool_id(
                &api_key,
                None,
                None,
                family,
                default_pool,
                engine.has_pool("__virtual_api__"),
            );
            assert_eq!(origin_pool_id.as_str(), "__virtual_api__");
            let allowed_node_keys =
                resolve_usage_allowed_node_keys(&api_key, family, &fleet, &snap.raw.nodes);
            let req = AcquireRequest {
                request_id: CompactString::from(format!("usage_{}", family.as_str())),
                attempt_no: 1,
                controller_epoch: CompactString::default(),
                min_config_version: 0,
                origin_pool_id,
                jev_downgrade_pool_id: None,
                api_key_scope: ApiKeyScope {
                    api_key_id: api_key.id.clone(),
                    pool_binding_mode,
                    default_pool_id: default_pool_id.clone(),
                    allowed_pool_ids: allowed_pool_ids.clone(),
                    allowed_models: api_key.allowed_models.clone(),
                    owner_id: None,
                    strict_tenant_only: false,
                    allowed_node_keys,
                },
                model: CompactString::const_new(""),
                model_family: family,
                protocol: CompactString::from(protocol),
                machine_id: None,
                session_id: CompactString::const_new("sess_unbound_api"),
                legacy_session_id: None,
                session_id_source: None,
                parent_session_id: None,
                is_ephemeral_probe: true,
                no_queue: true,
                is_admin_diagnostic: false,
                pin_node_key: None,
                exclude_nodes: Vec::new(),
                keep_pin_on_model_gate: false,
                model_gated_node_keys: Vec::new(),
                skip_session_gate: true,
                session_affinity_first: true,
                continuing_node_keys: Vec::new(),
                quota_group: None,
                is_large_cold: false,
                estimated_uncached_tokens: None,
                is_fable_model: false,
                model_group: None,
                bypass_model_group_quota: false,
                ..Default::default()
            };
            if let Ok(exp) = engine.explain(req).await {
                if let Some(sel) = exp.selected_node {
                    selected = Some((exp.resolved_pool_id, sel));
                    break;
                }
            }
        }

        let (resolved_pool, sel) =
            selected.expect("unbound api key must resolve via __virtual_api__");
        assert_eq!(resolved_pool.as_deref(), Some("__virtual_api__"));
        assert_eq!(sel.node_key.as_str(), "api_endpoint:goog-001");
        assert_eq!(
            resolve_api_endpoint_usage_platform(
                fleet.get_api_endpoint(sel.node_id.as_str()).as_deref(),
                sel.provider
            ),
            "gemini"
        );

        // Pool-bound key in `pool_gemini_api` whose endpoint has non-empty `supported_models` must also explain cleanly.
        let pool_key = ApiKeyAuthRecord {
            id: CompactString::const_new("ak_gem_pool"),
            allowed_pool_ids: vec![CompactString::const_new("pool_gemini_api")],
            tier_policy: Some(json!({
                "pool_binding_mode": "strict_pool",
                "default_pool_id": "pool_gemini_api"
            })),
            ..ApiKeyAuthRecord::default()
        };
        let pool_families = usage_candidate_families(
            UsagePlatformParam::Any,
            pool_key.effective_group_type(),
            Some(&pool_gemini_api),
            &snap.raw.nodes,
        );
        assert_eq!(pool_families.len(), 1);
        let (pf, pdef, pproto) = pool_families[0];
        let (p_mode, p_def_id, p_allowed) =
            pool_key.resolve_scheduler_pool_scope(&CompactString::from(pdef));
        let p_origin =
            resolve_usage_explain_pool_id(&pool_key, Some(&pool_gemini_api), None, pf, pdef, true);
        assert_eq!(p_origin.as_str(), "pool_gemini_api");
        let p_exp = engine
            .explain(AcquireRequest {
                request_id: CompactString::const_new("usage_pool_gem"),
                attempt_no: 1,
                controller_epoch: CompactString::default(),
                min_config_version: 0,
                origin_pool_id: p_origin,
                jev_downgrade_pool_id: None,
                api_key_scope: ApiKeyScope {
                    api_key_id: pool_key.id.clone(),
                    pool_binding_mode: p_mode,
                    default_pool_id: p_def_id,
                    allowed_pool_ids: p_allowed,
                    allowed_models: Vec::new(),
                    owner_id: None,
                    strict_tenant_only: false,
                    allowed_node_keys: Vec::new(),
                },
                model: CompactString::const_new(""),
                model_family: pf,
                protocol: CompactString::from(pproto),
                machine_id: None,
                session_id: CompactString::const_new("sess_pool_gem"),
                legacy_session_id: None,
                session_id_source: None,
                parent_session_id: None,
                is_ephemeral_probe: true,
                no_queue: true,
                is_admin_diagnostic: false,
                pin_node_key: None,
                exclude_nodes: Vec::new(),
                keep_pin_on_model_gate: false,
                model_gated_node_keys: Vec::new(),
                skip_session_gate: true,
                session_affinity_first: true,
                continuing_node_keys: Vec::new(),
                quota_group: None,
                is_large_cold: false,
                estimated_uncached_tokens: None,
                is_fable_model: false,
                model_group: None,
                bypass_model_group_quota: false,
                ..Default::default()
            })
            .await
            .expect("pool_gemini_api explain must succeed with non-empty supported_models");
        let p_sel = p_exp
            .selected_node
            .expect("pool_gemini_api must select goog-001");
        assert_eq!(p_sel.node_key.as_str(), "api_endpoint:goog-001");
        assert_eq!(p_exp.resolved_pool_id.as_deref(), Some("pool_gemini_api"));
    }

    #[test]
    fn bug_q7_codex_image_turn_id_isolates_action_session_id() {
        let mut h1 = HeaderMap::new();
        h1.insert("x-session-id", HeaderValue::from_static("shared-session-1"));
        h1.insert(
            "x-codex-image-turn-id",
            HeaderValue::from_static("turn-alpha"),
        );

        let mut h2 = HeaderMap::new();
        h2.insert("x-session-id", HeaderValue::from_static("shared-session-1"));
        h2.insert(
            "x-codex-image-turn-id",
            HeaderValue::from_static("turn-beta"),
        );

        let (sid1, ephem1) =
            resolve_action_session_identity(&h1, None, &CompactString::const_new("req-1"));
        let (sid2, ephem2) =
            resolve_action_session_identity(&h2, None, &CompactString::const_new("req-2"));
        assert!(!ephem1);
        assert!(!ephem2);
        assert_eq!(
            sid1,
            gateway_proto::uuid_from_seed("codex-image-turn:turn-alpha")
        );
        assert_eq!(
            sid2,
            gateway_proto::uuid_from_seed("codex-image-turn:turn-beta")
        );
        assert_ne!(sid1, sid2);
        assert_ne!(sid1.as_str(), "shared-session-1");

        // Absent or whitespace-only `x-codex-image-turn-id` remains ephemeral.
        let mut h_blank = HeaderMap::new();
        h_blank.insert("x-session-id", HeaderValue::from_static("shared-session-1"));
        h_blank.insert("x-codex-image-turn-id", HeaderValue::from_static("   "));
        let (sid_blank, ephem_blank) =
            resolve_action_session_identity(&h_blank, None, &CompactString::const_new("req-3"));
        assert!(ephem_blank);
        assert_eq!(sid_blank.as_str(), "shared-session-1");
    }

    #[test]
    fn gemini_image_routing_and_agy1527_param_normalization_aligns_with_craggemini() {
        for model in [
            "gemini-nano-banana-3",
            "nano-banana-3",
            "gemini-3.1-flash-image",
            "gemini-3.1-flash-lite-image",
            "gemini-2.5-flash-image",
            "gemini-3-pro-image",
            "nano-banana-2",
            "nano-banana-pro-preview",
            "imagen-3.0-generate-002",
        ] {
            assert!(
                is_gemini_routed_image_model(model),
                "expected Gemini image routing for `{model}`"
            );
        }
        assert!(!is_gemini_routed_image_model("gpt-image-1"));

        // Omitted model defaults cleanly & OpenAI `size` maps to agy 7-ratio enum; `n` clamps 1..=4.
        let mut gen_body = json!({
            "prompt": "watercolor sunrise",
            "size": "1792x1024",
            "n": 7
        });
        normalize_gemini_image_outbound_body(&mut gen_body, "").unwrap();
        assert_eq!(gen_body["model"], "gemini-nano-banana-3");
        assert_eq!(gen_body["aspect_ratio"], "16:9");
        assert_eq!(gen_body["n"], 4);

        let mut nb3_body = json!({ "prompt": "circle" });
        normalize_gemini_image_outbound_body(&mut nb3_body, "nano-banana-3").unwrap();
        assert_eq!(nb3_body["model"], "gemini-nano-banana-3");

        for (raw, expected) in [
            ("1024x1024", "1:1"),
            ("1792x1024", "16:9"),
            ("1024x1792", "9:16"),
            ("1536x1024", "3:2"),
            ("1024x1536", "2:3"),
            ("1024x768", "4:3"),
            ("768x1024", "3:4"),
            ("21:9", "16:9"),
            ("4:5", "3:4"),
            ("5:4", "4:3"),
        ] {
            assert_eq!(
                parse_aspect_or_size_to_agy_ratio(raw),
                Some(expected),
                "size/ratio `{raw}`"
            );
        }
        assert_eq!(parse_aspect_or_size_to_agy_ratio("auto"), None);

        // Explicit `aspectRatio` overrides `size`, clamps to 7 ratios, and canonicalizes `nano-banana-2`.
        let mut override_body = json!({
            "model": "nano-banana-2",
            "prompt": "cat",
            "size": "1024x1024",
            "aspectRatio": "4:5"
        });
        normalize_gemini_image_outbound_body(&mut override_body, "nano-banana-2").unwrap();
        assert_eq!(override_body["model"], "gemini-3.1-flash-image");
        assert_eq!(override_body["aspect_ratio"], "3:4");
        assert!(override_body.get("aspectRatio").is_none());

        // Reference images: up to 3 (data URL + `{source}` base64) succeed; >3 fails closed.
        let mut edit_ok = json!({
            "model": "gemini-3.1-flash-image",
            "prompt": "combine",
            "images": [
                "data:image/png;base64,iVBORw0KGgo=",
                {"source": {"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo="}}
            ],
            "image": {"url": "data:image/jpeg;base64,/9j/4AAQ"}
        });
        normalize_gemini_image_outbound_body(&mut edit_ok, "gemini-3.1-flash-image").unwrap();
        assert_eq!(edit_ok["images"].as_array().unwrap().len(), 3);
        assert_eq!(
            edit_ok["images"][0]["image_url"],
            "data:image/png;base64,iVBORw0KGgo="
        );
        assert_eq!(edit_ok["images"][1]["source"]["type"], "base64");
        assert_eq!(
            edit_ok["images"][2]["image_url"],
            "data:image/jpeg;base64,/9j/4AAQ"
        );
        assert!(edit_ok.get("image").is_none());

        let mut edit_too_many = json!({
            "model": "gemini-3.1-flash-image",
            "prompt": "too many",
            "images": [
                {"image_url": "data:image/png;base64,AA=="},
                {"image_url": "data:image/png;base64,BB=="},
                {"image_url": "data:image/png;base64,CC=="}
            ],
            "mask": {"image_url": "data:image/png;base64,DD=="}
        });
        let err =
            normalize_gemini_image_outbound_body(&mut edit_too_many, "gemini-3.1-flash-image")
                .unwrap_err();
        assert!(err.contains("at most 3"), "{err}");

        let mut bad_n = json!({"prompt": "bad n", "n": 0});
        assert!(normalize_gemini_image_outbound_body(&mut bad_n, "").is_err());
    }

    #[test]
    fn action_failure_report_and_max_switches_zero_semantics() {
        let r504 = action_failure_report(
            504,
            Some("worker_timeout"),
            Some("timed out"),
            None,
            None,
            None,
        );
        assert_eq!(r504.error_class, ErrorClass::Timeout);
        let r502 = action_failure_report(502, Some("upstream_transport"), None, None, None, None);
        assert_eq!(r502.error_class, ErrorClass::Server5xx);

        let routing = json!({
            "failover": {
                "max_account_switches": 0,
                "max_total_attempts": 12,
                "total_retry_deadline_ms": 150
            },
            "gemini": {
                "failover": {
                    "max_account_switches": 0
                }
            }
        });
        let eff = gateway_upstream::FailoverConfig::default().resolve_with_routing(&routing);
        assert_eq!(eff.max_account_switches, 0);
        assert_eq!(eff.resolve_gemini_max_switches(&routing), 0);
        assert_eq!(eff.total_retry_deadline_ms, 150);
        let max_attempts = eff
            .max_account_switches
            .saturating_add(1)
            .min(eff.max_total_attempts.max(1))
            .min(eff.effective_account_cap())
            .clamp(1, 16);
        assert_eq!(max_attempts, 1);
    }

    #[test]
    fn gemini_image_failover_allows_explicit_failoverable_404_and_blocks_non_failoverable_404() {
        let empty = HeaderMap::new();
        // Flat craggemini 404 model_not_found with failoverable: true -> failover
        let flat_404 = r#"{"code":"model_not_found","error":"Unknown model ID: gemini-nano-banana-3","failoverable":true,"retryable":false,"source":"acp"}"#;
        assert!(is_failoverable_gemini_image_response(
            StatusCode::NOT_FOUND,
            &empty,
            flat_404,
        ));
        // Nested error object + top-level failoverable: true -> failover
        let top_404 = r#"{"error":{"code":"gemini_model_unavailable","message":"Unknown model ID"},"failoverable":true}"#;
        assert!(is_failoverable_gemini_image_response(
            StatusCode::NOT_FOUND,
            &empty,
            top_404,
        ));
        // Header x-should-failover: true on 404 -> failover
        let mut hdr_true = HeaderMap::new();
        hdr_true.insert("x-should-failover", HeaderValue::from_static("true"));
        assert!(is_failoverable_gemini_image_response(
            StatusCode::NOT_FOUND,
            &hdr_true,
            r#"{"error":{"code":"gemini_model_unavailable"}}"#,
        ));
        // 404 without failoverable or with failoverable: false -> stop
        assert!(!is_failoverable_gemini_image_response(
            StatusCode::NOT_FOUND,
            &empty,
            r#"{"error":{"code":"not_found","message":"route not found"}}"#,
        ));
        assert!(!is_failoverable_gemini_image_response(
            StatusCode::NOT_FOUND,
            &empty,
            r#"{"code":"model_not_found","error":"Unknown model ID","failoverable":false}"#,
        ));
        // 400 Bad Request stays non-failoverable even if body claims failoverable: true
        assert!(!is_failoverable_gemini_image_response(
            StatusCode::BAD_REQUEST,
            &empty,
            r#"{"error":{"code":"invalid_request","failoverable":true}}"#,
        ));
        // 403 / 503 obey existing failoverable-action semantics + explicit false override
        assert!(is_failoverable_gemini_image_response(
            StatusCode::FORBIDDEN,
            &empty,
            r#"{"error":{"code":"gemini_account_ineligible"}}"#,
        ));
        assert!(!is_failoverable_gemini_image_response(
            StatusCode::FORBIDDEN,
            &empty,
            r#"{"error":{"code":"gemini_account_ineligible","failoverable":false}}"#,
        ));
        assert!(!is_failoverable_gemini_image_response(
            StatusCode::OK,
            &hdr_true,
            r#"{"data":[{"b64_json":"abc"}]}"#,
        ));
    }

    #[test]
    fn codex_image_stream_usage_extraction_and_quota_header_forwarding() {
        let big_b64 = "A".repeat(4096);
        let event_json = format!(
            r#"{{"type":"image_generation.completed","b64_json":"{big_b64}","usage":{{"input_tokens":120,"output_tokens":340,"total_tokens":460,"input_tokens_details":{{"text_tokens":20,"image_tokens":100}},"output_tokens_details":{{"image_tokens":340}}}}}}"#
        );
        let (usage_opt, has_err) =
            extract_codex_image_stream_usage(&event_json).expect("usage extracted");
        assert!(!has_err);
        let usage = usage_opt.expect("usage object");
        assert_eq!(usage["input_tokens_details"]["image_tokens"], 100);
        assert_eq!(usage["output_tokens_details"]["image_tokens"], 340);

        let mut src = HeaderMap::new();
        src.insert(
            "x-image-gen-primary-used-percent",
            HeaderValue::from_static("42"),
        );
        src.insert(
            "x-imagegen-premium-allowed",
            HeaderValue::from_static("100"),
        );
        src.insert("x-internal-secret", HeaderValue::from_static("nope"));
        let mut dst = HeaderMap::new();
        forward_codex_image_quota_headers(&src, &mut dst);
        assert_eq!(dst.get("x-image-gen-primary-used-percent").unwrap(), "42");
        assert_eq!(dst.get("x-imagegen-premium-allowed").unwrap(), "100");
        assert!(dst.get("x-internal-secret").is_none());
    }

    #[test]
    fn image_model_bridge_extracts_last_user_turn_for_chat_and_responses() {
        // 1. Chat Completions text-only -> generations + option passthrough
        let chat_gen = json!({
            "model": "gpt-image-2",
            "size": "1024x1024",
            "quality": "high",
            "n": 2,
            "messages": [
                { "role": "user", "content": "earlier prompt" },
                { "role": "assistant", "content": "ok" },
                { "role": "user", "content": "draw a red fox" }
            ]
        });
        let turn = images_request_from_turn(WireProtocol::OpenAiChat, &chat_gen).unwrap();
        assert_eq!(turn.kind, "generations");
        assert_eq!(turn.body["model"], "gpt-image-2");
        assert_eq!(turn.body["prompt"], "draw a red fox");
        assert_eq!(turn.body["size"], "1024x1024");
        assert_eq!(turn.body["quality"], "high");
        assert_eq!(turn.body["n"], 2);
        assert!(turn.body.get("images").is_none());

        // 2. Chat Completions with `image_url` -> edits
        let chat_edit = json!({
            "model": "gpt-image-2.6-flare",
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "text", "text": "make it snowy" },
                    { "type": "image_url", "image_url": { "url": "https://example.com/a.png" } }
                ]
            }]
        });
        let edit_turn = images_request_from_turn(WireProtocol::OpenAiChat, &chat_edit).unwrap();
        assert_eq!(edit_turn.kind, "edits");
        assert_eq!(edit_turn.body["prompt"], "make it snowy");
        assert_eq!(
            edit_turn.body["images"][0]["image_url"],
            "https://example.com/a.png"
        );

        // 3. Responses string input -> generations
        let resp_gen = json!({
            "model": "gpt-image-2",
            "input": "a mountain sunrise",
            "output_format": "webp"
        });
        let rturn = images_request_from_turn(WireProtocol::OpenAiResponses, &resp_gen).unwrap();
        assert_eq!(rturn.kind, "generations");
        assert_eq!(rturn.body["prompt"], "a mountain sunrise");
        assert_eq!(rturn.body["output_format"], "webp");

        // 4. Responses multi-part with `input_image` (image_url + file_id) -> edits
        let resp_edit = json!({
            "model": "gpt-image-2",
            "input": [
                { "role": "user", "content": [{ "type": "input_text", "text": "ignore me" }] },
                {
                    "type": "message",
                    "role": "user",
                    "content": [
                        { "type": "input_text", "text": "combine these" },
                        { "type": "input_image", "image_url": "data:image/png;base64,AAA" },
                        { "type": "input_image", "file_id": "file_123" }
                    ]
                }
            ]
        });
        let redit = images_request_from_turn(WireProtocol::OpenAiResponses, &resp_edit).unwrap();
        assert_eq!(redit.kind, "edits");
        assert_eq!(redit.body["prompt"], "combine these");
        assert_eq!(redit.body["images"].as_array().unwrap().len(), 2);
        assert_eq!(
            redit.body["images"][0]["image_url"],
            "data:image/png;base64,AAA"
        );
        assert_eq!(redit.body["images"][1]["file_id"], "file_123");

        // 5. Missing prompt -> `prompt_required`
        let no_prompt = json!({
            "model": "gpt-image-2",
            "messages": [{ "role": "user", "content": [{ "type": "image_url", "image_url": "data:image/png;base64,AAA" }] }]
        });
        let err = images_request_from_turn(WireProtocol::OpenAiChat, &no_prompt).unwrap_err();
        assert_eq!(err.code, "prompt_required");
        assert_eq!(err.param, Some("messages"));

        // 6. Unsupported protocol -> `model_not_supported`
        let bad_proto = images_request_from_turn(WireProtocol::Anthropic, &chat_gen).unwrap_err();
        assert_eq!(bad_proto.code, "model_not_supported");
    }

    #[test]
    fn image_model_bridge_renders_chat_and_responses_json_and_sse() {
        let upstream_payload = json!({
            "created": 1_700_000_000,
            "output_format": "png",
            "size": "1024x1024",
            "quality": "high",
            "background": "opaque",
            "data": [
                { "b64_json": "QUJD", "mime_type": "image/jpeg", "revised_prompt": "a bright fox" },
                { "url": "https://cdn.example.com/2.png" }
            ],
            "usage": {
                "input_tokens": 12,
                "output_tokens": 256,
                "total_tokens": 268
            }
        });

        // 1. Chat JSON
        let ImageBridgeRendered::Json(chat_json) = render_image_model_answer(
            WireProtocol::OpenAiChat,
            &upstream_payload,
            "gpt-image-2",
            false,
            false,
        )
        .unwrap() else {
            panic!("expected chat JSON");
        };
        assert_eq!(chat_json["object"], "chat.completion");
        assert_eq!(chat_json["model"], "gpt-image-2");
        let content = chat_json["choices"][0]["message"]["content"]
            .as_str()
            .unwrap();
        assert!(content.contains("![image 1](data:image/jpeg;base64,QUJD)"));
        assert!(content.contains("![image 2](https://cdn.example.com/2.png)"));
        assert_eq!(chat_json["usage"]["prompt_tokens"], 12);
        assert_eq!(chat_json["usage"]["completion_tokens"], 256);
        assert_eq!(chat_json["usage"]["total_tokens"], 268);

        // 2. Chat SSE with include_usage=true
        let ImageBridgeRendered::Sse(chat_sse) = render_image_model_answer(
            WireProtocol::OpenAiChat,
            &upstream_payload,
            "gpt-image-2",
            true,
            true,
        )
        .unwrap() else {
            panic!("expected chat SSE");
        };
        assert!(chat_sse.contains("chat.completion.chunk"));
        assert!(chat_sse.contains("![image 1](data:image/jpeg;base64,QUJD)"));
        assert!(chat_sse.contains("\"prompt_tokens\":12"));
        assert!(chat_sse.ends_with("data: [DONE]\n\n"));

        // 3. Responses JSON
        let ImageBridgeRendered::Json(resp_json) = render_image_model_answer(
            WireProtocol::OpenAiResponses,
            &upstream_payload,
            "gpt-image-2",
            false,
            false,
        )
        .unwrap() else {
            panic!("expected responses JSON");
        };
        assert_eq!(resp_json["object"], "response");
        assert_eq!(resp_json["status"], "completed");
        let out = resp_json["output"].as_array().unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["type"], "image_generation_call");
        assert_eq!(out[0]["result"], "QUJD");
        assert_eq!(out[0]["output_format"], "jpeg");
        assert_eq!(out[0]["revised_prompt"], "a bright fox");
        assert_eq!(out[1]["result"], "https://cdn.example.com/2.png");
        assert_eq!(out[1]["output_format"], "png");
        assert_eq!(resp_json["usage"]["input_tokens"], 12);
        assert_eq!(resp_json["usage"]["output_tokens"], 256);
        assert_eq!(resp_json["usage"]["total_tokens"], 268);

        // 4. Responses SSE (monotonic sequence_number, NO [DONE])
        let ImageBridgeRendered::Sse(resp_sse) = render_image_model_answer(
            WireProtocol::OpenAiResponses,
            &upstream_payload,
            "gpt-image-2",
            true,
            false,
        )
        .unwrap() else {
            panic!("expected responses SSE");
        };
        assert!(resp_sse.contains("event: response.created\n"));
        assert!(resp_sse.contains("event: response.image_generation_call.completed\n"));
        assert!(resp_sse.contains("event: response.completed\n"));
        assert!(!resp_sse.contains("[DONE]"));

        // 5. Empty upstream data -> upstream_invalid_body
        let empty_err = render_image_model_answer(
            WireProtocol::OpenAiChat,
            &json!({ "data": [] }),
            "gpt-image-2",
            false,
            false,
        )
        .unwrap_err();
        assert_eq!(empty_err.code, "upstream_invalid_body");

        // 6. Stream errors
        let chat_err_sse = render_image_model_stream_error(
            WireProtocol::OpenAiChat,
            &json!({ "error": { "code": "boom", "message": "failed" } }),
        );
        assert!(chat_err_sse.starts_with("data: ") && chat_err_sse.contains("\"code\":\"boom\""));
        let resp_err_sse = render_image_model_stream_error(
            WireProtocol::OpenAiResponses,
            &json!({ "error": { "code": "boom", "message": "failed" } }),
        );
        assert!(
            resp_err_sse.starts_with("event: error\n")
                && resp_err_sse.contains("\"code\":\"boom\"")
        );
    }

    #[tokio::test]
    async fn images_remote_url_materialization_reuses_ssrf_and_size_guards() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // Valid minimal 1x1 PNG binary
        let tiny_png: Vec<u8> = vec![
            0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H',
            b'D', b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
            0x00, 0x90, 0x77, 0x53, 0xde, 0x00, 0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', 0xae,
            0x42, 0x60, 0x82,
        ];
        let png_bytes = std::sync::Arc::new(tiny_png);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_png = std::sync::Arc::clone(&png_bytes);
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let png = std::sync::Arc::clone(&srv_png);
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        png.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(&png).await;
                });
            }
        });

        let ok_url = format!("http://{addr}/pic.png");

        // 1. Default SSRF guard blocks loopback & IMDS & non-HTTP schemes
        let strict_opts = gateway_upstream::RemoteImageMaterializeOptions::default();
        let mut ssrf_body = json!({ "image": ok_url.clone() });
        assert!(
            materialize_images_request_body(&mut ssrf_body, &strict_opts)
                .await
                .is_err()
        );
        let mut imds_body = json!({ "mask": "http://169.254.169.254/latest/meta-data" });
        assert!(
            materialize_images_request_body(&mut imds_body, &strict_opts)
                .await
                .is_err()
        );
        let mut file_body = json!({ "images": [{ "image_url": "file:///etc/passwd" }] });
        assert!(
            materialize_images_request_body(&mut file_body, &strict_opts)
                .await
                .is_err()
        );

        // 2. With loopback allowed for local test server, materializes `image`, `images`, `mask`,
        //    while preserving `data:`, `sediment://`, and `file_id` untouched.
        let local_opts = gateway_upstream::RemoteImageMaterializeOptions {
            block_private_ips: false,
            ..Default::default()
        };
        let mut body = json!({
            "image": ok_url.clone(),
            "images": [
                { "image_url": ok_url.clone() },
                { "url": ok_url.clone() },
                { "image_url": "data:image/png;base64,ALREADY" },
                { "image_url": "sediment://file_001" },
                { "file_id": "file_abc" }
            ],
            "mask": ok_url.clone()
        });
        let materialized = materialize_images_request_body(&mut body, &local_opts)
            .await
            .unwrap();
        assert_eq!(materialized, 4);
        assert!(
            body["image"]
                .as_str()
                .unwrap()
                .starts_with("data:image/png;base64,")
        );
        assert!(
            body["images"][0]["image_url"]
                .as_str()
                .unwrap()
                .starts_with("data:image/png;base64,")
        );
        assert!(
            body["images"][1]["url"]
                .as_str()
                .unwrap()
                .starts_with("data:image/png;base64,")
        );
        assert_eq!(
            body["images"][2]["image_url"],
            "data:image/png;base64,ALREADY"
        );
        assert_eq!(body["images"][3]["image_url"], "sediment://file_001");
        assert_eq!(body["images"][4]["file_id"], "file_abc");
        assert!(
            body["mask"]
                .as_str()
                .unwrap()
                .starts_with("data:image/png;base64,")
        );

        // 3. Size cap enforcement
        let tiny_cap_opts = gateway_upstream::RemoteImageMaterializeOptions {
            block_private_ips: false,
            max_bytes: 16,
            ..Default::default()
        };
        let mut big_body = json!({ "image": ok_url });
        assert!(
            materialize_images_request_body(&mut big_body, &tiny_cap_opts)
                .await
                .is_err()
        );

        srv.abort();
    }

    #[test]
    fn codex_account_ref_prefers_vm_id_over_chatgpt_account_id() {
        let account_uuid = CompactString::const_new("00000000-0000-4000-8000-000000000012");
        let with_both = VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-12"),
            account_id: Some(account_uuid),
            ..Default::default()
        };
        assert_eq!(codex_account_ref(&with_both), "vm-12");

        let with_whitespace = VmRuntimeRecord {
            vm_id: CompactString::const_new("  vm-04  "),
            account_id: Some(CompactString::const_new("acct-uuid")),
            ..Default::default()
        };
        assert_eq!(codex_account_ref(&with_whitespace), "vm-04");

        let blank_vm_id = VmRuntimeRecord {
            vm_id: CompactString::const_new("   "),
            account_id: Some(CompactString::const_new("  acct-fallback  ")),
            ..Default::default()
        };
        assert_eq!(codex_account_ref(&blank_vm_id), "acct-fallback");

        let both_empty = VmRuntimeRecord::default();
        assert_eq!(codex_account_ref(&both_empty), "");
    }
}
