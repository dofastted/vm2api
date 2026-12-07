use compact_str::CompactString;
use gateway_proto::ProtoError;
use gateway_risk::RiskError;
use gateway_store::StoreError;
use scheduler_proto::{ErrorClass, ScheduleError};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum GatewayError {
    #[error("scheduler error: {0}")]
    Schedule(#[from] ScheduleError),
    #[error("store error: {0}")]
    Store(#[from] StoreError),
    #[error("risk gate error: {0}")]
    Risk(#[from] RiskError),
    #[error("protocol error: {0}")]
    Proto(#[from] ProtoError),
    #[error("blocked by pre-dispatch ({http_status} {code}): {message}")]
    Blocked {
        http_status: u16,
        code: CompactString,
        message: String,
    },
    #[error("upstream transport error: {0}")]
    Upstream(String),
    #[error("not implemented: {0}")]
    NotImplemented(&'static str),
}

impl GatewayError {
    pub fn http_status(&self) -> u16 {
        match self {
            Self::Schedule(e) => e.http_status_code(),
            Self::Store(_) => 503,
            Self::Risk(_) => 500,
            Self::Proto(_) => 400,
            Self::Blocked { http_status, .. } => *http_status,
            Self::Upstream(_) => 502,
            Self::NotImplemented(_) => 501,
        }
    }

    pub fn is_blocked(&self) -> bool {
        matches!(self, Self::Blocked { .. })
    }

    pub fn error_class(&self) -> ErrorClass {
        match self {
            Self::Proto(_) | Self::Blocked { .. } => ErrorClass::Client4xx,
            Self::Upstream(msg) => {
                let lower = msg.to_ascii_lowercase();
                if msg.starts_with("Timeout:")
                    || msg.starts_with("IdleTimeout:")
                    || lower.contains("timeout")
                    || lower.contains("timed out")
                    || lower.contains("deadline")
                {
                    ErrorClass::Timeout
                } else {
                    ErrorClass::Transport
                }
            }
            Self::Schedule(_) | Self::Store(_) | Self::Risk(_) | Self::NotImplemented(_) => {
                ErrorClass::Transport
            }
        }
    }
}

/// Low-level transport/stream error kind from an upstream hop (`CragUdsClient` or `ApiDirectClient`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UpstreamTransportKind {
    Connect,
    Timeout,
    IdleTimeout,
    Tls,
    Proxy,
    StreamReset,
    InvalidResponse,
    Protocol,
}

impl UpstreamTransportKind {
    pub fn as_error_class(self) -> ErrorClass {
        match self {
            Self::Timeout | Self::IdleTimeout => ErrorClass::Timeout,
            Self::Connect
            | Self::Tls
            | Self::Proxy
            | Self::StreamReset
            | Self::InvalidResponse
            | Self::Protocol => ErrorClass::Transport,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::Connect => "upstream_connect_error",
            Self::Timeout => "upstream_timeout",
            Self::IdleTimeout => "upstream_stream_idle_timeout",
            Self::Tls => "upstream_tls_error",
            Self::Proxy => "proxy_transport_failure",
            Self::StreamReset => "upstream_stream_reset",
            Self::InvalidResponse => "upstream_invalid_response",
            Self::Protocol => "upstream_protocol_error",
        }
    }
}

/// Structured transport error produced by `CragUdsClient` or `ApiDirectClient`.
#[derive(Debug, Error)]
#[error("{kind:?}: {message}")]
pub struct UpstreamStreamError {
    pub kind: UpstreamTransportKind,
    pub message: String,
}

impl UpstreamStreamError {
    pub fn new(kind: UpstreamTransportKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    pub fn error_class(&self) -> ErrorClass {
        self.kind.as_error_class()
    }
}

impl From<UpstreamStreamError> for GatewayError {
    fn from(err: UpstreamStreamError) -> Self {
        Self::Upstream(err.to_string())
    }
}

/// Format Unix milliseconds as an RFC3339 UTC string (`YYYY-MM-DDTHH:MM:SS.sssZ`)
/// without external date crates.
pub fn format_utc_rfc3339_ms(unix_ms: u64) -> String {
    let total_secs = (unix_ms / 1000) as i64;
    let millis = unix_ms % 1000;
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    // Howard Hinnant civil_from_days algorithm (days since 1970-01-01).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = if m <= 2 { y + 1 } else { y };

    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// Parse an RFC3339 UTC/offset timestamp (`YYYY-MM-DDTHH:MM:SS[.fff](Z|+HH:MM|-HH:MM)`) into Unix ms.
pub(crate) fn parse_rfc3339_ms(input: &str) -> Option<u64> {
    let s = input.trim();
    if s.len() < 20 {
        return None;
    }
    let bytes = s.as_bytes();
    if !bytes[..19].is_ascii()
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || (bytes[10] != b'T' && bytes[10] != b't' && bytes[10] != b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year: i64 = s[0..4].parse().ok()?;
    let month: u32 = s[5..7].parse().ok()?;
    let day: u32 = s[8..10].parse().ok()?;
    let hour: u32 = s[11..13].parse().ok()?;
    let minute: u32 = s[14..16].parse().ok()?;
    let second: u32 = s[17..19].parse().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }

    let mut rest = &s[19..];
    let mut millis: u64 = 0;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let frac_len = after_dot.bytes().take_while(|b| b.is_ascii_digit()).count();
        if frac_len == 0 {
            return None;
        }
        let frac = &after_dot[..frac_len];
        let scaled = match frac.len() {
            1 => frac.parse::<u64>().ok()? * 100,
            2 => frac.parse::<u64>().ok()? * 10,
            _ => frac[..3].parse::<u64>().ok()?,
        };
        millis = scaled;
        rest = &after_dot[frac_len..];
    }

    let offset_secs: i64 = if rest.eq_ignore_ascii_case("Z") {
        0
    } else if rest.len() == 6
        && rest.is_ascii()
        && (rest.starts_with('+') || rest.starts_with('-'))
        && rest.as_bytes()[3] == b':'
    {
        let sign = if rest.starts_with('+') { 1i64 } else { -1i64 };
        let oh: i64 = rest[1..3].parse().ok()?;
        let om: i64 = rest[4..6].parse().ok()?;
        if oh > 23 || om > 59 {
            return None;
        }
        sign * (oh * 3600 + om * 60)
    } else {
        return None;
    };

    civil_to_unix_ms_with_offset(year, month, day, hour, minute, second, offset_secs, millis)
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            let leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
            if leap { 29 } else { 28 }
        }
        _ => 0,
    }
}

/// Convert a validated civil UTC timestamp to Unix milliseconds (Howard Hinnant `days_from_civil`).
pub(crate) fn civil_to_unix_ms(
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
) -> Option<u64> {
    civil_to_unix_ms_with_offset(year, month, day, hour, minute, second, 0, 0)
}

#[allow(clippy::too_many_arguments)]
fn civil_to_unix_ms_with_offset(
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
    offset_secs: i64,
    millis: u64,
) -> Option<u64> {
    if !(1..=12).contains(&month)
        || day == 0
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    // Howard Hinnant days_from_civil algorithm.
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe as i64 - 719_468;

    let secs = days
        .checked_mul(86_400)?
        .checked_add((hour as i64) * 3600 + (minute as i64) * 60 + (second as i64))?
        .checked_sub(offset_secs)?;
    if secs < 0 {
        return None;
    }
    (secs as u64).checked_mul(1000)?.checked_add(millis)
}

#[cfg(test)]
mod utf8_timestamp_tests {
    use super::*;

    #[test]
    fn parse_rfc3339_ms_handles_multibyte_utf8_at_seconds_and_offset_without_panicking() {
        // `'中'` spans bytes 17..20 (`s.len() == 23 >= 20` and all delimiter checks pass).
        assert_eq!(parse_rfc3339_ms("2026-12-08T10:42:中文"), None);
        assert_eq!(parse_rfc3339_ms("2026-12-08T10:42:00+08:é"), None);
        assert!(parse_rfc3339_ms("2026-12-08T10:42:00.250Z").is_some());
    }
}
