//! Judge usage telemetry (jev-usage.mjs): one row per HTTP attempt, no body, key, URL or provider
//! error text. [`normalize_jev_usage`] builds the `jev_usage_events` row exactly like
//! `normalizeJevUsage`. The gateway persists rows through `vm2_gate::usage_sink::StoreUsageSink`.
//! [`MemoryUsageSink`] keeps rows and totals in memory for tests.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use vm2_jscompat::json::Value;
use vm2_jscompat::regexp::Re;
use vm2_jscompat::string::{JsString, lossy};
use vm2_jscompat::time::iso_millis;

/// One attempt as `classifyJev` records it (`attemptUsage`, jev-intercept.mjs:1481-1535).
#[derive(Clone, Debug, PartialEq)]
pub struct AttemptUsage {
    /// `new Date(attemptStarted).toISOString()`.
    pub created_at: String,
    /// `cfg.policy_request_id` (any JS value; only a label-shaped string survives).
    pub request_id: Option<Value>,
    pub provider: String,
    pub model: JsString,
    pub key_fingerprint: String,
    /// `primary` | `shadow`.
    pub phase: &'static str,
    pub official_typesafe: bool,
    /// `Number(response.status) || null`.
    pub http_status: Option<f64>,
    /// `network_error` | `http_error` | `invalid_response` | `success` | `aborted`.
    pub outcome: &'static str,
    pub duration_ms: f64,
    /// `responsePayload?.usage`.
    pub usage: Option<Value>,
    /// `responsePayload?.model`.
    pub response_model: Option<Value>,
}

/// A `jev_usage_events` row (`normalizeJevUsage` output; same columns and values).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JevUsageEvent {
    pub id: String,
    pub created_at: String,
    pub request_id: String,
    pub provider: String,
    pub model: String,
    pub key_fingerprint: String,
    pub phase: String,
    pub http_status: Option<i32>,
    pub outcome: String,
    pub duration_ms: i64,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub estimated_cost_nano_usd: Option<i64>,
    pub input_nano_usd_per_token: Option<i64>,
    pub output_nano_usd_per_token: Option<i64>,
    pub pricing_basis: String,
}

impl JevUsageEvent {
    /// The row as a JS object in column order (`FIELDS` of jev-usage-repo.mjs).
    pub fn to_value(&self) -> Value {
        let mut o = vm2_jscompat::json::Object::new();
        let n = |v: Option<i64>| v.map_or(Value::Null, |x| Value::Number(x as f64));
        o.set("id", Value::str(&self.id));
        o.set("created_at", Value::str(&self.created_at));
        o.set("request_id", Value::str(&self.request_id));
        o.set("provider", Value::str(&self.provider));
        o.set("model", Value::str(&self.model));
        o.set("key_fingerprint", Value::str(&self.key_fingerprint));
        o.set("phase", Value::str(&self.phase));
        o.set("http_status", n(self.http_status.map(i64::from)));
        o.set("outcome", Value::str(&self.outcome));
        o.set("duration_ms", Value::Number(self.duration_ms as f64));
        o.set("input_tokens", n(self.input_tokens));
        o.set("output_tokens", n(self.output_tokens));
        o.set("estimated_cost_nano_usd", n(self.estimated_cost_nano_usd));
        o.set("input_nano_usd_per_token", n(self.input_nano_usd_per_token));
        o.set(
            "output_nano_usd_per_token",
            n(self.output_nano_usd_per_token),
        );
        o.set("pricing_basis", Value::str(&self.pricing_basis));
        Value::Object(o)
    }
}

/// `jevKeyFingerprint(key)`: first 12 hex of SHA-256 of the key, `""` without one.
pub fn jev_key_fingerprint(key: &[u16]) -> String {
    if key.is_empty() {
        return String::new();
    }
    hex::encode(Sha256::digest(lossy(key).as_bytes()))[..12].to_string()
}

/// `isOfficialTypeSafeUrl(value)`: `new URL(value).origin === 'https://api.typesafe.ai'`.
pub fn is_official_typesafe_url(value: &str) -> bool {
    match url::Url::parse(value) {
        Ok(u) => u.origin().ascii_serialization() == "https://api.typesafe.ai",
        Err(_) => false,
    }
}

/// `count(value)`: a safe integer in `[0, 1e9]`, else `None`.
fn count(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => count_f(*n),
        _ => None,
    }
}

fn count_f(n: f64) -> Option<i64> {
    if n.is_finite() && n.trunc() == n && (0.0..=1_000_000_000.0).contains(&n) {
        Some(n as i64)
    } else {
        None
    }
}

static LABEL: Re = Re::new("^[a-zA-Z0-9_.:-]+$", "");
static ISO: Re = Re::new(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$", "");
static FINGERPRINT: Re = Re::new("^[a-f0-9]{12}$", "");

/// `label(value, max)`.
fn label(v: Option<&Value>, max: usize) -> String {
    match v {
        Some(Value::String(s)) if s.len() <= max && LABEL.test(s) => lossy(s),
        _ => String::new(),
    }
}

/// `Math.round(x)`.
fn math_round(x: f64) -> f64 {
    if !x.is_finite() {
        return x;
    }
    let f = x.floor();
    if x - f >= 0.5 { f + 1.0 } else { f }
}

/// Days-in-month check `Date.parse` applies to an ISO string (V8 accepts day ≤ 31 for any month and
/// rolls over, and hour 24 only as `24:00:00.000`).
fn iso_parses(s: &str) -> bool {
    let b = s.as_bytes();
    let num = |a: usize, z: usize| s[a..z].parse::<u32>().unwrap_or(99);
    let (mo, d, h, mi, se, ms) = (
        num(5, 7),
        num(8, 10),
        num(11, 13),
        num(14, 16),
        num(17, 19),
        num(20, 23),
    );
    if b.len() != 24 || !(1..=12).contains(&mo) || !(1..=31).contains(&d) || mi > 59 || se > 59 {
        return false;
    }
    h < 24 || (h == 24 && mi == 0 && se == 0 && ms == 0)
}

/// `normalizeJevUsage(value)` with the row id supplied (`randomUUID()` in Node) and the clock for
/// the fallback `created_at`.
pub fn normalize_jev_usage(value: &AttemptUsage, id: String, now_ms: i64) -> JevUsageEvent {
    let provider =
        if ["jev", "laya", "modernbert", "deepseek_fallback"].contains(&value.provider.as_str()) {
            value.provider.clone()
        } else {
            "jev".into()
        };
    let usage = value.usage.as_ref();
    let input = count(usage.and_then(|u| u.get("input_tokens")));
    let output = count(usage.and_then(|u| u.get("output_tokens")));
    let priced = provider == "jev" && value.official_typesafe;
    let created_at =
        if ISO.test(&vm2_jscompat::string::w(&value.created_at)) && iso_parses(&value.created_at) {
            value.created_at.clone()
        } else {
            iso_millis(now_ms as f64).unwrap_or_default()
        };
    let model = {
        let m = label(value.response_model.as_ref(), 80);
        if m.is_empty() {
            label(Some(&Value::String(value.model.clone())), 80)
        } else {
            m
        }
    };
    let fp = vm2_jscompat::string::w(&value.key_fingerprint);
    JevUsageEvent {
        id,
        created_at,
        request_id: label(value.request_id.as_ref(), 100),
        provider,
        model,
        key_fingerprint: if FINGERPRINT.test(&fp) {
            value.key_fingerprint.clone()
        } else {
            String::new()
        },
        phase: if value.phase == "shadow" {
            "shadow"
        } else {
            "primary"
        }
        .into(),
        http_status: value
            .http_status
            .filter(|s| s.trunc() == *s && (100.0..=599.0).contains(s))
            .map(|s| s as i32),
        outcome: if [
            "success",
            "http_error",
            super::http::MAX_TOKENS_EXCEEDED,
            "network_error",
            "invalid_response",
            "aborted",
        ]
        .contains(&value.outcome)
        {
            value.outcome
        } else {
            "invalid_response"
        }
        .into(),
        duration_ms: count_f(math_round(value.duration_ms)).unwrap_or(0),
        input_tokens: input,
        output_tokens: output,
        estimated_cost_nano_usd: if priced { input.map(|i| i * 42) } else { None },
        input_nano_usd_per_token: priced.then_some(42),
        output_nano_usd_per_token: priced.then_some(0),
        pricing_basis: if priced {
            "typesafe-public-2026-10-25-estimate"
        } else {
            "unknown"
        }
        .into(),
    }
}

/// `shanghaiUsageDay(iso)`: the Asia/Shanghai calendar day of a timestamp.
pub fn shanghai_usage_day(iso: &str) -> Option<String> {
    let ms = parse_iso_ms(iso)?;
    iso_millis((ms + 8 * 3_600_000) as f64).map(|s| s[..10].to_string())
}

/// `Date.parse` of the `YYYY-MM-DDTHH:mm:ss.sssZ` form (day overflow rolls into the next month,
/// as V8 does).
pub fn parse_iso_ms(iso: &str) -> Option<i64> {
    if !ISO.test(&vm2_jscompat::string::w(iso)) || !iso_parses(iso) {
        return None;
    }
    let p = |a: usize, z: usize| iso[a..z].parse::<i64>().ok();
    let (y, mo, d) = (p(0, 4)?, p(5, 7)?, p(8, 10)?);
    let (h, mi, s, ms) = (p(11, 13)?, p(14, 16)?, p(17, 19)?, p(20, 23)?);
    // days_from_civil
    let (yy, m) = if mo <= 2 {
        (y - 1, mo + 9)
    } else {
        (y, mo - 3)
    };
    let era = yy.div_euclid(400);
    let yoe = yy - era * 400;
    let doy = (153 * m + 2) / 5;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468 + (d - 1);
    Some(((days * 24 + h) * 60 + mi) * 60_000 + s * 1000 + ms)
}

/// Where usage rows go. `record` must not block (the request path calls it); an `Err` is counted
/// like a throwing Node recorder (`jevUsageStorageErrors`).
pub trait JevUsageSink: Send + Sync {
    fn record(&self, event: JevUsageEvent) -> Result<(), String>;

    /// Rows `record` accepted that could not be stored later.
    fn failed(&self) -> u64 {
        0
    }
}

/// A sink that drops everything (Node with no recorder installed).
pub struct NoUsageSink;

impl JevUsageSink for NoUsageSink {
    fn record(&self, _event: JevUsageEvent) -> Result<(), String> {
        Ok(())
    }
}

/// `jev_usage_totals` counters (`COUNTS`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UsageTotals {
    pub requests: i64,
    pub successful: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub unknown_usage_requests: i64,
    pub estimated_cost_nano_usd: i64,
    pub unknown_cost_requests: i64,
}

impl UsageTotals {
    /// The amounts one event adds (jev-usage-repo.mjs `record`).
    pub fn of_event(e: &JevUsageEvent) -> Self {
        UsageTotals {
            requests: 1,
            successful: i64::from(e.outcome == "success"),
            input_tokens: e.input_tokens.unwrap_or(0),
            output_tokens: e.output_tokens.unwrap_or(0),
            unknown_usage_requests: i64::from(
                e.input_tokens.is_none() || e.output_tokens.is_none(),
            ),
            estimated_cost_nano_usd: e.estimated_cost_nano_usd.unwrap_or(0),
            unknown_cost_requests: i64::from(e.estimated_cost_nano_usd.is_none()),
        }
    }

    pub fn add(&mut self, o: &UsageTotals) {
        self.requests += o.requests;
        self.successful += o.successful;
        self.input_tokens += o.input_tokens;
        self.output_tokens += o.output_tokens;
        self.unknown_usage_requests += o.unknown_usage_requests;
        self.estimated_cost_nano_usd += o.estimated_cost_nano_usd;
        self.unknown_cost_requests += o.unknown_cost_requests;
    }

    /// As a row's counter columns (JS object in `COUNTS` order).
    pub fn to_value(&self) -> Value {
        let mut o = vm2_jscompat::json::Object::new();
        for (k, v) in [
            ("requests", self.requests),
            ("successful", self.successful),
            ("input_tokens", self.input_tokens),
            ("output_tokens", self.output_tokens),
            ("unknown_usage_requests", self.unknown_usage_requests),
            ("estimated_cost_nano_usd", self.estimated_cost_nano_usd),
            ("unknown_cost_requests", self.unknown_cost_requests),
        ] {
            o.set(k, Value::Number(v as f64));
        }
        Value::Object(o)
    }
}

/// Rows and totals in memory, with Node's accounting (`'all'` + Shanghai day per phase).
#[derive(Default)]
pub struct MemoryUsageSink {
    rows: Mutex<Vec<JevUsageEvent>>,
    /// (period, phase) → totals, in first-insert order.
    totals: Mutex<Vec<((String, String), UsageTotals)>>,
}

impl MemoryUsageSink {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn rows(&self) -> Vec<JevUsageEvent> {
        self.rows.lock().clone()
    }

    pub fn totals(&self) -> Vec<((String, String), UsageTotals)> {
        self.totals.lock().clone()
    }

    pub fn clear(&self) {
        self.rows.lock().clear();
        self.totals.lock().clear();
    }
}

impl JevUsageSink for MemoryUsageSink {
    fn record(&self, event: JevUsageEvent) -> Result<(), String> {
        let amounts = UsageTotals::of_event(&event);
        let day = shanghai_usage_day(&event.created_at).unwrap_or_default();
        {
            let mut totals = self.totals.lock();
            for period in ["all".to_string(), day] {
                let key = (period, event.phase.clone());
                match totals.iter_mut().find(|(k, _)| *k == key) {
                    Some((_, t)) => t.add(&amounts),
                    None => totals.push((key, amounts)),
                }
            }
        }
        self.rows.lock().push(event);
        Ok(())
    }
}

/// `recordJevUsage` + `jevUsageStorageErrors`: feeds the failure watch, normalizes and hands the
/// row to the sink.
pub struct UsageRecorder {
    sink: Arc<dyn JevUsageSink>,
    alerts: Arc<super::alert::FailureWatch>,
    storage_errors: AtomicU64,
}

impl UsageRecorder {
    pub fn new(sink: Arc<dyn JevUsageSink>, alerts: Arc<super::alert::FailureWatch>) -> Self {
        Self {
            sink,
            alerts,
            storage_errors: AtomicU64::new(0),
        }
    }

    /// `recordJevUsage(value)` at `now_ms`.
    pub fn record(&self, value: &AttemptUsage, now_ms: i64) {
        self.alerts.observe(value, now_ms);
        let id = uuid::Uuid::new_v4().to_string();
        let row = normalize_jev_usage(value, id, now_ms);
        if self.sink.record(row).is_err() {
            self.storage_errors.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// `jevUsageStorageErrors()`: rows the sink refused plus rows it failed to store later.
    pub fn storage_errors(&self) -> u64 {
        self.storage_errors.load(Ordering::Relaxed) + self.sink.failed()
    }

    pub fn alerts(&self) -> &Arc<super::alert::FailureWatch> {
        &self.alerts
    }
}
