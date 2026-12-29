//! Pure-Rust Base64, IANA TZif midnight math, cursor codecs, and `/v1/me/{quota,usage}` routes.

use crate::proxy::{
    GatewayDataPlane, GatewayHttpState, GatewayRateLimiter, current_time_ms,
    extract_api_key_token_with_uri, localized_error_response,
};
use axum::Json;
use axum::http::header::{self, HeaderValue};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use gateway_ir::WireProtocol;
use gateway_store::{
    ApiKeyAuthRecord, KeyRecentCursor, KeyUsagePeriodSpec, QuotaCheckVerdict, WINDOW_1D_MS,
    WINDOW_5H_MS, WINDOW_7D_MS, check_api_key_quota,
};
use gateway_upstream::{format_utc_rfc3339_ms, round8 as round_money};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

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
pub(super) fn parse_iso_timestamp(raw: &str) -> Option<(i64, u64)> {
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

pub(super) fn parse_query_params(query: Option<&str>) -> HashMap<String, String> {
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

pub(crate) fn percent_decode(input: &str) -> String {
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

    let operation = match uri.path() {
        "/v1/me/quota" | "/api/usage/token" => crate::proxy::KeyOperation::SelfQuota,
        "/v1/me/usage" => crate::proxy::KeyOperation::SelfUsage,
        _ => crate::proxy::KeyOperation::Other,
    };
    if !crate::proxy::authorize_key_operation(&api_key, operation) {
        return Err(crate::proxy::image_forbidden());
    }
    if api_key.key_mode == gateway_store::KeyMode::ImageOnly
        && headers.contains_key("x-vm2api-pool")
    {
        return Err(super::ImageRouteError::InvalidHeader.into_response());
    }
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

/// New API expresses one USD as 500,000 units. Never substitute the owner's
/// balance or a rolling window for a key without a lifetime USD limit.
fn token_usage(rec: &ApiKeyAuthRecord) -> Response {
    let units = |usd: f64| (usd.max(0.0) * 500_000.0).round() as u64;
    let granted = rec.quota_limit.map(units);
    let used = units(rec.quota_used);
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({
            "code": true,
            "message": "ok",
            "data": {
                "object": "token_usage",
                "total_granted": granted,
                "total_used": used,
                "total_available": granted.map(|limit| limit.saturating_sub(used)),
                "unlimited_quota": granted.is_none(),
            }
        })),
    )
        .into_response()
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
    if uri.path() == "/api/usage/token" {
        return token_usage(&rec);
    }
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
