use crate::error::{civil_to_unix_ms, parse_rfc3339_ms};
use compact_str::CompactString;
use http::{HeaderMap, StatusCode};
use scheduler_core::SchedulerEngine;
use scheduler_proto::{
    ErrorClass, NodeKey, NodeTelemetryUpdate, QuotaHeaders, TelemetryBatchRequest,
    TelemetryBatchResponse, TelemetrySource,
};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PassiveQuotaHeaders {
    pub quota_util_5h_pct: Option<f32>,
    pub quota_util_7d_pct: Option<f32>,
    pub quota_reset_5h_at_ms: Option<u64>,
    pub quota_reset_7d_at_ms: Option<u64>,
}

/// Parsed ChatGPT/Codex credits headers (`x-codex-credits-*`), aligned with
/// `codexCreditsFromHeaders` in `legacy/node/src/lib/protocol/codex-usage.mjs:134-158`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CodexCreditsHeaders {
    pub has_credits: bool,
    pub unlimited: bool,
    pub balance: Option<String>,
    pub fetched_at_ms: u64,
}

impl CodexCreditsHeaders {
    pub fn is_spendable(&self) -> bool {
        self.unlimited || self.has_credits
    }

    pub fn expires_at_ms(&self) -> Option<u64> {
        if self.is_spendable() && self.fetched_at_ms > 0 {
            Some(
                self.fetched_at_ms
                    .saturating_add(scheduler_proto::CODEX_CREDITS_TTL_MS),
            )
        } else {
            None
        }
    }
}

/// Non-blocking snapshot emitted by the pure-Rust Codex dataplane for write-behind
/// persistence into PG `codex_slot_runtime` (`P1-1`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CodexRuntimePersistEvent {
    pub vm_id: CompactString,
    pub grant: scheduler_proto::CodexGrant,
    pub observed_at_ms: u64,
    /// Indexed by [`scheduler_proto::codex_quota::QuotaField`]: a field the stream repeated from
    /// an earlier frame instead of sampling it in this one. It fills a gap but never wins a tie.
    pub carried: scheduler_proto::codex_quota::Applied,
    /// Indexed like `carried`: the scheduler node's passive frame counter value of the frame that
    /// installed the field on the node (`QuotaOrigin::Local`), `0` when the node did not take it.
    /// Once the write-behind committed the field, the node learns it is the committed row value.
    pub passive_gens: [u64; 5],
    pub extra_patch: serde_json::Map<String, serde_json::Value>,
    pub used_5h_pct: Option<f64>,
    pub used_7d_pct: Option<f64>,
    pub reset_5h_at_ms: Option<u64>,
    pub reset_7d_at_ms: Option<u64>,
    pub credits: Option<CodexCreditsHeaders>,
    pub limited_until_ms: Option<u64>,
    /// True when the response represents a critical transition (quota exhaustion / 429 park / credits change).
    pub critical: bool,
}

/// One `anthropic-ratelimit-unified-<window>-*` reading exactly as upstream sent it: the raw
/// utilization (ratio or percent, not rounded through the scheduler's `f32` percent), the
/// reset header text and the status string verbatim.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AnthropicQuotaWindowHeader {
    pub utilization: Option<f64>,
    pub reset: Option<String>,
    pub status: Option<String>,
}

impl AnthropicQuotaWindowHeader {
    fn read(headers: &HeaderMap, window: &str) -> Option<Self> {
        let name = |field: &str| format!("anthropic-ratelimit-unified-{window}-{field}");
        let text = |field: &str| {
            header_str(headers, &name(field))
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        let w = Self {
            utilization: text("utilization")
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|v| v.is_finite() && *v >= 0.0),
            reset: text("reset"),
            status: text("status"),
        };
        (w.utilization.is_some() || w.reset.is_some() || w.status.is_some()).then_some(w)
    }
}

/// Passive Anthropic unified quota snapshot emitted by the Rust dataplane after every upstream
/// response, for write-behind into `accounts.extra.unified.headers` (Node's
/// `accountQuota.ingestHeaders`, `account-quota.mjs:1093`). `sampled_at_ms` is stamped at
/// ingress so late or out-of-order deliveries can never overwrite a newer stored window.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AnthropicQuotaPersistEvent {
    pub vm_id: CompactString,
    /// The scheduler node's `account_session_key` (the account row id) at dispatch time.
    pub account_id: CompactString,
    pub sampled_at_ms: u64,
    /// The hop's request start (`checkResetWindowWrite`'s `startedAtMs`).
    pub request_started_at_ms: u64,
    pub http_status: u16,
    pub five_hour: Option<AnthropicQuotaWindowHeader>,
    pub seven_day: Option<AnthropicQuotaWindowHeader>,
    pub seven_day_oi: Option<AnthropicQuotaWindowHeader>,
    pub representative_claim: Option<String>,
    pub overage_status: Option<String>,
}

impl AnthropicQuotaPersistEvent {
    pub fn window(&self, key: &str) -> Option<&AnthropicQuotaWindowHeader> {
        match key {
            "5h" => self.five_hour.as_ref(),
            "7d" => self.seven_day.as_ref(),
            "7d_oi" => self.seven_day_oi.as_ref(),
            _ => None,
        }
    }
}

/// Extract the passive unified quota snapshot from an Anthropic upstream response; `None` when
/// the response carries no `anthropic-ratelimit-unified-*` window, claim or overage header.
pub fn extract_anthropic_quota_persist_event(
    vm_id: &str,
    account_id: &str,
    status: StatusCode,
    headers: &HeaderMap,
    sampled_at_ms: u64,
    request_started_at_ms: u64,
) -> Option<AnthropicQuotaPersistEvent> {
    let (vm_id, account_id) = (vm_id.trim(), account_id.trim());
    if vm_id.is_empty() || account_id.is_empty() {
        return None;
    }
    let text = |name: &str| {
        header_str(headers, name)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let ev = AnthropicQuotaPersistEvent {
        vm_id: CompactString::from(vm_id),
        account_id: CompactString::from(account_id),
        sampled_at_ms,
        request_started_at_ms,
        http_status: status.as_u16(),
        five_hour: AnthropicQuotaWindowHeader::read(headers, "5h"),
        seven_day: AnthropicQuotaWindowHeader::read(headers, "7d"),
        seven_day_oi: AnthropicQuotaWindowHeader::read(headers, "7d_oi"),
        representative_claim: text("anthropic-ratelimit-unified-representative-claim"),
        overage_status: text("anthropic-ratelimit-unified-overage-status"),
    };
    (ev.five_hour.is_some()
        || ev.seven_day.is_some()
        || ev.seven_day_oi.is_some()
        || ev.representative_claim.is_some()
        || ev.overage_status.is_some())
    .then_some(ev)
}

/// Extended passive telemetry & error classification extracted from an upstream response.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PassiveUpstreamSignals {
    pub quota: PassiveQuotaHeaders,
    pub codex_credits: Option<CodexCreditsHeaders>,
    pub quota_fable_util_7d_pct: Option<f32>,
    pub quota_reset_fable_at_ms: Option<u64>,
    pub rejected_5h: bool,
    pub rejected_7d: bool,
    pub rejected_fable_7d: bool,
    pub short_window_limited: bool,
    pub retry_after_sec: Option<u64>,
    pub overloaded: bool,
    pub auth_dead: bool,
    pub auth_dead_reason: Option<CompactString>,
    pub refusal: bool,
}

/// Retry/failover classification of an upstream HTTP response.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UpstreamHttpClassification {
    pub error_class: ErrorClass,
    pub retryable: bool,
    pub retry_same_account: bool,
    pub auth_dead: bool,
    pub refusal: bool,
    pub reason: CompactString,
    pub retry_after_sec: Option<u64>,
    pub wording_only_ban: bool,
    pub upstream_reason: Option<CompactString>,
    pub action_url: Option<String>,
    pub html_or_edge_403: bool,
    pub quota_exhausted_confirmed: Option<bool>,
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok().map(str::trim)
}

fn parse_pct_header(headers: &HeaderMap, name: &str) -> Option<f32> {
    let raw = header_str(headers, name)?;
    let v: f32 = raw.parse().ok()?;
    if !v.is_finite() || v < 0.0 {
        return None;
    }
    let pct = if v <= 1.5 { v * 100.0 } else { v };
    Some(pct.clamp(0.0, 100.0))
}

fn parse_reset_ms_header(headers: &HeaderMap, name: &str) -> Option<u64> {
    let raw = header_str(headers, name)?;
    if raw.is_empty() {
        return None;
    }
    if let Ok(n) = raw.parse::<f64>() {
        if !n.is_finite() || n <= 0.0 {
            return None;
        }
        let val = n.trunc() as u64;
        return Some(if val < 10_000_000_000 {
            val.saturating_mul(1000)
        } else {
            val
        });
    }
    parse_rfc3339_ms(raw)
}

fn is_rejected_status_header(headers: &HeaderMap, name: &str) -> bool {
    let Some(raw) = header_str(headers, name) else {
        return false;
    };
    raw.eq_ignore_ascii_case("rejected") || raw.eq_ignore_ascii_case("rate_limited")
}

fn parse_http_month(s: &str) -> Option<u32> {
    if s.eq_ignore_ascii_case("jan") {
        Some(1)
    } else if s.eq_ignore_ascii_case("feb") {
        Some(2)
    } else if s.eq_ignore_ascii_case("mar") {
        Some(3)
    } else if s.eq_ignore_ascii_case("apr") {
        Some(4)
    } else if s.eq_ignore_ascii_case("may") {
        Some(5)
    } else if s.eq_ignore_ascii_case("jun") {
        Some(6)
    } else if s.eq_ignore_ascii_case("jul") {
        Some(7)
    } else if s.eq_ignore_ascii_case("aug") {
        Some(8)
    } else if s.eq_ignore_ascii_case("sep") {
        Some(9)
    } else if s.eq_ignore_ascii_case("oct") {
        Some(10)
    } else if s.eq_ignore_ascii_case("nov") {
        Some(11)
    } else if s.eq_ignore_ascii_case("dec") {
        Some(12)
    } else {
        None
    }
}

fn parse_hms(s: &str) -> Option<(u32, u32, u32)> {
    let mut parts = s.split(':');
    let hour: u32 = parts.next()?.parse().ok()?;
    let minute: u32 = parts.next()?.parse().ok()?;
    let second: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    Some((hour, minute, second))
}

/// Parse an RFC 9110 §5.6.7 HTTP-date (`IMF-fixdate`, `RFC 850`, or `asctime`) into Unix ms.
pub(crate) fn parse_http_date_ms(input: &str) -> Option<u64> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some((_weekday, rest)) = trimmed.split_once(',') {
        let tokens: Vec<&str> = rest.split_whitespace().collect();
        // IMF-fixdate: `21 Oct 2015 07:28:00 GMT`
        if tokens.len() == 5
            && (tokens[4].eq_ignore_ascii_case("GMT") || tokens[4].eq_ignore_ascii_case("UTC"))
        {
            let day: u32 = tokens[0].parse().ok()?;
            let month = parse_http_month(tokens[1])?;
            if tokens[2].len() != 4 {
                return None;
            }
            let year: i64 = tokens[2].parse().ok()?;
            let (hour, minute, second) = parse_hms(tokens[3])?;
            return civil_to_unix_ms(year, month, day, hour, minute, second);
        }
        // RFC 850: `06-Nov-94 08:49:37 GMT`
        if tokens.len() == 3
            && (tokens[2].eq_ignore_ascii_case("GMT") || tokens[2].eq_ignore_ascii_case("UTC"))
        {
            let mut dparts = tokens[0].split('-');
            let day: u32 = dparts.next()?.parse().ok()?;
            let month = parse_http_month(dparts.next()?)?;
            let yy_str = dparts.next()?;
            if dparts.next().is_some() || yy_str.len() != 2 {
                return None;
            }
            let yy: i64 = yy_str.parse().ok()?;
            let year = if yy >= 70 { 1900 + yy } else { 2000 + yy };
            let (hour, minute, second) = parse_hms(tokens[1])?;
            return civil_to_unix_ms(year, month, day, hour, minute, second);
        }
        return None;
    }

    // asctime: `Sun Nov  6 08:49:37 1994`
    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    if tokens.len() == 5 {
        let month = parse_http_month(tokens[1])?;
        let day: u32 = tokens[2].parse().ok()?;
        let (hour, minute, second) = parse_hms(tokens[3])?;
        if tokens[4].len() != 4 {
            return None;
        }
        let year: i64 = tokens[4].parse().ok()?;
        return civil_to_unix_ms(year, month, day, hour, minute, second);
    }
    None
}

fn parse_explicit_retry_after_sec(headers: &HeaderMap, now_ms: u64) -> Option<u64> {
    if let Some(raw) = header_str(headers, "retry-after") {
        if raw.is_empty() {
            return None;
        }
        if let Ok(secs) = raw.parse::<f64>() {
            if secs.is_finite() && secs > 0.0 {
                return Some((secs.ceil() as u64).max(1));
            }
            return None;
        }
        if let Some(target_ms) = parse_rfc3339_ms(raw).or_else(|| parse_http_date_ms(raw)) {
            if target_ms > now_ms {
                return Some(((target_ms - now_ms).div_ceil(1000)).max(1));
            }
            return None;
        }
        return None;
    }
    if let Some(ms) = parse_retry_after_ms_only(headers) {
        return Some(ms.div_ceil(1000).max(1));
    }
    None
}

/// Parse `retry-after` / `retry-after-ms` header (numeric seconds/ms, RFC3339 timestamp,
/// or RFC 9110 HTTP-date relative to `now_ms`), falling back to spent Codex window reset headers.
pub fn parse_retry_after_sec(headers: &HeaderMap, now_ms: u64) -> Option<u64> {
    if let Some(secs) = parse_explicit_retry_after_sec(headers, now_ms) {
        return Some(secs);
    }
    for role in ["secondary", "primary"] {
        let used_name = format!("x-codex-{role}-used-percent");
        if parse_percent_100_header(headers, &used_name).is_some_and(|p| p >= 100.0) {
            let reset_after_name = format!("x-codex-{role}-reset-after-seconds");
            if let Some(sec_raw) = header_str(headers, &reset_after_name) {
                if let Ok(sec) = sec_raw.parse::<f64>() {
                    if sec.is_finite() && sec > 0.0 {
                        return Some((sec.ceil() as u64).max(1));
                    }
                }
            }
            let reset_at_name = format!("x-codex-{role}-reset-at");
            if let Some(target_ms) = parse_reset_ms_header(headers, &reset_at_name) {
                if target_ms > now_ms {
                    return Some(((target_ms - now_ms).div_ceil(1000)).max(1));
                }
            }
        }
    }
    None
}

fn parse_retry_after_ms_only(headers: &HeaderMap) -> Option<u64> {
    for name in ["retry-after-ms", "x-retry-after-ms"] {
        if let Some(raw) = header_str(headers, name) {
            if let Ok(ms) = raw.parse::<f64>() {
                if ms.is_finite() && ms > 0.0 {
                    return Some((ms.ceil() as u64).max(1));
                }
            }
        }
    }
    None
}

fn parse_percent_100_header(headers: &HeaderMap, name: &str) -> Option<f32> {
    let raw = header_str(headers, name)?;
    let v: f32 = raw.parse().ok()?;
    if !v.is_finite() || v < 0.0 {
        return None;
    }
    Some(v.clamp(0.0, 100.0))
}

fn parse_go_duration_ms(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let mut idx = 0usize;
    let bytes = s.as_bytes();
    let mut total_ms = 0.0f64;
    let mut matched = false;
    while idx < bytes.len() {
        let num_start = idx;
        while idx < bytes.len() && (bytes[idx].is_ascii_digit() || bytes[idx] == b'.') {
            idx += 1;
        }
        if idx == num_start {
            return None;
        }
        let val: f64 = s[num_start..idx].parse().ok()?;
        let unit_start = idx;
        while idx < bytes.len() && bytes[idx].is_ascii_alphabetic() {
            idx += 1;
        }
        let mult_ms = match &s[unit_start..idx] {
            "ms" => 1.0,
            "s" => 1_000.0,
            "m" => 60_000.0,
            "h" => 3_600_000.0,
            _ => return None,
        };
        total_ms += val * mult_ms;
        matched = true;
    }
    if matched && total_ms.is_finite() && total_ms > 0.0 {
        Some((total_ms.ceil() as u64).max(1))
    } else {
        None
    }
}

fn parse_unix_timestamp_ms_val(v: &serde_json::Value) -> Option<u64> {
    if let Some(n) = v.as_f64() {
        if !n.is_finite() || n <= 0.0 {
            return None;
        }
        let val = n.trunc() as u64;
        return Some(if val < 10_000_000_000 {
            val.saturating_mul(1000)
        } else {
            val
        });
    }
    v.as_str().and_then(parse_rfc3339_ms)
}

/// Model tests can wait for the full quota window. Keep this separate from the
/// worker's short Retry-After used by live requests and their failover policy.
pub(crate) fn gemini_test_quota_reset_ms(body: &serde_json::Value, now_ms: u64) -> Option<u64> {
    let err = &body["error"];
    let mut delay = None;
    for source in [body, err, &err["upstream_error"], &body["upstream_error"]] {
        if let Some(at) = source["quota_reset_at_ms"]
            .as_u64()
            .filter(|&at| at > now_ms)
        {
            return Some(at);
        }
        if let Some(at) = source["quota_reset_at"]
            .as_str()
            .and_then(parse_rfc3339_ms)
            .filter(|&at| at > now_ms)
        {
            return Some(at);
        }
        for detail in source["details"].as_array().into_iter().flatten() {
            let meta = &detail["metadata"];
            if let Some(at) =
                parse_unix_timestamp_ms_val(&meta["quotaResetTimeStamp"]).filter(|&at| at > now_ms)
            {
                return Some(at);
            }
            let duration = meta["quotaResetDelay"]
                .as_str()
                .and_then(parse_go_duration_ms);
            delay = delay.max(duration);
        }
    }
    delay.map(|ms| now_ms.saturating_add(ms))
}

/// Extract `(retry_after_ms, resets_at_ms, failoverable)` from Codex / CRAGGemini JSON error bodies.
pub fn parse_body_retry_and_reset_ms(
    body_snippet: Option<&str>,
    now_ms: u64,
) -> (Option<u64>, Option<u64>, Option<bool>) {
    let Some(raw) = body_snippet.map(str::trim).filter(|s| s.starts_with('{')) else {
        return (None, None, None);
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
        return (None, None, None);
    };
    let err_obj = val.get("error").filter(|v| v.is_object()).unwrap_or(&val);

    let mut retry_ms: Option<u64> = None;
    let mut resets_at_ms: Option<u64> = None;
    let mut failoverable: Option<bool> = err_obj
        .get("failoverable")
        .and_then(|v| v.as_bool())
        .or_else(|| val.get("failoverable").and_then(|v| v.as_bool()));

    let mut consider_retry_ms = |ms: u64| {
        if ms > 0 {
            retry_ms = Some(retry_ms.map_or(ms, |prev| prev.max(ms)));
        }
    };

    for container in [&val, err_obj] {
        for key in ["retry_after_ms", "retryAfterMs"] {
            if let Some(ms) = container
                .get(key)
                .and_then(|v| v.as_f64())
                .filter(|m| m.is_finite() && *m > 0.0)
            {
                consider_retry_ms(ms.ceil() as u64);
            }
        }
        for key in ["retry_after", "retryAfter", "resets_in_seconds"] {
            if let Some(sec) = container
                .get(key)
                .and_then(|v| v.as_f64())
                .filter(|s| s.is_finite() && *s > 0.0)
            {
                consider_retry_ms((sec * 1000.0).ceil() as u64);
            }
        }
        if let Some(ts_ms) = container
            .get("resets_at")
            .and_then(parse_unix_timestamp_ms_val)
        {
            resets_at_ms = Some(resets_at_ms.map_or(ts_ms, |prev| prev.min(ts_ms)));
            if ts_ms > now_ms {
                consider_retry_ms(ts_ms - now_ms);
            }
        }
    }

    if let Some(details) = err_obj.get("details").and_then(|d| d.as_array()) {
        for item in details {
            if let Some(rd_ms) = item
                .get("retryDelay")
                .and_then(|v| v.as_str())
                .and_then(parse_go_duration_ms)
            {
                consider_retry_ms(rd_ms);
            }
            if let Some(meta) = item.get("metadata").and_then(|m| m.as_object()) {
                if let Some(fb) = meta.get("failoverable").and_then(|v| {
                    v.as_bool().or_else(|| {
                        v.as_str().and_then(|s| {
                            if s.eq_ignore_ascii_case("true") || s == "1" {
                                Some(true)
                            } else if s.eq_ignore_ascii_case("false") || s == "0" {
                                Some(false)
                            } else {
                                None
                            }
                        })
                    })
                }) {
                    failoverable = Some(fb);
                }
                if let Some(ms) = meta
                    .get("retryAfterMs")
                    .or_else(|| meta.get("retry_after_ms"))
                    .and_then(|v| v.as_f64())
                    .filter(|m| m.is_finite() && *m > 0.0)
                {
                    consider_retry_ms(ms.ceil() as u64);
                }
                if let Some(qd_ms) = meta
                    .get("quotaResetDelay")
                    .and_then(|v| v.as_str())
                    .and_then(parse_go_duration_ms)
                {
                    consider_retry_ms(qd_ms);
                }
                if let Some(ts_ms) = meta
                    .get("quotaResetTimeStamp")
                    .and_then(parse_unix_timestamp_ms_val)
                {
                    resets_at_ms = Some(resets_at_ms.map_or(ts_ms, |prev| prev.min(ts_ms)));
                    if ts_ms > now_ms {
                        consider_retry_ms(ts_ms - now_ms);
                    }
                }
            }
        }
    }

    if resets_at_ms.is_none() {
        if let Some(ms) = retry_ms.filter(|&m| m > 0 && now_ms > 0) {
            resets_at_ms = Some(now_ms.saturating_add(ms));
        }
    }

    (retry_ms, resets_at_ms, failoverable)
}

/// Read `x-should-failover` HTTP header or `CRAGGemini` `metadata.failoverable` boolean.
pub fn should_failover_header_or_body(
    headers: &HeaderMap,
    body_snippet: Option<&str>,
) -> Option<bool> {
    if let Some(raw) = header_str(headers, "x-should-failover") {
        if raw.eq_ignore_ascii_case("true") || raw == "1" {
            return Some(true);
        }
        if raw.eq_ignore_ascii_case("false") || raw == "0" {
            return Some(false);
        }
    }
    parse_body_retry_and_reset_ms(body_snippet, 0).2
}

/// Extract Codex passive rate-limit headers (`x-codex-{primary,secondary}-*`).
pub fn parse_codex_ratelimit_headers(
    headers: &HeaderMap,
    now_ms: u64,
) -> Option<PassiveQuotaHeaders> {
    let mut q = PassiveQuotaHeaders::default();
    let mut seen = false;
    for role in ["primary", "secondary"] {
        let used_name = format!("x-codex-{role}-used-percent");
        let min_name = format!("x-codex-{role}-window-minutes");
        let reset_at_name = format!("x-codex-{role}-reset-at");
        let reset_after_name = format!("x-codex-{role}-reset-after-seconds");

        let used_pct = parse_percent_100_header(headers, &used_name);
        let window_min = header_str(headers, &min_name).and_then(|s| s.parse::<u64>().ok());
        let reset_ms = parse_reset_ms_header(headers, &reset_at_name).or_else(|| {
            let sec: f64 = header_str(headers, &reset_after_name)?.parse().ok()?;
            if !sec.is_finite() || sec <= 0.0 || now_ms == 0 {
                return None;
            }
            Some(now_ms.saturating_add((sec * 1000.0).ceil() as u64))
        });

        if used_pct.is_none() && reset_ms.is_none() {
            continue;
        }
        // A missing length takes the standard window the sibling leaves free. An explicit
        // custom length is never a standard window, even when its role usually is.
        use scheduler_proto::codex_quota::QuotaField;
        let is_5h = match window_min {
            Some(minutes) => match QuotaField::window_from_minutes(minutes as i64) {
                Some(QuotaField::Window5h) => true,
                Some(QuotaField::Window7d) => false,
                _ => continue,
            },
            None => {
                let sibling = if role == "primary" {
                    "secondary"
                } else {
                    "primary"
                };
                match header_str(headers, &format!("x-codex-{sibling}-window-minutes"))
                    .and_then(|s| s.parse().ok())
                    .and_then(QuotaField::window_from_minutes)
                {
                    Some(QuotaField::Window5h) => false,
                    Some(QuotaField::Window7d) => true,
                    _ => role == "secondary",
                }
            }
        };
        seen = true;
        if is_5h {
            if used_pct.is_some() {
                q.quota_util_5h_pct = used_pct;
            }
            if reset_ms.is_some() {
                q.quota_reset_5h_at_ms = reset_ms;
            }
        } else {
            if used_pct.is_some() {
                q.quota_util_7d_pct = used_pct;
            }
            if reset_ms.is_some() {
                q.quota_reset_7d_at_ms = reset_ms;
            }
        }
    }
    seen.then_some(q)
}

fn parse_codex_flag_header(headers: &HeaderMap, name: &str) -> Option<bool> {
    let raw = header_str(headers, name)?;
    if raw.eq_ignore_ascii_case("true") || raw == "1" {
        Some(true)
    } else if raw.eq_ignore_ascii_case("false") || raw == "0" {
        Some(false)
    } else {
        None
    }
}

/// Extract Codex credits headers (`x-codex-credits-{has-credits,unlimited,balance}`).
/// Both `has-credits` and `unlimited` flags are required, matching Codex CLI and
/// `codexCreditsFromHeaders` in `legacy/node/src/lib/protocol/codex-usage.mjs:134-158`.
pub fn parse_codex_credits_headers(
    headers: &HeaderMap,
    now_ms: u64,
) -> Option<CodexCreditsHeaders> {
    let has_credits = parse_codex_flag_header(headers, "x-codex-credits-has-credits")?;
    let unlimited = parse_codex_flag_header(headers, "x-codex-credits-unlimited")?;
    let balance = header_str(headers, "x-codex-credits-balance")
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Some(CodexCreditsHeaders {
        has_credits,
        unlimited,
        balance,
        fetched_at_ms: now_ms,
    })
}

fn unix_ms_to_iso(ms: u64) -> String {
    let secs = (ms / 1000) as i64;
    let millis = (ms % 1000) as u32;
    let days = secs.div_euclid(86_400);
    let secs_of_day = secs.rem_euclid(86_400) as u32;
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    // Howard Hinnant civil-from-days algorithm
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// Extract a canonical `codex_slot_runtime` persistence event from a Codex upstream response,
/// mirroring `extraFromCodexHeaders` + `ingestCodexHop` (`handle-codex.mjs:308-334`).
pub fn extract_codex_runtime_persist_event(
    grant: &scheduler_proto::CodexGrant,
    vm_id: &str,
    status: StatusCode,
    headers: &HeaderMap,
    body_snippet: Option<&str>,
    now_ms: u64,
) -> Option<CodexRuntimePersistEvent> {
    let vm_id_clean = vm_id.trim();
    if vm_id_clean.is_empty() {
        return None;
    }
    const CODEX_DEFAULT_PARK_MS: u64 = 60_000;
    const CODEX_USAGE_LIMIT_PARK_MS: u64 = 10 * 60_000;

    let mut extra = serde_json::Map::new();
    let mut seen_header = false;
    for role in ["primary", "secondary"] {
        let used_name = format!("x-codex-{role}-used-percent");
        let min_name = format!("x-codex-{role}-window-minutes");
        let reset_at_name = format!("x-codex-{role}-reset-at");
        let reset_after_name = format!("x-codex-{role}-reset-after-seconds");

        let used_pct = parse_percent_100_header(headers, &used_name);
        let window_min = header_str(headers, &min_name)
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|n| n.is_finite())
            .map(|n| n.trunc() as i64);
        let reset_at_ms = parse_reset_ms_header(headers, &reset_at_name);
        let reset_after_sec = header_str(headers, &reset_after_name)
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|n| n.is_finite())
            .map(|n| n.trunc() as i64);

        if used_pct.is_none()
            && window_min.is_none()
            && reset_at_ms.is_none()
            && reset_after_sec.is_none()
        {
            continue;
        }
        seen_header = true;
        let reset_ms = reset_at_ms.or_else(|| {
            reset_after_sec
                .filter(|&s| s > 0 && now_ms > 0)
                .map(|s| now_ms.saturating_add((s as u64).saturating_mul(1000)))
        });
        let eff_reset_after = reset_after_sec
            .or_else(|| reset_ms.map(|ms| ms.saturating_sub(now_ms).div_ceil(1000) as i64));
        extra.insert(
            format!("codex_{role}_used_percent"),
            used_pct
                .map(|p| serde_json::json!(f64::from(p)))
                .unwrap_or(serde_json::Value::Null),
        );
        extra.insert(
            format!("codex_{role}_window_minutes"),
            window_min
                .map(|m| serde_json::json!(m))
                .unwrap_or(serde_json::Value::Null),
        );
        extra.insert(
            format!("codex_{role}_reset_at"),
            reset_ms
                .map(|ms| serde_json::Value::String(unix_ms_to_iso(ms)))
                .unwrap_or(serde_json::Value::Null),
        );
        extra.insert(
            format!("codex_{role}_reset_after_seconds"),
            eff_reset_after
                .map(|s| serde_json::json!(s))
                .unwrap_or(serde_json::Value::Null),
        );
    }
    if seen_header {
        if let Some(over) = header_str(headers, "x-codex-primary-over-secondary-limit-percent")
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|n| n.is_finite())
        {
            extra.insert(
                "codex_primary_over_secondary_percent".to_owned(),
                serde_json::json!(over),
            );
        }
        let reached = header_str(headers, "x-codex-rate-limit-reached-type")
            .filter(|s| !s.is_empty())
            .map(|s| serde_json::Value::String(s.to_owned()))
            .unwrap_or(serde_json::Value::Null);
        extra.insert("codex_rate_limit_reached_type".to_owned(), reached);
        if now_ms > 0 {
            extra.insert(
                "codex_usage_updated_at".to_owned(),
                serde_json::Value::String(unix_ms_to_iso(now_ms)),
            );
        }
    }

    let parsed_rl = parse_codex_ratelimit_headers(headers, now_ms);
    let credits = parse_codex_credits_headers(headers, now_ms);
    let text_lower = body_snippet.unwrap_or("").to_ascii_lowercase();
    if is_single_model_capacity_error(status.as_u16(), &text_lower) {
        return None;
    }
    let is_usage_limit = !status.is_success() && is_codex_usage_limit_text(&text_lower);
    let is_rate_limited =
        !status.is_success() && (status == StatusCode::TOO_MANY_REQUESTS || is_usage_limit);

    let mut limited_until_ms = None;
    let mut critical = false;
    if is_rate_limited {
        let fallback_ms = if is_usage_limit {
            CODEX_USAGE_LIMIT_PARK_MS
        } else {
            CODEX_DEFAULT_PARK_MS
        };
        let mut soonest_cap_reset: Option<u64> = None;
        if let Some(ref rl) = parsed_rl {
            if rl.quota_util_5h_pct.is_some_and(|u| u >= 100.0) {
                if let Some(r5) = rl.quota_reset_5h_at_ms.filter(|&ms| ms > now_ms) {
                    soonest_cap_reset = Some(soonest_cap_reset.map_or(r5, |prev| prev.min(r5)));
                }
            }
            if rl.quota_util_7d_pct.is_some_and(|u| u >= 100.0) {
                if let Some(r7) = rl.quota_reset_7d_at_ms.filter(|&ms| ms > now_ms) {
                    soonest_cap_reset = Some(soonest_cap_reset.map_or(r7, |prev| prev.min(r7)));
                }
            }
        }
        let body_reset_ms = body_snippet
            .and_then(|raw| parse_openai_429_reset_after_sec(raw, now_ms))
            .map(|sec| now_ms.saturating_add(sec.saturating_mul(1000)));
        let header_retry_ms = parse_retry_after_sec(headers, now_ms)
            .map(|sec| now_ms.saturating_add(sec.saturating_mul(1000)));
        let until = soonest_cap_reset
            .or(body_reset_ms)
            .or(header_retry_ms)
            .unwrap_or_else(|| now_ms.saturating_add(fallback_ms));
        limited_until_ms = Some(until);
        extra.insert(
            "codex_limited_until".to_owned(),
            serde_json::Value::String(unix_ms_to_iso(until)),
        );
        critical = true;
    } else if parsed_rl.as_ref().is_some_and(|rl| {
        rl.quota_util_5h_pct.is_some_and(|u| u >= 100.0)
            || rl.quota_util_7d_pct.is_some_and(|u| u >= 100.0)
    }) {
        critical = true;
    }

    if !seen_header && credits.is_none() && limited_until_ms.is_none() {
        return None;
    }

    Some(CodexRuntimePersistEvent {
        vm_id: CompactString::from(vm_id_clean),
        grant: grant.clone(),
        observed_at_ms: now_ms,
        carried: [false; 5],
        passive_gens: [0; 5],
        extra_patch: extra,
        used_5h_pct: parsed_rl
            .as_ref()
            .and_then(|rl| rl.quota_util_5h_pct)
            .map(f64::from),
        used_7d_pct: parsed_rl
            .as_ref()
            .and_then(|rl| rl.quota_util_7d_pct)
            .map(f64::from),
        reset_5h_at_ms: parsed_rl.as_ref().and_then(|rl| rl.quota_reset_5h_at_ms),
        reset_7d_at_ms: parsed_rl.as_ref().and_then(|rl| rl.quota_reset_7d_at_ms),
        credits,
        limited_until_ms,
        critical,
    })
}

/// Extract Anthropic passive unified rate-limit headers (`anthropic-ratelimit-unified-*`).
pub fn parse_anthropic_ratelimit_headers(headers: &HeaderMap) -> Option<PassiveQuotaHeaders> {
    let q = PassiveQuotaHeaders {
        quota_util_5h_pct: parse_pct_header(headers, "anthropic-ratelimit-unified-5h-utilization"),
        quota_util_7d_pct: parse_pct_header(headers, "anthropic-ratelimit-unified-7d-utilization"),
        quota_reset_5h_at_ms: parse_reset_ms_header(
            headers,
            "anthropic-ratelimit-unified-5h-reset",
        ),
        quota_reset_7d_at_ms: parse_reset_ms_header(
            headers,
            "anthropic-ratelimit-unified-7d-reset",
        ),
    };
    if q.quota_util_5h_pct.is_none()
        && q.quota_util_7d_pct.is_none()
        && q.quota_reset_5h_at_ms.is_none()
        && q.quota_reset_7d_at_ms.is_none()
    {
        None
    } else {
        Some(q)
    }
}

/// Convert passive quota headers to `scheduler_proto::QuotaHeaders` for failure/release reports.
pub fn to_scheduler_quota_headers(headers: &HeaderMap) -> Option<QuotaHeaders> {
    to_scheduler_quota_headers_with_context(headers, None, 0)
}

/// Body- and clock-aware quota extraction supporting Anthropic, Codex (`x-codex-*` & JSON), and Gemini (`RetryInfo` / `quotaResetTimeStamp`).
pub fn to_scheduler_quota_headers_with_context(
    headers: &HeaderMap,
    body_snippet: Option<&str>,
    now_ms: u64,
) -> Option<QuotaHeaders> {
    let text_lower = body_snippet.unwrap_or("").to_ascii_lowercase();
    let single_model_capacity = is_single_model_capacity_body(&text_lower);
    let anth = parse_anthropic_ratelimit_headers(headers);
    let mut codex = parse_codex_ratelimit_headers(headers, now_ms);
    if single_model_capacity && let Some(c) = codex.as_mut() {
        if c.quota_util_5h_pct.is_some_and(|p| p >= 100.0) {
            c.quota_util_5h_pct = None;
            c.quota_reset_5h_at_ms = None;
        }
        if c.quota_util_7d_pct.is_some_and(|p| p >= 100.0) {
            c.quota_util_7d_pct = None;
            c.quota_reset_7d_at_ms = None;
        }
        if c.quota_util_5h_pct.is_none()
            && c.quota_util_7d_pct.is_none()
            && c.quota_reset_5h_at_ms.is_none()
            && c.quota_reset_7d_at_ms.is_none()
        {
            codex = None;
        }
    }
    let rejected_5h = !single_model_capacity
        && (is_rejected_status_header(headers, "anthropic-ratelimit-unified-5h-status")
            || codex
                .as_ref()
                .and_then(|c| c.quota_util_5h_pct)
                .is_some_and(|p| p >= 100.0));
    let rejected_7d = !single_model_capacity
        && (is_rejected_status_header(headers, "anthropic-ratelimit-unified-7d-status")
            || codex
                .as_ref()
                .and_then(|c| c.quota_util_7d_pct)
                .is_some_and(|p| p >= 100.0));
    let rep_claim = header_str(headers, "anthropic-ratelimit-unified-representative-claim")
        .unwrap_or("")
        .to_ascii_lowercase();
    let rejected_fable_7d =
        is_rejected_status_header(headers, "anthropic-ratelimit-unified-7d_oi-status")
            || rep_claim.contains("seven_day_overage_included")
            || rep_claim.contains("7d_oi");
    let fable_util_pct = parse_pct_header(headers, "anthropic-ratelimit-unified-7d_oi-utilization");
    let fable_reset_ms = parse_reset_ms_header(headers, "anthropic-ratelimit-unified-7d_oi-reset");
    let requests_reset_ms = parse_reset_ms_header(headers, "anthropic-ratelimit-requests-reset");
    let (body_retry_ms, body_reset_ms, _) = parse_body_retry_and_reset_ms(body_snippet, now_ms);
    let header_retry_ms = parse_retry_after_ms_only(headers);

    if anth.is_none()
        && codex.is_none()
        && !rejected_5h
        && !rejected_7d
        && !rejected_fable_7d
        && fable_util_pct.is_none()
        && fable_reset_ms.is_none()
        && requests_reset_ms.is_none()
        && body_reset_ms.is_none()
        && header_retry_ms.is_none()
        && body_retry_ms.is_none()
    {
        return None;
    }

    let a = anth.unwrap_or_default();
    let c = codex.unwrap_or_default();
    let p = PassiveQuotaHeaders {
        quota_util_5h_pct: a.quota_util_5h_pct.or(c.quota_util_5h_pct),
        quota_util_7d_pct: a.quota_util_7d_pct.or(c.quota_util_7d_pct),
        quota_reset_5h_at_ms: a.quota_reset_5h_at_ms.or(c.quota_reset_5h_at_ms),
        quota_reset_7d_at_ms: a.quota_reset_7d_at_ms.or(c.quota_reset_7d_at_ms),
    };
    // Only turn a window's rolling reset into a cooldown `resets_at_ms` when THAT window is
    // actually rejected/exhausted — never fall back to another window whose status is `allowed`
    // (e.g. 5h=rejected without a 5h reset + 7d=allowed with a 6-day reset must leave
    // `resets_at_ms` None so `Retry-After` governs cooldown) (#4590).
    let rejected_5h_reset = rejected_5h.then_some(p.quota_reset_5h_at_ms).flatten();
    let rejected_7d_reset = rejected_7d.then_some(p.quota_reset_7d_at_ms).flatten();
    let mut resets_at_ms = if rejected_5h || rejected_7d {
        match (rejected_5h_reset, rejected_7d_reset) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => requests_reset_ms,
        }
    } else if rejected_fable_7d {
        fable_reset_ms.or(requests_reset_ms)
    } else {
        requests_reset_ms
    };
    if resets_at_ms.is_none() {
        resets_at_ms = body_reset_ms.or_else(|| {
            header_retry_ms
                .filter(|&ms| ms > 0 && now_ms > 0)
                .map(|ms| now_ms.saturating_add(ms))
        });
    }
    Some(QuotaHeaders {
        quota_util_5h_pct: p.quota_util_5h_pct,
        quota_util_7d_pct: p.quota_util_7d_pct,
        resets_at_ms,
        rejected_5h,
        rejected_7d,
        rejected_fable_7d,
        quota_util_fable_7d_pct: fable_util_pct,
        reset_5h_at_ms: p.quota_reset_5h_at_ms,
        reset_7d_at_ms: p.quota_reset_7d_at_ms,
        reset_fable_7d_at_ms: fable_reset_ms,
        skip_live_telemetry: false,
    })
}

pub(crate) fn is_proxy_edge_403(text_lower: &str) -> bool {
    is_edge_challenge(text_lower) || text_lower.contains("proxy") || text_lower.contains("captcha")
}

fn is_edge_challenge(text_lower: &str) -> bool {
    text_lower.contains("<html")
        || text_lower.contains("<!doctype")
        || text_lower.contains("cloudflare")
        || text_lower.contains("cf-ray")
        || text_lower.contains("just a moment")
        || text_lower.contains("turnstile")
        || text_lower.contains("challenge-platform")
}

pub(crate) fn is_deactivated_workspace(text_lower: &str) -> bool {
    text_lower.contains("deactivated_workspace")
        || text_lower.contains("workspace_deactivated")
        || text_lower.contains("account_deactivated")
}

pub(crate) fn is_credit_balance_error(text_lower: &str) -> bool {
    text_lower.contains("credit balance is too low") || text_lower.contains("credit balance")
}

fn contains_anthropic_portal_host(text_lower: &str) -> bool {
    const HOST: &str = "portal.anthropic.com";
    let bytes = text_lower.as_bytes();
    let mut offset = 0;
    while let Some(rel) = text_lower[offset..].find(HOST) {
        let start = offset + rel;
        let end = start + HOST.len();
        let valid_before = start == 0
            || !matches!(
                bytes[start - 1],
                b'a'..=b'z' | b'0'..=b'9' | b'.' | b'-'
            );
        let valid_after = match bytes.get(end).copied() {
            None => true,
            Some(b'/' | b'\\' | b'?' | b'"' | b'\'' | b')' | b']' | b'}' | b',' | b'>' | b';') => {
                true
            }
            Some(b) if b.is_ascii_whitespace() => true,
            Some(b'.') => bytes.get(end + 1).is_none_or(|&next| {
                next.is_ascii_whitespace()
                    || matches!(next, b'"' | b'\'' | b')' | b']' | b'}' | b',' | b'>')
            }),
            _ => false,
        };
        if valid_before && valid_after {
            return true;
        }
        offset = end;
    }
    false
}

pub(crate) fn is_anthropic_verification_portal_text(text_lower: &str) -> bool {
    contains_anthropic_portal_host(text_lower)
        && (text_lower.contains("portal.anthropic.com/verify") || text_lower.contains("verif"))
}

pub(crate) fn is_identity_verification_required(text_lower: &str) -> bool {
    text_lower.contains("identity verification is required")
        || text_lower.contains("requires verification")
        || text_lower.contains("verify your account")
        || text_lower.contains("verification_required")
        || text_lower.contains("gemini_account_verification_required")
        || text_lower.contains("validation_required")
        || is_anthropic_verification_portal_text(text_lower)
}

pub(crate) fn is_openai_unauthorized_detail(raw: &str) -> bool {
    let trimmed = raw.trim();
    if !trimmed.starts_with('{') {
        return false;
    }
    let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(trimmed)
    else {
        return false;
    };
    map.len() == 1
        && map
            .get("detail")
            .and_then(|v| v.as_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("unauthorized"))
}

fn validate_google_action_candidate(raw_candidate: &str) -> Option<String> {
    let candidate = raw_candidate.trim();
    if candidate.is_empty() || candidate.len() > 2048 || candidate.contains('#') {
        return None;
    }
    let after_scheme = candidate.strip_prefix("https://")?;
    let (authority, path_and_query) = match after_scheme.find('/') {
        Some(i) => (&after_scheme[..i], &after_scheme[i..]),
        None => (after_scheme, ""),
    };
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    if authority.eq_ignore_ascii_case("accounts.google.com")
        || authority.eq_ignore_ascii_case("support.google.com")
    {
        return Some(candidate.to_owned());
    }
    if authority.eq_ignore_ascii_case("forms.gle")
        && !path_and_query.contains('?')
        && let Some(slug) = path_and_query.strip_prefix('/')
        && (6..=64).contains(&slug.len())
        && slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Some(candidate.to_owned());
    }
    None
}

fn extract_google_action_url_from_text(raw: &str) -> Option<String> {
    let normalized = raw
        .replace(r"\/", "/")
        .replace(r"\u0026", "&")
        .replace(r"\U0026", "&")
        .replace(r"\u003d", "=")
        .replace(r"\u003D", "=")
        .replace(r"\U003d", "=")
        .replace(r"\U003D", "=");
    let mut rest = normalized.as_str();
    while let Some(idx) = rest.find("https://") {
        let candidate_slice = &rest[idx..];
        let end = candidate_slice
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '"' | '\'' | '\\' | ')' | ']' | '}' | ',' | '>')
            })
            .unwrap_or(candidate_slice.len());
        let candidate = candidate_slice[..end].trim_end_matches('.');
        if let Some(valid) = validate_google_action_candidate(candidate) {
            return Some(valid);
        }
        rest = &candidate_slice["https://".len()..];
    }
    None
}

fn extract_google_action_url_from_json(val: &serde_json::Value) -> Option<String> {
    match val {
        serde_json::Value::Object(map) => {
            for key in [
                "validation_url",
                "validationUrl",
                "verification_url",
                "verificationUrl",
                "appeal_url",
                "appealUrl",
                "url",
            ] {
                if let Some(s) = map.get(key).and_then(serde_json::Value::as_str)
                    && let Some(valid) = validate_google_action_candidate(s)
                {
                    return Some(valid);
                }
            }
            for child in map.values() {
                if let Some(valid) = extract_google_action_url_from_json(child) {
                    return Some(valid);
                }
            }
            None
        }
        serde_json::Value::Array(arr) => arr.iter().find_map(extract_google_action_url_from_json),
        serde_json::Value::String(s) => extract_google_action_url_from_text(s),
        _ => None,
    }
}

pub(crate) fn extract_google_action_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if (trimmed.starts_with('{') || trimmed.starts_with('['))
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed)
        && let Some(valid) = extract_google_action_url_from_json(&val)
    {
        return Some(valid);
    }
    extract_google_action_url_from_text(raw)
}

fn validate_anthropic_action_candidate(raw_candidate: &str) -> Option<String> {
    let candidate = raw_candidate.trim();
    if candidate.is_empty()
        || candidate.len() > 2048
        || candidate.contains('#')
        || candidate.chars().any(|c| {
            c.is_control() || c.is_whitespace() || matches!(c, '\\' | '<' | '>' | '"' | '\'')
        })
    {
        return None;
    }
    let after_scheme = candidate.strip_prefix("https://")?;
    let (authority, _path_and_query) = match after_scheme.find(['/', '?']) {
        Some(i) => (&after_scheme[..i], &after_scheme[i..]),
        None => (after_scheme, ""),
    };
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    if authority.eq_ignore_ascii_case("portal.anthropic.com") {
        return Some(candidate.to_owned());
    }
    None
}

fn extract_anthropic_action_url_from_text(raw: &str) -> Option<String> {
    let normalized = raw
        .replace(r"\/", "/")
        .replace(r"\u0026", "&")
        .replace(r"\U0026", "&")
        .replace(r"\u003d", "=")
        .replace(r"\u003D", "=")
        .replace(r"\U003d", "=")
        .replace(r"\U003D", "=");
    let mut rest = normalized.as_str();
    while let Some(idx) = rest.find("https://") {
        let candidate_slice = &rest[idx..];
        let end = candidate_slice
            .find(|c: char| {
                c.is_whitespace()
                    || matches!(
                        c,
                        '"' | '\'' | '\\' | ')' | ']' | '}' | ',' | '>' | '<' | ';'
                    )
            })
            .unwrap_or(candidate_slice.len());
        let candidate = candidate_slice[..end].trim_end_matches('.');
        if let Some(valid) = validate_anthropic_action_candidate(candidate) {
            return Some(valid);
        }
        rest = &candidate_slice[end.max("https://".len())..];
    }
    None
}

fn extract_anthropic_action_url_from_json(val: &serde_json::Value) -> Option<String> {
    const URL_KEYS: &[&str] = &[
        "validation_url",
        "validationUrl",
        "verification_url",
        "verificationUrl",
        "action_url",
        "actionUrl",
        "url",
    ];
    match val {
        serde_json::Value::Object(map) => {
            for key in URL_KEYS {
                if let Some(s) = map.get(*key).and_then(serde_json::Value::as_str)
                    && let Some(valid) = validate_anthropic_action_candidate(s)
                {
                    return Some(valid);
                }
            }
            for (k, child) in map {
                if URL_KEYS.contains(&k.as_str()) {
                    continue;
                }
                if let Some(valid) = extract_anthropic_action_url_from_json(child) {
                    return Some(valid);
                }
            }
            None
        }
        serde_json::Value::Array(arr) => {
            arr.iter().find_map(extract_anthropic_action_url_from_json)
        }
        serde_json::Value::String(s) => extract_anthropic_action_url_from_text(s),
        _ => None,
    }
}

pub(crate) fn extract_anthropic_action_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if (trimmed.starts_with('{') || trimmed.starts_with('['))
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed)
    {
        return extract_anthropic_action_url_from_json(&val);
    }
    extract_anthropic_action_url_from_text(raw)
}

pub(crate) fn extract_action_url(raw: &str) -> Option<String> {
    extract_anthropic_action_url(raw).or_else(|| extract_google_action_url(raw))
}

pub(crate) fn parse_codex_quota_exhausted_confirmed(headers: &HeaderMap) -> Option<bool> {
    let mut seen = false;
    let mut exhausted = false;
    for name in [
        "x-codex-primary-used-percent",
        "x-codex-secondary-used-percent",
    ] {
        if let Some(raw) = header_str(headers, name) {
            if let Ok(val) = raw.parse::<f64>() {
                if val.is_finite() {
                    seen = true;
                    if val >= 100.0 {
                        exhausted = true;
                    }
                }
            }
        }
    }
    seen.then_some(exhausted)
}

pub(crate) fn parse_openai_429_reset_after_sec(raw: &str, now_ms: u64) -> Option<u64> {
    const MAX_RETRY_SEC: u64 = 30 * 86_400;
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw.trim()) else {
        return None;
    };
    let err = val.get("error")?.as_object()?;
    let err_type = err.get("type").and_then(|v| v.as_str()).unwrap_or("");
    if err_type != "usage_limit_reached" && err_type != "rate_limit_exceeded" {
        return None;
    }
    let parse_num = |v: Option<&serde_json::Value>| -> Option<u64> {
        let v = v?;
        if let Some(n) = v.as_f64() {
            (n.is_finite() && n > 0.0).then_some(n.ceil() as u64)
        } else if let Some(s) = v.as_str() {
            s.trim()
                .parse::<f64>()
                .ok()
                .filter(|n| n.is_finite() && *n > 0.0)
                .map(|n| n.ceil() as u64)
        } else {
            None
        }
    };
    if let Some(reset_at_sec) = parse_num(err.get("resets_at")) {
        let target_ms = reset_at_sec.saturating_mul(1000);
        if target_ms > now_ms {
            return Some(((target_ms - now_ms).div_ceil(1000)).clamp(1, MAX_RETRY_SEC));
        }
        return None;
    }
    parse_num(err.get("resets_in_seconds")).map(|s| s.clamp(1, MAX_RETRY_SEC))
}

pub(crate) fn is_org_disabled(text_lower: &str) -> bool {
    text_lower.contains("organization has been disabled")
        || text_lower.contains("oauth authentication is currently not allowed")
        || is_deactivated_workspace(text_lower)
        || (text_lower.contains("organization")
            && (text_lower.contains("blocked")
                || text_lower.contains("banned")
                || text_lower.contains("disabled")))
}

pub(crate) fn is_grant_revoked(text_lower: &str) -> bool {
    text_lower.contains("invalid_grant")
        || text_lower.contains("token has been revoked")
        || text_lower.contains("token_revoked")
        || text_lower.contains("token_invalidated")
        || text_lower.contains("refresh_token_reused")
        || text_lower.contains("invalidated oauth token")
        || text_lower.contains("oauth_revoked")
}

fn is_model_not_found_404(text_lower: &str) -> bool {
    text_lower.contains("model_not_found")
        || text_lower.contains("unsupported_model")
        || (text_lower.contains("model")
            && (text_lower.contains("does not exist")
                || text_lower.contains("not found")
                || text_lower.contains("not supported")))
}

pub(crate) fn is_google_permanent_ban_text(text_lower: &str) -> bool {
    text_lower.contains("tos_violation")
        || text_lower.contains("account_suspended")
        || text_lower.contains("account_tos_disabled")
        || text_lower.contains("gemini_account_ineligible")
        || text_lower.contains("account_ineligible")
        || text_lower.contains("terms of service")
        || text_lower.contains("service has been disabled in this account")
        || text_lower.contains("违反服务条款")
        || text_lower.contains("因违反服务条款已停用")
        || text_lower.contains("account has been suspended")
        || text_lower.contains("account is suspended")
        || text_lower.contains("account suspended")
        || text_lower.contains("account has been disabled")
        || text_lower.contains("account is disabled")
        || text_lower.contains("account has been banned")
        || text_lower.contains("account is banned")
}

pub(crate) fn is_structured_permanent_ban_code(text_lower: &str) -> bool {
    text_lower.contains("organization_disabled")
        || text_lower.contains("account_deactivated")
        || text_lower.contains("workspace_deactivated")
        || text_lower.contains("deactivated_workspace")
        || text_lower.contains("tos_violation")
        || text_lower.contains("account_suspended")
        || text_lower.contains("account_on_hold")
        || text_lower.contains("account is on hold")
        || text_lower.contains("account_tos_disabled")
        || text_lower.contains("gemini_account_suspended")
        || text_lower.contains("gemini_account_ineligible")
        || text_lower.contains("account_ineligible")
}

fn auth_dead_classification_reason(raw: &str, text_lower: &str) -> CompactString {
    if text_lower.contains("deactivated_workspace") || text_lower.contains("workspace_deactivated")
    {
        CompactString::const_new("deactivated_workspace")
    } else if text_lower.contains("account_on_hold") || text_lower.contains("account is on hold") {
        CompactString::const_new("account_on_hold")
    } else if text_lower.contains("token_invalidated") {
        CompactString::const_new("token_invalidated")
    } else if is_openai_unauthorized_detail(raw) {
        CompactString::const_new("unauthorized_detail")
    } else if is_org_disabled(text_lower) {
        CompactString::const_new("organization_disabled")
    } else if is_credit_balance_error(text_lower) {
        CompactString::const_new("credit_balance")
    } else if is_identity_verification_required(text_lower) {
        CompactString::const_new("verification_required")
    } else {
        CompactString::const_new("auth_dead")
    }
}

/// Google's structured `GOOGLE_TOS_NOT_SUPPORTED_BY_CLIENT` (often worded "Terms of service ...
/// not supported by this client"): the calling client cannot present the account's terms. It is
/// not a suspension, so it wins over the "terms of service" prose unless an explicit ban code
/// (`TOS_VIOLATION`, `ACCOUNT_SUSPENDED`, ...) is present as well.
pub(crate) fn is_google_client_terms_rejection(text_lower: &str) -> bool {
    text_lower.contains("google_tos_not_supported_by_client")
        && !is_structured_permanent_ban_code(text_lower)
}

pub(crate) fn is_wording_only_ban_text(text_lower: &str) -> bool {
    is_permanent_ban_text(text_lower)
        && !is_grant_revoked(text_lower)
        && !is_structured_permanent_ban_code(text_lower)
}

pub(crate) fn is_google_location_restriction(text_lower: &str) -> bool {
    text_lower.contains("unsupported_region")
        || text_lower.contains("location_unsupported")
        || text_lower.contains("location_not_supported")
        || text_lower.contains("unsupported location")
}

pub(crate) fn extract_structured_upstream_reason(text_lower: &str) -> Option<CompactString> {
    if text_lower.contains("validation_required")
        || text_lower.contains("gemini_account_verification_required")
        || text_lower.contains("verification_required")
        || text_lower.contains("requires verification")
        || text_lower.contains("verify your account")
    {
        Some(CompactString::const_new("VALIDATION_REQUIRED"))
    } else if is_google_client_terms_rejection(text_lower) {
        Some(CompactString::const_new(
            "GOOGLE_TOS_NOT_SUPPORTED_BY_CLIENT",
        ))
    } else if text_lower.contains("tos_violation")
        || text_lower.contains("account_tos_disabled")
        || text_lower.contains("terms of service")
        || text_lower.contains("违反服务条款")
    {
        Some(CompactString::const_new("TOS_VIOLATION"))
    } else if text_lower.contains("gemini_account_suspended")
        || text_lower.contains("account_suspended")
    {
        Some(CompactString::const_new("ACCOUNT_SUSPENDED"))
    } else if is_google_location_restriction(text_lower) {
        Some(CompactString::const_new("UNSUPPORTED_REGION"))
    } else if text_lower.contains("unsupported_client") {
        Some(CompactString::const_new("UNSUPPORTED_CLIENT"))
    } else {
        None
    }
}

pub(crate) fn is_permanent_ban_text(text_lower: &str) -> bool {
    is_org_disabled(text_lower)
        || is_grant_revoked(text_lower)
        || (is_google_permanent_ban_text(text_lower)
            && !is_google_client_terms_rejection(text_lower))
}

fn is_google_auth_dead_403(text_lower: &str) -> bool {
    is_google_permanent_ban_text(text_lower)
        || text_lower.contains("validation_required")
        || text_lower.contains("gemini_account_verification_required")
        || text_lower.contains("verification_required")
        || text_lower.contains("requires verification")
        || text_lower.contains("verify your account")
        || is_google_location_restriction(text_lower)
        || text_lower.contains("reauth_required")
        || text_lower.contains("permission_denied")
}

fn is_codex_token_expired_text(text_lower: &str) -> bool {
    text_lower.contains("token_expired")
        || text_lower.contains("token is expired")
        || text_lower.contains("token has expired")
        || text_lower.contains("authentication token is expired")
        || text_lower.contains("expired access token")
        || text_lower.contains("jwt expired")
        || text_lower.contains("needs_refresh")
        || text_lower.contains("credential needs refresh")
}

/// Returns `true` when an upstream 401 indicates a refreshable expired access token
/// (as opposed to an unrecoverable revocation, deactivated workspace, `reauth_required`,
/// or `{"detail":"Unauthorized"}`).
pub fn is_codex_token_expired_401(status: StatusCode, body_snippet: Option<&str>) -> bool {
    if status != StatusCode::UNAUTHORIZED {
        return false;
    }
    let raw = body_snippet.unwrap_or("");
    let text_lower = raw.to_ascii_lowercase();
    if is_grant_revoked(&text_lower)
        || is_org_disabled(&text_lower)
        || is_deactivated_workspace(&text_lower)
        || is_openai_unauthorized_detail(raw)
        || text_lower.contains("reauth_required")
    {
        return false;
    }
    is_codex_token_expired_text(&text_lower)
}

fn is_unconfirmed_auth_failure(text_lower: &str) -> bool {
    text_lower.contains("upstream_stream_incomplete")
        || text_lower.contains("\"request_id\":null")
        || text_lower.contains("\"request_id\": null")
        || text_lower.contains("slot has no credential")
        || text_lower.contains("credential_required")
        || is_codex_token_expired_text(text_lower)
}

/// OpenAI/Codex usage-limit body matcher, aligned with `CODEX_USAGE_LIMIT_MESSAGE_RE`
/// and `/usage_limit_reached/` in `legacy/node/src/lib/pool/codex-slot-pool.mjs:207,358-370`.
pub(crate) fn is_codex_usage_limit_text(text_lower: &str) -> bool {
    text_lower.contains("usage_limit_reached")
        || text_lower.contains("the usage limit has been reached")
        || text_lower.contains("usage limit has been reached")
        || text_lower.contains("usage limit reached")
}

pub(crate) fn is_plan_limit_text(text_lower: &str) -> bool {
    if text_lower.contains("extra usage required") {
        return false;
    }
    text_lower.contains("hit your limit")
        || text_lower.contains("hit your weekly limit")
        || text_lower.contains("hit your 5-hour limit")
        || text_lower.contains("out of extra usage")
        || text_lower.contains("individual quota reached")
        || is_codex_usage_limit_text(text_lower)
}

/// Codex also stamps the `usage_limit_reached` code on capacity rejections, so that code alone
/// does not veto explicit capacity wording. Usage-limit wording still does.
pub(crate) fn is_single_model_capacity_body(text_lower: &str) -> bool {
    !is_plan_limit_text(&text_lower.replace("usage_limit_reached", ""))
        && scheduler_core::health::is_single_model_capacity_rate_limit_text(text_lower)
}

fn is_single_model_capacity_error(code: u16, text_lower: &str) -> bool {
    matches!(code, 429 | 503) && is_single_model_capacity_body(text_lower)
}

fn is_refusal_text(text_lower: &str) -> bool {
    text_lower.contains("refusal_guard")
        || text_lower.contains("content_policy")
        || text_lower.contains("usage_policy")
        || text_lower.contains("usage policy")
        || text_lower.contains("output blocked by content filtering")
        || text_lower.contains("violate our usage policy")
}

fn is_license_error_text(text_lower: &str) -> bool {
    text_lower.contains("license_required")
        || text_lower.contains("license_expired")
        || text_lower.contains("license_not_yet_valid")
        || text_lower.contains("license_invalid")
        || text_lower.contains("license_binding_mismatch")
        || text_lower.contains("license_unconfigured")
}

pub(crate) fn is_overloaded_text(text_lower: &str) -> bool {
    text_lower.contains("overloaded_error") || text_lower.contains("overloaded")
}

fn is_runtime_queue_full_text(text_lower: &str) -> bool {
    text_lower.contains("runtime_queue_full") || text_lower.contains("runtime queue is full")
}

/// The wrap kernel's own 503 when every process slot of the slot is taken (a finished session
/// stays resident for `session_idle_ttl_seconds`): a local capacity limit of this slot, not an
/// upstream overload. It arrives as a plain HTTP 503 with the kernel's `worker_error` kind and
/// `no_capacity` code, for streaming and non-streaming requests alike. This classifier is not
/// wrap-specific, so the wording alone is not enough: the body must be the kernel's JSON
/// envelope, kind and code included. Without this the refusal sorts as `upstream_5xx`, which bans
/// the node for 30s and burns same-account retries on a slot that has no room anyway.
fn is_local_slot_capacity_body(raw: &str) -> bool {
    const WORDING: &str = "no compatible capacity is currently available";
    serde_json::from_str::<serde_json::Value>(raw)
        .ok()
        .and_then(|v| {
            let error = v.get("error")?;
            let kind = error.get("type")?.as_str()?;
            let code = error.get("code")?.as_str()?;
            let message = error.get("message")?.as_str()?;
            (kind == "worker_error"
                && code == "no_capacity"
                && message.to_ascii_lowercase().contains(WORDING))
            .then_some(())
        })
        .is_some()
}

fn has_short_window_zero(headers: &HeaderMap) -> bool {
    const SHORT_WINDOW_HEADERS: &[&str] = &[
        "anthropic-ratelimit-requests-remaining",
        "anthropic-ratelimit-tokens-remaining",
        "anthropic-ratelimit-input-tokens-remaining",
        "anthropic-ratelimit-output-tokens-remaining",
    ];
    SHORT_WINDOW_HEADERS
        .iter()
        .any(|name| header_str(headers, name) == Some("0"))
}

/// Extract full passive quota + cooldown + auth-dead + overloaded signals from an upstream response.
pub fn parse_passive_upstream_signals(
    status: StatusCode,
    headers: &HeaderMap,
    body_snippet: Option<&str>,
    now_ms: u64,
) -> PassiveUpstreamSignals {
    let text_lower = body_snippet.unwrap_or("").to_ascii_lowercase();
    let code = status.as_u16();
    let single_model_capacity = is_single_model_capacity_error(code, &text_lower);
    let anth_quota = parse_anthropic_ratelimit_headers(headers).unwrap_or_default();
    let mut codex_quota = parse_codex_ratelimit_headers(headers, now_ms).unwrap_or_default();
    if single_model_capacity {
        if codex_quota.quota_util_5h_pct.is_some_and(|p| p >= 100.0) {
            codex_quota.quota_util_5h_pct = None;
            codex_quota.quota_reset_5h_at_ms = None;
        }
        if codex_quota.quota_util_7d_pct.is_some_and(|p| p >= 100.0) {
            codex_quota.quota_util_7d_pct = None;
            codex_quota.quota_reset_7d_at_ms = None;
        }
    }
    let codex_credits = parse_codex_credits_headers(headers, now_ms);
    let base_quota = PassiveQuotaHeaders {
        quota_util_5h_pct: anth_quota
            .quota_util_5h_pct
            .or(codex_quota.quota_util_5h_pct),
        quota_util_7d_pct: anth_quota
            .quota_util_7d_pct
            .or(codex_quota.quota_util_7d_pct),
        quota_reset_5h_at_ms: anth_quota
            .quota_reset_5h_at_ms
            .or(codex_quota.quota_reset_5h_at_ms),
        quota_reset_7d_at_ms: anth_quota
            .quota_reset_7d_at_ms
            .or(codex_quota.quota_reset_7d_at_ms),
    };
    let quota_fable_util_7d_pct =
        parse_pct_header(headers, "anthropic-ratelimit-unified-7d_oi-utilization");
    let quota_reset_fable_at_ms =
        parse_reset_ms_header(headers, "anthropic-ratelimit-unified-7d_oi-reset");
    let rejected_5h = !single_model_capacity
        && (is_rejected_status_header(headers, "anthropic-ratelimit-unified-5h-status")
            || codex_quota.quota_util_5h_pct.is_some_and(|p| p >= 100.0));
    let rejected_7d = !single_model_capacity
        && (is_rejected_status_header(headers, "anthropic-ratelimit-unified-7d-status")
            || codex_quota.quota_util_7d_pct.is_some_and(|p| p >= 100.0));
    let rep_claim = header_str(headers, "anthropic-ratelimit-unified-representative-claim")
        .unwrap_or("")
        .to_ascii_lowercase();
    let rejected_fable_7d =
        is_rejected_status_header(headers, "anthropic-ratelimit-unified-7d_oi-status")
            || rep_claim.contains("seven_day_overage_included")
            || rep_claim.contains("7d_oi");
    let short_window_limited = has_short_window_zero(headers);
    let (body_retry_ms, _, _) = parse_body_retry_and_reset_ms(body_snippet, now_ms);
    let retry_after_sec = if single_model_capacity {
        parse_explicit_retry_after_sec(headers, now_ms)
    } else {
        parse_retry_after_sec(headers, now_ms)
    }
    .or_else(|| body_retry_ms.map(|ms| ms.div_ceil(1000).max(1)));

    let overloaded = code == 529 || (code >= 500 && is_overloaded_text(&text_lower));
    let refusal = (code == 400 || code == 422 || code == 200) && is_refusal_text(&text_lower);

    let auth_dead_hit = ((is_org_disabled(&text_lower) || is_deactivated_workspace(&text_lower))
        && matches!(code, 400..=403))
        || (code == 400
            && (is_credit_balance_error(&text_lower)
                || is_identity_verification_required(&text_lower)))
        || (code == 401 && !is_unconfirmed_auth_failure(&text_lower))
        || (code == 402 && is_credit_balance_error(&text_lower))
        || (code == 403
            && !text_lower.trim().is_empty()
            && !is_proxy_edge_403(&text_lower)
            && !is_license_error_text(&text_lower)
            && (is_grant_revoked(&text_lower)
                || is_identity_verification_required(&text_lower)
                || is_google_auth_dead_403(&text_lower)
                || text_lower.contains("authentication_error")
                || text_lower.contains("permission_error")
                || text_lower.contains("forbidden")
                || text_lower.contains("invalid x-api-key")
                || text_lower.contains("invalid api key")));
    let (auth_dead, auth_dead_reason) = if auth_dead_hit {
        let reason = if is_identity_verification_required(&text_lower) {
            CompactString::const_new("verification_required")
        } else if is_google_location_restriction(&text_lower) {
            CompactString::const_new("location_unsupported")
        } else {
            CompactString::const_new("auth_dead")
        };
        (true, Some(reason))
    } else {
        (false, None)
    };

    PassiveUpstreamSignals {
        quota: base_quota,
        codex_credits,
        quota_fable_util_7d_pct,
        quota_reset_fable_at_ms,
        rejected_5h,
        rejected_7d,
        rejected_fable_7d,
        short_window_limited,
        retry_after_sec,
        overloaded,
        auth_dead,
        auth_dead_reason,
        refusal,
    }
}

/// Classify an upstream HTTP status + headers + body snippet for `FailoverRunner` & `SchedulerEngine`.
pub fn classify_upstream_http_response(
    status: StatusCode,
    headers: &HeaderMap,
    body_snippet: Option<&str>,
    now_ms: u64,
) -> UpstreamHttpClassification {
    let signals = parse_passive_upstream_signals(status, headers, body_snippet, now_ms);
    let raw = body_snippet.unwrap_or("");
    let text_lower = raw.to_ascii_lowercase();
    let code = status.as_u16();

    if signals.refusal {
        return UpstreamHttpClassification {
            error_class: ErrorClass::Refusal,
            retryable: false,
            retry_same_account: false,
            auth_dead: false,
            refusal: true,
            reason: CompactString::const_new("content_policy_refusal"),
            retry_after_sec: None,
            ..Default::default()
        };
    }

    if is_license_error_text(&text_lower) {
        return UpstreamHttpClassification {
            error_class: ErrorClass::Client4xx,
            retryable: false,
            retry_same_account: false,
            auth_dead: false,
            refusal: false,
            reason: CompactString::const_new("crag_license_denied"),
            retry_after_sec: None,
            ..Default::default()
        };
    }

    if signals.auth_dead {
        let unauthorized_detail = is_openai_unauthorized_detail(raw);
        let is_perm = is_permanent_ban_text(&text_lower)
            || is_deactivated_workspace(&text_lower)
            || unauthorized_detail;
        let error_class = if is_perm {
            ErrorClass::PermanentBan
        } else {
            ErrorClass::AuthError
        };
        let reason = auth_dead_classification_reason(raw, &text_lower);
        return UpstreamHttpClassification {
            error_class,
            retryable: true,
            retry_same_account: false,
            auth_dead: true,
            refusal: false,
            reason,
            retry_after_sec: signals.retry_after_sec,
            wording_only_ban: unauthorized_detail
                || (is_perm && is_wording_only_ban_text(&text_lower)),
            upstream_reason: extract_structured_upstream_reason(&text_lower),
            action_url: extract_action_url(raw),
            ..Default::default()
        };
    }

    // OpenAI/Codex explicit usage-limit error (`usage_limit_reached` / "The usage limit has been reached")
    // can arrive as HTTP 429 or HTTP 400 without rate-limit headers (`codex-slot-pool.mjs:358-370`).
    // Unless it is a model capacity rejection, classify as `ErrorClass::QuotaExhausted` with
    // `reason = "quota_exhausted"` so it never degrades to `rate_limited_429` (bypassing
    // `codex_cooldown_revalidation`) or non-retryable `Client4xx`.
    if is_codex_usage_limit_text(&text_lower) && !is_single_model_capacity_error(code, &text_lower)
    {
        return UpstreamHttpClassification {
            error_class: ErrorClass::QuotaExhausted,
            retryable: true,
            retry_same_account: false,
            auth_dead: false,
            refusal: false,
            reason: CompactString::const_new("quota_exhausted"),
            retry_after_sec: signals
                .retry_after_sec
                .or_else(|| parse_openai_429_reset_after_sec(raw, now_ms)),
            quota_exhausted_confirmed: parse_codex_quota_exhausted_confirmed(headers),
            ..Default::default()
        };
    }

    match code {
        400 if gateway_proto::wire::error_localize::is_context_length_exceeded_message(raw) => {
            UpstreamHttpClassification {
                error_class: ErrorClass::ContextTooLong,
                reason: CompactString::const_new("context_length_exceeded"),
                retryable: false,
                retry_same_account: false,
                ..Default::default()
            }
        }
        400 => UpstreamHttpClassification {
            error_class: if text_lower.contains("prompt is too long")
                || text_lower.contains("context length")
                || text_lower.contains("too many tokens")
            {
                ErrorClass::ContextTooLong
            } else {
                ErrorClass::Client4xx
            },
            retryable: false,
            retry_same_account: false,
            auth_dead: false,
            refusal: false,
            reason: CompactString::const_new("upstream_400"),
            retry_after_sec: None,
            ..Default::default()
        },
        401 if is_codex_token_expired_401(status, body_snippet) => UpstreamHttpClassification {
            error_class: ErrorClass::AuthError,
            retryable: true,
            retry_same_account: false,
            auth_dead: false,
            refusal: false,
            reason: CompactString::const_new("oauth_refresh_required"),
            retry_after_sec: signals.retry_after_sec,
            ..Default::default()
        },
        401 => UpstreamHttpClassification {
            error_class: ErrorClass::AuthError,
            retryable: true,
            retry_same_account: false,
            auth_dead: false,
            refusal: false,
            reason: CompactString::const_new("oauth_unconfirmed"),
            retry_after_sec: signals.retry_after_sec,
            ..Default::default()
        },
        403 if is_proxy_edge_403(&text_lower) => UpstreamHttpClassification {
            error_class: ErrorClass::Transport,
            retryable: true,
            retry_same_account: false,
            auth_dead: false,
            refusal: false,
            reason: CompactString::const_new("proxy_edge_403"),
            retry_after_sec: signals.retry_after_sec,
            html_or_edge_403: true,
            ..Default::default()
        },
        403 => {
            let empty_body = text_lower.trim().is_empty();
            UpstreamHttpClassification {
                error_class: ErrorClass::AuthError,
                retryable: true,
                retry_same_account: false,
                auth_dead: !empty_body,
                refusal: false,
                reason: CompactString::const_new(if empty_body {
                    "upstream_403_empty"
                } else {
                    "upstream_403"
                }),
                retry_after_sec: signals.retry_after_sec,
                ..Default::default()
            }
        }
        408 | 504 => UpstreamHttpClassification {
            error_class: ErrorClass::Timeout,
            retryable: true,
            retry_same_account: true,
            auth_dead: false,
            refusal: false,
            reason: CompactString::const_new("provider_timeout"),
            retry_after_sec: signals.retry_after_sec,
            ..Default::default()
        },
        409 if text_lower.contains("principal_identity_drift") => UpstreamHttpClassification {
            error_class: ErrorClass::AuthError,
            retryable: true,
            retry_same_account: false,
            auth_dead: false,
            refusal: false,
            reason: CompactString::const_new("principal_identity_drift"),
            retry_after_sec: signals.retry_after_sec,
            ..Default::default()
        },
        429 if is_single_model_capacity_error(code, &text_lower) => UpstreamHttpClassification {
            error_class: ErrorClass::RateLimit429,
            retryable: true,
            retry_same_account: false,
            auth_dead: false,
            refusal: false,
            reason: CompactString::const_new(
                scheduler_core::health::MODEL_CAPACITY_RATE_LIMIT_SIGNATURE,
            ),
            retry_after_sec: signals.retry_after_sec,
            quota_exhausted_confirmed: Some(false),
            ..Default::default()
        },
        429 => {
            let account_exhausted =
                signals.rejected_5h || signals.rejected_7d || is_plan_limit_text(&text_lower);
            let fable_exhausted = !account_exhausted && signals.rejected_fable_7d;
            let exhausted = account_exhausted || fable_exhausted;
            UpstreamHttpClassification {
                error_class: if exhausted {
                    ErrorClass::QuotaExhausted
                } else {
                    ErrorClass::RateLimit429
                },
                retryable: true,
                retry_same_account: signals.short_window_limited && !exhausted,
                auth_dead: false,
                refusal: false,
                reason: CompactString::const_new(if account_exhausted {
                    "account_quota_exhausted"
                } else if fable_exhausted {
                    "fable_rate_limited"
                } else {
                    "rate_limited_429"
                }),
                retry_after_sec: signals
                    .retry_after_sec
                    .or_else(|| parse_openai_429_reset_after_sec(raw, now_ms)),
                quota_exhausted_confirmed: parse_codex_quota_exhausted_confirmed(headers),
                ..Default::default()
            }
        }
        529 => UpstreamHttpClassification {
            error_class: ErrorClass::Overloaded529,
            retryable: true,
            retry_same_account: true,
            auth_dead: false,
            refusal: false,
            reason: CompactString::const_new("provider_overloaded"),
            retry_after_sec: signals.retry_after_sec,
            ..Default::default()
        },
        503 if is_runtime_queue_full_text(&text_lower) => UpstreamHttpClassification {
            error_class: ErrorClass::KernelBusy,
            retryable: true,
            retry_same_account: false,
            auth_dead: false,
            refusal: false,
            reason: CompactString::const_new("runtime_queue_full"),
            retry_after_sec: signals.retry_after_sec,
            ..Default::default()
        },
        503 if body_snippet.is_some_and(is_local_slot_capacity_body) => {
            UpstreamHttpClassification {
                error_class: ErrorClass::KernelBusy,
                retryable: true,
                retry_same_account: false,
                auth_dead: false,
                refusal: false,
                reason: CompactString::const_new("kernel_no_capacity"),
                retry_after_sec: signals.retry_after_sec,
                ..Default::default()
            }
        }
        503 if is_single_model_capacity_error(code, &text_lower) => UpstreamHttpClassification {
            error_class: ErrorClass::RateLimit429,
            retryable: true,
            retry_same_account: false,
            auth_dead: false,
            refusal: false,
            reason: CompactString::const_new(
                scheduler_core::health::MODEL_CAPACITY_RATE_LIMIT_SIGNATURE,
            ),
            retry_after_sec: signals.retry_after_sec,
            quota_exhausted_confirmed: Some(false),
            ..Default::default()
        },
        500..=599 => {
            if text_lower.contains("acp_models_uninitialized") {
                // CRAGGemini >= 0.6.18 already performs an in-process session/new retry plus a
                // full agy worker respawn before returning `acp_models_uninitialized`; skip
                // same-account retries and fail over immediately to another healthy account.
                UpstreamHttpClassification {
                    error_class: ErrorClass::Server5xx,
                    retryable: true,
                    retry_same_account: false,
                    auth_dead: false,
                    refusal: false,
                    reason: CompactString::const_new("acp_models_uninitialized"),
                    retry_after_sec: signals.retry_after_sec,
                    ..Default::default()
                }
            } else if text_lower.contains("acp_worker_draining") {
                UpstreamHttpClassification {
                    error_class: ErrorClass::Server5xx,
                    retryable: true,
                    retry_same_account: true,
                    auth_dead: false,
                    refusal: false,
                    reason: CompactString::const_new("acp_worker_draining"),
                    retry_after_sec: signals.retry_after_sec,
                    ..Default::default()
                }
            } else if signals.overloaded {
                UpstreamHttpClassification {
                    error_class: ErrorClass::Overloaded529,
                    retryable: true,
                    retry_same_account: true,
                    auth_dead: false,
                    refusal: false,
                    reason: CompactString::const_new("provider_overloaded"),
                    retry_after_sec: signals.retry_after_sec,
                    ..Default::default()
                }
            } else {
                UpstreamHttpClassification {
                    error_class: ErrorClass::Server5xx,
                    retryable: true,
                    retry_same_account: true,
                    auth_dead: false,
                    refusal: false,
                    reason: CompactString::const_new("upstream_5xx"),
                    retry_after_sec: signals.retry_after_sec,
                    ..Default::default()
                }
            }
        }
        404 if is_model_not_found_404(&text_lower) => UpstreamHttpClassification {
            error_class: ErrorClass::Client4xx,
            retryable: true,
            retry_same_account: false,
            auth_dead: false,
            refusal: false,
            reason: CompactString::const_new("model_not_found"),
            retry_after_sec: None,
            ..Default::default()
        },
        409 | 410 => UpstreamHttpClassification {
            error_class: ErrorClass::Client4xx,
            retryable: false,
            retry_same_account: false,
            auth_dead: false,
            refusal: false,
            reason: CompactString::const_new("upstream_error"),
            retry_after_sec: signals.retry_after_sec,
            ..Default::default()
        },
        404 | 405 | 413 | 415 | 422 => UpstreamHttpClassification {
            error_class: ErrorClass::Client4xx,
            retryable: false,
            retry_same_account: false,
            auth_dead: false,
            refusal: false,
            reason: CompactString::const_new("upstream_4xx"),
            retry_after_sec: None,
            ..Default::default()
        },
        _ => UpstreamHttpClassification {
            error_class: ErrorClass::Unknown,
            retryable: code >= 500,
            retry_same_account: false,
            auth_dead: false,
            refusal: false,
            reason: CompactString::const_new("upstream_error"),
            retry_after_sec: signals.retry_after_sec,
            ..Default::default()
        },
    }
}

/// Extract embedded Google / CRAGGemini retry delay (in seconds, rounded up, clamped to 30d)
/// from error bodies such as:
/// - `"retryDelay": "42s"` / `"retryDelay": "1500ms"` / `"retryDelay": "1.5s"`
/// - `retry-after-ms=45000`
/// - `Retry requires 12000ms wait` / `Provider requested 30000ms wait`
pub fn parse_google_retry_after_sec(text: &str) -> Option<u64> {
    if text.is_empty() {
        return None;
    }
    const MAX_RETRY_SEC: u64 = 30 * 86_400;
    let lower = text.to_ascii_lowercase();

    // 1. `retry-after-ms=<N>` / `retry requires <N>ms wait` / `provider requested <N>ms wait`
    for marker in [
        "retry-after-ms=",
        "retry-after-ms = ",
        "retry requires ",
        "provider requested ",
    ] {
        if let Some(idx) = lower.find(marker) {
            let rest = lower[idx + marker.len()..].trim_start();
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if !digits.is_empty() {
                if let Ok(ms) = digits.parse::<u64>() {
                    if ms > 0 {
                        return Some(ms.div_ceil(1000).clamp(1, MAX_RETRY_SEC));
                    }
                }
            }
        }
    }

    // 2. JSON `"retryDelay": "42s"` or `"retryDelay": "1500ms"`
    if let Some(idx) = lower.find("\"retrydelay\"") {
        let rest = &lower[idx + "\"retrydelay\"".len()..];
        if let Some(colon) = rest.find(':') {
            let after_colon = rest[colon + 1..].trim_start();
            let val_str = if let Some(stripped) = after_colon.strip_prefix('"') {
                stripped.split('"').next().unwrap_or("")
            } else {
                after_colon
                    .split(|c: char| !c.is_ascii_alphanumeric() && c != '.')
                    .next()
                    .unwrap_or("")
            }
            .trim();
            if let Some(ms_str) = val_str.strip_suffix("ms") {
                if let Ok(ms) = ms_str.trim().parse::<f64>() {
                    if ms.is_finite() && ms > 0.0 {
                        return Some(((ms / 1000.0).ceil() as u64).clamp(1, MAX_RETRY_SEC));
                    }
                }
            } else if let Some(s_str) = val_str.strip_suffix('s') {
                if let Ok(secs) = s_str.trim().parse::<f64>() {
                    if secs.is_finite() && secs > 0.0 {
                        return Some((secs.ceil() as u64).clamp(1, MAX_RETRY_SEC));
                    }
                }
            }
        }
    }

    None
}

fn is_gemini_context_overflow_text(text_lower: &str) -> bool {
    text_lower.contains("context_length_exceeded")
        || text_lower.contains("prompt is too long")
        || text_lower.contains("context length")
        || text_lower.contains("too many tokens")
        || text_lower.contains("input token count exceeds")
        || text_lower.contains("token count exceeds")
        || text_lower.contains("exceeds the maximum number of tokens")
        || text_lower.contains("request payload size exceeds")
        || text_lower.contains("prompt_part_too_long")
        || text_lower.contains("maxmessagetokens must be positive")
        || text_lower.contains("max_message_tokens must be positive")
        || text_lower.contains("acp systemprompt.append length")
        || text_lower.contains("compiled acp prompt length")
}

fn is_gemini_refusal_text(text_lower: &str) -> bool {
    is_refusal_text(text_lower)
        || text_lower.contains("gemini_content_rejected")
        || text_lower.contains("prohibited_content")
        || text_lower.contains("blocked by safety")
        || text_lower.contains("safety_ratings")
}

fn is_gemini_non_retryable_client_code(text_lower: &str) -> bool {
    text_lower.contains("unsupported_media_type")
        || text_lower.contains("gemini_invalid_request")
        || text_lower.contains("gemini_unsupported_turn")
        || text_lower.contains("gemini_inference_bad_input")
        || text_lower.contains("gemini_inference_tool_blocked")
        || text_lower.contains("gemini_inference_output_limit")
        || text_lower.contains("gemini_tool_call_required")
        || text_lower.contains("gemini_native_config_invalid")
        || text_lower.contains("gemini_subscription_sync_pending")
        || text_lower.contains("gemini_proxy_calibration_mismatch")
        || text_lower.contains("conversation_not_found")
}

fn is_gemini_account_quota_exhausted_text(text_lower: &str) -> bool {
    text_lower.contains("account_quota_exhausted")
        || text_lower.contains("insufficient_g1_credits_balance")
        || text_lower.contains("individual quota reached")
        || text_lower.contains("plan limit")
        || text_lower.contains("hit your limit")
        || text_lower.contains("daily limit")
        || text_lower.contains("weekly limit")
        || text_lower.contains("subscription quota")
}

fn is_gemini_capacity_or_rate_limit_text(text_lower: &str) -> bool {
    text_lower.contains("resource_exhausted")
        || text_lower.contains("resource has been exhausted")
        || text_lower.contains("model_capacity_exhausted")
        || text_lower.contains("no capacity available")
        || text_lower.contains("gemini_quota_exhausted")
        || text_lower.contains("rate_limit_exceeded")
        || text_lower.contains("cooldown_fast_fail")
        || text_lower.contains("quota exceeded")
        || text_lower.contains("too many requests")
}

/// ACP process failures carry worker stderr, so auth words in them are not account evidence.
/// An explicit 401/403 or verification demand from the upstream still is.
fn is_acp_process_5xx_error(code: u16, raw: &str) -> bool {
    if code < 500 {
        return false;
    }
    let acp_codes = [
        "acp_process_failed",
        "acp_turn_failed",
        "acp_executor_error",
        "acp_spawn_failed",
        "acp_stdio_error",
        "gemini_inference_invalid_output",
        // Startup failures append the worker's stderr to their message.
        "slot_handshake_failed",
        "agy_spawn_failed",
        "acp_startup_failed",
    ];
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) {
        let error = &val["error"];
        let upstream_rejected = [
            &val["upstream_status"],
            &error["upstream_status"],
            &error["code"],
        ]
        .iter()
        .any(|status| matches!(status.as_u64(), Some(401 | 403)))
            || [&val["status"], &error["status"]].iter().any(|status| {
                matches!(
                    status.as_str(),
                    Some("UNAUTHENTICATED" | "PERMISSION_DENIED")
                )
            })
            || is_identity_verification_required(&raw.to_ascii_lowercase());
        // The host keeps the ACP code in `worker_code`; a kernel stream frame keeps it in
        // `error.details[].reason`.
        let details = error["details"].as_array().into_iter().flatten();
        return !upstream_rejected
            && [&val["code"], &val["worker_code"], &error["code"]]
                .into_iter()
                .chain(details.map(|detail| &detail["reason"]))
                .filter_map(serde_json::Value::as_str)
                .any(|c| acp_codes.contains(&c.to_ascii_lowercase().as_str()));
    }
    let trimmed = raw.trim_start().to_ascii_lowercase();
    acp_codes.iter().any(|c| {
        trimmed.strip_prefix(c).is_some_and(|rest| {
            rest.is_empty() || rest.starts_with(':') || rest.starts_with(char::is_whitespace)
        })
    })
}

/// The host rewrites an ACP 401 to 502 and keeps the upstream verdict only in `upstream_status`.
fn is_acp_upstream_unauthorized(code: u16, raw: &str) -> bool {
    code >= 500
        && serde_json::from_str::<serde_json::Value>(raw).is_ok_and(|val| {
            val["upstream_status"].as_u64() == Some(401)
                && val["worker_code"]
                    .as_str()
                    .is_some_and(|worker| worker.starts_with("acp_"))
        })
}

fn gemini_auth_reason(text_lower: &str) -> Option<(&'static str, Option<&'static str>)> {
    if is_identity_verification_required(text_lower)
        || text_lower.contains("account verification required")
        || text_lower.contains("captcha required")
        || text_lower.contains("captcha_required")
        || (text_lower.contains("captcha") && text_lower.contains("verify"))
    {
        return Some((
            "gemini_account_verification_required",
            Some("VALIDATION_REQUIRED"),
        ));
    }
    if is_google_location_restriction(text_lower)
        || text_lower.contains("unsupported region")
        || text_lower.contains("location is not supported")
        || text_lower.contains("region is not supported")
        || text_lower.contains("not available in your region")
    {
        return Some(("gemini_location_unsupported", Some("UNSUPPORTED_REGION")));
    }
    (text_lower.contains("reauth_required")
        || text_lower.contains("gemini_auth_failed")
        || text_lower.contains("auth_dead")
        || text_lower.contains("authentication_error")
        || text_lower.contains("invalid api key")
        || text_lower.contains("invalid x-api-key")
        || text_lower.contains("gemini_oauth_required")
        || text_lower.contains("gemini_client_unsupported")
        || text_lower.contains("unauthenticated"))
    .then_some(("gemini_auth_failed", None))
}

fn is_gemini_maintenance_draining_text(text_lower: &str) -> bool {
    text_lower.contains("gemini_maintenance_draining")
        || text_lower.contains("acp_worker_draining")
        || text_lower.contains("kernel_stopping")
}

fn is_local_capacity_kernel_header(headers: &HeaderMap) -> bool {
    headers
        .get("x-kernel-error-scope")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("local_capacity"))
}

fn is_gemini_busy_or_conflict_text(text_lower: &str) -> bool {
    text_lower.contains("gemini_operation_busy")
        || text_lower.contains("gemini_session_conflict")
        || text_lower.contains("acp_tool_conflict_worker_cap")
        || text_lower.contains("acp_worker_capacity_exhausted")
        || text_lower.contains("acp_mcp_bridge_not_ready")
        || text_lower.contains("queue_full")
        || text_lower.contains("input_busy")
        || text_lower.contains("slot_busy")
        || is_gemini_maintenance_draining_text(text_lower)
        || is_runtime_queue_full_text(text_lower)
}

fn is_gemini_proxy_or_transport_text(text_lower: &str) -> bool {
    text_lower.contains("gemini_proxy_error")
        || text_lower.contains("gemini_proxy_unavailable")
        || is_proxy_edge_403(text_lower)
}

// Google verification instructions may mention a CAPTCHA or ask the user to
// disable a proxy. Only explicit transport evidence takes priority over them.
fn is_gemini_proxy_403(text_lower: &str) -> bool {
    is_edge_challenge(text_lower)
        || text_lower.contains("proxy error")
        || text_lower.contains("proxy_error")
        || text_lower.contains("proxy_unavailable")
        || text_lower.contains("proxy authentication required")
        || text_lower.contains("proxy connection failed")
}

fn is_gemini_worker_or_timeout_text(text_lower: &str) -> bool {
    text_lower.contains("gemini_native_worker_unavailable")
        || text_lower.contains("gemini_native_bridge_timeout")
        || text_lower.contains("gemini_inference_start_failed")
        || text_lower.contains("gemini_inference_timeout")
        || text_lower.contains("deadline_exceeded")
}

fn is_gemini_upstream_switch_text(text_lower: &str) -> bool {
    text_lower.contains("gemini_upstream_unavailable")
        || text_lower.contains("gemini_inference_failed")
        || text_lower.contains("gemini_inference_invalid_output")
        || text_lower.contains("gemini_host_protocol_error")
        || text_lower.contains("acp_models_uninitialized")
        || text_lower.contains("acp_worker_draining")
        || text_lower.contains("model_capacity_exhausted")
        || text_lower.contains("no capacity available")
        || text_lower.contains("\"status\":\"unavailable\"")
        || text_lower.contains("\"status\": \"unavailable\"")
        || text_lower.contains("\"status\":\"internal\"")
        || text_lower.contains("\"status\": \"internal\"")
}

fn is_gemini_upstream_overload_503_text(text_lower: &str) -> bool {
    is_overloaded_text(text_lower)
        || text_lower.contains("model_capacity_exhausted")
        || text_lower.contains("no capacity available")
        || text_lower.contains("\"status\":\"unavailable\"")
        || text_lower.contains("\"status\": \"unavailable\"")
        || text_lower.contains("\"upstream_reason\":\"unavailable\"")
        || text_lower.contains("\"upstream_reason\": \"unavailable\"")
        || text_lower.contains("gemini_upstream_unavailable")
        || text_lower.contains("upstream_unavailable")
        || text_lower.contains("upstream_overloaded")
        || text_lower.contains("provider_overloaded")
        || text_lower.contains("high demand")
        || text_lower.contains("service is currently unavailable")
        || text_lower.contains("service temporarily unavailable")
        || text_lower.contains("temporarily unavailable")
        || text_lower.contains("service unavailable")
        || text_lower == "unavailable"
        || text_lower.starts_with("unavailable:")
}

pub(crate) const IMAGE_GENERATION_BLOCKED: &str = "image_generation_blocked";

/// Only for CRAGGemini. `/messages` requests Gemini-native ErrorInfo, while
/// `/images/*` uses the raw envelope with a string `error` and top-level `code`.
pub fn is_craggemini_image_blocked(status: u16, body: &serde_json::Value) -> bool {
    status == 400
        && (body["error"]["details"][0]["reason"] == IMAGE_GENERATION_BLOCKED
            || (body["error"].is_string() && body["code"] == IMAGE_GENERATION_BLOCKED))
}

pub(crate) fn craggemini_image_error(
    status: u16,
    raw: Option<&str>,
) -> Option<UpstreamHttpClassification> {
    if status != 400 {
        return None;
    }
    let body: serde_json::Value = serde_json::from_str(raw?).ok()?;
    is_craggemini_image_blocked(status, &body).then(|| UpstreamHttpClassification {
        error_class: ErrorClass::Client4xx,
        reason: CompactString::const_new(IMAGE_GENERATION_BLOCKED),
        ..Default::default()
    })
}

/// Classify a CRAGGemini response. Direct providers cannot assert kernel reasons.
pub fn classify_gemini_upstream_response(
    status: StatusCode,
    headers: &HeaderMap,
    body_snippet: Option<&str>,
    now_ms: u64,
) -> UpstreamHttpClassification {
    if let Some(class) = craggemini_image_error(status.as_u16(), body_snippet) {
        return class;
    }
    classify_gemini_provider_response(status, headers, body_snippet, now_ms)
}

pub(crate) fn classify_gemini_provider_response(
    status: StatusCode,
    headers: &HeaderMap,
    body_snippet: Option<&str>,
    now_ms: u64,
) -> UpstreamHttpClassification {
    let raw = body_snippet.unwrap_or("");
    let text_lower = raw.to_ascii_lowercase();
    let code = status.as_u16();
    let retry_after_sec =
        parse_retry_after_sec(headers, now_ms).or_else(|| parse_google_retry_after_sec(raw));

    // A proxy can echo an upstream credential error in its own 403 response.
    // Never let that text install an account lock, including on the SSE path.
    if code == 403 && is_gemini_proxy_403(&text_lower) {
        return UpstreamHttpClassification {
            error_class: ErrorClass::Transport,
            retryable: true,
            reason: CompactString::const_new("gemini_proxy_error"),
            html_or_edge_403: true,
            retry_after_sec,
            ..Default::default()
        };
    }

    if is_gemini_refusal_text(&text_lower) {
        return UpstreamHttpClassification {
            error_class: ErrorClass::Refusal,
            retryable: false,
            retry_same_account: false,
            auth_dead: false,
            refusal: true,
            reason: CompactString::const_new("gemini_content_rejected"),
            retry_after_sec: None,
            ..Default::default()
        };
    }

    if code == 403
        && (text_lower.contains("license_invalid") || text_lower.contains("crag_license_denied"))
    {
        return UpstreamHttpClassification {
            error_class: ErrorClass::AuthError,
            retryable: true,
            auth_dead: true,
            reason: CompactString::const_new("crag_license_denied"),
            ..Default::default()
        };
    }

    if is_license_error_text(&text_lower) {
        return UpstreamHttpClassification {
            error_class: ErrorClass::Client4xx,
            retryable: false,
            retry_same_account: false,
            auth_dead: false,
            refusal: false,
            reason: CompactString::const_new("crag_license_denied"),
            retry_after_sec: None,
            ..Default::default()
        };
    }

    if is_gemini_context_overflow_text(&text_lower) {
        return UpstreamHttpClassification {
            error_class: ErrorClass::ContextTooLong,
            retryable: false,
            retry_same_account: false,
            auth_dead: false,
            refusal: false,
            reason: CompactString::const_new("context_length_exceeded"),
            retry_after_sec: None,
            ..Default::default()
        };
    }

    if code == 403 && is_google_client_terms_rejection(&text_lower) {
        // Recoverable: stop scheduling this account until the client is changed, never a ban.
        return UpstreamHttpClassification {
            error_class: ErrorClass::AuthError,
            retryable: true,
            retry_same_account: false,
            auth_dead: true,
            refusal: false,
            reason: CompactString::const_new("gemini_client_unsupported"),
            retry_after_sec,
            wording_only_ban: false,
            upstream_reason: Some(CompactString::const_new(
                "GOOGLE_TOS_NOT_SUPPORTED_BY_CLIENT",
            )),
            action_url: extract_google_action_url(raw),
            ..Default::default()
        };
    }

    if is_permanent_ban_text(&text_lower) {
        return UpstreamHttpClassification {
            error_class: ErrorClass::PermanentBan,
            retryable: true,
            retry_same_account: false,
            auth_dead: true,
            refusal: false,
            reason: CompactString::const_new("gemini_account_suspended"),
            retry_after_sec,
            wording_only_ban: is_wording_only_ban_text(&text_lower),
            upstream_reason: extract_structured_upstream_reason(&text_lower),
            action_url: extract_google_action_url(raw),
            ..Default::default()
        };
    }

    let auth = gemini_auth_reason(&text_lower)
        .filter(|_| !is_acp_process_5xx_error(code, raw))
        .or_else(|| {
            is_acp_upstream_unauthorized(code, raw).then_some(("gemini_auth_failed", None))
        });
    if let Some((reason, upstream_reason)) = auth {
        return UpstreamHttpClassification {
            error_class: ErrorClass::AuthError,
            retryable: true,
            retry_same_account: false,
            auth_dead: true,
            refusal: false,
            reason: CompactString::const_new(reason),
            retry_after_sec,
            wording_only_ban: false,
            upstream_reason: upstream_reason
                .map(CompactString::const_new)
                .or_else(|| extract_structured_upstream_reason(&text_lower)),
            action_url: extract_google_action_url(raw),
            ..Default::default()
        };
    }

    if text_lower.contains("gemini_model_unavailable") {
        return UpstreamHttpClassification {
            error_class: ErrorClass::Server5xx,
            retryable: true,
            retry_same_account: false,
            auth_dead: false,
            refusal: false,
            reason: CompactString::const_new("gemini_model_unavailable"),
            retry_after_sec: None,
            ..Default::default()
        };
    }

    if is_gemini_maintenance_draining_text(&text_lower) {
        return UpstreamHttpClassification {
            error_class: ErrorClass::KernelBusy,
            retryable: true,
            retry_same_account: true,
            auth_dead: false,
            refusal: false,
            reason: CompactString::const_new("gemini_maintenance_draining"),
            retry_after_sec: None,
            ..Default::default()
        };
    }

    if is_local_capacity_kernel_header(headers) || is_gemini_busy_or_conflict_text(&text_lower) {
        let reason = if text_lower.contains("acp_tool_conflict_worker_cap") {
            "acp_tool_conflict_worker_cap"
        } else if text_lower.contains("acp_worker_capacity_exhausted") {
            "acp_worker_capacity_exhausted"
        } else if text_lower.contains("acp_mcp_bridge_not_ready") {
            "acp_mcp_bridge_not_ready"
        } else if text_lower.contains("queue_full") {
            "queue_full"
        } else if text_lower.contains("input_busy") {
            "input_busy"
        } else if text_lower.contains("slot_busy") {
            "slot_busy"
        } else {
            "gemini_operation_busy"
        };
        return UpstreamHttpClassification {
            error_class: ErrorClass::KernelBusy,
            retryable: true,
            retry_same_account: false,
            auth_dead: false,
            refusal: false,
            reason: CompactString::const_new(reason),
            retry_after_sec,
            ..Default::default()
        };
    }

    if is_gemini_proxy_or_transport_text(&text_lower) {
        return UpstreamHttpClassification {
            error_class: ErrorClass::Transport,
            retryable: true,
            retry_same_account: false,
            auth_dead: false,
            refusal: false,
            reason: CompactString::const_new("gemini_proxy_error"),
            retry_after_sec,
            ..Default::default()
        };
    }

    if is_gemini_worker_or_timeout_text(&text_lower) {
        return UpstreamHttpClassification {
            error_class: ErrorClass::Timeout,
            retryable: true,
            retry_same_account: false,
            auth_dead: false,
            refusal: false,
            reason: CompactString::const_new("gemini_inference_timeout"),
            retry_after_sec,
            ..Default::default()
        };
    }

    if code == 503 && is_gemini_upstream_overload_503_text(&text_lower) {
        let is_model_cap = text_lower.contains("model_capacity_exhausted")
            || text_lower.contains("no capacity available");
        return UpstreamHttpClassification {
            error_class: ErrorClass::Overloaded529,
            retryable: true,
            retry_same_account: false,
            auth_dead: false,
            refusal: false,
            reason: CompactString::const_new(if is_model_cap {
                "model_capacity_exhausted"
            } else {
                "provider_overloaded"
            }),
            retry_after_sec,
            upstream_reason: is_model_cap
                .then_some(CompactString::const_new("MODEL_CAPACITY_EXHAUSTED")),
            ..Default::default()
        };
    }

    if code == 429
        || (!matches!(code, 400 | 401 | 403)
            && (is_gemini_account_quota_exhausted_text(&text_lower)
                || is_gemini_capacity_or_rate_limit_text(&text_lower)))
    {
        let account_exhausted = is_gemini_account_quota_exhausted_text(&text_lower);
        return UpstreamHttpClassification {
            error_class: if account_exhausted {
                ErrorClass::QuotaExhausted
            } else {
                ErrorClass::RateLimit429
            },
            retryable: true,
            retry_same_account: false,
            auth_dead: false,
            refusal: false,
            reason: CompactString::const_new(if account_exhausted {
                "account_quota_exhausted"
            } else {
                "gemini_rate_limit_429"
            }),
            retry_after_sec,
            ..Default::default()
        };
    }

    if is_gemini_non_retryable_client_code(&text_lower) {
        return UpstreamHttpClassification {
            error_class: ErrorClass::Client4xx,
            retryable: false,
            retry_same_account: false,
            auth_dead: false,
            refusal: false,
            reason: CompactString::const_new("gemini_invalid_request"),
            retry_after_sec: None,
            ..Default::default()
        };
    }

    if matches!(code, 500..=599) && is_gemini_upstream_switch_text(&text_lower) {
        let overloaded = code == 529
            || is_overloaded_text(&text_lower)
            || (matches!(code, 502 | 503) && is_gemini_upstream_overload_503_text(&text_lower))
            || text_lower.contains("model_capacity_exhausted")
            || text_lower.contains("no capacity available")
            || text_lower.contains("\"status\":\"unavailable\"")
            || text_lower.contains("\"status\": \"unavailable\"");
        return UpstreamHttpClassification {
            error_class: if overloaded {
                ErrorClass::Overloaded529
            } else {
                ErrorClass::Server5xx
            },
            retryable: true,
            retry_same_account: false,
            auth_dead: false,
            refusal: false,
            reason: CompactString::const_new(if text_lower.contains("acp_models_uninitialized") {
                "acp_models_uninitialized"
            } else if overloaded {
                "provider_overloaded"
            } else {
                "gemini_upstream_unavailable"
            }),
            retry_after_sec,
            ..Default::default()
        };
    }

    let mut base = classify_upstream_http_response(status, headers, body_snippet, now_ms);
    // The shared HTTP classifier treats PERMISSION_DENIED and Forbidden as
    // auth_dead. On Gemini, only the explicit evidence handled above warrants
    // reauthorization. Keep failover and let the timed penalty expire on its own.
    if code == 403 && matches!(base.reason.as_str(), "upstream_403" | "auth_dead") {
        base.reason = CompactString::const_new("upstream_403");
        base.auth_dead = false;
    }
    if base.retry_after_sec.is_none() {
        base.retry_after_sec = retry_after_sec;
    }
    // For Gemini 5xx / timeout / overloaded / 401 / 403 errors, prefer switching accounts immediately
    // rather than burning retries on the failing Gemini account.
    if base.retryable && matches!(code, 401 | 403 | 408 | 429 | 500..=599) {
        base.retry_same_account = false;
    }
    base
}

/// Classify a decoded pre-commit Gemini SSE error (`status`, `code`, `message`) with optional
/// raw JSON error frame via the same SSOT.
pub fn classify_gemini_canonical_error_with_raw(
    status: u16,
    code: &str,
    message: &str,
    raw_json: Option<&str>,
) -> UpstreamHttpClassification {
    let http_status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    let base = if code.is_empty() {
        message.to_owned()
    } else if message.is_empty() {
        code.to_owned()
    } else {
        format!("{code}: {message}")
    };
    let raw_trimmed = raw_json.map(str::trim).filter(|s| !s.is_empty());
    let classify_text = match (base.is_empty(), raw_trimmed) {
        // An ACP 5xx is judged from its structured frame; a `code: message` prefix would hide it.
        (_, Some(raw))
            if is_acp_process_5xx_error(status, raw)
                || is_acp_upstream_unauthorized(status, raw) =>
        {
            raw.to_owned()
        }
        (true, Some(raw)) => raw.to_owned(),
        (false, Some(raw)) => format!("{base}\n{raw}"),
        (_, None) => base,
    };
    let mut class =
        classify_gemini_provider_response(http_status, &HeaderMap::new(), Some(&classify_text), 0);
    if let Some(raw) = raw_trimmed {
        let raw_lower = raw.to_ascii_lowercase();
        class.action_url = extract_google_action_url(raw).or(class.action_url);
        if class.upstream_reason.is_none() {
            class.upstream_reason = extract_structured_upstream_reason(&raw_lower);
        }
        if !matches!(
            class.error_class,
            ErrorClass::Refusal | ErrorClass::ContextTooLong
        ) && is_identity_verification_required(&raw_lower)
        {
            class.error_class = ErrorClass::AuthError;
            class.reason = CompactString::const_new("gemini_account_verification_required");
            class.auth_dead = true;
            class.retryable = true;
            class.retry_same_account = false;
            if class.upstream_reason.is_none() {
                class.upstream_reason = Some(CompactString::const_new("VALIDATION_REQUIRED"));
            }
        }
    }
    class
}

/// Classify a decoded pre-commit Gemini SSE error (`status`, `code`, `message`) via the same SSOT.
pub fn classify_gemini_canonical_error(
    status: u16,
    code: &str,
    message: &str,
) -> UpstreamHttpClassification {
    classify_gemini_canonical_error_with_raw(status, code, message, None)
}

/// Push parsed passive quota headers directly into the in-process `SchedulerEngine`
/// under `TelemetrySource::DataPlane` (single-writer SSOT).
pub fn apply_passive_quota_headers(
    engine: &SchedulerEngine,
    node_key: NodeKey,
    headers: &HeaderMap,
) -> Option<TelemetryBatchResponse> {
    if node_key.starts_with("codex_vm:") {
        return None;
    }
    let now_ms = engine.now_ms();
    let parsed = parse_anthropic_ratelimit_headers(headers)
        .or_else(|| parse_codex_ratelimit_headers(headers, now_ms));
    let credits = parse_codex_credits_headers(headers, now_ms);
    if parsed.is_none() && credits.is_none() {
        return None;
    }
    let q = parsed.unwrap_or_default();
    let upd = NodeTelemetryUpdate {
        node_key,
        quota_util_5h_pct: q.quota_util_5h_pct,
        quota_util_7d_pct: q.quota_util_7d_pct,
        quota_reset_5h_at_ms: q.quota_reset_5h_at_ms.map(Some),
        quota_reset_7d_at_ms: q.quota_reset_7d_at_ms.map(Some),
        has_spendable_credits: credits.as_ref().map(CodexCreditsHeaders::is_spendable),
        codex_credits_expires_at_ms: credits.as_ref().map(CodexCreditsHeaders::expires_at_ms),
        codex_credits_balance: credits
            .as_ref()
            .map(|c| c.balance.as_deref().map(CompactString::from)),
        ..Default::default()
    };
    Some(engine.update_telemetry_from(
        TelemetrySource::DataPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::DataPlane,
            nodes: vec![upd],
        },
    ))
}

/// Push full passive upstream signals (5h/7d/fable utilization, resets, rejected windows,
/// and `auth_dead` hard unschedulable lock) into the in-process `SchedulerEngine` under
/// `TelemetrySource::DataPlane`.
pub fn apply_upstream_response_telemetry(
    engine: &SchedulerEngine,
    node_key: NodeKey,
    status: StatusCode,
    headers: &HeaderMap,
    body_snippet: Option<&str>,
) -> Option<TelemetryBatchResponse> {
    if node_key.starts_with("codex_vm:") {
        return None;
    }
    apply_response_at(
        engine,
        node_key,
        status,
        headers,
        body_snippet,
        ResponseSample::Other,
    )
}

/// [`apply_upstream_response_telemetry`] for one upstream attempt that began at
/// `attempt_started_at_ms`. The scheduler compares that start time with the slot's latest
/// OAuth rotation to recognise an `auth_dead` observation that only reports the access token
/// the rotation replaced (#4740).
pub fn apply_upstream_attempt_response_telemetry(
    engine: &SchedulerEngine,
    node_key: NodeKey,
    status: StatusCode,
    headers: &HeaderMap,
    body_snippet: Option<&str>,
    attempt_started_at_ms: u64,
) -> Option<TelemetryBatchResponse> {
    if node_key.starts_with("codex_vm:") {
        return None;
    }
    apply_response_at(
        engine,
        node_key,
        status,
        headers,
        body_snippet,
        ResponseSample::Attempt(attempt_started_at_ms),
    )
}

pub(crate) enum ResponseSample<'a> {
    Other,
    /// A Claude attempt that began at the carried epoch ms.
    Attempt(u64),
    Codex(u64, &'a scheduler_proto::CodexGrant),
}

pub(crate) fn apply_response_at(
    engine: &SchedulerEngine,
    node_key: NodeKey,
    status: StatusCode,
    headers: &HeaderMap,
    body_snippet: Option<&str>,
    sample: ResponseSample<'_>,
) -> Option<TelemetryBatchResponse> {
    let now_ms = match sample {
        ResponseSample::Other | ResponseSample::Attempt(_) => engine.now_ms(),
        ResponseSample::Codex(at, _) => at,
    };
    let signals = parse_passive_upstream_signals(status, headers, body_snippet, now_ms);

    let util_5h = signals.quota.quota_util_5h_pct.or(if signals.rejected_5h {
        Some(100.0)
    } else {
        None
    });
    let util_7d = signals.quota.quota_util_7d_pct.or(if signals.rejected_7d {
        Some(100.0)
    } else {
        None
    });
    let util_fable_7d = signals
        .quota_fable_util_7d_pct
        .or(if signals.rejected_fable_7d {
            Some(100.0)
        } else {
            None
        });

    let mode = engine.credential_health_mode_for(&node_key);
    let suppress_wording_ban_lock = mode == scheduler_proto::CredentialHealthMode::Enforce
        && body_snippet.is_some_and(|b| {
            is_wording_only_ban_text(&b.to_ascii_lowercase()) || is_openai_unauthorized_detail(b)
        });
    let mut auth_dead_reason = signals.auth_dead.then(|| {
        signals
            .auth_dead_reason
            .unwrap_or_else(|| CompactString::const_new("auth_dead"))
    });
    if suppress_wording_ban_lock || engine.uses_gemini_model_test(&node_key) {
        auth_dead_reason = None;
    } else if status == StatusCode::FORBIDDEN && node_key.starts_with("gemini_env:") {
        // Passive telemetry precedes the release report. Use the same specific
        // evidence here so that the first observation cannot install a reauth lock.
        let class = classify_gemini_upstream_response(status, headers, body_snippet, now_ms);
        auth_dead_reason = match class.reason.as_str() {
            _ if !class.auth_dead => None,
            "gemini_auth_failed" | "crag_license_denied" => {
                Some(CompactString::const_new("auth_dead"))
            }
            "gemini_account_verification_required" => {
                Some(CompactString::const_new("verification_required"))
            }
            "gemini_location_unsupported" => Some(CompactString::const_new("location_unsupported")),
            "gemini_client_unsupported" => Some(CompactString::const_new("client_unsupported")),
            _ => auth_dead_reason,
        };
    }

    let has_any = util_5h.is_some()
        || util_7d.is_some()
        || util_fable_7d.is_some()
        || signals.quota.quota_reset_5h_at_ms.is_some()
        || signals.quota.quota_reset_7d_at_ms.is_some()
        || signals.quota_reset_fable_at_ms.is_some()
        || signals.codex_credits.is_some()
        || auth_dead_reason.is_some();

    if !has_any {
        return None;
    }

    // When a rejected 5h/7d/7d_oi reading carries no valid future upstream window reset timestamp,
    // attach a bounded fallback scheduling expiry (derived from `Retry-After` when present, or a
    // 5-minute default cap) so a cold-started slot with `anthropic_quota` gating enabled and
    // `usage_probe` disabled is never permanently bricked at 100% after its cooldown elapses.
    // Real upstream future window resets are strictly preserved (#4590).
    const NO_RESET_REJECT_DEFAULT_TTL_MS: u64 = 5 * 60_000;
    const NO_RESET_REJECT_MAX_TTL_MS: u64 = 3_600_000;
    let fallback_reject_expiry_ms = |rejected: bool, real_reset: Option<u64>| -> Option<u64> {
        if !rejected || real_reset.is_some_and(|r| r > now_ms) || now_ms == 0 {
            return None;
        }
        let ttl_ms = signals
            .retry_after_sec
            .filter(|&s| s > 0)
            .map(|s| s.saturating_mul(1000))
            .unwrap_or(NO_RESET_REJECT_DEFAULT_TTL_MS)
            .min(NO_RESET_REJECT_MAX_TTL_MS);
        Some(now_ms.saturating_add(ttl_ms))
    };
    let quota_5h_fallback_expires_at_ms =
        fallback_reject_expiry_ms(signals.rejected_5h, signals.quota.quota_reset_5h_at_ms);
    let quota_7d_fallback_expires_at_ms =
        fallback_reject_expiry_ms(signals.rejected_7d, signals.quota.quota_reset_7d_at_ms);
    let quota_fable_7d_fallback_expires_at_ms =
        fallback_reject_expiry_ms(signals.rejected_fable_7d, signals.quota_reset_fable_at_ms);

    let upd = NodeTelemetryUpdate {
        node_key,
        schedulable: auth_dead_reason.as_ref().map(|_| false),
        unschedulable_reason: auth_dead_reason.map(Some),
        // The scheduler reads this only on an `auth_dead` lock; the other updates carry it
        // for uniformity and ignore it.
        attempt_started_at_ms: match sample {
            ResponseSample::Attempt(started_at_ms) => Some(started_at_ms),
            ResponseSample::Other | ResponseSample::Codex(..) => None,
        },
        quota_util_5h_pct: util_5h,
        quota_util_7d_pct: util_7d,
        quota_fable_util_7d_pct: util_fable_7d,
        quota_reset_5h_at_ms: signals.quota.quota_reset_5h_at_ms.map(Some),
        quota_reset_7d_at_ms: signals.quota.quota_reset_7d_at_ms.map(Some),
        quota_reset_fable_7d_at_ms: signals.quota_reset_fable_at_ms.map(Some),
        quota_5h_fallback_expires_at_ms,
        quota_7d_fallback_expires_at_ms,
        quota_fable_7d_fallback_expires_at_ms,
        has_spendable_credits: signals
            .codex_credits
            .as_ref()
            .map(CodexCreditsHeaders::is_spendable),
        codex_credits_expires_at_ms: signals
            .codex_credits
            .as_ref()
            .map(CodexCreditsHeaders::expires_at_ms),
        codex_credits_balance: signals
            .codex_credits
            .as_ref()
            .map(|c| c.balance.as_deref().map(CompactString::from)),
        ..Default::default()
    };

    let source = TelemetrySource::DataPlane;
    let req = TelemetryBatchRequest {
        source,
        nodes: vec![upd],
    };
    Some(match sample {
        ResponseSample::Other | ResponseSample::Attempt(_) => {
            engine.update_telemetry_from(source, req)
        }
        ResponseSample::Codex(at, grant) => engine.update_telemetry_from_at(source, req, at, grant),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::{HeaderName, HeaderValue};

    fn header_map(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(
                HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        h
    }

    /// #4016: the passive persist event keeps every unified window (5h / 7d / 7d_oi) verbatim:
    /// raw ratios (zero included), reset header text and upstream status strings.
    #[test]
    fn anthropic_quota_persist_event_keeps_raw_5h_7d_and_7d_oi_windows() {
        let h = header_map(&[
            ("anthropic-ratelimit-unified-5h-utilization", "0"),
            ("anthropic-ratelimit-unified-5h-reset", "1800000000"),
            ("anthropic-ratelimit-unified-5h-status", "allowed"),
            ("anthropic-ratelimit-unified-7d-utilization", "0.42"),
            ("anthropic-ratelimit-unified-7d-reset", "1800500000"),
            ("anthropic-ratelimit-unified-7d-status", "allowed_warning"),
            ("anthropic-ratelimit-unified-7d_oi-utilization", "0.13"),
            ("anthropic-ratelimit-unified-7d_oi-reset", "1800600000"),
            ("anthropic-ratelimit-unified-7d_oi-status", "allowed"),
            (
                "anthropic-ratelimit-unified-representative-claim",
                "five_hour",
            ),
            ("anthropic-ratelimit-unified-overage-status", "rejected"),
        ]);
        let ev = extract_anthropic_quota_persist_event(
            " vm-a ",
            "acct-a",
            StatusCode::OK,
            &h,
            1_700_000_000_123,
            1_700_000_000_000,
        )
        .expect("unified headers present");
        assert_eq!(ev.vm_id, "vm-a");
        assert_eq!(ev.account_id, "acct-a");
        assert_eq!(ev.sampled_at_ms, 1_700_000_000_123);
        assert_eq!(ev.request_started_at_ms, 1_700_000_000_000);
        assert_eq!(ev.http_status, 200);
        assert_eq!(
            ev.five_hour,
            Some(AnthropicQuotaWindowHeader {
                utilization: Some(0.0),
                reset: Some("1800000000".into()),
                status: Some("allowed".into()),
            })
        );
        let w7 = ev.window("7d").unwrap();
        assert_eq!(w7.utilization, Some(0.42), "no f32 percent round trip");
        assert_eq!(w7.status.as_deref(), Some("allowed_warning"));
        let oi = ev.window("7d_oi").unwrap();
        assert_eq!(oi.utilization, Some(0.13));
        assert_eq!(oi.reset.as_deref(), Some("1800600000"));
        assert_eq!(ev.representative_claim.as_deref(), Some("five_hour"));
        assert_eq!(ev.overage_status.as_deref(), Some("rejected"));
    }

    #[test]
    fn anthropic_quota_persist_event_requires_unified_headers_and_identity() {
        let none = header_map(&[("anthropic-ratelimit-requests-remaining", "10")]);
        assert!(
            extract_anthropic_quota_persist_event("vm", "acct", StatusCode::OK, &none, 1, 1)
                .is_none()
        );
        let some = header_map(&[("anthropic-ratelimit-unified-5h-status", "rejected")]);
        assert!(
            extract_anthropic_quota_persist_event("", "acct", StatusCode::OK, &some, 1, 1)
                .is_none()
        );
        assert!(
            extract_anthropic_quota_persist_event("vm", " ", StatusCode::OK, &some, 1, 1).is_none()
        );
        let ev = extract_anthropic_quota_persist_event(
            "vm",
            "acct",
            StatusCode::TOO_MANY_REQUESTS,
            &some,
            1,
            1,
        )
        .unwrap();
        assert_eq!(ev.http_status, 429);
        assert_eq!(
            ev.five_hour.unwrap().status.as_deref(),
            Some("rejected"),
            "status-only window still surfaces"
        );
        assert!(ev.seven_day.is_none());
    }

    #[test]
    fn parse_retry_after_sec_supports_http_date_imf_fixdate_rfc850_and_asctime() {
        // Wed, 21 Oct 2015 07:28:00 GMT == 1445412480000 ms
        let target_ms = 1_445_412_480_000u64;
        let now_ms = target_ms - 12_300; // 12.3s before target -> rounds up to 13s

        for fmt in [
            "Wed, 21 Oct 2015 07:28:00 GMT",
            "Wednesday, 21-Oct-15 07:28:00 GMT",
            "Wed Oct 21 07:28:00 2015",
        ] {
            let mut headers = HeaderMap::new();
            headers.insert("retry-after", HeaderValue::from_static(fmt));
            assert_eq!(parse_retry_after_sec(&headers, now_ms), Some(13), "{fmt}");
            assert_eq!(parse_retry_after_sec(&headers, target_ms), None, "{fmt}");
            assert_eq!(
                parse_retry_after_sec(&headers, target_ms + 5_000),
                None,
                "{fmt}"
            );
        }

        // Single-digit day asctime + numeric + RFC3339 + invalid HTTP-date
        let mut h_asctime = HeaderMap::new();
        h_asctime.insert(
            "retry-after",
            HeaderValue::from_static("Sun Nov  6 08:49:37 1994"),
        );
        assert_eq!(
            parse_retry_after_sec(&h_asctime, 784_111_777_000 - 5_000),
            Some(5)
        );

        let mut h_bad = HeaderMap::new();
        h_bad.insert(
            "retry-after",
            HeaderValue::from_static("Wed, 31 Feb 2015 07:28:00 GMT"),
        );
        assert_eq!(parse_retry_after_sec(&h_bad, 0), None);
    }

    #[test]
    fn fable_7d_oi_429_with_allowed_5h_and_7d_classifies_as_fable_rate_limited_with_7d_oi_reset() {
        let mut headers = HeaderMap::new();
        headers.insert("retry-after", HeaderValue::from_static("100249"));
        headers.insert(
            "anthropic-ratelimit-unified-5h-status",
            HeaderValue::from_static("allowed"),
        );
        headers.insert(
            "anthropic-ratelimit-unified-5h-utilization",
            HeaderValue::from_static("0.0"),
        );
        headers.insert(
            "anthropic-ratelimit-unified-5h-reset",
            HeaderValue::from_static("1796770000"),
        );
        headers.insert(
            "anthropic-ratelimit-unified-7d-status",
            HeaderValue::from_static("allowed"),
        );
        headers.insert(
            "anthropic-ratelimit-unified-7d-utilization",
            HeaderValue::from_static("0.55"),
        );
        headers.insert(
            "anthropic-ratelimit-unified-7d-reset",
            HeaderValue::from_static("1797100000"),
        );
        headers.insert(
            "anthropic-ratelimit-unified-7d_oi-status",
            HeaderValue::from_static("rejected"),
        );
        headers.insert(
            "anthropic-ratelimit-unified-7d_oi-utilization",
            HeaderValue::from_static("1.0"),
        );
        headers.insert(
            "anthropic-ratelimit-unified-7d_oi-reset",
            HeaderValue::from_static("1796857200"),
        );
        headers.insert(
            "anthropic-ratelimit-unified-representative-claim",
            HeaderValue::from_static("seven_day_overage_included"),
        );

        let cls = classify_upstream_http_response(
            StatusCode::TOO_MANY_REQUESTS,
            &headers,
            Some(
                r#"{"type":"error","error":{"type":"rate_limit_error","message":"Rate limited"}}"#,
            ),
            1_796_756_951_000,
        );
        assert_eq!(cls.error_class, ErrorClass::QuotaExhausted);
        assert_eq!(cls.reason.as_str(), "fable_rate_limited");
        assert!(!cls.retry_same_account);
        assert_eq!(cls.retry_after_sec, Some(100_249));

        let qh = to_scheduler_quota_headers(&headers).expect("quota headers present");
        assert_eq!(qh.quota_util_5h_pct, Some(0.0));
        assert_eq!(qh.quota_util_7d_pct, Some(55.0));
        assert_eq!(qh.resets_at_ms, Some(1_796_857_200_000));
    }

    #[test]
    fn fable_7d_oi_rejected_without_its_own_reset_header_falls_back_to_requests_reset() {
        let mut headers = HeaderMap::new();
        for (name, value) in [
            ("anthropic-ratelimit-unified-5h-status", "allowed"),
            ("anthropic-ratelimit-unified-5h-reset", "1796770000"),
            ("anthropic-ratelimit-unified-7d-status", "allowed"),
            ("anthropic-ratelimit-unified-7d-reset", "1797100000"),
            ("anthropic-ratelimit-unified-7d_oi-status", "rejected"),
            ("anthropic-ratelimit-requests-reset", "2026-12-12T00:00:00Z"),
        ] {
            headers.insert(
                HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_static(value),
            );
        }
        let qh = to_scheduler_quota_headers(&headers).expect("quota headers present");
        // 2026-12-12T00:00:00Z, not the earlier 5h reset that an account-level rejection would use.
        assert_eq!(qh.resets_at_ms, Some(1_797_033_600_000));
    }

    #[test]
    fn fable_7d_oi_rejected_together_with_5h_or_7d_stays_account_level() {
        for (rejected_window, other_window, reset_5h, reset_7d, expected_reset_ms) in [
            ("5h", "7d", "1796770000", "1797100000", 1_796_770_000_000),
            ("7d", "5h", "1796770000", "1797100000", 1_797_100_000_000),
        ] {
            let mut headers = HeaderMap::new();
            for (name, value) in [
                (
                    format!("anthropic-ratelimit-unified-{rejected_window}-status"),
                    "rejected",
                ),
                (
                    format!("anthropic-ratelimit-unified-{other_window}-status"),
                    "allowed",
                ),
                ("anthropic-ratelimit-unified-5h-reset".to_owned(), reset_5h),
                ("anthropic-ratelimit-unified-7d-reset".to_owned(), reset_7d),
                (
                    "anthropic-ratelimit-unified-7d_oi-status".to_owned(),
                    "rejected",
                ),
                (
                    "anthropic-ratelimit-unified-7d_oi-reset".to_owned(),
                    "1796857200",
                ),
                (
                    "anthropic-ratelimit-unified-representative-claim".to_owned(),
                    "seven_day_overage_included",
                ),
            ] {
                headers.insert(
                    HeaderName::from_bytes(name.as_bytes()).unwrap(),
                    HeaderValue::from_str(value).unwrap(),
                );
            }
            let cls = classify_upstream_http_response(
                StatusCode::TOO_MANY_REQUESTS,
                &headers,
                Some(
                    r#"{"type":"error","error":{"type":"rate_limit_error","message":"Rate limited"}}"#,
                ),
                1_796_756_951_000,
            );
            assert_eq!(
                cls.error_class,
                ErrorClass::QuotaExhausted,
                "{rejected_window}"
            );
            assert_eq!(
                cls.reason.as_str(),
                "account_quota_exhausted",
                "{rejected_window}"
            );
            // The account-level reset (earliest of 5h/7d) still wins; 7d_oi must not stretch it.
            let qh = to_scheduler_quota_headers(&headers).expect("quota headers present");
            assert_eq!(
                qh.resets_at_ms,
                Some(expected_reset_ms),
                "{rejected_window}"
            );
        }
    }

    #[test]
    fn parse_google_retry_after_sec_extracts_embedded_durations() {
        assert_eq!(
            parse_google_retry_after_sec(r#"{"error":{"details":[{"retryDelay":"42s"}]}}"#),
            Some(42)
        );
        assert_eq!(
            parse_google_retry_after_sec(r#"{"retryDelay": "1500ms"}"#),
            Some(2)
        );
        assert_eq!(
            parse_google_retry_after_sec("upstream failed retry-after-ms=12000"),
            Some(12)
        );
        assert_eq!(
            parse_google_retry_after_sec("Retry requires 5001ms wait, exceeds retry.maxDelayMs"),
            Some(6)
        );
        assert_eq!(parse_google_retry_after_sec("no delay here"), None);
    }

    #[test]
    fn http_context_overflow_matches_stream_code_without_retry() {
        for message in [
            "Your input exceeds the context window of this model.",
            "context_length_exceeded",
            "maximum context length",
        ] {
            let result = classify_upstream_http_response(
                StatusCode::BAD_REQUEST,
                &HeaderMap::new(),
                Some(message),
                0,
            );
            assert_eq!(result.reason.as_str(), "context_length_exceeded");
            assert_eq!(result.error_class, ErrorClass::ContextTooLong);
            assert!(!result.retryable && !result.retry_same_account);
        }
        for message in [
            "invalid context window setting",
            "uploaded file exceeds the maximum file size of 20 MB",
            "unsupported image format",
        ] {
            let invalid = classify_upstream_http_response(
                StatusCode::BAD_REQUEST,
                &HeaderMap::new(),
                Some(message),
                0,
            );
            assert_eq!(invalid.reason.as_str(), "upstream_400");
        }
    }

    #[test]
    fn classify_upstream_http_response_fails_over_on_409_principal_identity_drift() {
        let headers = HeaderMap::new();
        let drift = classify_upstream_http_response(
            StatusCode::CONFLICT,
            &headers,
            Some(
                r#"{"type":"error","error":{"type":"principal_identity_drift","message":"incoming credential account_uuid (9999) drifted from locked principal (1111)"}}"#,
            ),
            0,
        );
        assert_eq!(drift.error_class, ErrorClass::AuthError);
        assert!(drift.retryable);
        assert!(!drift.retry_same_account);
        assert!(!drift.auth_dead);
        assert_eq!(drift.reason.as_str(), "principal_identity_drift");

        let generic_409 = classify_upstream_http_response(
            StatusCode::CONFLICT,
            &headers,
            Some(
                r#"{"type":"error","error":{"type":"conflict_error","message":"resource conflict"}}"#,
            ),
            0,
        );
        assert!(!generic_409.retryable);
    }

    #[test]
    fn gemini_generic_403_does_not_prelock_inference() {
        let engine = SchedulerEngine::new(scheduler_core::EngineOptions::default());
        for body in [
            "Forbidden",
            "access denied",
            "PERMISSION_DENIED",
            "permission_error",
            "",
        ] {
            let class = classify_gemini_upstream_response(
                StatusCode::FORBIDDEN,
                &HeaderMap::new(),
                Some(body),
                0,
            );
            assert_eq!(class.error_class, ErrorClass::AuthError);
            assert!(!class.auth_dead && class.retryable, "{body}");
            assert!(
                apply_upstream_response_telemetry(
                    &engine,
                    "gemini_env:a".into(),
                    StatusCode::FORBIDDEN,
                    &HeaderMap::new(),
                    Some(body)
                )
                .is_none()
            );
        }
        for body in [
            "authentication_error",
            "gemini_auth_failed",
            "reauth_required",
            "license_invalid",
            "crag_license_denied",
        ] {
            let class = classify_gemini_upstream_response(
                StatusCode::FORBIDDEN,
                &HeaderMap::new(),
                Some(body),
                0,
            );
            assert!(class.auth_dead && class.retryable, "{body}");
        }
    }

    #[test]
    fn gemini_review_verification_beats_incidental_proxy_and_captcha() {
        for body in [
            "VALIDATION_REQUIRED: verify your account with captcha",
            "Identity verification is required. Disable your proxy.",
            "Account verification required: complete the CAPTCHA",
        ] {
            let class = classify_gemini_canonical_error(403, "PERMISSION_DENIED", body);
            assert_eq!(
                class.reason, "gemini_account_verification_required",
                "{body}"
            );
            assert_eq!(
                class.upstream_reason.as_deref(),
                Some("VALIDATION_REQUIRED")
            );
            assert!(!class.html_or_edge_403 && class.auth_dead);
        }
        for body in [
            "proxy error: VALIDATION_REQUIRED",
            "<html>captcha</html>",
            "gemini_proxy_unavailable",
        ] {
            let class = classify_gemini_canonical_error(403, "PERMISSION_DENIED", body);
            assert_eq!(class.error_class, ErrorClass::Transport);
            assert!(class.html_or_edge_403 && !class.auth_dead);
        }
    }

    #[test]
    fn gemini_review_plain_region_rejection_keeps_location_reason() {
        for body in [
            "User location is not supported for the API use.",
            "Unsupported region",
            "Unsupported location",
            "UNSUPPORTED_REGION",
            "LOCATION_NOT_SUPPORTED",
            "USER_LOCATION_UNSUPPORTED",
            "This service is not available in your region.",
        ] {
            let class = classify_gemini_upstream_response(
                StatusCode::FORBIDDEN,
                &HeaderMap::new(),
                Some(body),
                0,
            );
            assert_eq!(class.reason, "gemini_location_unsupported", "{body}");
            assert_eq!(class.upstream_reason.as_deref(), Some("UNSUPPORTED_REGION"));
            assert!(!class.html_or_edge_403 && class.auth_dead);
        }
    }

    #[test]
    fn gemini_review_proxy_403_precedes_credential_text() {
        let engine = SchedulerEngine::new(scheduler_core::EngineOptions::default());
        for evidence in [
            "gemini_auth_failed",
            "license_invalid",
            "crag_license_denied",
            "VALIDATION_REQUIRED",
            "ACCOUNT_SUSPENDED",
            "organization has been disabled",
        ] {
            let body = format!("proxy error: {evidence}");
            let class = classify_gemini_upstream_response(
                StatusCode::FORBIDDEN,
                &HeaderMap::new(),
                Some(&body),
                1000,
            );
            assert_eq!(class.error_class, ErrorClass::Transport, "{evidence}");
            assert!(!class.auth_dead && class.html_or_edge_403);
            assert!(
                apply_upstream_response_telemetry(
                    &engine,
                    "gemini_env:proxy".into(),
                    StatusCode::FORBIDDEN,
                    &HeaderMap::new(),
                    Some(&body),
                )
                .is_none(),
                "{evidence}"
            );
        }
    }

    #[test]
    fn gemini_health_invalid_license_switches_accounts() {
        let failure = classify_gemini_upstream_response(
            StatusCode::FORBIDDEN,
            &HeaderMap::new(),
            Some(r#"{"error":{"type":"license_invalid"}}"#),
            1000,
        );
        assert_eq!(failure.reason, "crag_license_denied");
        assert_eq!(failure.error_class, ErrorClass::AuthError);
        assert!(failure.auth_dead && failure.retryable && !failure.retry_same_account);
    }

    #[test]
    fn classify_gemini_upstream_response_switches_on_google_errors_and_stops_on_client_errors() {
        let headers = HeaderMap::new();

        // 1. Model capacity / resource exhausted 429 -> switch account (not same-account retry)
        let cap = classify_gemini_upstream_response(
            StatusCode::TOO_MANY_REQUESTS,
            &headers,
            Some(
                r#"{"error":{"status":"RESOURCE_EXHAUSTED","message":"MODEL_CAPACITY_EXHAUSTED","details":[{"retryDelay":"18s"}]}}"#,
            ),
            0,
        );
        assert_eq!(cap.error_class, ErrorClass::RateLimit429);
        assert!(cap.retryable);
        assert!(!cap.retry_same_account);
        assert_eq!(cap.retry_after_sec, Some(18));

        // 2. Account-wide quota exhausted -> QuotaExhausted + switch account
        let quota = classify_gemini_upstream_response(
            StatusCode::TOO_MANY_REQUESTS,
            &headers,
            Some(r#"{"error":{"message":"Individual quota reached"}}"#),
            0,
        );
        assert_eq!(quota.error_class, ErrorClass::QuotaExhausted);
        assert!(quota.retryable);
        assert!(!quota.retry_same_account);

        // 3. Permanent ban / TOS disabled -> PermanentBan + switch account
        let ban = classify_gemini_upstream_response(
            StatusCode::FORBIDDEN,
            &headers,
            Some(
                r#"{"error":{"code":"gemini_account_suspended","message":"Terms of Service violation"}}"#,
            ),
            0,
        );
        assert_eq!(ban.error_class, ErrorClass::PermanentBan);
        assert!(ban.retryable);
        assert!(ban.auth_dead);

        // 4. Verification / location unsupported -> AuthError + switch account
        let loc = classify_gemini_upstream_response(
            StatusCode::BAD_REQUEST,
            &headers,
            Some(
                r#"{"error":{"code":"gemini_location_unsupported","message":"User location is not supported"}}"#,
            ),
            0,
        );
        assert_eq!(loc.error_class, ErrorClass::AuthError);
        assert!(loc.retryable);
        assert!(loc.auth_dead);

        // 5. Busy / session conflict (even on 409/400) -> KernelBusy + switch account
        let busy = classify_gemini_upstream_response(
            StatusCode::CONFLICT,
            &headers,
            Some(r#"{"error":{"code":"gemini_operation_busy","message":"busy"}}"#),
            0,
        );
        assert_eq!(busy.error_class, ErrorClass::KernelBusy);
        assert!(busy.retryable);
        assert!(!busy.retry_same_account);

        // 6. Proxy / worker / model unavailable -> switch account
        let proxy = classify_gemini_upstream_response(
            StatusCode::BAD_GATEWAY,
            &headers,
            Some(r#"{"error":{"code":"gemini_proxy_error"}}"#),
            0,
        );
        assert_eq!(proxy.error_class, ErrorClass::Transport);
        assert!(proxy.retryable);

        let worker = classify_gemini_upstream_response(
            StatusCode::GATEWAY_TIMEOUT,
            &headers,
            Some(r#"{"error":{"code":"gemini_native_worker_unavailable"}}"#),
            0,
        );
        assert_eq!(worker.error_class, ErrorClass::Timeout);
        assert!(worker.retryable);

        let model_unavail = classify_gemini_upstream_response(
            StatusCode::NOT_FOUND,
            &headers,
            Some(r#"{"error":{"code":"gemini_model_unavailable"}}"#),
            0,
        );
        assert!(model_unavail.retryable);
        assert_eq!(model_unavail.reason.as_str(), "gemini_model_unavailable");

        // 7. Terminal client / safety / context errors -> never switch
        let refusal = classify_gemini_upstream_response(
            StatusCode::BAD_REQUEST,
            &headers,
            Some(r#"{"error":{"code":"gemini_content_rejected","message":"PROHIBITED_CONTENT"}}"#),
            0,
        );
        assert_eq!(refusal.error_class, ErrorClass::Refusal);
        assert!(!refusal.retryable);

        let ctx = classify_gemini_upstream_response(
            StatusCode::BAD_REQUEST,
            &headers,
            Some(r#"{"error":{"message":"input token count exceeds maximum"}}"#),
            0,
        );
        assert_eq!(ctx.error_class, ErrorClass::ContextTooLong);
        assert!(!ctx.retryable);

        let invalid = classify_gemini_upstream_response(
            StatusCode::BAD_REQUEST,
            &headers,
            Some(r#"{"error":{"code":"gemini_invalid_request","message":"bad field"}}"#),
            0,
        );
        assert_eq!(invalid.error_class, ErrorClass::Client4xx);
        assert!(!invalid.retryable);

        // 8. Canonical SSE error path reuses the same SSOT
        let sse = classify_gemini_canonical_error(
            429,
            "RESOURCE_EXHAUSTED",
            "Retry requires 9000ms wait",
        );
        assert_eq!(sse.error_class, ErrorClass::RateLimit429);
        assert!(sse.retryable);
        assert_eq!(sse.retry_after_sec, Some(9));
    }

    #[test]
    fn classifies_wrap_kernel_slot_capacity_503_as_kernel_busy() {
        let headers = HeaderMap::new();
        // The wrap kernel's refusal when every process slot of the slot is taken, as captured from
        // a production slot: a plain 503 with this body, for streaming and non-streaming requests.
        const KERNEL_BODY: &str = r#"{"ok":false,"error":{"type":"worker_error","code":"no_capacity","message":"no compatible capacity is currently available","status":503}}"#;
        let classify = |status: StatusCode, body: Option<&str>| {
            classify_upstream_http_response(status, &headers, body, 0)
        };
        let local = classify(StatusCode::SERVICE_UNAVAILABLE, Some(KERNEL_BODY));
        assert_eq!(local.error_class, ErrorClass::KernelBusy);
        assert!(local.retryable);
        assert!(!local.retry_same_account);
        assert_eq!(local.reason.as_str(), "kernel_no_capacity");

        // The same wording from anything but the kernel's envelope is not this condition.
        for body in [
            r#"{"type":"error","error":{"type":"api_error","message":"no compatible capacity is currently available"}}"#,
            r#"{"ok":false,"error":{"type":"worker_error","code":"internal","message":"worker exited"}}"#,
            r#"{"ok":false,"error":{"type":"worker_error","message":"no compatible capacity is currently available"}}"#,
            r#"{"ok":false,"error":{"type":"worker_error","code":"internal","message":"no compatible capacity is currently available"}}"#,
            r#"{"ok":false,"error":{"type":"api_error","code":"no_capacity","message":"no compatible capacity is currently available","status":503}}"#,
            r#"{"ok":false,"error":{"type":"worker_error","code":"no_capacity","message":"worker exited","status":503}}"#,
            "no compatible capacity is currently available",
        ] {
            let other = classify(StatusCode::SERVICE_UNAVAILABLE, Some(body));
            assert_eq!(other.error_class, ErrorClass::Server5xx, "{body}");
            assert_eq!(other.reason.as_str(), "upstream_5xx", "{body}");
            assert!(other.retry_same_account, "{body}");
        }
        // An upstream overload with that wording stays a provider overload.
        let overloaded = classify(
            StatusCode::SERVICE_UNAVAILABLE,
            Some(
                r#"{"type":"error","error":{"type":"overloaded_error","message":"no compatible capacity is currently available"}}"#,
            ),
        );
        assert_eq!(overloaded.error_class, ErrorClass::Overloaded529);
        assert_eq!(overloaded.reason.as_str(), "provider_overloaded");

        // Only on 503, and only with a body.
        let on_500 = classify(StatusCode::INTERNAL_SERVER_ERROR, Some(KERNEL_BODY));
        assert_eq!(on_500.error_class, ErrorClass::Server5xx);
        let no_body = classify(StatusCode::SERVICE_UNAVAILABLE, None);
        assert_eq!(no_body.error_class, ErrorClass::Server5xx);

        // The runtime queue wording keeps its own reason.
        let queue = classify(
            StatusCode::SERVICE_UNAVAILABLE,
            Some(r#"{"error":{"code":"runtime_queue_full"}}"#),
        );
        assert_eq!(queue.error_class, ErrorClass::KernelBusy);
        assert_eq!(queue.reason.as_str(), "runtime_queue_full");
    }

    #[test]
    fn distinguishes_wording_only_ban_from_structured_permanent_ban() {
        let headers = HeaderMap::new();
        let prose = classify_upstream_http_response(
            StatusCode::FORBIDDEN,
            &headers,
            Some(r#"{"error":{"message":"This organization has been disabled."}}"#),
            0,
        );
        assert_eq!(prose.error_class, ErrorClass::PermanentBan);
        assert!(prose.wording_only_ban);

        let structured = classify_gemini_upstream_response(
            StatusCode::FORBIDDEN,
            &headers,
            Some(
                r#"{"error":{"code":"gemini_account_suspended","message":"Terms of Service violation"}}"#,
            ),
            0,
        );
        assert_eq!(structured.error_class, ErrorClass::PermanentBan);
        assert!(!structured.wording_only_ban);
        assert_eq!(structured.upstream_reason.as_deref(), Some("TOS_VIOLATION"));
    }

    #[test]
    fn aligns_claude_400_codex_401_402_429_and_gemini_503_classifications() {
        let headers = HeaderMap::new();

        // Claude 400 credit balance / verification required
        let cb = classify_upstream_http_response(
            StatusCode::BAD_REQUEST,
            &headers,
            Some(
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the Anthropic API."}}"#,
            ),
            0,
        );
        assert_eq!(cb.error_class, ErrorClass::AuthError);
        assert!(cb.auth_dead);
        assert_eq!(cb.reason.as_str(), "credit_balance");

        let iv = classify_upstream_http_response(
            StatusCode::BAD_REQUEST,
            &headers,
            Some(
                r#"{"type":"error","error":{"message":"Identity verification is required before using this workspace."}}"#,
            ),
            0,
        );
        assert_eq!(iv.error_class, ErrorClass::AuthError);
        assert!(iv.auth_dead);
        assert_eq!(iv.reason.as_str(), "verification_required");

        // OpenAI 402 deactivated_workspace -> PermanentBan (not wording-only)
        let dw = classify_upstream_http_response(
            StatusCode::PAYMENT_REQUIRED,
            &headers,
            Some(r#"{"detail":{"code":"deactivated_workspace"}}"#),
            0,
        );
        assert_eq!(dw.error_class, ErrorClass::PermanentBan);
        assert!(!dw.wording_only_ban);
        assert_eq!(dw.reason.as_str(), "deactivated_workspace");

        // OpenAI 401 token_invalidated / {"detail":"Unauthorized"}
        let ti = classify_upstream_http_response(
            StatusCode::UNAUTHORIZED,
            &headers,
            Some(r#"{"error":{"code":"token_invalidated"}}"#),
            0,
        );
        assert_eq!(ti.error_class, ErrorClass::PermanentBan);
        assert!(!ti.wording_only_ban);
        assert_eq!(ti.reason.as_str(), "token_invalidated");

        let ud = classify_upstream_http_response(
            StatusCode::UNAUTHORIZED,
            &headers,
            Some(r#"{"detail": "Unauthorized"}"#),
            0,
        );
        assert_eq!(ud.error_class, ErrorClass::PermanentBan);
        assert!(ud.wording_only_ban);
        assert_eq!(ud.reason.as_str(), "unauthorized_detail");

        // Codex x-codex-primary-used-percent < 100 + body resets_at
        let mut h_codex = HeaderMap::new();
        h_codex.insert(
            "x-codex-primary-used-percent",
            HeaderValue::from_static("42"),
        );
        let r429 = classify_upstream_http_response(
            StatusCode::TOO_MANY_REQUESTS,
            &h_codex,
            Some(r#"{"error":{"type":"usage_limit_reached","resets_in_seconds":600}}"#),
            1_000_000,
        );
        assert_eq!(r429.error_class, ErrorClass::QuotaExhausted);
        assert_eq!(r429.reason.as_str(), "quota_exhausted");
        assert!(r429.retryable);
        assert_eq!(r429.quota_exhausted_confirmed, Some(false));
        assert_eq!(r429.retry_after_sec, Some(600));

        h_codex.insert(
            "x-codex-secondary-used-percent",
            HeaderValue::from_static("100"),
        );
        let r429_full = classify_upstream_http_response(
            StatusCode::TOO_MANY_REQUESTS,
            &h_codex,
            None,
            1_000_000,
        );
        assert_eq!(r429_full.quota_exhausted_confirmed, Some(true));

        // Gemini 503 MODEL_CAPACITY_EXHAUSTED -> Overloaded529 (group-level short backoff, never 30s TransientBan)
        let g503 = classify_gemini_upstream_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &headers,
            Some(
                r#"{"error":{"status":"UNAVAILABLE","message":"MODEL_CAPACITY_EXHAUSTED","details":[{"retryDelay":"5s"}]}}"#,
            ),
            0,
        );
        assert_eq!(g503.error_class, ErrorClass::Overloaded529);
        assert!(g503.retryable);
        assert!(!g503.retry_same_account);
        assert_eq!(
            g503.upstream_reason.as_deref(),
            Some("MODEL_CAPACITY_EXHAUSTED")
        );

        // Gemini 403 VALIDATION_REQUIRED URL extraction
        let g403 = classify_gemini_upstream_response(
            StatusCode::FORBIDDEN,
            &headers,
            Some(
                r#"{"error":{"message":"VALIDATION_REQUIRED","validation_url":"https://accounts.google.com/signin/continue?sarp=1"}}"#,
            ),
            0,
        );
        assert_eq!(
            g403.action_url.as_deref(),
            Some("https://accounts.google.com/signin/continue?sarp=1")
        );

        // Selected upstream account requires verification -> verification_required + VALIDATION_REQUIRED
        let req_verify_body = r#"{"error":{"code":"gemini_account_verification_required","message":"The selected upstream account requires verification."}}"#;
        let gverify = classify_gemini_upstream_response(
            StatusCode::FORBIDDEN,
            &headers,
            Some(req_verify_body),
            0,
        );
        assert_eq!(gverify.error_class, ErrorClass::AuthError);
        assert!(gverify.auth_dead);
        assert_eq!(
            gverify.reason.as_str(),
            "gemini_account_verification_required"
        );
        assert_eq!(
            gverify.upstream_reason.as_deref(),
            Some("VALIDATION_REQUIRED")
        );
        let passive_verify = parse_passive_upstream_signals(
            StatusCode::FORBIDDEN,
            &headers,
            Some(req_verify_body),
            0,
        );
        assert!(passive_verify.auth_dead);
        assert_eq!(
            passive_verify.auth_dead_reason.as_deref(),
            Some("verification_required")
        );

        // CRAGGemini ACP `prompt_part_too_long` and `maxMessageTokens must be positive` classify as ContextTooLong
        for body in [
            r#"{"error":{"code":"prompt_part_too_long","message":"ACP systemPrompt.append length (4200000 bytes) exceeds limit"}}"#,
            r#"{"error":{"code":400,"message":"serializing trajectory: maxMessageTokens must be positive, got 0"}}"#,
        ] {
            let cls =
                classify_gemini_upstream_response(StatusCode::BAD_REQUEST, &headers, Some(body), 0);
            assert_eq!(cls.error_class, ErrorClass::ContextTooLong);
            assert_eq!(cls.reason.as_str(), "context_length_exceeded");
            assert!(!cls.retryable);
        }

        // Host maintenance draining MUST classify as KernelBusy (zero health/circuit/cooldown penalty).
        let maint = classify_gemini_upstream_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &headers,
            Some(r#"{"code":"gemini_maintenance_draining","message":"draining"}"#),
            0,
        );
        assert_eq!(maint.error_class, ErrorClass::KernelBusy);
        assert_eq!(maint.reason.as_str(), "gemini_maintenance_draining");
        assert!(maint.retryable);
        assert!(maint.retry_same_account);
        assert!(!maint.auth_dead);
        assert!(!maint.refusal);
    }

    #[test]
    fn gemini_local_capacity_503_and_upstream_capacity_503_align_with_anthropic_ssot() {
        let empty = HeaderMap::new();

        // 1. CRAGGemini local capacity / bridge / queue 503s classify as KernelBusy (zero cooldown/ban)
        //    and are recognized by `is_zero_execution_slot_busy`.
        for code in [
            "acp_tool_conflict_worker_cap",
            "acp_worker_capacity_exhausted",
            "acp_mcp_bridge_not_ready",
            "queue_full",
            "input_busy",
            "slot_busy",
        ] {
            let body = format!(r#"{{"error":{{"code":"{code}","message":"local worker busy"}}}}"#);
            let cls = classify_gemini_upstream_response(
                StatusCode::SERVICE_UNAVAILABLE,
                &empty,
                Some(&body),
                0,
            );
            assert_eq!(
                cls.error_class,
                ErrorClass::KernelBusy,
                "{code} must classify as KernelBusy"
            );
            assert!(cls.retryable);
            assert!(!cls.retry_same_account);
            assert_eq!(cls.reason.as_str(), code);
            assert!(crate::failover::is_zero_execution_slot_busy(
                cls.error_class,
                Some(cls.reason.as_str())
            ));
            assert!(crate::failover::is_zero_execution_slot_busy(
                ErrorClass::Unknown,
                Some(code)
            ));
        }

        // 2. Explicit `x-kernel-error-scope: local_capacity` header always maps to KernelBusy.
        let mut scoped_headers = HeaderMap::new();
        scoped_headers.insert(
            "x-kernel-error-scope",
            HeaderValue::from_static("local_capacity"),
        );
        let scoped = classify_gemini_upstream_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &scoped_headers,
            Some(r#"{"error":{"message":"worker saturated"}}"#),
            0,
        );
        assert_eq!(scoped.error_class, ErrorClass::KernelBusy);
        assert!(scoped.retryable);
        assert!(!scoped.retry_same_account);

        // 3. Upstream 503 capacity / UNAVAILABLE classify as Overloaded529 (never Server5xx).
        for (body, expected_reason, expected_upstream) in [
            (
                r#"{"error":{"status":"UNAVAILABLE","message":"MODEL_CAPACITY_EXHAUSTED"}}"#,
                "model_capacity_exhausted",
                Some("MODEL_CAPACITY_EXHAUSTED"),
            ),
            (
                r#"{"error":{"code":503,"message":"No capacity available for model gemini-2.5-pro"}}"#,
                "model_capacity_exhausted",
                Some("MODEL_CAPACITY_EXHAUSTED"),
            ),
            (
                r#"{"error":{"code":503,"status":"UNAVAILABLE","message":"The service is currently unavailable."}}"#,
                "provider_overloaded",
                None,
            ),
        ] {
            let cls = classify_gemini_upstream_response(
                StatusCode::SERVICE_UNAVAILABLE,
                &empty,
                Some(body),
                0,
            );
            assert_eq!(
                cls.error_class,
                ErrorClass::Overloaded529,
                "upstream 503 {body} must classify as Overloaded529"
            );
            assert!(cls.retryable);
            assert!(!cls.retry_same_account);
            assert_eq!(cls.reason.as_str(), expected_reason);
            assert_eq!(cls.upstream_reason.as_deref(), expected_upstream);
        }

        // 4. gemini-host.py 503 envelopes and high-demand wording classify as Overloaded529.
        for (body, expected_reason, expected_upstream) in [
            (
                r#"{"code":"gemini_upstream_unavailable","message":"The service is currently unavailable.","worker_code":"upstream_unavailable","upstream_status":503}"#,
                "provider_overloaded",
                None,
            ),
            (
                r#"{"error":{"code":503,"message":"This model is currently experiencing high demand. Spikes in demand are usually temporary. Please try again later."}}"#,
                "provider_overloaded",
                None,
            ),
            (
                r#"{"code":"gemini_upstream_unavailable","message":"No capacity","upstream_reason":"MODEL_CAPACITY_EXHAUSTED","upstream_status":503}"#,
                "model_capacity_exhausted",
                Some("MODEL_CAPACITY_EXHAUSTED"),
            ),
        ] {
            let cls = classify_gemini_upstream_response(
                StatusCode::SERVICE_UNAVAILABLE,
                &empty,
                Some(body),
                0,
            );
            assert_eq!(
                cls.error_class,
                ErrorClass::Overloaded529,
                "gemini-host 503 {body} must classify as Overloaded529"
            );
            assert!(cls.retryable);
            assert!(!cls.retry_same_account);
            assert_eq!(cls.reason.as_str(), expected_reason);
            assert_eq!(cls.upstream_reason.as_deref(), expected_upstream);
        }

        // 5. SSE canonical error classification preserves raw_json UNAVAILABLE / MODEL_CAPACITY_EXHAUSTED / retryDelay.
        let sse_unavail_raw = classify_gemini_canonical_error_with_raw(
            503,
            "UNAVAILABLE",
            "The service is currently unavailable.",
            Some(
                r#"{"error":{"code":503,"status":"UNAVAILABLE","message":"The service is currently unavailable."}}"#,
            ),
        );
        assert_eq!(sse_unavail_raw.error_class, ErrorClass::Overloaded529);
        assert_eq!(sse_unavail_raw.reason.as_str(), "provider_overloaded");

        let sse_unavail_no_raw = classify_gemini_canonical_error_with_raw(
            503,
            "UNAVAILABLE",
            "generic backend failure",
            None,
        );
        assert_eq!(sse_unavail_no_raw.error_class, ErrorClass::Overloaded529);
        assert_eq!(sse_unavail_no_raw.reason.as_str(), "provider_overloaded");

        let sse_cap_raw = classify_gemini_canonical_error_with_raw(
            503,
            "UNAVAILABLE",
            "Temporary upstream issue",
            Some(
                r#"{"error":{"code":503,"status":"UNAVAILABLE","message":"Temporary upstream issue","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"MODEL_CAPACITY_EXHAUSTED"},{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"7s"}]}}"#,
            ),
        );
        assert_eq!(sse_cap_raw.error_class, ErrorClass::Overloaded529);
        assert_eq!(sse_cap_raw.reason.as_str(), "model_capacity_exhausted");
        assert_eq!(
            sse_cap_raw.upstream_reason.as_deref(),
            Some("MODEL_CAPACITY_EXHAUSTED")
        );
        assert_eq!(sse_cap_raw.retry_after_sec, Some(7));

        // 6. Counterexamples stay Server5xx.
        for (status, body) in [
            (
                StatusCode::BAD_GATEWAY,
                r#"{"code":"gemini_inference_failed","message":"bad gateway"}"#,
            ),
            (
                StatusCode::BAD_GATEWAY,
                r#"{"error":{"code":"acp_models_uninitialized","message":"missing models"}}"#,
            ),
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                r#"{"error":{"code":500,"status":"INTERNAL","message":"internal error"}}"#,
            ),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                r#"{"error":{"code":503,"message":"generic backend failure"}}"#,
            ),
        ] {
            let cls = classify_gemini_upstream_response(status, &empty, Some(body), 0);
            assert_eq!(
                cls.error_class,
                ErrorClass::Server5xx,
                "counterexample {status} {body} must stay Server5xx"
            );
        }
    }

    #[test]
    fn classify_gemini_canonical_error_with_raw_respects_4xx_status_boundaries() {
        let raw_400 = r#"{"error":{"code":400,"status":"UNAVAILABLE","details":[{"reason":"MODEL_CAPACITY_EXHAUSTED"},{"retryDelay":"7s"}]}}"#;
        let c400 = classify_gemini_canonical_error_with_raw(
            400,
            "INVALID_ARGUMENT",
            "bad request",
            Some(raw_400),
        );
        assert_eq!(c400.error_class, ErrorClass::Client4xx);
        assert!(!c400.retryable);

        let raw_401 = r#"{"error":{"code":401,"status":"UNAVAILABLE","details":[{"reason":"MODEL_CAPACITY_EXHAUSTED"},{"retryDelay":"7s"}]}}"#;
        let c401 = classify_gemini_canonical_error_with_raw(
            401,
            "UNAUTHENTICATED",
            "invalid token",
            Some(raw_401),
        );
        assert_eq!(c401.error_class, ErrorClass::AuthError);
        assert!(c401.retryable);

        let raw_403 = r#"{"error":{"code":403,"status":"UNAVAILABLE","details":[{"reason":"MODEL_CAPACITY_EXHAUSTED"},{"retryDelay":"7s"}]}}"#;
        let c403 = classify_gemini_canonical_error_with_raw(
            403,
            "PERMISSION_DENIED",
            "access denied",
            Some(raw_403),
        );
        assert_eq!(c403.error_class, ErrorClass::AuthError);
        assert_eq!(c403.reason.as_str(), "upstream_403");
        assert!(!c403.auth_dead);
    }

    #[test]
    fn codex_credits_headers_parse_and_extract_runtime_persist_event() {
        let now_ms = 1_700_000_000_000u64;
        let mut hdrs = HeaderMap::new();
        hdrs.insert(
            "x-codex-primary-used-percent",
            HeaderValue::from_static("100"),
        );
        hdrs.insert(
            "x-codex-primary-window-minutes",
            HeaderValue::from_static("300"),
        );
        hdrs.insert(
            "x-codex-secondary-used-percent",
            HeaderValue::from_static("88"),
        );
        hdrs.insert(
            "x-codex-secondary-window-minutes",
            HeaderValue::from_static("10080"),
        );
        hdrs.insert(
            "x-codex-primary-reset-after-seconds",
            HeaderValue::from_static("1800"),
        );
        hdrs.insert(
            "x-codex-credits-has-credits",
            HeaderValue::from_static("true"),
        );
        hdrs.insert(
            "x-codex-credits-unlimited",
            HeaderValue::from_static("false"),
        );
        hdrs.insert("x-codex-credits-balance", HeaderValue::from_static("24.50"));

        let credits = parse_codex_credits_headers(&hdrs, now_ms).expect("credits parsed");
        assert!(credits.has_credits);
        assert!(!credits.unlimited);
        assert!(credits.is_spendable());
        assert_eq!(credits.balance.as_deref(), Some("24.50"));
        assert_eq!(
            credits.expires_at_ms(),
            Some(now_ms + scheduler_proto::CODEX_CREDITS_TTL_MS)
        );

        // Missing required `x-codex-credits-unlimited` pair -> None (aligned with codex-usage.mjs:164-169).
        let mut incomplete = HeaderMap::new();
        incomplete.insert(
            "x-codex-credits-has-credits",
            HeaderValue::from_static("true"),
        );
        assert!(parse_codex_credits_headers(&incomplete, now_ms).is_none());

        let ev = extract_codex_runtime_persist_event(
            &scheduler_proto::CodexGrant::default(),
            "vm-codex-1",
            StatusCode::OK,
            &hdrs,
            None,
            now_ms,
        )
        .expect("runtime persist event");
        assert_eq!(ev.vm_id.as_str(), "vm-codex-1");
        assert_eq!(ev.used_5h_pct, Some(100.0));
        assert_eq!(ev.used_7d_pct, Some(88.0));
        assert_eq!(ev.reset_5h_at_ms, Some(now_ms + 1_800_000));
        assert!(
            ev.credits
                .as_ref()
                .is_some_and(CodexCreditsHeaders::is_spendable)
        );
        assert!(ev.critical);
    }

    #[test]
    fn codex_usage_limit_reached_and_text_classify_as_quota_exhausted_across_429_and_400() {
        let empty = HeaderMap::new();
        for (status, body) in [
            (
                StatusCode::TOO_MANY_REQUESTS,
                r#"{"error":{"type":"usage_limit_reached","message":"You have hit your ChatGPT usage limit"}}"#,
            ),
            (
                StatusCode::BAD_REQUEST,
                r#"{"error":{"message":"The usage limit has been reached. Please try again later."}}"#,
            ),
            (
                StatusCode::TOO_MANY_REQUESTS,
                r#"{"error":{"message":"THE USAGE LIMIT HAS BEEN REACHED"}}"#,
            ),
        ] {
            let cls = classify_upstream_http_response(status, &empty, Some(body), 1_000_000);
            assert_eq!(
                cls.error_class,
                ErrorClass::QuotaExhausted,
                "status={status} body={body} must map to QuotaExhausted"
            );
            assert_eq!(cls.reason.as_str(), "quota_exhausted");
            assert!(cls.retryable);
            assert!(!cls.retry_same_account);
        }
    }

    #[test]
    fn codex_401_token_expired_distinguished_from_revocation_and_unauthorized_detail() {
        let empty = HeaderMap::new();
        for body in [
            r#"{"error":{"code":"token_expired","message":"Provided authentication token is expired"}}"#,
            r#"{"error":{"message":"JWT expired"}}"#,
            r#"{"error":{"code":"needs_refresh"}}"#,
        ] {
            assert!(is_codex_token_expired_401(
                StatusCode::UNAUTHORIZED,
                Some(body)
            ));
            let cls = classify_upstream_http_response(
                StatusCode::UNAUTHORIZED,
                &empty,
                Some(body),
                1_000_000,
            );
            assert_eq!(cls.error_class, ErrorClass::AuthError);
            assert_eq!(cls.reason.as_str(), "oauth_refresh_required");
            assert!(!cls.auth_dead);
            assert!(cls.retryable);
            assert!(!cls.retry_same_account);
        }

        for non_refreshable in [
            r#"{"error":{"code":"token_invalidated"}}"#,
            r#"{"error":{"code":"oauth_revoked"}}"#,
            r#"{"error":{"code":"reauth_required"}}"#,
            r#"{"detail":"Unauthorized"}"#,
            r#"{"detail":{"code":"deactivated_workspace"}}"#,
        ] {
            assert!(
                !is_codex_token_expired_401(StatusCode::UNAUTHORIZED, Some(non_refreshable)),
                "non-refreshable 401 must not trigger refresh: {non_refreshable}"
            );
        }
        assert!(!is_codex_token_expired_401(
            StatusCode::FORBIDDEN,
            Some(r#"{"error":{"code":"token_expired"}}"#)
        ));
    }

    #[test]
    fn extracts_google_action_url_from_json_and_escaped_query_in_sse_error() {
        let escaped_body = r#"{"error":{"code":403,"status":"PERMISSION_DENIED","message":"Verify your account to continue.","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"VALIDATION_REQUIRED","metadata":{"validationUrl":"https://accounts.google.com/signin/continue?sarp=1\u0026scc=1\u0026continue=https%3A%2F%2Fdevelopers.google.com%2Fgemini-code-assist%2Fauth%2Fauth_success_gemini\u0026plt=AKgnsbt7_xyz"}}]}} "#;
        let expected = "https://accounts.google.com/signin/continue?sarp=1&scc=1&continue=https%3A%2F%2Fdevelopers.google.com%2Fgemini-code-assist%2Fauth%2Fauth_success_gemini&plt=AKgnsbt7_xyz";
        assert_eq!(
            extract_google_action_url(escaped_body).as_deref(),
            Some(expected)
        );

        let cls = classify_gemini_canonical_error_with_raw(
            403,
            "PERMISSION_DENIED",
            "Verify your account to continue.",
            Some(escaped_body),
        );
        assert_eq!(cls.reason.as_str(), "gemini_account_verification_required");
        assert_eq!(cls.upstream_reason.as_deref(), Some("VALIDATION_REQUIRED"));
        assert_eq!(cls.action_url.as_deref(), Some(expected));
        assert!(cls.auth_dead);
    }

    #[test]
    fn acp_process_502_with_unauthenticated_stderr_is_not_auth_dead() {
        let raw_502 = r#"{"code":"acp_process_failed","message":"I1220 20:57:02.383360 40 server.go:238] ACP Request received: session/resume unauthenticated"}"#;
        let cls_502 = classify_gemini_canonical_error_with_raw(
            502,
            "INTERNAL",
            "acp_process_failed: unauthenticated",
            Some(raw_502),
        );
        assert!(
            !cls_502.auth_dead,
            "502 acp_process_failed must not latch auth_dead: {cls_502:?}"
        );
        assert_ne!(cls_502.error_class, ErrorClass::AuthError);

        let cls_401 = classify_gemini_canonical_error_with_raw(
            401,
            "UNAUTHENTICATED",
            "Request had invalid authentication credentials.",
            None,
        );
        assert!(cls_401.auth_dead);
        assert_eq!(cls_401.error_class, ErrorClass::AuthError);
    }

    /// Body `gemini-host.py` sends after `_map_worker_error` rewrites an ACP process failure.
    fn host_rewritten_acp_body(
        code: &str,
        worker_code: &str,
        upstream_status: u16,
        message: &str,
    ) -> String {
        serde_json::json!({
            "code": code,
            "message": message,
            "worker_code": worker_code,
            "upstream_status": upstream_status,
            "retryable": true,
            "failoverable": true,
        })
        .to_string()
    }

    #[test]
    fn host_rewritten_acp_failures_keep_auth_evidence_rules() {
        let stderr = "resident worker exited (stderr: session/resume unauthenticated)";
        let classify = |status: u16, body: &str| {
            classify_gemini_upstream_response(
                StatusCode::from_u16(status).unwrap(),
                &HeaderMap::new(),
                Some(body),
                0,
            )
        };
        for (status, code, worker_code) in [
            (502, "gemini_inference_invalid_output", "acp_process_failed"),
            (503, "gemini_native_worker_unavailable", "acp_spawn_failed"),
            (503, "gemini_native_worker_unavailable", "acp_stdio_error"),
            (
                503,
                "gemini_native_worker_unavailable",
                "slot_handshake_failed",
            ),
            (502, "gemini_inference_failed", "agy_spawn_failed"),
            (502, "gemini_inference_failed", "acp_startup_failed"),
        ] {
            let body = host_rewritten_acp_body(code, worker_code, status, stderr);
            let class = classify(status, &body);
            assert!(!class.auth_dead, "{worker_code}: {class:?}");
            assert_ne!(class.error_class, ErrorClass::AuthError, "{worker_code}");
        }
    }

    #[test]
    fn host_rewritten_acp_body_with_upstream_401_403_stays_auth_dead() {
        // Messages the kernel really sends; neither host body carries a gRPC status.
        for (upstream_status, message) in [
            (401, "You are not logged into Antigravity"),
            (403, "Verify your account to continue"),
        ] {
            let body = host_rewritten_acp_body(
                "gemini_inference_invalid_output",
                "acp_turn_failed",
                upstream_status,
                message,
            );
            let http = classify_gemini_upstream_response(
                StatusCode::BAD_GATEWAY,
                &HeaderMap::new(),
                Some(&body),
                0,
            );
            let decoded = classify_gemini_canonical_error_with_raw(
                502,
                "gemini_inference_invalid_output",
                message,
                Some(&body),
            );
            for class in [http, decoded] {
                assert!(class.auth_dead, "upstream {upstream_status}: {class:?}");
                assert_eq!(class.error_class, ErrorClass::AuthError);
            }
        }
    }

    #[test]
    fn kernel_stream_error_frame_for_acp_failure_is_not_auth_dead() {
        use gateway_platform::UpstreamEventDecoder;
        use gateway_platform::gemini_native::GeminiUpstreamEventDecoder;
        // CRAG kernel `format_gemini_error_body`: numeric `code`, ACP code in `details[].reason`.
        let classify = |code: u16, status: &str| {
            let frame = serde_json::json!({"error": {
                "code": code,
                "status": status,
                "message": "resident worker exited (stderr: session/resume unauthenticated)",
                "details": [{
                    "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                    "reason": "acp_process_failed",
                }],
            }})
            .to_string();
            let mut decoder = GeminiUpstreamEventDecoder::new(None, "gemini-3-pro");
            let mut out = Vec::new();
            decoder.decode_chunk(None, &frame, &mut out).unwrap();
            let err = out
                .into_iter()
                .find_map(|event| match event {
                    gateway_ir::FlatStreamEvent::Error(err) => Some(err),
                    _ => None,
                })
                .expect("error event");
            classify_gemini_canonical_error_with_raw(
                err.status,
                err.code.as_str(),
                &err.message,
                decoder.last_error_json(),
            )
        };
        let transient = classify(502, "UNKNOWN");
        assert!(!transient.auth_dead, "{transient:?}");
        assert_ne!(transient.error_class, ErrorClass::AuthError);
        let rejected = classify(401, "UNAUTHENTICATED");
        assert!(rejected.auth_dead, "{rejected:?}");
        assert_eq!(rejected.error_class, ErrorClass::AuthError);
    }

    #[test]
    fn codex_capacity_wording_outranks_usage_limit_reached_code() {
        let now_ms = 1_700_000_000_000;
        let empty = HeaderMap::new();
        // The two body shapes production recorded as quota_exhausted.
        let flat = r#"{"error":{"type":"api_error","code":"usage_limit_reached","message":"Codex is at capacity, please try again later"}}"#;
        let nested = r#"{"error":{"type":"api_error","code":"usage_limit_reached","message":"upstream status 429: {\"error\":{\"type\":\"rate_limit_error\",\"code\":\"turn_rate_limit_exceeded\",\"message\":\"Codex is at capacity, please try again later\"}}"}}"#;
        for (status, body) in [
            (StatusCode::TOO_MANY_REQUESTS, flat),
            (StatusCode::TOO_MANY_REQUESTS, nested),
            (StatusCode::SERVICE_UNAVAILABLE, flat),
        ] {
            let cls = classify_upstream_http_response(status, &empty, Some(body), now_ms);
            assert_eq!(cls.error_class, ErrorClass::RateLimit429, "{status}");
            assert_eq!(
                cls.reason.as_str(),
                scheduler_core::health::MODEL_CAPACITY_RATE_LIMIT_SIGNATURE
            );
            assert_eq!(cls.quota_exhausted_confirmed, Some(false));
            assert!(
                extract_codex_runtime_persist_event(
                    &scheduler_proto::CodexGrant::default(),
                    "vm-04",
                    status,
                    &empty,
                    Some(body),
                    now_ms,
                )
                .is_none(),
                "capacity must not persist account-wide codex_limited_until"
            );
        }
        // Stream errors reach model scoping through this predicate.
        assert!(is_single_model_capacity_body(&flat.to_ascii_lowercase()));
        // Only the structured code is ignored; usage-limit wording still means the account.
        for genuine in [
            "usage_limit_reached: you've hit your weekly limit; codex is at capacity",
            "the usage limit has been reached; codex is at capacity",
        ] {
            assert!(!is_single_model_capacity_body(genuine), "{genuine}");
        }
    }

    #[test]
    fn codex_turn_rate_limit_exceeded_capacity_429_is_model_scoped_and_never_quota_exhausted() {
        let now_ms = 1_700_000_000_000;
        let capacity_body = r#"{"error":{"type":"rate_limit_error","code":"turn_rate_limit_exceeded","message":"Codex is at capacity, please try again later"}}"#;

        // 1. Plain HTTP 429 without quota headers -> model-scoped RateLimit429, never QuotaExhausted.
        let empty = HeaderMap::new();
        let plain = classify_upstream_http_response(
            StatusCode::TOO_MANY_REQUESTS,
            &empty,
            Some(capacity_body),
            now_ms,
        );
        assert_eq!(plain.error_class, ErrorClass::RateLimit429);
        assert_eq!(
            plain.reason.as_str(),
            scheduler_core::health::MODEL_CAPACITY_RATE_LIMIT_SIGNATURE
        );
        assert!(plain.retryable);
        assert!(!plain.retry_same_account);
        assert_eq!(plain.quota_exhausted_confirmed, Some(false));
        assert!(
            extract_codex_runtime_persist_event(
                &scheduler_proto::CodexGrant::default(),
                "vm-04",
                StatusCode::TOO_MANY_REQUESTS,
                &empty,
                Some(capacity_body),
                now_ms,
            )
            .is_none(),
            "single-model capacity 429 must not persist account-wide codex_limited_until"
        );

        // 2. Even if upstream echoes a 100% primary header on a single-model capacity 429 while
        //    7d usage is healthy (5%), it must NOT escalate to QuotaExhausted, pull the 5h reset,
        //    or overwrite the node's 5h quota meter.
        let h_100 = header_map(&[
            ("x-codex-primary-used-percent", "100"),
            ("x-codex-primary-window-minutes", "300"),
            ("x-codex-primary-reset-after-seconds", "18000"),
            ("x-codex-secondary-used-percent", "5"),
            ("x-codex-secondary-window-minutes", "10080"),
        ]);
        let with_hdr = classify_upstream_http_response(
            StatusCode::TOO_MANY_REQUESTS,
            &h_100,
            Some(capacity_body),
            now_ms,
        );
        assert_eq!(with_hdr.error_class, ErrorClass::RateLimit429);
        assert_eq!(
            with_hdr.reason.as_str(),
            scheduler_core::health::MODEL_CAPACITY_RATE_LIMIT_SIGNATURE
        );
        assert_eq!(with_hdr.retry_after_sec, None);
        assert_eq!(with_hdr.quota_exhausted_confirmed, Some(false));

        let signals = parse_passive_upstream_signals(
            StatusCode::TOO_MANY_REQUESTS,
            &h_100,
            Some(capacity_body),
            now_ms,
        );
        assert!(!signals.rejected_5h);
        assert!(!signals.rejected_7d);
        assert_eq!(signals.quota.quota_util_5h_pct, None);
        assert_eq!(signals.quota.quota_util_7d_pct, Some(5.0));

        let sched_q = to_scheduler_quota_headers_with_context(&h_100, Some(capacity_body), now_ms)
            .expect("healthy 7d header retained");
        assert!(!sched_q.rejected_5h);
        assert!(!sched_q.rejected_7d);
        assert_eq!(sched_q.quota_util_5h_pct, None);
        assert_eq!(sched_q.quota_util_7d_pct, Some(5.0));
        assert_eq!(sched_q.resets_at_ms, None);

        // 3. Explicit Retry-After on a single-model capacity 429 is still honored.
        let h_ra = header_map(&[("retry-after", "25")]);
        let with_ra = classify_upstream_http_response(
            StatusCode::TOO_MANY_REQUESTS,
            &h_ra,
            Some(capacity_body),
            now_ms,
        );
        assert_eq!(with_ra.error_class, ErrorClass::RateLimit429);
        assert_eq!(with_ra.retry_after_sec, Some(25));

        // 4. Control: genuine whole-account quota exhaustion (5h=100% generic 429 or explicit
        //    `usage_limit_reached`) still classifies as QuotaExhausted and persists limited_until.
        let generic_100 = classify_upstream_http_response(
            StatusCode::TOO_MANY_REQUESTS,
            &h_100,
            Some(r#"{"error":{"type":"rate_limit_error","message":"Too many requests"}}"#),
            now_ms,
        );
        assert_eq!(generic_100.error_class, ErrorClass::QuotaExhausted);
        assert_eq!(generic_100.reason.as_str(), "account_quota_exhausted");
        assert_eq!(generic_100.retry_after_sec, Some(18000));
        assert!(
            extract_codex_runtime_persist_event(
                &scheduler_proto::CodexGrant::default(),
                "vm-04",
                StatusCode::TOO_MANY_REQUESTS,
                &h_100,
                Some(r#"{"error":{"type":"usage_limit_reached","resets_in_seconds":3600}}"#),
                now_ms,
            )
            .and_then(|ev| ev.limited_until_ms)
            .is_some()
        );
    }

    #[test]
    fn claude_portal_verification_detects_verify_account_and_whitelists_action_url() {
        let headers = HeaderMap::new();

        // 1. Claude 403 permission_error with portal.anthropic.com/verify URL -> verification_required + action_url
        let body_403 = r#"{"type":"error","error":{"type":"permission_error","message":"Please verify your account at https://portal.anthropic.com/verify?org=org_abc123&step=id."}}"#;
        let c403 =
            classify_upstream_http_response(StatusCode::FORBIDDEN, &headers, Some(body_403), 0);
        assert_eq!(c403.error_class, ErrorClass::AuthError);
        assert!(c403.auth_dead);
        assert_eq!(c403.reason.as_str(), "verification_required");
        assert_eq!(
            c403.action_url.as_deref(),
            Some("https://portal.anthropic.com/verify?org=org_abc123&step=id")
        );

        // 2. Claude 403 without permission_error/forbidden keyword (only portal.anthropic.com/verify)
        let body_403_bare = r#"{"type":"error","error":{"type":"invalid_request_error","message":"Visit https://portal.anthropic.com/verify?org=xxx"}}"#;
        let c403_bare = classify_upstream_http_response(
            StatusCode::FORBIDDEN,
            &headers,
            Some(body_403_bare),
            0,
        );
        assert_eq!(c403_bare.error_class, ErrorClass::AuthError);
        assert!(c403_bare.auth_dead);
        assert_eq!(c403_bare.reason.as_str(), "verification_required");
        assert_eq!(
            c403_bare.action_url.as_deref(),
            Some("https://portal.anthropic.com/verify?org=xxx")
        );

        // 3. Claude 400 with portal.anthropic.com + verif wording & JSON-escaped query
        let body_400 = r#"{"type":"error","error":{"message":"Additional verification required at https:\/\/portal.anthropic.com\/account\/verify?org=1\u0026lang=en"}}"#;
        let c400 =
            classify_upstream_http_response(StatusCode::BAD_REQUEST, &headers, Some(body_400), 0);
        assert_eq!(c400.error_class, ErrorClass::AuthError);
        assert!(c400.auth_dead);
        assert_eq!(c400.reason.as_str(), "verification_required");
        assert_eq!(
            c400.action_url.as_deref(),
            Some("https://portal.anthropic.com/account/verify?org=1&lang=en")
        );

        // 4. Structured validation_url field prioritized over non-whitelisted URL in message
        let body_field = r#"{"error":{"message":"Verify your account (see https://evil.example/phish)","validation_url":"https://portal.anthropic.com/verify?org=safe"}}"#;
        assert_eq!(
            extract_anthropic_action_url(body_field).as_deref(),
            Some("https://portal.anthropic.com/verify?org=safe")
        );

        // 5. Malicious / non-whitelisted domains, non-https, fragments, and control chars are rejected
        for bad in [
            "https://evil.example/verify?org=xxx",
            "http://portal.anthropic.com/verify?org=xxx",
            "https://portal.anthropic.com.evil.example/verify?org=xxx",
            "https://portal.anthropic.com@evil.example/verify?org=xxx",
            "https://portal.anthropic.com:8443/verify?org=xxx",
            "https://portal.anthropic.com/verify#fragment",
            "https://portal.anthropic.com/verify\x00bad",
            "https://evil.example/redirect?next=https://portal.anthropic.com/verify",
            "javascript:alert(1)",
        ] {
            assert_eq!(
                validate_anthropic_action_candidate(bad),
                None,
                "must reject invalid candidate: {bad:?}"
            );
            assert_eq!(
                extract_anthropic_action_url(bad),
                None,
                "must reject extracted invalid URL: {bad:?}"
            );
        }
        assert_eq!(
            validate_anthropic_action_candidate(
                "https://portal.anthropic.com/verify\r\nX-Injected: 1"
            ),
            None
        );
        assert_eq!(
            extract_anthropic_action_url(
                r#"{"validation_url":"https://portal.anthropic.com/verify\r\nX-Injected: 1"}"#
            ),
            None
        );
        // Multi-line prose truncates safely before CRLF, never leaking injected lines
        assert_eq!(
            extract_anthropic_action_url(
                "Please verify at https://portal.anthropic.com/verify\r\nNext line"
            )
            .as_deref(),
            Some("https://portal.anthropic.com/verify")
        );

        // 6. Spoofed host in 403 body must not falsely classify as verification_required or extract URL
        let spoofed = r#"{"type":"error","error":{"type":"permission_error","message":"Visit https://portal.anthropic.com.evil.example/verify?org=xxx"}}"#;
        let c_spoof =
            classify_upstream_http_response(StatusCode::FORBIDDEN, &headers, Some(spoofed), 0);
        assert_ne!(c_spoof.reason.as_str(), "verification_required");
        assert_eq!(c_spoof.action_url, None);

        // 7. Verification wording with malicious URL keeps verification_required but strips action_url
        let bad_url_verify = r#"{"type":"error","error":{"type":"permission_error","message":"Identity verification is required at https://evil.example/verify"}}"#;
        let c_bad_url = classify_upstream_http_response(
            StatusCode::FORBIDDEN,
            &headers,
            Some(bad_url_verify),
            0,
        );
        assert_eq!(c_bad_url.reason.as_str(), "verification_required");
        assert_eq!(c_bad_url.action_url, None);
    }
}
