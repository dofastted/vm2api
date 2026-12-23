use crate::models::{ApiKeyAuthRecord, BillingDelta, WindowQuotaState};
use chrono::{DateTime, TimeZone, Utc};
use std::time::{SystemTime, UNIX_EPOCH};

pub const WINDOW_5H_MS: u64 = 5 * 3_600_000;
pub const WINDOW_1D_MS: u64 = 24 * 3_600_000;
pub const WINDOW_7D_MS: u64 = 7 * 24 * 3_600_000;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClaimedBillingBatch {
    pub entries: Vec<AccumulatedBillingDelta>,
    pub redis_claims: Vec<(String, String)>,
    pub local_entries: Vec<AccumulatedBillingDelta>,
    pub reclaimed: usize,
}

pub(super) fn is_record_quota_capped(rec: &ApiKeyAuthRecord, now_ms: u64) -> bool {
    if rec.status == "quota_exhausted" {
        return true;
    }
    let usd_hit = rec
        .quota_limit
        .is_some_and(|lim| lim > 0.0 && rec.quota_used >= lim);
    let req_limit = rec.effective_quota_requests();
    let req_hit = req_limit > 0 && rec.effective_quota_requests_used() >= req_limit;
    let win_hit = [
        (&rec.window_5h, WINDOW_5H_MS),
        (&rec.window_1d, WINDOW_1D_MS),
        (&rec.window_7d, WINDOW_7D_MS),
    ]
    .iter()
    .any(|(win, ms)| {
        win.limit.is_some_and(|lim| {
            if lim <= 0.0 {
                return false;
            }
            let (open, used, _) = active_window_usage(win, *ms, now_ms);
            open && used >= lim
        })
    });
    usd_hit || req_hit || win_hit
}

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AccumulatedBillingDelta {
    pub key_id: String,
    pub requests: i64,
    pub quota_requests_used: i64,
    pub tokens_in: i64,
    pub tokens_out: i64,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: i64,
    pub cost_usd: f64,
    pub last_used_at: Option<String>,
}

impl AccumulatedBillingDelta {
    pub fn from_billing_delta(delta: &BillingDelta) -> Self {
        let last_used = if delta.now_ms > 0 {
            Some(ms_to_iso(delta.now_ms))
        } else {
            Some(now_iso())
        };
        Self {
            key_id: delta.api_key_id.to_string(),
            requests: delta.requests as i64,
            quota_requests_used: delta.requests as i64,
            tokens_in: delta.tokens_in as i64,
            tokens_out: delta.tokens_out as i64,
            cache_read_tokens: delta.cache_read as i64,
            cache_creation_tokens: delta.cache_write as i64,
            cost_usd: if delta.cost_usd.is_finite() {
                delta.cost_usd
            } else {
                0.0
            },
            last_used_at: last_used,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.requests == 0
            && self.quota_requests_used == 0
            && self.tokens_in == 0
            && self.tokens_out == 0
            && self.cache_read_tokens == 0
            && self.cache_creation_tokens == 0
            && self.cost_usd.abs() <= 1e-12
            && self.last_used_at.is_none()
    }

    pub fn merge_from(&mut self, other: &Self) {
        self.requests += other.requests;
        self.quota_requests_used += other.quota_requests_used;
        self.tokens_in += other.tokens_in;
        self.tokens_out += other.tokens_out;
        self.cache_read_tokens += other.cache_read_tokens;
        self.cache_creation_tokens += other.cache_creation_tokens;
        self.cost_usd += other.cost_usd;
        if let Some(ref ts) = other.last_used_at {
            match &self.last_used_at {
                Some(prev) if prev >= ts => {}
                _ => self.last_used_at = Some(ts.clone()),
            }
        }
    }

    pub fn subtract(&mut self, flushed: &Self) {
        self.requests = (self.requests - flushed.requests).max(0);
        self.quota_requests_used = (self.quota_requests_used - flushed.quota_requests_used).max(0);
        self.tokens_in = (self.tokens_in - flushed.tokens_in).max(0);
        self.tokens_out = (self.tokens_out - flushed.tokens_out).max(0);
        self.cache_read_tokens = (self.cache_read_tokens - flushed.cache_read_tokens).max(0);
        self.cache_creation_tokens =
            (self.cache_creation_tokens - flushed.cache_creation_tokens).max(0);
        self.cost_usd = (self.cost_usd - flushed.cost_usd).max(0.0);
    }
}

/// Deterministic ascending `key_id` ordering for PG `UNNEST` batches to prevent `40P01` deadlocks.
pub fn sort_billing_entries_by_key_id(entries: &mut [AccumulatedBillingDelta]) {
    entries.sort_by(|a, b| a.key_id.cmp(&b.key_id));
}

/// Evaluate a rolling USD spend window (`5h` / `1d` / `7d`), matching `api-keys.mjs` `rollSpendWindow`.
pub fn roll_spend_window(
    current: &WindowQuotaState,
    window_ms: u64,
    cost: f64,
    now_ms: u64,
    now_iso_str: &str,
) -> WindowQuotaState {
    let start_ms = current.window_start.as_deref().and_then(parse_iso_to_ms);
    let expired_or_unset = match start_ms {
        Some(s) => now_ms.saturating_sub(s) >= window_ms,
        None => true,
    };
    if expired_or_unset {
        WindowQuotaState {
            limit: current.limit,
            used: cost,
            window_start: Some(now_iso_str.to_string()),
        }
    } else {
        WindowQuotaState {
            limit: current.limit,
            used: current.used + cost,
            window_start: current.window_start.clone(),
        }
    }
}

/// Inspect active spend in a rolling window at `now_ms`. Closed/expired windows read `used = 0.0`.
pub fn active_window_usage(
    win: &WindowQuotaState,
    window_ms: u64,
    now_ms: u64,
) -> (bool, f64, Option<u64>) {
    let Some(start_ms) = win.window_start.as_deref().and_then(parse_iso_to_ms) else {
        return (false, 0.0, None);
    };
    if now_ms.saturating_sub(start_ms) < window_ms {
        (true, win.used, Some(start_ms + window_ms))
    } else {
        (false, 0.0, None)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum QuotaCheckVerdict {
    Allowed,
    StatusDisabled {
        status: String,
    },
    Expired {
        expires_at: String,
    },
    RequestsQuotaExhausted {
        limit: i64,
        used: i64,
    },
    UsdQuotaExhausted {
        limit: f64,
        used: f64,
    },
    WindowExceeded {
        window: &'static str,
        limit: f64,
        used: f64,
        reset_at_ms: u64,
    },
}

/// Extract `(quota_requests, quota_requests_used)` from `ApiKeyAuthRecord`.
pub fn extract_request_quota(rec: &ApiKeyAuthRecord) -> (i64, i64) {
    (
        rec.effective_quota_requests(),
        rec.effective_quota_requests_used(),
    )
}

/// Check static status, expiration, request quota, USD quota, and open 5h/1d/7d rolling spend windows.
pub fn check_api_key_quota(rec: &ApiKeyAuthRecord, now_ms: u64) -> QuotaCheckVerdict {
    let req_limit = rec.effective_quota_requests();
    let req_used = rec.effective_quota_requests_used();
    if rec.status != "active" {
        if rec.status == "quota_exhausted" {
            let has_usd_quota = rec.quota_limit.is_some_and(|l| l > 0.0);
            let usd_exhausted = has_usd_quota && rec.quota_used >= rec.quota_limit.unwrap_or(0.0);
            if !usd_exhausted && req_limit > 0 && req_used >= req_limit {
                return QuotaCheckVerdict::RequestsQuotaExhausted {
                    limit: req_limit,
                    used: req_used,
                };
            }
            return QuotaCheckVerdict::UsdQuotaExhausted {
                limit: rec.quota_limit.unwrap_or(0.0),
                used: rec.quota_used,
            };
        }
        return QuotaCheckVerdict::StatusDisabled {
            status: rec.status.to_string(),
        };
    }
    if rec.is_expired(now_ms) {
        return QuotaCheckVerdict::Expired {
            expires_at: rec.effective_expires_at().unwrap_or_default().to_owned(),
        };
    }
    if req_limit > 0 && req_used >= req_limit {
        return QuotaCheckVerdict::RequestsQuotaExhausted {
            limit: req_limit,
            used: req_used,
        };
    }
    if let Some(limit) = rec.quota_limit {
        if limit > 0.0 && rec.quota_used >= limit {
            return QuotaCheckVerdict::UsdQuotaExhausted {
                limit,
                used: rec.quota_used,
            };
        }
    }
    for (name, win, ms) in [
        ("5h", &rec.window_5h, WINDOW_5H_MS),
        ("1d", &rec.window_1d, WINDOW_1D_MS),
        ("7d", &rec.window_7d, WINDOW_7D_MS),
    ] {
        if let Some(limit) = win.limit {
            if limit > 0.0 {
                let (open, used, reset_at) = active_window_usage(win, ms, now_ms);
                if open && used >= limit {
                    return QuotaCheckVerdict::WindowExceeded {
                        window: name,
                        limit,
                        used,
                        reset_at_ms: reset_at.unwrap_or(now_ms + ms),
                    };
                }
            }
        }
    }
    QuotaCheckVerdict::Allowed
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BillingFlushReport {
    pub flushed: usize,
    pub failed: usize,
    pub reclaimed: usize,
}

pub(crate) fn current_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub(crate) fn ms_to_iso(ms: u64) -> String {
    Utc.timestamp_millis_opt(ms as i64)
        .single()
        .unwrap_or_else(Utc::now)
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

pub(crate) fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

pub(crate) fn parse_iso_to_ms(s: &str) -> Option<u64> {
    let trimmed = s.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.timestamp_millis().max(0) as u64);
    }
    if let Ok(ndt) = chrono::NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S") {
        return Some(ndt.and_utc().timestamp_millis().max(0) as u64);
    }
    if let Ok(nd) = chrono::NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        if let Some(ndt) = nd.and_hms_opt(0, 0, 0) {
            return Some(ndt.and_utc().timestamp_millis().max(0) as u64);
        }
    }
    None
}
