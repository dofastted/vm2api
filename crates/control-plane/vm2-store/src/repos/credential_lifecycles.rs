//! `credential_lifecycles` (+ append-only `credential_lifecycle_events`): one row per credential
//! from load to swap / revoke / ban / unload / delete. Port of
//! `src/lib/db/repos/credential-lifecycles-repo.mjs` (PostgreSQL paths).
//!
//! Structural upserts never touch counters; counters only move through additive UNNEST updates
//! (`col = col + delta`), so the structural and counter writers never lose each other's work.
//! [`CredentialLifecyclesRepo::flush_batch`] (used by [`crate::flushers::LifecycleFlusher`]) writes
//! structural rows, deltas and events in one transaction (Node issued three independent queries).

use super::{Committed, committed_if};
use crate::Store;
use crate::error::Result;
use crate::jscompat_local::{
    js_trim, json_stringify, math_round, to_js_string, to_number, utf16_prefix,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::sync::OnceLock;
use tokio_postgres::Row;
use tokio_postgres::types::ToSql;

pub const LIFECYCLE_STATUSES: &[&str] = &[
    "active", "swapped", "unloaded", "revoked", "banned", "disabled", "deleted", "migrated",
];

const SELECT_COLS: &str = "lifecycle_id, credential_key, provider, auth_method, slot_id, slot_code, \
     external_account_id, email, status, loaded_at, first_used_at, last_used_at, ended_at, end_reason, active_since, \
     active_ms, last_state, refresh_count, refresh_fail_count, last_refreshed_at, requests, success_requests, \
     error_requests, billed_requests, unbilled_requests, image_billed_requests, first_billed_at, last_billed_at, \
     status_429_count, status_401_count, status_403_count, status_5xx_count, status_529_count, \
     attempt_errors, input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, total_cost, actual_cost, \
     duration_ms_sum, ttft_ms_sum, ttft_count, created_at, updated_at, owner_user_id, load_source, end_detail, actor, \
     last_reason, last_detail";
const EVENT_SELECT_COLS: &str = "event_id, idempotency_key, lifecycle_id, credential_key, provider, slot_id, \
     slot_code, email, owner_user_id, event_type, reason, detail, actor, meta_json, created_at";

/// An ended row never becomes active again: another instance may still hold its active version.
const UPSERT_STRUCTURAL_SQL: &str = "INSERT INTO credential_lifecycles (lifecycle_id, credential_key, provider, \
     auth_method, slot_id, slot_code, external_account_id, email, status, loaded_at, first_used_at, last_used_at, \
     ended_at, end_reason, active_since, active_ms, last_state, refresh_count, refresh_fail_count, last_refreshed_at, \
     requests, success_requests, error_requests, status_429_count, status_401_count, status_403_count, \
     status_5xx_count, status_529_count, attempt_errors, input_tokens, output_tokens, cache_read_tokens, \
     cache_creation_tokens, total_cost, actual_cost, duration_ms_sum, ttft_ms_sum, ttft_count, created_at, updated_at, \
     owner_user_id, load_source, end_detail, actor, last_reason, last_detail) SELECT * FROM UNNEST($1::text[], $2::text[], $3::text[], \
     $4::text[], $5::text[], $6::text[], $7::text[], $8::text[], $9::text[], $10::text[], $11::text[], $12::text[], \
     $13::text[], $14::text[], $15::text[], $16::bigint[], $17::text[], $18::bigint[], $19::bigint[], $20::text[], \
     $21::bigint[], $22::bigint[], $23::bigint[], $24::bigint[], $25::bigint[], $26::bigint[], $27::bigint[], \
     $28::bigint[], $29::bigint[], $30::bigint[], $31::bigint[], $32::bigint[], $33::bigint[], \
     $34::double precision[], $35::double precision[], $36::bigint[], $37::bigint[], $38::bigint[], $39::text[], \
     $40::text[], $41::text[], $42::text[], $43::text[], $44::text[], $45::text[], $46::text[]) \
     ON CONFLICT (lifecycle_id) DO UPDATE SET slot_id = EXCLUDED.slot_id, \
     slot_code = COALESCE(EXCLUDED.slot_code, credential_lifecycles.slot_code), \
     external_account_id = COALESCE(EXCLUDED.external_account_id, credential_lifecycles.external_account_id), \
     email = COALESCE(EXCLUDED.email, credential_lifecycles.email), \
     auth_method = COALESCE(EXCLUDED.auth_method, credential_lifecycles.auth_method), status = EXCLUDED.status, \
     ended_at = COALESCE(EXCLUDED.ended_at, credential_lifecycles.ended_at), \
     end_reason = COALESCE(EXCLUDED.end_reason, credential_lifecycles.end_reason), \
     active_since = EXCLUDED.active_since, last_state = COALESCE(EXCLUDED.last_state, credential_lifecycles.last_state), \
     owner_user_id = COALESCE(EXCLUDED.owner_user_id, credential_lifecycles.owner_user_id), \
     load_source = COALESCE(EXCLUDED.load_source, credential_lifecycles.load_source), \
     end_detail = COALESCE(EXCLUDED.end_detail, credential_lifecycles.end_detail), \
     actor = COALESCE(EXCLUDED.actor, credential_lifecycles.actor), \
     last_reason = EXCLUDED.last_reason, last_detail = EXCLUDED.last_detail, updated_at = EXCLUDED.updated_at \
     WHERE credential_lifecycles.status = 'active' OR EXCLUDED.status <> 'active'";

const APPLY_DELTAS_SQL: &str = "UPDATE credential_lifecycles AS t SET active_ms = t.active_ms + d.active_ms_delta, \
     refresh_count = t.refresh_count + d.refresh_count, refresh_fail_count = t.refresh_fail_count + d.refresh_fail_count, \
     last_refreshed_at = CASE WHEN d.last_refreshed_at IS NULL THEN t.last_refreshed_at \
       WHEN t.last_refreshed_at IS NULL OR d.last_refreshed_at > t.last_refreshed_at THEN d.last_refreshed_at ELSE t.last_refreshed_at END, \
     first_used_at = CASE WHEN d.first_used_at IS NULL THEN t.first_used_at \
       WHEN t.first_used_at IS NULL OR d.first_used_at < t.first_used_at THEN d.first_used_at ELSE t.first_used_at END, \
     last_used_at = CASE WHEN d.last_used_at IS NULL THEN t.last_used_at \
       WHEN t.last_used_at IS NULL OR d.last_used_at > t.last_used_at THEN d.last_used_at ELSE t.last_used_at END, \
     requests = t.requests + d.requests, success_requests = t.success_requests + d.success_requests, \
     error_requests = t.error_requests + d.error_requests, status_429_count = t.status_429_count + d.status_429_count, \
     status_401_count = t.status_401_count + d.status_401_count, status_403_count = t.status_403_count + d.status_403_count, \
     status_5xx_count = t.status_5xx_count + d.status_5xx_count, status_529_count = t.status_529_count + d.status_529_count, \
     attempt_errors = t.attempt_errors + d.attempt_errors, input_tokens = t.input_tokens + d.input_tokens, \
     output_tokens = t.output_tokens + d.output_tokens, cache_read_tokens = t.cache_read_tokens + d.cache_read_tokens, \
     cache_creation_tokens = t.cache_creation_tokens + d.cache_creation_tokens, total_cost = t.total_cost + d.total_cost, \
     actual_cost = t.actual_cost + d.actual_cost, duration_ms_sum = t.duration_ms_sum + d.duration_ms_sum, \
     ttft_ms_sum = t.ttft_ms_sum + d.ttft_ms_sum, ttft_count = t.ttft_count + d.ttft_count, \
     billed_requests = t.billed_requests + d.billed_requests, unbilled_requests = t.unbilled_requests + d.unbilled_requests, \
     image_billed_requests = t.image_billed_requests + d.image_billed_requests, \
     first_billed_at = CASE WHEN d.first_billed_at IS NULL THEN t.first_billed_at \
       WHEN t.first_billed_at IS NULL OR d.first_billed_at < t.first_billed_at THEN d.first_billed_at ELSE t.first_billed_at END, \
     last_billed_at = CASE WHEN d.last_billed_at IS NULL THEN t.last_billed_at \
       WHEN t.last_billed_at IS NULL OR d.last_billed_at > t.last_billed_at THEN d.last_billed_at ELSE t.last_billed_at END, \
     updated_at = d.updated_at \
     FROM UNNEST($1::text[], $2::bigint[], $3::bigint[], $4::bigint[], $5::text[], $6::text[], $7::text[], \
     $8::bigint[], $9::bigint[], $10::bigint[], $11::bigint[], $12::bigint[], $13::bigint[], $14::bigint[], \
     $15::bigint[], $16::bigint[], $17::bigint[], $18::bigint[], $19::bigint[], $20::bigint[], \
     $21::double precision[], $22::double precision[], $23::bigint[], $24::bigint[], $25::bigint[], $26::text[], \
     $27::bigint[], $28::bigint[], $29::bigint[], $30::text[], $31::text[]) \
     AS d(lifecycle_id, active_ms_delta, refresh_count, refresh_fail_count, last_refreshed_at, first_used_at, \
     last_used_at, requests, success_requests, error_requests, status_429_count, status_401_count, status_403_count, \
     status_5xx_count, status_529_count, attempt_errors, input_tokens, output_tokens, cache_read_tokens, \
     cache_creation_tokens, total_cost, actual_cost, duration_ms_sum, ttft_ms_sum, ttft_count, updated_at, \
     billed_requests, unbilled_requests, image_billed_requests, first_billed_at, last_billed_at) \
     WHERE t.lifecycle_id = d.lifecycle_id";

const INSERT_EVENTS_SQL: &str = "INSERT INTO credential_lifecycle_events (event_id, idempotency_key, lifecycle_id, \
     credential_key, provider, slot_id, slot_code, email, owner_user_id, event_type, reason, detail, actor, meta_json, \
     created_at) SELECT * FROM UNNEST($1::text[], $2::text[], $3::text[], $4::text[], $5::text[], $6::text[], \
     $7::text[], $8::text[], $9::text[], $10::text[], $11::text[], $12::text[], $13::text[], $14::text[], $15::text[]) \
     ON CONFLICT DO NOTHING";

/// Counter columns shared by records and deltas, in table order.
const COUNTERS: &[&str] = &[
    "requests",
    "success_requests",
    "error_requests",
    "status_429_count",
    "status_401_count",
    "status_403_count",
    "status_5xx_count",
    "status_529_count",
    "attempt_errors",
    "input_tokens",
    "output_tokens",
    "cache_read_tokens",
    "cache_creation_tokens",
];

fn camel(snake: &str) -> String {
    let mut out = String::new();
    let mut up = false;
    for c in snake.chars() {
        if c == '_' {
            up = true;
        } else if up {
            out.extend(c.to_uppercase());
            up = false;
        } else {
            out.push(c);
        }
    }
    out
}

/// `rec.snake ?? rec.camelCase`.
fn pick<'a>(m: &'a Map<String, Value>, snake: &str) -> Option<&'a Value> {
    m.get(snake)
        .filter(|v| !v.is_null())
        .or_else(|| m.get(&camel(snake)).filter(|v| !v.is_null()))
}

/// `filters.camelCase ?? filters.snake` (the query filters check camelCase first).
fn pick_filter<'a>(m: &'a Map<String, Value>, snake: &str) -> Option<&'a Value> {
    m.get(&camel(snake))
        .filter(|v| !v.is_null())
        .or_else(|| m.get(snake).filter(|v| !v.is_null()))
}

/// `cleanStr(val)`.
fn clean(v: Option<&Value>) -> Option<String> {
    match v {
        None | Some(Value::Null) => None,
        Some(v) => {
            let s = js_trim(&to_js_string(v)).to_string();
            (!s.is_empty()).then_some(s)
        }
    }
}

/// `cleanNonNegInt(val)`.
fn non_neg_int(v: Option<&Value>) -> i64 {
    let n = v.map(to_number).unwrap_or(f64::NAN);
    if !n.is_finite() || n <= 0.0 {
        0
    } else {
        n.floor() as i64
    }
}

/// `cleanNonNegNum(val)`.
fn non_neg_num(v: Option<&Value>) -> f64 {
    let n = v.map(to_number).unwrap_or(f64::NAN);
    if !n.is_finite() || n <= 0.0 { 0.0 } else { n }
}

/// `normalizeProviderFilter(provider)`.
pub fn normalize_provider(v: Option<&Value>) -> Option<String> {
    let s = clean(v)?.to_lowercase();
    Some(match s.as_str() {
        "anthropic" | "claude" => "anthropic".into(),
        "openai" | "codex" | "chatgpt" | "gpt" => "openai".into(),
        "gemini" | "google" | "antigravity" => "gemini".into(),
        _ => s,
    })
}

fn split_list(v: Option<&Value>) -> Vec<Value> {
    match v {
        Some(Value::Array(a)) => a.clone(),
        None | Some(Value::Null) => Vec::new(),
        Some(v) => to_js_string(v)
            .split(',')
            .map(|s| Value::String(s.into()))
            .collect(),
    }
}

/// `normalizeStatusFilter(status)` (`dead` → revoked + banned).
pub fn normalize_status_filter(v: Option<&Value>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in split_list(v) {
        let Some(s) = clean(Some(&item)).map(|s| s.to_lowercase()) else {
            continue;
        };
        if s == "dead" {
            for e in ["revoked", "banned"] {
                if !out.iter().any(|x| x == e) {
                    out.push(e.into());
                }
            }
            continue;
        }
        if !out.contains(&s) {
            out.push(s);
        }
    }
    out
}

/// `normalizeEventTypeFilter(eventType)`.
pub fn normalize_event_type_filter(v: Option<&Value>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in split_list(v) {
        if let Some(s) = clean(Some(&item)).map(|s| s.to_lowercase()) {
            if !out.contains(&s) {
                out.push(s);
            }
        }
    }
    out
}

fn secret_patterns() -> &'static [(Regex, &'static str)] {
    static P: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    P.get_or_init(|| {
        let mk = |re: &str| Regex::new(re).unwrap_or_else(|_| Regex::new("$^").unwrap_or_else(|_| unreachable!()));
        vec![
            (mk(r"(?-u:\b)sk-ant-[A-Za-z0-9_-]{8,}(?-u:\b)"), "[redacted]"),
            (mk(r"(?-u:\b)sk-[A-Za-z0-9_-]{12,}(?-u:\b)"), "[redacted]"),
            (mk(r"(?i)(?-u:\b)Bearer\s+[A-Za-z0-9._~+/=-]{8,}"), "Bearer [redacted]"),
            (
                mk(r"(?-u:\b)eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}(?:\.[A-Za-z0-9_-]+)?"),
                "[redacted_jwt]",
            ),
            (
                mk(r#"(?i)((?:refresh_token|access_token|id_token|api_key|session_key|sessionKey|authorization)\s*[:=]\s*["']?)([^\s"',;}&]+)"#),
                "${1}[redacted]",
            ),
        ]
    })
}

/// `sanitizeLifecycleDetail(val, maxLen = 300)`: redact credential-looking tokens, collapse
/// whitespace, clamp to 300 UTF-16 units.
pub fn sanitize_detail(v: Option<&Value>) -> Option<String> {
    let raw = clean(v)?;
    let mut s = raw;
    for (re, rep) in secret_patterns() {
        s = re.replace_all(&s, *rep).into_owned();
    }
    static WS: OnceLock<Regex> = OnceLock::new();
    let ws = WS.get_or_init(|| Regex::new(r"\s+").unwrap_or_else(|_| unreachable!()));
    let s = ws.replace_all(&s, " ");
    let s = js_trim(&s);
    if s.is_empty() {
        return None;
    }
    Some(utf16_prefix(s, 300).into_owned())
}

/// Decoded lifecycle row (`decodeCredentialLifecycleRow`); also the normalized write record.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Lifecycle {
    pub lifecycle_id: String,
    pub credential_key: String,
    pub provider: String,
    pub auth_method: String,
    pub slot_id: String,
    pub slot_code: Option<String>,
    pub external_account_id: Option<String>,
    pub email: Option<String>,
    pub status: String,
    pub loaded_at: String,
    pub first_used_at: Option<String>,
    pub last_used_at: Option<String>,
    pub ended_at: Option<String>,
    pub end_reason: Option<String>,
    pub active_since: Option<String>,
    pub active_ms: i64,
    pub last_state: Option<String>,
    pub refresh_count: i64,
    pub refresh_fail_count: i64,
    pub last_refreshed_at: Option<String>,
    pub requests: i64,
    pub success_requests: i64,
    pub error_requests: i64,
    #[serde(default)]
    pub billed_requests: i64,
    #[serde(default)]
    pub unbilled_requests: i64,
    #[serde(default)]
    pub image_billed_requests: i64,
    #[serde(default)]
    pub first_billed_at: Option<String>,
    #[serde(default)]
    pub last_billed_at: Option<String>,
    pub status_429_count: i64,
    pub status_401_count: i64,
    pub status_403_count: i64,
    pub status_5xx_count: i64,
    pub status_529_count: i64,
    pub attempt_errors: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: i64,
    pub total_cost: f64,
    pub actual_cost: f64,
    pub duration_ms_sum: i64,
    pub ttft_ms_sum: i64,
    pub ttft_count: i64,
    pub created_at: String,
    pub updated_at: String,
    pub owner_user_id: Option<String>,
    pub load_source: Option<String>,
    pub end_detail: Option<String>,
    pub actor: Option<String>,
    pub last_reason: Option<String>,
    pub last_detail: Option<String>,
    /// Read-only provenance; never written back as a lifecycle column.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_source: Option<String>,
}

/// What an active lifecycle misses because its slot also counted on another row.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Recovered {
    /// Durable counters of the same member's overlapping rows: added.
    carried: Option<UsageSum>,
    /// Retained logs since the lifecycle was loaded: a lower bound of the total.
    logs: Option<UsageSum>,
}

/// Usage summed over lifecycle rows or request logs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageSum {
    requests: i64,
    success_requests: i64,
    error_requests: i64,
    billed_requests: i64,
    unbilled_requests: i64,
    image_billed_requests: i64,
    input_tokens: i64,
    output_tokens: i64,
    cache_read_tokens: i64,
    cache_creation_tokens: i64,
    total_cost: f64,
    actual_cost: f64,
    duration_ms_sum: i64,
    ttft_ms_sum: i64,
    ttft_count: i64,
    first_used_at: Option<String>,
    last_used_at: Option<String>,
    first_billed_at: Option<String>,
    last_billed_at: Option<String>,
}

impl UsageSum {
    fn decode(r: &Row) -> Self {
        Self {
            requests: r.get("requests"),
            success_requests: r.get("success_requests"),
            error_requests: r.get("error_requests"),
            billed_requests: r.try_get("billed_requests").unwrap_or(0),
            unbilled_requests: r.try_get("unbilled_requests").unwrap_or(0),
            image_billed_requests: r.try_get("image_billed_requests").unwrap_or(0),
            input_tokens: r.get("input_tokens"),
            output_tokens: r.get("output_tokens"),
            cache_read_tokens: r.get("cache_read_tokens"),
            cache_creation_tokens: r.get("cache_creation_tokens"),
            total_cost: r.get("total_cost"),
            actual_cost: r.get("actual_cost"),
            duration_ms_sum: r.get("duration_ms_sum"),
            ttft_ms_sum: r.get("ttft_ms_sum"),
            ttft_count: r.get("ttft_count"),
            first_used_at: r.get("first_used_at"),
            last_used_at: r.get("last_used_at"),
            first_billed_at: r.try_get("first_billed_at").ok().flatten(),
            last_billed_at: r.try_get("last_billed_at").ok().flatten(),
        }
    }

    fn add_to(&self, l: &mut Lifecycle) {
        l.requests += self.requests;
        l.success_requests += self.success_requests;
        l.error_requests += self.error_requests;
        l.billed_requests += self.billed_requests;
        l.unbilled_requests += self.unbilled_requests;
        l.image_billed_requests += self.image_billed_requests;
        l.input_tokens += self.input_tokens;
        l.output_tokens += self.output_tokens;
        l.cache_read_tokens += self.cache_read_tokens;
        l.cache_creation_tokens += self.cache_creation_tokens;
        l.total_cost += self.total_cost;
        l.actual_cost += self.actual_cost;
        l.duration_ms_sum += self.duration_ms_sum;
        l.ttft_ms_sum += self.ttft_ms_sum;
        l.ttft_count += self.ttft_count;
        self.widen(l);
    }

    fn widen(&self, l: &mut Lifecycle) {
        if let Some(first) = &self.first_used_at
            && l.first_used_at.as_ref().is_none_or(|s| first < s)
        {
            l.first_used_at = Some(first.clone());
        }
        if let Some(last) = &self.last_used_at
            && l.last_used_at.as_ref().is_none_or(|s| last > s)
        {
            l.last_used_at = Some(last.clone());
        }
        if let Some(first) = &self.first_billed_at
            && l.first_billed_at.as_ref().is_none_or(|s| first < s)
        {
            l.first_billed_at = Some(first.clone());
        }
        if let Some(last) = &self.last_billed_at
            && l.last_billed_at.as_ref().is_none_or(|s| last > s)
        {
            l.last_billed_at = Some(last.clone());
        }
    }

    /// Independent lower bounds: pruned logs and a slower observability flush must never reduce
    /// durable counters. Never sum two overlapping sources.
    fn raise(&self, l: &mut Lifecycle) {
        if self.total_cost > l.total_cost
            || self.input_tokens > l.input_tokens
            || self.output_tokens > l.output_tokens
            || self.cache_read_tokens > l.cache_read_tokens
            || self.cache_creation_tokens > l.cache_creation_tokens
        {
            l.usage_source = Some("retained_logs".into());
        }
        l.success_requests = l.success_requests.max(self.success_requests);
        l.error_requests = l.error_requests.max(self.error_requests);
        l.billed_requests = l.billed_requests.max(self.billed_requests);
        l.unbilled_requests = l.unbilled_requests.max(self.unbilled_requests);
        l.image_billed_requests = l.image_billed_requests.max(self.image_billed_requests);
        l.requests = l
            .requests
            .max(self.requests)
            .max(l.success_requests + l.error_requests);
        l.input_tokens = l.input_tokens.max(self.input_tokens);
        l.output_tokens = l.output_tokens.max(self.output_tokens);
        l.cache_read_tokens = l.cache_read_tokens.max(self.cache_read_tokens);
        l.cache_creation_tokens = l.cache_creation_tokens.max(self.cache_creation_tokens);
        l.total_cost = l.total_cost.max(self.total_cost);
        l.actual_cost = l.actual_cost.max(self.actual_cost);
        l.duration_ms_sum = l.duration_ms_sum.max(self.duration_ms_sum);
        l.ttft_ms_sum = l.ttft_ms_sum.max(self.ttft_ms_sum);
        l.ttft_count = l.ttft_count.max(self.ttft_count);
        self.widen(l);
    }
}

impl Lifecycle {
    fn counter(&self, k: &str) -> i64 {
        match k {
            "requests" => self.requests,
            "success_requests" => self.success_requests,
            "error_requests" => self.error_requests,
            "status_429_count" => self.status_429_count,
            "status_401_count" => self.status_401_count,
            "status_403_count" => self.status_403_count,
            "status_5xx_count" => self.status_5xx_count,
            "status_529_count" => self.status_529_count,
            "attempt_errors" => self.attempt_errors,
            "input_tokens" => self.input_tokens,
            "output_tokens" => self.output_tokens,
            "cache_read_tokens" => self.cache_read_tokens,
            _ => self.cache_creation_tokens,
        }
    }

    fn from_map(m: &Map<String, Value>) -> Lifecycle {
        // Shared by decode (row JSON) and normalize: callers fix up defaults afterwards.
        let n = |k: &str| non_neg_int(pick(m, k));
        Lifecycle {
            lifecycle_id: clean(pick(m, "lifecycle_id")).unwrap_or_default(),
            credential_key: clean(pick(m, "credential_key")).unwrap_or_default(),
            provider: String::new(),
            auth_method: clean(pick(m, "auth_method")).unwrap_or_else(|| "oauth".into()),
            slot_id: clean(pick(m, "slot_id")).unwrap_or_default(),
            slot_code: clean(pick(m, "slot_code")),
            external_account_id: clean(pick(m, "external_account_id")),
            email: clean(m.get("email")),
            status: String::new(),
            loaded_at: String::new(),
            first_used_at: clean(pick(m, "first_used_at")),
            last_used_at: clean(pick(m, "last_used_at")),
            ended_at: clean(pick(m, "ended_at")),
            end_reason: clean(pick(m, "end_reason")),
            active_since: clean(pick(m, "active_since")),
            active_ms: n("active_ms"),
            last_state: clean(pick(m, "last_state")),
            refresh_count: n("refresh_count"),
            refresh_fail_count: n("refresh_fail_count"),
            last_refreshed_at: clean(pick(m, "last_refreshed_at")),
            requests: non_neg_int(m.get("requests")),
            success_requests: n("success_requests"),
            error_requests: n("error_requests"),
            billed_requests: n("billed_requests"),
            unbilled_requests: n("unbilled_requests"),
            image_billed_requests: n("image_billed_requests"),
            first_billed_at: clean(pick(m, "first_billed_at")),
            last_billed_at: clean(pick(m, "last_billed_at")),
            status_429_count: n("status_429_count"),
            status_401_count: n("status_401_count"),
            status_403_count: n("status_403_count"),
            status_5xx_count: n("status_5xx_count"),
            status_529_count: n("status_529_count"),
            attempt_errors: n("attempt_errors"),
            input_tokens: n("input_tokens"),
            output_tokens: n("output_tokens"),
            cache_read_tokens: n("cache_read_tokens"),
            cache_creation_tokens: n("cache_creation_tokens"),
            total_cost: non_neg_num(pick(m, "total_cost")),
            actual_cost: non_neg_num(pick(m, "actual_cost")),
            duration_ms_sum: n("duration_ms_sum"),
            ttft_ms_sum: n("ttft_ms_sum"),
            ttft_count: n("ttft_count"),
            created_at: String::new(),
            updated_at: String::new(),
            owner_user_id: clean(pick(m, "owner_user_id")),
            load_source: clean(pick(m, "load_source")),
            end_detail: None,
            actor: clean(m.get("actor")),
            last_reason: clean(pick(m, "last_reason")),
            last_detail: None,
            usage_source: None,
        }
    }

    /// `decodeCredentialLifecycleRow(row)`.
    fn decode(r: &Row) -> Option<Lifecycle> {
        let m = super::row_json(r);
        let id = m.get("lifecycle_id").and_then(Value::as_str).unwrap_or("");
        if id.is_empty() {
            return None;
        }
        let s = |k: &str| m.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let mut l = Lifecycle::from_map(&m);
        l.lifecycle_id = id.to_string();
        l.credential_key = s("credential_key");
        l.provider = s("provider");
        l.slot_id = s("slot_id");
        l.status = clean(m.get("status")).unwrap_or_else(|| "active".into());
        l.loaded_at = s("loaded_at");
        l.created_at = clean(m.get("created_at")).unwrap_or_else(|| l.loaded_at.clone());
        l.updated_at = clean(m.get("updated_at")).unwrap_or_else(|| l.loaded_at.clone());
        l.end_detail = clean(m.get("end_detail"));
        l.last_detail = clean(m.get("last_detail"));
        Some(l)
    }

    /// `normalizeCredentialLifecycleRecord(record, nowIso)`.
    pub fn normalize(m: &Map<String, Value>, now_iso: &str) -> Option<Lifecycle> {
        let mut l = Lifecycle::from_map(m);
        let provider = normalize_provider(m.get("provider"))?;
        if l.lifecycle_id.is_empty() || l.credential_key.is_empty() || l.slot_id.is_empty() {
            return None;
        }
        l.provider = provider;
        l.status = clean(m.get("status"))
            .map(|s| s.to_lowercase())
            .unwrap_or_else(|| "active".into());
        l.loaded_at = clean(pick(m, "loaded_at")).unwrap_or_else(|| now_iso.into());
        l.created_at = clean(pick(m, "created_at")).unwrap_or_else(|| l.loaded_at.clone());
        l.updated_at = clean(pick(m, "updated_at")).unwrap_or_else(|| now_iso.into());
        l.end_detail = sanitize_detail(pick(m, "end_detail"));
        l.last_detail = sanitize_detail(pick(m, "last_detail"));
        Some(l)
    }
}

/// Normalized additive delta (`normalizeCredentialLifecycleDelta`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LifecycleDelta {
    pub lifecycle_id: String,
    pub active_ms_delta: i64,
    pub refresh_count: i64,
    pub refresh_fail_count: i64,
    pub last_refreshed_at: Option<String>,
    pub first_used_at: Option<String>,
    pub last_used_at: Option<String>,
    pub counters: [i64; 13],
    pub total_cost: f64,
    pub actual_cost: f64,
    pub duration_ms_sum: i64,
    pub ttft_ms_sum: i64,
    pub ttft_count: i64,
    #[serde(default)]
    pub billed_requests: i64,
    #[serde(default)]
    pub unbilled_requests: i64,
    #[serde(default)]
    pub image_billed_requests: i64,
    #[serde(default)]
    pub first_billed_at: Option<String>,
    #[serde(default)]
    pub last_billed_at: Option<String>,
    pub updated_at: String,
}

impl LifecycleDelta {
    pub fn normalize(m: &Map<String, Value>, now_iso: &str) -> Option<LifecycleDelta> {
        let id = clean(pick(m, "lifecycle_id"))?;
        let l = Lifecycle::from_map(m);
        let mut counters = [0i64; 13];
        for (i, k) in COUNTERS.iter().enumerate() {
            counters[i] = l.counter(k);
        }
        Some(LifecycleDelta {
            lifecycle_id: id,
            active_ms_delta: non_neg_int(pick(m, "active_ms_delta")),
            refresh_count: l.refresh_count,
            refresh_fail_count: l.refresh_fail_count,
            last_refreshed_at: l.last_refreshed_at,
            first_used_at: l.first_used_at,
            last_used_at: l.last_used_at,
            counters,
            total_cost: l.total_cost,
            actual_cost: l.actual_cost,
            duration_ms_sum: l.duration_ms_sum,
            ttft_ms_sum: l.ttft_ms_sum,
            ttft_count: l.ttft_count,
            billed_requests: l.billed_requests,
            unbilled_requests: l.unbilled_requests,
            image_billed_requests: l.image_billed_requests,
            first_billed_at: l.first_billed_at,
            last_billed_at: l.last_billed_at,
            updated_at: clean(pick(m, "updated_at")).unwrap_or_else(|| now_iso.into()),
        })
    }

    /// Merge `d` into `self` (`mergeDeltas` / tracker `addIntoDelta`): sums, earliest first use,
    /// latest refresh / last use / update.
    pub fn absorb(&mut self, d: &LifecycleDelta) {
        self.active_ms_delta += d.active_ms_delta;
        self.refresh_count += d.refresh_count;
        self.refresh_fail_count += d.refresh_fail_count;
        if let Some(x) = &d.last_refreshed_at {
            if self.last_refreshed_at.as_ref().is_none_or(|p| x > p) {
                self.last_refreshed_at = Some(x.clone());
            }
        }
        if let Some(x) = &d.first_used_at {
            if self.first_used_at.as_ref().is_none_or(|p| x < p) {
                self.first_used_at = Some(x.clone());
            }
        }
        if let Some(x) = &d.last_used_at {
            if self.last_used_at.as_ref().is_none_or(|p| x > p) {
                self.last_used_at = Some(x.clone());
            }
        }
        if let Some(x) = &d.first_billed_at {
            if self.first_billed_at.as_ref().is_none_or(|p| x < p) {
                self.first_billed_at = Some(x.clone());
            }
        }
        if let Some(x) = &d.last_billed_at {
            if self.last_billed_at.as_ref().is_none_or(|p| x > p) {
                self.last_billed_at = Some(x.clone());
            }
        }
        for i in 0..13 {
            self.counters[i] += d.counters[i];
        }
        self.total_cost += d.total_cost;
        self.actual_cost += d.actual_cost;
        self.duration_ms_sum += d.duration_ms_sum;
        self.ttft_ms_sum += d.ttft_ms_sum;
        self.ttft_count += d.ttft_count;
        self.billed_requests += d.billed_requests;
        self.unbilled_requests += d.unbilled_requests;
        self.image_billed_requests += d.image_billed_requests;
        if d.updated_at > self.updated_at {
            self.updated_at = d.updated_at.clone();
        }
    }
}

/// Normalized event (`normalizeCredentialLifecycleEvent`) / decoded event row.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LifecycleEvent {
    pub event_id: String,
    pub idempotency_key: Option<String>,
    pub lifecycle_id: Option<String>,
    pub credential_key: Option<String>,
    pub provider: String,
    pub slot_id: String,
    pub slot_code: Option<String>,
    pub email: Option<String>,
    pub owner_user_id: Option<String>,
    pub event_type: String,
    pub reason: Option<String>,
    pub detail: Option<String>,
    pub actor: String,
    pub meta: Value,
    pub meta_json: Option<String>,
    pub created_at: String,
}

fn parse_meta(s: Option<&str>) -> Value {
    match s
        .map(js_trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
    {
        Some(v @ (Value::Object(_) | Value::Array(_))) => v,
        _ => Value::Null,
    }
}

impl LifecycleEvent {
    pub fn normalize(m: &Map<String, Value>, now_iso: &str) -> Option<LifecycleEvent> {
        let provider = normalize_provider(m.get("provider"))?;
        let slot_id = clean(pick(m, "slot_id"))?;
        let event_type = clean(pick(m, "event_type"))?.to_lowercase();
        let created_at =
            clean(pick(m, "created_at").or_else(|| m.get("at").filter(|v| !v.is_null())))
                .unwrap_or_else(|| now_iso.into());
        let meta_json = match pick(m, "meta_json") {
            Some(Value::String(s)) if !js_trim(s).is_empty() => Some(js_trim(s).to_string()),
            _ => match m.get("meta") {
                Some(v @ (Value::Object(_) | Value::Array(_))) => Some(json_stringify(v)),
                _ => None,
            },
        };
        Some(LifecycleEvent {
            event_id: clean(pick(m, "event_id")).unwrap_or_else(crate::uuid::new_uuid),
            idempotency_key: clean(pick(m, "idempotency_key")),
            lifecycle_id: clean(pick(m, "lifecycle_id")),
            credential_key: clean(pick(m, "credential_key")),
            provider,
            slot_id,
            slot_code: clean(pick(m, "slot_code")),
            email: clean(m.get("email")),
            owner_user_id: clean(pick(m, "owner_user_id")),
            event_type,
            reason: clean(m.get("reason")),
            detail: sanitize_detail(m.get("detail")),
            actor: clean(m.get("actor")).unwrap_or_else(|| "system".into()),
            meta: parse_meta(meta_json.as_deref()),
            meta_json,
            created_at,
        })
    }

    fn decode(r: &Row) -> Option<LifecycleEvent> {
        let m = super::row_json(r);
        let id = m
            .get("event_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if id.is_empty() {
            return None;
        }
        let s = |k: &str| m.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let meta_json = clean(m.get("meta_json"));
        Some(LifecycleEvent {
            event_id: id,
            idempotency_key: clean(m.get("idempotency_key")),
            lifecycle_id: clean(m.get("lifecycle_id")),
            credential_key: clean(m.get("credential_key")),
            provider: s("provider"),
            slot_id: s("slot_id"),
            slot_code: clean(m.get("slot_code")),
            email: clean(m.get("email")),
            owner_user_id: clean(m.get("owner_user_id")),
            event_type: s("event_type"),
            reason: clean(m.get("reason")),
            detail: clean(m.get("detail")),
            actor: clean(m.get("actor")).unwrap_or_else(|| "system".into()),
            meta: parse_meta(meta_json.as_deref()),
            meta_json,
            created_at: s("created_at"),
        })
    }
}

/// `mergeDeltas(deltas)`: one delta per lifecycle, first-seen order.
pub fn merge_deltas(deltas: &[LifecycleDelta]) -> Vec<LifecycleDelta> {
    let mut out: Vec<LifecycleDelta> = Vec::new();
    for d in deltas {
        match out.iter_mut().find(|x| x.lifecycle_id == d.lifecycle_id) {
            Some(prev) => prev.absorb(d),
            None => out.push(d.clone()),
        }
    }
    out
}

/// `dedupeNormalizedEvents`: drop repeated event ids / idempotency keys.
pub fn dedupe_events(events: &[LifecycleEvent]) -> Vec<LifecycleEvent> {
    let mut ids = std::collections::HashSet::new();
    let mut keys = std::collections::HashSet::new();
    let mut out = Vec::new();
    for e in events {
        if ids.contains(&e.event_id) {
            continue;
        }
        if let Some(k) = &e.idempotency_key {
            if keys.contains(k) {
                continue;
            }
        }
        ids.insert(e.event_id.clone());
        if let Some(k) = &e.idempotency_key {
            keys.insert(k.clone());
        }
        out.push(e.clone());
    }
    out
}

fn escape_like(q: &str) -> String {
    q.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

fn clamp_limit(v: Option<&Value>, fallback: i64, max: i64) -> i64 {
    let n = v.map(to_number).unwrap_or(f64::NAN);
    if !n.is_finite() || n < 1.0 {
        fallback
    } else {
        (n.floor() as i64).min(max)
    }
}

fn clamp_offset(v: Option<&Value>) -> i64 {
    let n = v.map(to_number).unwrap_or(f64::NAN);
    if !n.is_finite() || n < 0.0 {
        0
    } else {
        n.floor() as i64
    }
}

/// Positional parameters of a dynamic WHERE.
#[derive(Default)]
struct Ph {
    params: Vec<Box<dyn ToSql + Sync + Send>>,
}

impl Ph {
    fn add<T: ToSql + Sync + Send + 'static>(&mut self, v: T) -> String {
        self.params.push(Box::new(v));
        format!("${}", self.params.len())
    }
    fn refs(&self) -> Vec<&(dyn ToSql + Sync)> {
        self.params
            .iter()
            .map(|b| b.as_ref() as &(dyn ToSql + Sync))
            .collect()
    }
}

fn slot_ids_or(f: &Map<String, Value>, ph: &mut Ph) -> String {
    let Some(Value::Array(a)) = f.get("qSlotIds") else {
        return String::new();
    };
    let mut ids: Vec<String> = Vec::new();
    for v in a {
        if let Some(s) = clean(Some(v)) {
            if !ids.contains(&s) {
                ids.push(s);
            }
        }
    }
    ids.truncate(500);
    if ids.is_empty() {
        return String::new();
    }
    format!(" OR slot_id = ANY({}::text[])", ph.add(ids))
}

/// Access is separate from URL filters. A tenant must own both the recorded
/// activity and the live slot. An operator's optional owner filter is historical.
#[derive(Debug, PartialEq, Eq)]
pub enum LifecycleScope {
    Operator(Option<String>),
    Tenant {
        owner: String,
        vm_ids: Vec<String>,
        gemini_env_ids: Vec<String>,
    },
}

impl LifecycleScope {
    fn predicates(&self, ph: &mut Ph) -> Vec<String> {
        match self {
            Self::Operator(None) => Vec::new(),
            Self::Operator(Some(owner)) => {
                vec![format!("owner_user_id = {}", ph.add(owner.clone()))]
            }
            Self::Tenant {
                owner,
                vm_ids,
                gemini_env_ids,
            } => {
                if owner.trim().is_empty() || (vm_ids.is_empty() && gemini_env_ids.is_empty()) {
                    return vec!["FALSE".into()];
                }
                let user = ph.add(owner.clone());
                let vms = ph.add(vm_ids.clone());
                // Gemini has both raw (legacy) and prefixed slot IDs. Keep the
                // provider check even for raw IDs that coincide with VM names.
                let envs = ph.add(
                    gemini_env_ids
                        .iter()
                        .flat_map(|id| [id.clone(), format!("gemini:{id}")])
                        .collect::<Vec<_>>(),
                );
                vec![
                    format!("owner_user_id = {user}"),
                    format!(
                        "((provider IN ('anthropic', 'openai') AND slot_id = ANY({vms}::text[])) OR \
                              (provider = 'gemini' AND slot_id = ANY({envs}::text[])))"
                    ),
                ]
            }
        }
    }
}

/// `buildLifecycleWhere(filters, { dialect: 'postgres', ignoreStatus })`.
fn lifecycle_where(
    f: &Map<String, Value>,
    scope: &LifecycleScope,
    ignore_status: bool,
) -> (String, Ph) {
    let mut ph = Ph::default();
    let mut w = scope.predicates(&mut ph);
    if let Some(p) = normalize_provider(f.get("provider")) {
        w.push(format!("provider = {}", ph.add(p)));
    }
    if let Some(s) = clean(pick_filter(f, "slot_id")) {
        w.push(format!("slot_id = {}", ph.add(s)));
    }
    if let Some(s) = clean(pick_filter(f, "credential_key")) {
        w.push(format!("credential_key = {}", ph.add(s)));
    }
    if !ignore_status {
        let st = normalize_status_filter(f.get("status"));
        if st.len() == 1 {
            w.push(format!("status = {}", ph.add(st[0].clone())));
        } else if st.len() > 1 {
            w.push(format!("status = ANY({}::text[])", ph.add(st)));
        }
    }
    if let Some(s) = clean(pick_filter(f, "end_reason")) {
        w.push(format!(
            "LOWER(COALESCE(end_reason, '')) = {}",
            ph.add(s.to_lowercase())
        ));
    }
    if let Some(q) = clean(f.get("q")) {
        let r = ph.add(format!("%{}%", escape_like(&q)));
        let extra = slot_ids_or(f, &mut ph);
        w.push(format!(
            "(COALESCE(email, '') ILIKE {r} ESCAPE '\\' OR COALESCE(slot_code, '') ILIKE {r} ESCAPE '\\' OR \
             COALESCE(slot_id, '') ILIKE {r} ESCAPE '\\' OR COALESCE(credential_key, '') ILIKE {r} ESCAPE '\\' OR \
             COALESCE(end_reason, '') ILIKE {r} ESCAPE '\\'{extra})"
        ));
    }
    let tf = clean(pick_filter(f, "time_field")).map(|s| s.to_lowercase());
    let since = clean(f.get("since"));
    let until = clean(f.get("until"));
    if tf.as_deref() == Some("active") {
        if let Some(s) = since {
            w.push(format!("(ended_at IS NULL OR ended_at >= {})", ph.add(s)));
        }
        if let Some(u) = until {
            w.push(format!("loaded_at <= {}", ph.add(u)));
        }
    } else {
        let col = if tf.as_deref() == Some("ended_at") {
            "ended_at"
        } else {
            "loaded_at"
        };
        if let Some(s) = since {
            w.push(format!("{col} >= {}", ph.add(s)));
        }
        if let Some(u) = until {
            w.push(format!("{col} <= {}", ph.add(u)));
        }
    }
    let sql = if w.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", w.join(" AND "))
    };
    (sql, ph)
}

/// `buildEventsWhere(filters, { dialect: 'postgres', ignoreEventType })`.
fn events_where(f: &Map<String, Value>, scope: &LifecycleScope, ignore_type: bool) -> (String, Ph) {
    let mut ph = Ph::default();
    let mut w = scope.predicates(&mut ph);
    if let Some(p) = normalize_provider(f.get("provider")) {
        w.push(format!("provider = {}", ph.add(p)));
    }
    for k in ["slot_id", "lifecycle_id", "credential_key"] {
        if let Some(s) = clean(pick_filter(f, k)) {
            w.push(format!("{k} = {}", ph.add(s)));
        }
    }
    if !ignore_type {
        let t = normalize_event_type_filter(pick_filter(f, "event_type"));
        if t.len() == 1 {
            w.push(format!("event_type = {}", ph.add(t[0].clone())));
        } else if t.len() > 1 {
            w.push(format!("event_type = ANY({}::text[])", ph.add(t)));
        }
    }
    if let Some(q) = clean(f.get("q")) {
        let r = ph.add(format!("%{}%", escape_like(&q)));
        let extra = slot_ids_or(f, &mut ph);
        w.push(format!(
            "(COALESCE(email, '') ILIKE {r} ESCAPE '\\' OR COALESCE(slot_code, '') ILIKE {r} ESCAPE '\\' OR \
             COALESCE(slot_id, '') ILIKE {r} ESCAPE '\\' OR COALESCE(credential_key, '') ILIKE {r} ESCAPE '\\' OR \
             COALESCE(reason, '') ILIKE {r} ESCAPE '\\' OR COALESCE(detail, '') ILIKE {r} ESCAPE '\\' OR \
             COALESCE(actor, '') ILIKE {r} ESCAPE '\\'{extra})"
        ));
    }
    if let Some(s) = clean(f.get("since")) {
        w.push(format!("created_at >= {}", ph.add(s)));
    }
    if let Some(u) = clean(f.get("until")) {
        w.push(format!("created_at <= {}", ph.add(u)));
    }
    let sql = if w.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", w.join(" AND "))
    };
    (sql, ph)
}

/// `resolveLifecycleOrderBy(sort)`.
fn order_by(sort: Option<&Value>) -> &'static str {
    let s = sort
        .map(|v| js_trim(&to_js_string(v)).to_lowercase())
        .unwrap_or_default();
    match s.as_str() {
        "ended_at_desc" => {
            "ORDER BY CASE WHEN ended_at IS NULL THEN 1 ELSE 0 END ASC, ended_at DESC, loaded_at DESC, created_at DESC"
        }
        "total_cost_desc" => "ORDER BY actual_cost DESC, loaded_at DESC, created_at DESC",
        "requests_desc" => "ORDER BY requests DESC, loaded_at DESC, created_at DESC",
        _ => "ORDER BY loaded_at DESC, created_at DESC",
    }
}

fn empty_provider_bucket() -> Value {
    serde_json::json!({"total": 0, "active": 0, "dead": 0, "unloaded": 0, "swapped": 0, "disabled": 0, "deleted": 0, "migrated": 0})
}

/// `createEmptyLifecycleSummary()`.
pub fn empty_summary() -> Value {
    serde_json::json!({
        "total_imported": 0,
        "distinct_accounts": 0,
        "by_status": {"active": 0, "swapped": 0, "unloaded": 0, "revoked": 0, "banned": 0, "disabled": 0, "deleted": 0, "migrated": 0},
        "dead_total": 0,
        "by_provider": {"anthropic": empty_provider_bucket(), "openai": empty_provider_bucket(), "gemini": empty_provider_bucket()},
        "totals": {"requests": 0, "success_requests": 0, "error_requests": 0, "billed_requests": 0, "unbilled_requests": 0, "image_billed_requests": 0, "input_tokens": 0, "output_tokens": 0,
                   "cache_read_tokens": 0, "cache_creation_tokens": 0, "total_tokens": 0, "total_cost": 0, "actual_cost": 0,
                   "active_ms": 0},
    })
}

fn add_int(m: &mut Value, path: &[&str], n: i64) {
    let mut cur = m;
    for p in &path[..path.len() - 1] {
        cur = &mut cur[*p];
    }
    let last = path[path.len() - 1];
    let v = cur.get(last).and_then(Value::as_i64).unwrap_or(0) + n;
    cur[last] = Value::from(v);
}

fn add_num(m: &mut Value, key: &str, n: f64) {
    let v = m["totals"].get(key).and_then(Value::as_f64).unwrap_or(0.0) + n;
    m["totals"][key] = crate::jscompat_local::number_value(v);
}

const SUMMARY_COLS: &str = "provider, status, COUNT(*) AS cnt, COALESCE(SUM(requests), 0)::float8 AS requests, \
     COALESCE(SUM(success_requests), 0)::float8 AS success_requests, COALESCE(SUM(error_requests), 0)::float8 AS error_requests, \
     COALESCE(SUM(billed_requests), 0)::float8 AS billed_requests, COALESCE(SUM(unbilled_requests), 0)::float8 AS unbilled_requests, \
     COALESCE(SUM(image_billed_requests), 0)::float8 AS image_billed_requests, \
     COALESCE(SUM(input_tokens), 0)::float8 AS input_tokens, COALESCE(SUM(output_tokens), 0)::float8 AS output_tokens, \
     COALESCE(SUM(cache_read_tokens), 0)::float8 AS cache_read_tokens, \
     COALESCE(SUM(cache_creation_tokens), 0)::float8 AS cache_creation_tokens, \
     COALESCE(SUM(total_cost), 0) AS total_cost, COALESCE(SUM(actual_cost), 0) AS actual_cost, \
     COALESCE(SUM(active_ms), 0)::float8 AS active_ms";

const AGGREGATE_COLS: &str = "COUNT(*) AS lifecycles_count, MIN(loaded_at) AS first_loaded_at, \
     MAX(loaded_at) AS last_loaded_at, MIN(first_used_at) AS first_used_at, MAX(last_used_at) AS last_used_at, \
     MIN(first_billed_at) AS first_billed_at, MAX(last_billed_at) AS last_billed_at, \
     COALESCE(SUM(active_ms), 0)::float8 AS active_ms, COALESCE(SUM(refresh_count), 0)::float8 AS refresh_count, \
     COALESCE(SUM(refresh_fail_count), 0)::float8 AS refresh_fail_count, COALESCE(SUM(requests), 0)::float8 AS requests, \
     COALESCE(SUM(success_requests), 0)::float8 AS success_requests, COALESCE(SUM(error_requests), 0)::float8 AS error_requests, \
     COALESCE(SUM(billed_requests), 0)::float8 AS billed_requests, COALESCE(SUM(unbilled_requests), 0)::float8 AS unbilled_requests, \
     COALESCE(SUM(image_billed_requests), 0)::float8 AS image_billed_requests, \
     COALESCE(SUM(status_429_count), 0)::float8 AS status_429_count, COALESCE(SUM(status_401_count), 0)::float8 AS status_401_count, \
     COALESCE(SUM(status_403_count), 0)::float8 AS status_403_count, COALESCE(SUM(status_5xx_count), 0)::float8 AS status_5xx_count, \
     COALESCE(SUM(status_529_count), 0)::float8 AS status_529_count, COALESCE(SUM(attempt_errors), 0)::float8 AS attempt_errors, \
     COALESCE(SUM(input_tokens), 0)::float8 AS input_tokens, COALESCE(SUM(output_tokens), 0)::float8 AS output_tokens, \
     COALESCE(SUM(cache_read_tokens), 0)::float8 AS cache_read_tokens, \
     COALESCE(SUM(cache_creation_tokens), 0)::float8 AS cache_creation_tokens, COALESCE(SUM(total_cost), 0) AS total_cost, \
     COALESCE(SUM(actual_cost), 0) AS actual_cost, COALESCE(SUM(duration_ms_sum), 0)::float8 AS duration_ms_sum, \
     COALESCE(SUM(ttft_ms_sum), 0)::float8 AS ttft_ms_sum, COALESCE(SUM(ttft_count), 0)::float8 AS ttft_count";

const TABLES: &[&str] = &["credential_lifecycles"];

pub struct CredentialLifecyclesRepo {
    store: Store,
}

impl CredentialLifecyclesRepo {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    async fn lifecycles(&self, sql: &str, p: &[&(dyn ToSql + Sync)]) -> Result<Vec<Lifecycle>> {
        let c = self.store.db().heavy().await?;
        Ok(c.query(sql, p)
            .await?
            .iter()
            .filter_map(Lifecycle::decode)
            .collect())
    }

    pub async fn get(&self, lifecycle_id: &str) -> Result<Option<Lifecycle>> {
        Ok(self
            .lifecycles(
                &format!("SELECT {SELECT_COLS} FROM credential_lifecycles WHERE lifecycle_id = $1"),
                &[&lifecycle_id],
            )
            .await?
            .into_iter()
            .next())
    }

    /// `getActiveBySlot(slotId)`.
    pub async fn get_active_by_slot(&self, slot_id: &str) -> Result<Option<Lifecycle>> {
        Ok(self
            .list_active_by_slots(&[slot_id.to_owned()])
            .await?
            .remove(slot_id))
    }

    /// The slot's active row for a tracker that does not hold it, right before a credential load.
    /// Older rows still active beside it (left by versions that never closed them) end here.
    pub async fn take_over_active(&self, slot_id: &str) -> Result<Option<Lifecycle>> {
        let c = self.store.db().write().await?;
        c.execute(
            "UPDATE credential_lifecycles SET status = 'swapped', last_state = 'swapped', ended_at = $2, \
             end_reason = 'credential_reimport', end_detail = 'overlapping active row', active_since = NULL, updated_at = $2 \
             WHERE slot_id = $1 AND status = 'active' AND lifecycle_id <> (SELECT lifecycle_id FROM credential_lifecycles \
               WHERE slot_id = $1 AND status = 'active' ORDER BY loaded_at DESC, created_at DESC LIMIT 1)",
            &[&slot_id, &self.store.now_iso()],
        )
        .await?;
        Ok(c.query_opt(
            &format!(
                "SELECT {SELECT_COLS} FROM credential_lifecycles WHERE slot_id = $1 AND status = 'active' \
                 ORDER BY loaded_at DESC, created_at DESC LIMIT 1"
            ),
            &[&slot_id],
        )
        .await?
        .as_ref()
        .and_then(Lifecycle::decode))
    }

    /// A row the gateway auto-opened never learned the member's email, nor the account when it
    /// opened on a failed attempt (`openai:slot:<slot>`). Name it after the account the slot held
    /// (`key`, `email`), unless its retained logs show another account's requests.
    pub async fn name_auto_opened_codex(
        &self,
        slot_id: &str,
        key: &str,
        email: Option<&str>,
    ) -> Result<u64> {
        let c = self.store.db().write().await?;
        let updated = c
            .execute(
                "WITH current AS (
                   SELECT lifecycle_id, loaded_at, load_source, email
                   FROM credential_lifecycles
                   WHERE slot_id = $1 AND status = 'active'
                   ORDER BY loaded_at DESC, created_at DESC LIMIT 1
                 ), candidate AS (
                   SELECT t.lifecycle_id
                   FROM credential_lifecycles t CROSS JOIN current cur
                   WHERE t.slot_id = $1 AND t.load_source = 'traffic_auto_open' AND t.email IS NULL
                     AND t.status IN ('active', 'swapped')
                     AND (
                       t.lifecycle_id = cur.lifecycle_id
                       OR (
                         t.loaded_at < cur.loaded_at
                         AND NOT (cur.load_source = 'traffic_auto_open' AND cur.email IS NULL)
                       )
                     )
                     AND t.credential_key IN ($2, 'openai:slot:' || t.slot_id)
                     AND NOT EXISTS (
                       SELECT 1 FROM credential_lifecycles mid
                       WHERE mid.slot_id = t.slot_id
                         AND mid.lifecycle_id NOT IN (t.lifecycle_id, cur.lifecycle_id)
                         AND mid.loaded_at > t.loaded_at
                         AND (t.lifecycle_id = cur.lifecycle_id OR mid.loaded_at < cur.loaded_at)
                     )
                     AND NOT EXISTS (
                       SELECT 1 FROM usage_logs u
                       WHERE u.vm_id = t.slot_id AND u.created_at >= t.loaded_at
                         AND (t.lifecycle_id = cur.lifecycle_id OR u.created_at < cur.loaded_at)
                         AND COALESCE(NULLIF(u.usage_account_id, ''), 'openai:' || NULLIF(
                           COALESCE(NULLIF(u.final_account_id, ''), u.account_id), u.vm_id)) <> $2
                     )
                   ORDER BY t.loaded_at DESC, t.created_at DESC LIMIT 1
                 )
                 UPDATE credential_lifecycles AS t SET credential_key = $2, email = $3
                 WHERE t.lifecycle_id = (SELECT lifecycle_id FROM candidate)",
                &[&slot_id, &key, &email],
            )
            .await?;
        if updated > 0
            && let Some(row) = c
                .query_opt(
                    "SELECT lifecycle_id FROM credential_lifecycles WHERE slot_id = $1 AND status = 'active' \
                     ORDER BY loaded_at DESC, created_at DESC LIMIT 1",
                    &[&slot_id],
                )
                .await?
        {
            self.store
                .caches()
                .lifecycle_recovery
                .remove(&row.get::<_, String>("lifecycle_id"));
        }
        Ok(updated)
    }

    /// Inside the flush: a lifecycle written for the first time closes whatever is still active on
    /// its slot, e.g. a row the gateway auto-opened between the import and this flush.
    async fn end_superseded_on(
        c: &impl tokio_postgres::GenericClient,
        recs: &[Lifecycle],
        now: &str,
    ) -> Result<()> {
        let fresh: Vec<&Lifecycle> = recs.iter().filter(|l| l.status == "active").collect();
        if fresh.is_empty() {
            return Ok(());
        }
        let ids: Vec<&str> = fresh.iter().map(|l| l.lifecycle_id.as_str()).collect();
        let slots: Vec<&str> = fresh.iter().map(|l| l.slot_id.as_str()).collect();
        c.execute(
            "UPDATE credential_lifecycles AS t SET status = 'swapped', last_state = 'swapped', ended_at = $3, \
             end_reason = 'account_swapped', active_since = NULL, updated_at = $3 \
             FROM UNNEST($1::text[], $2::text[]) AS n(lifecycle_id, slot_id) \
             WHERE t.slot_id = n.slot_id AND t.status = 'active' AND t.lifecycle_id <> n.lifecycle_id \
             AND NOT EXISTS (SELECT 1 FROM credential_lifecycles e WHERE e.lifecycle_id = n.lifecycle_id)",
            &[&ids, &slots, &now],
        )
        .await?;
        Ok(())
    }

    /// `listActiveCredentialLifecyclesPgAsync({ provider })`.
    pub async fn list_active(&self, provider: Option<&str>) -> Result<Vec<Lifecycle>> {
        match normalize_provider(provider.map(|p| Value::String(p.into())).as_ref()) {
            Some(p) => {
                self.lifecycles(
                    &format!(
                        "SELECT {SELECT_COLS} FROM credential_lifecycles WHERE status = 'active' AND provider = $1 \
                         ORDER BY loaded_at DESC, created_at DESC"
                    ),
                    &[&p],
                )
                .await
            }
            None => {
                self.lifecycles(
                    &format!(
                        "SELECT {SELECT_COLS} FROM credential_lifecycles WHERE status = 'active' ORDER BY loaded_at DESC, created_at DESC"
                    ),
                    &[],
                )
                .await
            }
        }
    }

    /// `listActiveCredentialLifecyclesBySlotsPgAsync(slotIds)`: latest active lifecycle per slot.
    pub async fn list_active_by_slots(
        &self,
        slot_ids: &[String],
    ) -> Result<BTreeMap<String, Lifecycle>> {
        let mut ids: Vec<String> = Vec::new();
        for s in slot_ids {
            if let Some(c) = clean(Some(&Value::String(s.clone()))) {
                if !ids.contains(&c) {
                    ids.push(c);
                }
            }
        }
        let mut out = BTreeMap::new();
        if ids.is_empty() {
            return Ok(out);
        }
        for l in self
            .lifecycles(
                &format!(
                    "SELECT DISTINCT ON (slot_id) {SELECT_COLS} FROM credential_lifecycles WHERE slot_id = ANY($1::text[]) \
                     AND status = 'active' ORDER BY slot_id ASC, loaded_at DESC, created_at DESC"
                ),
                &[&ids],
            )
            .await?
        {
            out.entry(l.slot_id.clone()).or_insert(l);
        }
        if let Err(error) = self.recover_overlapping_codex_usage(&mut out).await {
            // Losing the base lifecycle here can make callers fall back to a shared archive.
            // Keep its identity and counters if optional recovery is unavailable.
            tracing::warn!(%error, "[lifecycle] overlapping Codex usage recovery failed");
        }
        Ok(out)
    }

    /// Slots that went to another tenant (account unchanged) → when that last happened. The
    /// account's archived totals then include the previous tenant's spend. Read from the events:
    /// they cover a change while no lifecycle was active, and outlive re-imports.
    pub async fn owner_changes_by_slot(
        &self,
        slot_ids: &[String],
    ) -> Result<BTreeMap<String, String>> {
        let c = self.store.db().heavy().await?;
        Ok(c.query(
            "SELECT slot_id, MAX(created_at) AS at FROM credential_lifecycle_events \
             WHERE event_type = 'owner_changed' AND slot_id = ANY($1::text[]) GROUP BY slot_id",
            &[&slot_ids],
        )
        .await?
        .iter()
        .map(|r| (r.get("slot_id"), r.get("at")))
        .collect())
    }

    /// Until imported rows were flushed as they happened, traffic after an import kept counting
    /// on the slot's previous row, so the imported one can read $0.
    /// Rows of the same member carry over. Otherwise recover a *retained-log lower bound*, never
    /// an organization/slot lifetime total: another member of a Business organization or a
    /// previous credential must not leak in.
    /// This is a read projection; neither lifecycle nor billing records are rewritten.
    /// Each lifecycle's result (including "nothing to recover") is cached: the slot list polls
    /// every 5 seconds.
    async fn recover_overlapping_codex_usage(
        &self,
        active: &mut BTreeMap<String, Lifecycle>,
    ) -> Result<()> {
        let cache = &self.store.caches().lifecycle_recovery;
        let mut known: BTreeMap<String, Recovered> = BTreeMap::new();
        let mut stale: Vec<String> = Vec::new();
        for l in active
            .values()
            .filter(|l| matches!(l.provider.as_str(), "openai" | "anthropic"))
        {
            match cache.get(&l.lifecycle_id) {
                Some(r) => {
                    known.insert(l.lifecycle_id.clone(), r);
                }
                None => stale.push(l.lifecycle_id.clone()),
            }
        }
        if !stale.is_empty() {
            let mut carried = self.sum_same_member_rows(&stale).await?;
            let mut logs = self.scan_misattributed_logs(&stale).await?;
            for id in stale {
                let r = Recovered {
                    carried: carried.remove(&id),
                    logs: logs.remove(&id),
                };
                cache.put(&id, &r);
                known.insert(id, r);
            }
        }
        for l in active.values_mut() {
            let Some(r) = known.get(&l.lifecycle_id) else {
                continue;
            };
            if let Some(sum) = &r.carried {
                sum.add_to(l);
            }
            if let Some(sum) = &r.logs {
                sum.raise(l);
            }
        }
        Ok(())
    }

    /// Per lifecycle id: all earlier durable rows of the same member (account key, email and owner),
    /// unless a proven member or tenant transition separates them. An unnamed automatic row has no
    /// identity and is isolated by itself without cutting off an earlier proven row.
    async fn sum_same_member_rows(&self, ids: &[String]) -> Result<BTreeMap<String, UsageSum>> {
        let c = self.store.db().heavy().await?;
        let rows = c
            .query(
                "SELECT cur.lifecycle_id, SUM(old.requests)::bigint AS requests,
                SUM(old.success_requests)::bigint AS success_requests,
                SUM(old.error_requests)::bigint AS error_requests,
                SUM(old.billed_requests)::bigint AS billed_requests,
                SUM(old.unbilled_requests)::bigint AS unbilled_requests,
                SUM(old.image_billed_requests)::bigint AS image_billed_requests,
                SUM(old.input_tokens)::bigint AS input_tokens,
                SUM(old.output_tokens)::bigint AS output_tokens,
                SUM(old.cache_read_tokens)::bigint AS cache_read_tokens,
                SUM(old.cache_creation_tokens)::bigint AS cache_creation_tokens,
                SUM(old.total_cost) AS total_cost, SUM(old.actual_cost) AS actual_cost,
                SUM(old.duration_ms_sum)::bigint AS duration_ms_sum,
                SUM(old.ttft_ms_sum)::bigint AS ttft_ms_sum, SUM(old.ttft_count)::bigint AS ttft_count,
                MIN(old.first_used_at) AS first_used_at, MAX(old.last_used_at) AS last_used_at,
                MIN(old.first_billed_at) AS first_billed_at, MAX(old.last_billed_at) AS last_billed_at
             FROM credential_lifecycles cur
             JOIN credential_lifecycles old ON old.slot_id = cur.slot_id AND old.provider = cur.provider
                AND old.lifecycle_id <> cur.lifecycle_id AND old.loaded_at <= cur.loaded_at
                AND old.credential_key = cur.credential_key
                AND NULLIF(BTRIM(cur.email), '') IS NOT NULL
                AND (
                    lower(old.email) = lower(cur.email)
                    OR (cur.provider = 'anthropic' AND NULLIF(BTRIM(old.email), '') IS NULL)
                )
                AND old.owner_user_id IS NOT DISTINCT FROM cur.owner_user_id
             WHERE cur.lifecycle_id = ANY($1::text[]) AND cur.status = 'active'
                AND NOT EXISTS (SELECT 1 FROM credential_lifecycles mid WHERE mid.slot_id = cur.slot_id
                    AND mid.lifecycle_id NOT IN (cur.lifecycle_id, old.lifecycle_id)
                    AND mid.loaded_at > old.loaded_at AND mid.loaded_at < cur.loaded_at
                    AND NOT (
                        mid.load_source = 'traffic_auto_open'
                        AND NULLIF(BTRIM(mid.email), '') IS NULL
                    )
                    AND (mid.credential_key IS DISTINCT FROM cur.credential_key
                        OR (
                            NULLIF(BTRIM(mid.email), '') IS NOT NULL
                            AND lower(mid.email) IS DISTINCT FROM lower(cur.email)
                        )
                        OR mid.owner_user_id IS DISTINCT FROM cur.owner_user_id))
             GROUP BY cur.lifecycle_id",
                &[&ids],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|r| (r.get("lifecycle_id"), UsageSum::decode(r)))
            .collect())
    }

    /// Per lifecycle id: the retained requests its own account and owner made on its slot since it
    /// was loaded, for lifecycles whose slot kept counting on another row after that. A swap leaves
    /// up to one flush period on the old row; that alone is not worth a log scan per minute. A row
    /// that ended with a change of tenant rightly keeps the requests that were still running.
    async fn scan_misattributed_logs(&self, ids: &[String]) -> Result<BTreeMap<String, UsageSum>> {
        let c = self.store.db().heavy().await?;
        let rows = c.query(
            "WITH candidates AS MATERIALIZED (
             SELECT current.* FROM credential_lifecycles current
             WHERE current.lifecycle_id = ANY($1::text[]) AND current.status = 'active'
                AND EXISTS (SELECT 1 FROM credential_lifecycles old
                    WHERE old.slot_id = current.slot_id AND old.provider = current.provider
                        AND old.lifecycle_id <> current.lifecycle_id
                        AND old.end_reason IS DISTINCT FROM 'owner_changed'
                        AND old.last_used_at::timestamptz >= current.loaded_at::timestamptz + interval '1 minute'
                        AND (old.total_cost > 0 OR old.input_tokens > 0 OR old.output_tokens > 0
                            OR old.cache_read_tokens > 0 OR old.cache_creation_tokens > 0))
             )
             SELECT current.lifecycle_id,
                COUNT(*)::bigint AS requests,
                COUNT(*) FILTER (WHERE u.status >= 200 AND u.status < 300
                    AND COALESCE(BTRIM(u.error_code), '') = '')::bigint AS success_requests,
                COUNT(*) FILTER (WHERE NOT (COALESCE(u.status, 0) >= 200 AND COALESCE(u.status, 0) < 300
                    AND COALESCE(BTRIM(u.error_code), '') = ''))::bigint AS error_requests,
                COUNT(*) FILTER (WHERE (COALESCE(u.status, 0) >= 200 AND COALESCE(u.status, 0) < 300
                    AND COALESCE(BTRIM(u.error_code), '') = '')
                    OR COALESCE(u.actual_cost, 0) > 0 OR COALESCE(u.total_cost, 0) > 0
                    OR COALESCE(u.input_tokens, 0) > 0 OR COALESCE(u.output_tokens, 0) > 0
                    OR COALESCE(u.cache_read_tokens, 0) > 0 OR COALESCE(u.cache_creation_tokens, 0) > 0)::bigint AS billed_requests,
                COUNT(*) FILTER (WHERE NOT ((COALESCE(u.status, 0) >= 200 AND COALESCE(u.status, 0) < 300
                    AND COALESCE(BTRIM(u.error_code), '') = '')
                    OR COALESCE(u.actual_cost, 0) > 0 OR COALESCE(u.total_cost, 0) > 0
                    OR COALESCE(u.input_tokens, 0) > 0 OR COALESCE(u.output_tokens, 0) > 0
                    OR COALESCE(u.cache_read_tokens, 0) > 0 OR COALESCE(u.cache_creation_tokens, 0) > 0))::bigint AS unbilled_requests,
                0::bigint AS image_billed_requests,
                COALESCE(SUM(u.input_tokens), 0)::bigint AS input_tokens,
                COALESCE(SUM(u.output_tokens), 0)::bigint AS output_tokens,
                COALESCE(SUM(u.cache_read_tokens), 0)::bigint AS cache_read_tokens,
                COALESCE(SUM(u.cache_creation_tokens), 0)::bigint AS cache_creation_tokens,
                COALESCE(SUM(u.total_cost), 0)::float8 AS total_cost,
                COALESCE(SUM(u.actual_cost), 0)::float8 AS actual_cost,
                COALESCE(SUM(u.duration_ms), 0)::bigint AS duration_ms_sum,
                COALESCE(SUM(u.first_token_ms) FILTER (WHERE u.first_token_ms > 0), 0)::bigint AS ttft_ms_sum,
                COUNT(*) FILTER (WHERE u.first_token_ms > 0)::bigint AS ttft_count,
                MIN(u.created_at) AS first_used_at, MAX(u.created_at) AS last_used_at,
                MIN(u.created_at) FILTER (WHERE (COALESCE(u.status, 0) >= 200 AND COALESCE(u.status, 0) < 300
                    AND COALESCE(BTRIM(u.error_code), '') = '')
                    OR COALESCE(u.actual_cost, 0) > 0 OR COALESCE(u.total_cost, 0) > 0
                    OR COALESCE(u.input_tokens, 0) > 0 OR COALESCE(u.output_tokens, 0) > 0
                    OR COALESCE(u.cache_read_tokens, 0) > 0 OR COALESCE(u.cache_creation_tokens, 0) > 0) AS first_billed_at,
                MAX(u.created_at) FILTER (WHERE (COALESCE(u.status, 0) >= 200 AND COALESCE(u.status, 0) < 300
                    AND COALESCE(BTRIM(u.error_code), '') = '')
                    OR COALESCE(u.actual_cost, 0) > 0 OR COALESCE(u.total_cost, 0) > 0
                    OR COALESCE(u.input_tokens, 0) > 0 OR COALESCE(u.output_tokens, 0) > 0
                    OR COALESCE(u.cache_read_tokens, 0) > 0 OR COALESCE(u.cache_creation_tokens, 0) > 0) AS last_billed_at
             FROM candidates current
             JOIN usage_logs u ON u.vm_id = current.slot_id
                AND u.created_at >= current.loaded_at
                AND (current.ended_at IS NULL OR u.created_at < current.ended_at)
                AND u.vm_owner_user_id IS NOT DISTINCT FROM current.owner_user_id
                AND (
                    CASE current.provider
                        WHEN 'openai' THEN COALESCE(
                            NULLIF(u.usage_account_id, ''),
                            'openai:' || COALESCE(NULLIF(u.final_account_id, ''), u.account_id)
                        )
                        WHEN 'anthropic' THEN CASE
                            WHEN COALESCE(NULLIF(u.usage_account_id, ''), NULLIF(u.final_account_id, ''), u.account_id)
                                LIKE 'claude:%'
                            THEN COALESCE(NULLIF(u.usage_account_id, ''), NULLIF(u.final_account_id, ''), u.account_id)
                            ELSE 'claude:' || COALESCE(NULLIF(u.usage_account_id, ''), NULLIF(u.final_account_id, ''), u.account_id)
                        END
                        ELSE COALESCE(NULLIF(u.usage_account_id, ''), u.final_account_id, u.account_id)
                    END
                ) = current.credential_key
             GROUP BY current.lifecycle_id",
            &[&ids],
        ).await?;
        Ok(rows
            .iter()
            .map(|r| (r.get("lifecycle_id"), UsageSum::decode(r)))
            .collect())
    }

    /// Solidify overlapping Codex usage from `usage_logs` into `credential_lifecycles` before
    /// `usage_logs` rows older than `cutoff` are pruned. Uses strictly monotonic `GREATEST`/`LEAST`
    /// bounds so durable counters never decrease and repeated runs stay idempotent.
    pub async fn persist_misattributed_codex_before_prune(
        c: &impl tokio_postgres::GenericClient,
        cutoff: &str,
    ) -> Result<u64> {
        let n = c
            .execute(
                "WITH candidates AS MATERIALIZED (
                 SELECT current.* FROM credential_lifecycles current
                 WHERE current.status = 'active'
                    AND current.loaded_at < $1
                    AND EXISTS (SELECT 1 FROM credential_lifecycles old
                        WHERE old.slot_id = current.slot_id AND old.provider = current.provider
                            AND old.lifecycle_id <> current.lifecycle_id
                            AND old.end_reason IS DISTINCT FROM 'owner_changed'
                            AND old.last_used_at::timestamptz >= current.loaded_at::timestamptz + interval '1 minute'
                            AND (old.total_cost > 0 OR old.input_tokens > 0 OR old.output_tokens > 0
                                OR old.cache_read_tokens > 0 OR old.cache_creation_tokens > 0))
                 ),
                 agg AS (
                 SELECT current.lifecycle_id,
                    COUNT(*)::bigint AS requests,
                    COUNT(*) FILTER (WHERE u.status >= 200 AND u.status < 300
                        AND COALESCE(BTRIM(u.error_code), '') = '')::bigint AS success_requests,
                    COUNT(*) FILTER (WHERE NOT (COALESCE(u.status, 0) >= 200 AND COALESCE(u.status, 0) < 300
                        AND COALESCE(BTRIM(u.error_code), '') = ''))::bigint AS error_requests,
                    COUNT(*) FILTER (WHERE (COALESCE(u.status, 0) >= 200 AND COALESCE(u.status, 0) < 300
                        AND COALESCE(BTRIM(u.error_code), '') = '')
                        OR COALESCE(u.actual_cost, 0) > 0 OR COALESCE(u.total_cost, 0) > 0
                        OR COALESCE(u.input_tokens, 0) > 0 OR COALESCE(u.output_tokens, 0) > 0
                        OR COALESCE(u.cache_read_tokens, 0) > 0 OR COALESCE(u.cache_creation_tokens, 0) > 0)::bigint AS billed_requests,
                    COUNT(*) FILTER (WHERE NOT ((COALESCE(u.status, 0) >= 200 AND COALESCE(u.status, 0) < 300
                        AND COALESCE(BTRIM(u.error_code), '') = '')
                        OR COALESCE(u.actual_cost, 0) > 0 OR COALESCE(u.total_cost, 0) > 0
                        OR COALESCE(u.input_tokens, 0) > 0 OR COALESCE(u.output_tokens, 0) > 0
                        OR COALESCE(u.cache_read_tokens, 0) > 0 OR COALESCE(u.cache_creation_tokens, 0) > 0))::bigint AS unbilled_requests,
                    COALESCE(SUM(u.input_tokens), 0)::bigint AS input_tokens,
                    COALESCE(SUM(u.output_tokens), 0)::bigint AS output_tokens,
                    COALESCE(SUM(u.cache_read_tokens), 0)::bigint AS cache_read_tokens,
                    COALESCE(SUM(u.cache_creation_tokens), 0)::bigint AS cache_creation_tokens,
                    COALESCE(SUM(u.total_cost), 0)::float8 AS total_cost,
                    COALESCE(SUM(u.actual_cost), 0)::float8 AS actual_cost,
                    COALESCE(SUM(u.duration_ms), 0)::bigint AS duration_ms_sum,
                    COALESCE(SUM(u.first_token_ms) FILTER (WHERE u.first_token_ms > 0), 0)::bigint AS ttft_ms_sum,
                    COUNT(*) FILTER (WHERE u.first_token_ms > 0)::bigint AS ttft_count,
                    MIN(u.created_at) AS first_used_at,
                    MAX(u.created_at) AS last_used_at,
                    MIN(u.created_at) FILTER (WHERE (COALESCE(u.status, 0) >= 200 AND COALESCE(u.status, 0) < 300
                        AND COALESCE(BTRIM(u.error_code), '') = '')
                        OR COALESCE(u.actual_cost, 0) > 0 OR COALESCE(u.total_cost, 0) > 0
                        OR COALESCE(u.input_tokens, 0) > 0 OR COALESCE(u.output_tokens, 0) > 0
                        OR COALESCE(u.cache_read_tokens, 0) > 0 OR COALESCE(u.cache_creation_tokens, 0) > 0) AS first_billed_at,
                    MAX(u.created_at) FILTER (WHERE (COALESCE(u.status, 0) >= 200 AND COALESCE(u.status, 0) < 300
                        AND COALESCE(BTRIM(u.error_code), '') = '')
                        OR COALESCE(u.actual_cost, 0) > 0 OR COALESCE(u.total_cost, 0) > 0
                        OR COALESCE(u.input_tokens, 0) > 0 OR COALESCE(u.output_tokens, 0) > 0
                        OR COALESCE(u.cache_read_tokens, 0) > 0 OR COALESCE(u.cache_creation_tokens, 0) > 0) AS last_billed_at
                 FROM candidates current
                 JOIN usage_logs u ON u.vm_id = current.slot_id
                    AND u.created_at >= current.loaded_at
                    AND (current.ended_at IS NULL OR u.created_at < current.ended_at)
                    AND u.vm_owner_user_id IS NOT DISTINCT FROM current.owner_user_id
                    AND COALESCE(NULLIF(u.usage_account_id, ''),
                        'openai:' || COALESCE(NULLIF(u.final_account_id, ''), u.account_id)) = current.credential_key
                 GROUP BY current.lifecycle_id
                 )
                 UPDATE credential_lifecycles AS t SET
                    success_requests = GREATEST(t.success_requests, a.success_requests),
                    error_requests = GREATEST(t.error_requests, a.error_requests),
                    billed_requests = GREATEST(t.billed_requests, a.billed_requests),
                    unbilled_requests = GREATEST(t.unbilled_requests, a.unbilled_requests),
                    requests = GREATEST(t.requests, a.requests, GREATEST(t.success_requests, a.success_requests) + GREATEST(t.error_requests, a.error_requests)),
                    input_tokens = GREATEST(t.input_tokens, a.input_tokens),
                    output_tokens = GREATEST(t.output_tokens, a.output_tokens),
                    cache_read_tokens = GREATEST(t.cache_read_tokens, a.cache_read_tokens),
                    cache_creation_tokens = GREATEST(t.cache_creation_tokens, a.cache_creation_tokens),
                    total_cost = GREATEST(t.total_cost, a.total_cost),
                    actual_cost = GREATEST(t.actual_cost, a.actual_cost),
                    duration_ms_sum = GREATEST(t.duration_ms_sum, a.duration_ms_sum),
                    ttft_ms_sum = GREATEST(t.ttft_ms_sum, a.ttft_ms_sum),
                    ttft_count = GREATEST(t.ttft_count, a.ttft_count),
                    first_used_at = CASE WHEN a.first_used_at IS NULL THEN t.first_used_at WHEN t.first_used_at IS NULL OR a.first_used_at < t.first_used_at THEN a.first_used_at ELSE t.first_used_at END,
                    last_used_at = CASE WHEN a.last_used_at IS NULL THEN t.last_used_at WHEN t.last_used_at IS NULL OR a.last_used_at > t.last_used_at THEN a.last_used_at ELSE t.last_used_at END,
                    first_billed_at = CASE WHEN a.first_billed_at IS NULL THEN t.first_billed_at WHEN t.first_billed_at IS NULL OR a.first_billed_at < t.first_billed_at THEN a.first_billed_at ELSE t.first_billed_at END,
                    last_billed_at = CASE WHEN a.last_billed_at IS NULL THEN t.last_billed_at WHEN t.last_billed_at IS NULL OR a.last_billed_at > t.last_billed_at THEN a.last_billed_at ELSE t.last_billed_at END
                 FROM agg a
                 WHERE t.lifecycle_id = a.lifecycle_id",
                &[&cutoff],
            )
            .await?;
        Ok(n)
    }

    /// `listSlotCredentialLifecyclesPgAsync(slotId, { includeActive, limit, offset })`.
    pub async fn list_by_slot(
        &self,
        slot_id: &str,
        include_active: bool,
        limit: Option<f64>,
        offset: Option<f64>,
    ) -> Result<Vec<Lifecycle>> {
        if slot_id.is_empty() {
            return Ok(Vec::new());
        }
        let lim = clamp_limit(limit.map(Value::from).as_ref(), 50, 500);
        let off = clamp_offset(offset.map(Value::from).as_ref());
        let filter = if include_active {
            ""
        } else {
            " AND status <> 'active'"
        };
        self.lifecycles(
            &format!(
                "SELECT {SELECT_COLS} FROM credential_lifecycles WHERE slot_id = $1{filter} \
                 ORDER BY loaded_at DESC, created_at DESC LIMIT $2 OFFSET $3"
            ),
            &[&slot_id, &lim, &off],
        )
        .await
    }

    /// `aggregateCredentialKeyPgAsync(credentialKey)`.
    pub async fn aggregate_by_credential_key(&self, key: &str) -> Result<Option<Value>> {
        if key.is_empty() {
            return Ok(None);
        }
        let c = self.store.db().heavy().await?;
        let row = c
            .query_one(
                &format!(
                    "SELECT {AGGREGATE_COLS} FROM credential_lifecycles WHERE credential_key = $1"
                ),
                &[&key],
            )
            .await?;
        let m = super::row_json(&row);
        if non_neg_int(m.get("lifecycles_count")) == 0 {
            return Ok(None);
        }
        let n = |k: &str| non_neg_int(m.get(k));
        let (it, ot, cr, cc) = (
            n("input_tokens"),
            n("output_tokens"),
            n("cache_read_tokens"),
            n("cache_creation_tokens"),
        );
        let (req, dur, ttft, ttftc) = (
            n("requests"),
            n("duration_ms_sum"),
            n("ttft_ms_sum"),
            n("ttft_count"),
        );
        let mut o = Map::new();
        o.insert("credential_key".into(), Value::String(key.into()));
        o.insert(
            "lifecycles_count".into(),
            Value::from(n("lifecycles_count")),
        );
        for k in [
            "first_loaded_at",
            "last_loaded_at",
            "first_used_at",
            "last_used_at",
            "first_billed_at",
            "last_billed_at",
        ] {
            o.insert(
                k.into(),
                clean(m.get(k)).map(Value::String).unwrap_or(Value::Null),
            );
        }
        for k in ["active_ms", "refresh_count", "refresh_fail_count"] {
            o.insert(k.into(), Value::from(n(k)));
        }
        o.insert("requests".into(), Value::from(req));
        o.insert("billed_requests".into(), Value::from(n("billed_requests")));
        o.insert(
            "unbilled_requests".into(),
            Value::from(n("unbilled_requests")),
        );
        o.insert(
            "image_billed_requests".into(),
            Value::from(n("image_billed_requests")),
        );
        for k in &COUNTERS[1..9] {
            o.insert((*k).into(), Value::from(n(k)));
        }
        o.insert("input_tokens".into(), Value::from(it));
        o.insert("output_tokens".into(), Value::from(ot));
        o.insert("cache_read_tokens".into(), Value::from(cr));
        o.insert("cache_creation_tokens".into(), Value::from(cc));
        o.insert("total_tokens".into(), Value::from(it + ot + cr + cc));
        for k in ["total_cost", "actual_cost"] {
            o.insert(
                k.into(),
                crate::jscompat_local::number_value(non_neg_num(m.get(k))),
            );
        }
        o.insert("duration_ms_sum".into(), Value::from(dur));
        o.insert("ttft_ms_sum".into(), Value::from(ttft));
        o.insert("ttft_count".into(), Value::from(ttftc));
        let avg = |a: i64, b: i64| {
            if b > 0 {
                math_round(a as f64 / b as f64) as i64
            } else {
                0
            }
        };
        o.insert("avg_duration_ms".into(), Value::from(avg(dur, req)));
        o.insert("avg_ttft_ms".into(), Value::from(avg(ttft, ttftc)));
        Ok(Some(Value::Object(o)))
    }

    /// `listCredentialLifecyclesPgAsync(filters)` → `{ items, total }`.
    pub async fn list(
        &self,
        f: &Map<String, Value>,
        scope: &LifecycleScope,
    ) -> Result<(Vec<Lifecycle>, i64)> {
        let (where_sql, mut ph) = lifecycle_where(f, scope, false);
        let c = self.store.db().heavy().await?;
        let total: i64 = c
            .query_one(
                &format!("SELECT COUNT(*) AS c FROM credential_lifecycles{where_sql}"),
                &ph.refs(),
            )
            .await?
            .get(0);
        let lim = ph.add(clamp_limit(f.get("limit"), 100, 500));
        let off = ph.add(clamp_offset(f.get("offset")));
        let items = c
            .query(
                &format!(
                    "SELECT {SELECT_COLS} FROM credential_lifecycles{where_sql} {} LIMIT {lim} OFFSET {off}",
                    order_by(f.get("sort"))
                ),
                &ph.refs(),
            )
            .await?
            .iter()
            .filter_map(Lifecycle::decode)
            .collect();
        Ok((items, total))
    }

    /// `summarizeCredentialLifecyclesPgAsync(filters)` (`reduceSummaryRows`).
    pub async fn summarize(&self, f: &Map<String, Value>, scope: &LifecycleScope) -> Result<Value> {
        let (where_sql, ph) = lifecycle_where(f, scope, true);
        let c = self.store.db().heavy().await?;
        let groups = c
            .query(
                &format!("SELECT {SUMMARY_COLS} FROM credential_lifecycles{where_sql} GROUP BY provider, status"),
                &ph.refs(),
            )
            .await?;
        let distinct: i64 = c
            .query_one(
                &format!("SELECT COUNT(DISTINCT credential_key) AS distinct_accounts FROM credential_lifecycles{where_sql}"),
                &ph.refs(),
            )
            .await?
            .get(0);
        let mut s = empty_summary();
        s["distinct_accounts"] = Value::from(distinct.max(0));
        for r in &groups {
            let m = super::row_json(r);
            let cnt = non_neg_int(m.get("cnt"));
            let st = clean(m.get("status"))
                .map(|s| s.to_lowercase())
                .unwrap_or_else(|| "active".into());
            let prov = normalize_provider(m.get("provider")).unwrap_or_else(|| "anthropic".into());
            add_int(&mut s, &["total_imported"], cnt);
            add_int(&mut s, &["by_status", &st], cnt);
            let dead = st == "revoked" || st == "banned";
            if dead {
                add_int(&mut s, &["dead_total"], cnt);
            }
            if s["by_provider"].get(&prov).is_none() {
                s["by_provider"][&prov] = empty_provider_bucket();
            }
            add_int(&mut s, &["by_provider", &prov, "total"], cnt);
            if dead {
                add_int(&mut s, &["by_provider", &prov, "dead"], cnt);
            } else if s["by_provider"][&prov].get(&st).is_some() {
                add_int(&mut s, &["by_provider", &prov, &st], cnt);
            }
            let n = |k: &str| non_neg_int(m.get(k));
            let (it, ot, cr, cc) = (
                n("input_tokens"),
                n("output_tokens"),
                n("cache_read_tokens"),
                n("cache_creation_tokens"),
            );
            for k in [
                "requests",
                "success_requests",
                "error_requests",
                "billed_requests",
                "unbilled_requests",
                "image_billed_requests",
            ] {
                add_int(&mut s, &["totals", k], n(k));
            }
            add_int(&mut s, &["totals", "input_tokens"], it);
            add_int(&mut s, &["totals", "output_tokens"], ot);
            add_int(&mut s, &["totals", "cache_read_tokens"], cr);
            add_int(&mut s, &["totals", "cache_creation_tokens"], cc);
            add_int(&mut s, &["totals", "total_tokens"], it + ot + cr + cc);
            add_num(&mut s, "total_cost", non_neg_num(m.get("total_cost")));
            add_num(&mut s, "actual_cost", non_neg_num(m.get("actual_cost")));
            add_int(&mut s, &["totals", "active_ms"], n("active_ms"));
        }
        Ok(s)
    }

    /// `queryCredentialLifecycleEventsPgAsync(filters)` → `(items, total, by_event_type)`.
    pub async fn query_events(
        &self,
        f: &Map<String, Value>,
        scope: &LifecycleScope,
    ) -> Result<(Vec<LifecycleEvent>, i64, Map<String, Value>)> {
        let (where_sql, mut ph) = events_where(f, scope, false);
        let (type_where, type_ph) = events_where(f, scope, true);
        let c = self.store.db().heavy().await?;
        let total: i64 = c
            .query_one(
                &format!("SELECT COUNT(*) AS c FROM credential_lifecycle_events{where_sql}"),
                &ph.refs(),
            )
            .await?
            .get(0);
        let lim = ph.add(clamp_limit(f.get("limit"), 50, 500));
        let off = ph.add(clamp_offset(f.get("offset")));
        let items = c
            .query(
                &format!(
                    "SELECT {EVENT_SELECT_COLS} FROM credential_lifecycle_events{where_sql} \
                     ORDER BY created_at DESC, event_id DESC LIMIT {lim} OFFSET {off}"
                ),
                &ph.refs(),
            )
            .await?
            .iter()
            .filter_map(LifecycleEvent::decode)
            .collect();
        let mut by_type = Map::new();
        for r in c
            .query(
                &format!("SELECT event_type, COUNT(*) AS cnt FROM credential_lifecycle_events{type_where} GROUP BY event_type"),
                &type_ph.refs(),
            )
            .await?
        {
            if let Some(t) = clean(Some(&Value::String(r.get(0)))).map(|s| s.to_lowercase()) {
                by_type.insert(t, Value::from(r.get::<_, i64>(1).max(0)));
            }
        }
        Ok((items, total, by_type))
    }

    async fn upsert_structural_on(
        c: &impl tokio_postgres::GenericClient,
        recs: &[Lifecycle],
    ) -> Result<usize> {
        let mut by_id: Vec<&Lifecycle> = Vec::new();
        for r in recs {
            match by_id.iter_mut().find(|x| x.lifecycle_id == r.lifecycle_id) {
                Some(slot) => *slot = r,
                None => by_id.push(r),
            }
        }
        if by_id.is_empty() {
            return Ok(0);
        }
        let t = |f: &dyn Fn(&Lifecycle) -> Option<String>| {
            by_id.iter().map(|l| f(l)).collect::<Vec<_>>()
        };
        let i = |f: &dyn Fn(&Lifecycle) -> i64| by_id.iter().map(|l| f(l)).collect::<Vec<_>>();
        let d = |f: &dyn Fn(&Lifecycle) -> f64| by_id.iter().map(|l| f(l)).collect::<Vec<_>>();
        let cols_t1 = [
            t(&|l| Some(l.lifecycle_id.clone())),
            t(&|l| Some(l.credential_key.clone())),
            t(&|l| Some(l.provider.clone())),
            t(&|l| Some(l.auth_method.clone())),
            t(&|l| Some(l.slot_id.clone())),
            t(&|l| l.slot_code.clone()),
            t(&|l| l.external_account_id.clone()),
            t(&|l| l.email.clone()),
            t(&|l| Some(l.status.clone())),
            t(&|l| Some(l.loaded_at.clone())),
            t(&|l| l.first_used_at.clone()),
            t(&|l| l.last_used_at.clone()),
            t(&|l| l.ended_at.clone()),
            t(&|l| l.end_reason.clone()),
            t(&|l| l.active_since.clone()),
        ];
        let active_ms = i(&|l| l.active_ms);
        let last_state = t(&|l| l.last_state.clone());
        let rc = i(&|l| l.refresh_count);
        let rfc = i(&|l| l.refresh_fail_count);
        let lra = t(&|l| l.last_refreshed_at.clone());
        let counters: Vec<Vec<i64>> = COUNTERS.iter().map(|k| i(&|l| l.counter(k))).collect();
        let tc = d(&|l| l.total_cost);
        let ac = d(&|l| l.actual_cost);
        let dur = i(&|l| l.duration_ms_sum);
        let tt = i(&|l| l.ttft_ms_sum);
        let ttc = i(&|l| l.ttft_count);
        let tail = [
            t(&|l| Some(l.created_at.clone())),
            t(&|l| Some(l.updated_at.clone())),
            t(&|l| l.owner_user_id.clone()),
            t(&|l| l.load_source.clone()),
            t(&|l| l.end_detail.clone()),
            t(&|l| l.actor.clone()),
            t(&|l| l.last_reason.clone()),
            t(&|l| l.last_detail.clone()),
        ];
        let mut p: Vec<&(dyn ToSql + Sync)> = Vec::with_capacity(46);
        for c in &cols_t1 {
            p.push(c);
        }
        p.push(&active_ms);
        p.push(&last_state);
        p.push(&rc);
        p.push(&rfc);
        p.push(&lra);
        for c in &counters {
            p.push(c);
        }
        p.push(&tc);
        p.push(&ac);
        p.push(&dur);
        p.push(&tt);
        p.push(&ttc);
        for c in &tail {
            p.push(c);
        }
        c.execute(UPSERT_STRUCTURAL_SQL, &p).await?;
        Ok(by_id.len())
    }

    async fn apply_deltas_on(
        c: &impl tokio_postgres::GenericClient,
        deltas: &[LifecycleDelta],
    ) -> Result<usize> {
        let merged = merge_deltas(deltas);
        if merged.is_empty() {
            return Ok(0);
        }
        let ids: Vec<String> = merged.iter().map(|d| d.lifecycle_id.clone()).collect();
        let am: Vec<i64> = merged.iter().map(|d| d.active_ms_delta).collect();
        let rc: Vec<i64> = merged.iter().map(|d| d.refresh_count).collect();
        let rfc: Vec<i64> = merged.iter().map(|d| d.refresh_fail_count).collect();
        let lr: Vec<Option<String>> = merged.iter().map(|d| d.last_refreshed_at.clone()).collect();
        let fu: Vec<Option<String>> = merged.iter().map(|d| d.first_used_at.clone()).collect();
        let lu: Vec<Option<String>> = merged.iter().map(|d| d.last_used_at.clone()).collect();
        let counters: Vec<Vec<i64>> = (0..13)
            .map(|j| merged.iter().map(|d| d.counters[j]).collect())
            .collect();
        let tc: Vec<f64> = merged.iter().map(|d| d.total_cost).collect();
        let ac: Vec<f64> = merged.iter().map(|d| d.actual_cost).collect();
        let dur: Vec<i64> = merged.iter().map(|d| d.duration_ms_sum).collect();
        let tt: Vec<i64> = merged.iter().map(|d| d.ttft_ms_sum).collect();
        let ttc: Vec<i64> = merged.iter().map(|d| d.ttft_count).collect();
        let up: Vec<String> = merged.iter().map(|d| d.updated_at.clone()).collect();
        let br: Vec<i64> = merged.iter().map(|d| d.billed_requests).collect();
        let ubr: Vec<i64> = merged.iter().map(|d| d.unbilled_requests).collect();
        let ibr: Vec<i64> = merged.iter().map(|d| d.image_billed_requests).collect();
        let fb: Vec<Option<String>> = merged.iter().map(|d| d.first_billed_at.clone()).collect();
        let lb: Vec<Option<String>> = merged.iter().map(|d| d.last_billed_at.clone()).collect();
        let mut p: Vec<&(dyn ToSql + Sync)> = vec![&ids, &am, &rc, &rfc, &lr, &fu, &lu];
        for c in &counters {
            p.push(c);
        }
        p.extend([
            &tc as &(dyn ToSql + Sync),
            &ac,
            &dur,
            &tt,
            &ttc,
            &up,
            &br,
            &ubr,
            &ibr,
            &fb,
            &lb,
        ]);
        c.execute(APPLY_DELTAS_SQL, &p).await?;
        Ok(merged.len())
    }

    async fn insert_events_on(
        c: &impl tokio_postgres::GenericClient,
        events: &[LifecycleEvent],
    ) -> Result<u64> {
        let list = dedupe_events(events);
        if list.is_empty() {
            return Ok(0);
        }
        let col =
            |f: &dyn Fn(&LifecycleEvent) -> Option<String>| list.iter().map(f).collect::<Vec<_>>();
        let cols = [
            col(&|e| Some(e.event_id.clone())),
            col(&|e| e.idempotency_key.clone()),
            col(&|e| e.lifecycle_id.clone()),
            col(&|e| e.credential_key.clone()),
            col(&|e| Some(e.provider.clone())),
            col(&|e| Some(e.slot_id.clone())),
            col(&|e| e.slot_code.clone()),
            col(&|e| e.email.clone()),
            col(&|e| e.owner_user_id.clone()),
            col(&|e| Some(e.event_type.clone())),
            col(&|e| e.reason.clone()),
            col(&|e| e.detail.clone()),
            col(&|e| Some(e.actor.clone())),
            col(&|e| e.meta_json.clone()),
            col(&|e| Some(e.created_at.clone())),
        ];
        let p: Vec<&(dyn ToSql + Sync)> = cols.iter().map(|c| c as &(dyn ToSql + Sync)).collect();
        Ok(c.execute(INSERT_EVENTS_SQL, &p).await?)
    }

    /// `upsertCredentialLifecyclesBatchPgAsync(records)` (structural columns only).
    pub async fn upsert_structural_batch(
        &self,
        recs: &[Map<String, Value>],
    ) -> Result<Committed<usize>> {
        let now = self.store.now_iso();
        let list: Vec<Lifecycle> = recs
            .iter()
            .filter_map(|r| Lifecycle::normalize(r, &now))
            .collect();
        let c = self.store.db().write().await?;
        let n = Self::upsert_structural_on(&**c, &list).await?;
        Ok(committed_if(n, n > 0, TABLES))
    }

    /// `applyCredentialLifecycleDeltasPgAsync(deltas)` (merged per lifecycle, additive).
    pub async fn apply_deltas(&self, deltas: &[Map<String, Value>]) -> Result<usize> {
        let now = self.store.now_iso();
        let list: Vec<LifecycleDelta> = deltas
            .iter()
            .filter_map(|d| LifecycleDelta::normalize(d, &now))
            .collect();
        let c = self.store.db().write().await?;
        Self::apply_deltas_on(&**c, &list).await
    }

    /// `insertCredentialLifecycleEventsBatchPgAsync(events)`: rows actually inserted.
    pub async fn insert_events_batch(&self, events: &[Map<String, Value>]) -> Result<u64> {
        let now = self.store.now_iso();
        let list: Vec<LifecycleEvent> = events
            .iter()
            .filter_map(|e| LifecycleEvent::normalize(e, &now))
            .collect();
        let c = self.store.db().write().await?;
        Self::insert_events_on(&**c, &list).await
    }

    /// One tracker flush (structural, deltas, events) in a single transaction.
    pub async fn flush_batch(
        &self,
        structural: &[Lifecycle],
        deltas: &[LifecycleDelta],
        events: &[LifecycleEvent],
    ) -> Result<Committed<(usize, usize, u64)>> {
        let mut conn = gateway_store::InUse::new(self.store.db().write().await?);
        let written: Result<_> = async {
            let tx = conn.transaction().await?;
            Self::end_superseded_on(&*tx, structural, &self.store.now_iso()).await?;
            let s = Self::upsert_structural_on(&*tx, structural).await?;
            let d = Self::apply_deltas_on(&*tx, deltas).await?;
            let e = Self::insert_events_on(&*tx, events).await?;
            tx.commit().await?;
            Ok((s, d, e))
        }
        .await;
        // Not reached when the job or a stop gives up on it.
        drop(conn.release());
        let (s, d, e) = written?;
        Ok(committed_if((s, d, e), s > 0, TABLES))
    }

    /// `backfillMissingOwnerUserIdsPgAsync()` → `(vms_updated, gemini_updated)`; each half is best
    /// effort like Node's `try {} catch {}`. A row from before the slot changed tenants is not the
    /// current owner's.
    pub async fn backfill_missing_owner_user_ids(&self) -> Result<(u64, u64)> {
        let c = self.store.db().write().await?;
        let vms = c
            .execute(
                "UPDATE credential_lifecycles AS c SET owner_user_id = v.owner_user_id FROM vms AS v \
                 WHERE (c.owner_user_id IS NULL OR c.owner_user_id = '') AND v.id = c.slot_id \
                 AND v.owner_user_id IS NOT NULL AND v.owner_user_id <> '' \
                 AND NOT EXISTS (SELECT 1 FROM credential_lifecycle_events e WHERE e.slot_id = c.slot_id \
                   AND e.event_type = 'owner_changed' AND e.created_at > c.loaded_at)",
                &[],
            )
            .await
            .unwrap_or(0);
        let gem = c
            .execute(
                "UPDATE credential_lifecycles AS c SET owner_user_id = g.owner_user_id FROM gemini_environment_owners AS g \
                 WHERE (c.owner_user_id IS NULL OR c.owner_user_id = '') AND c.provider = 'gemini' \
                 AND ('gemini:' || g.env_id = c.slot_id OR g.env_id = c.slot_id) \
                 AND g.owner_user_id IS NOT NULL AND g.owner_user_id <> '' \
                 AND NOT EXISTS (SELECT 1 FROM credential_lifecycle_events e WHERE e.slot_id = c.slot_id \
                   AND e.event_type = 'owner_changed' AND e.created_at > c.loaded_at)",
                &[],
            )
            .await
            .unwrap_or(0);
        Ok((vms, gem))
    }

    /// `retargetSlotId(from, to, { slotCode, nowIso })`.
    pub async fn retarget_slot_id(
        &self,
        from: &str,
        to: &str,
        slot_code: Option<&str>,
        now_iso: Option<&str>,
    ) -> Result<u64> {
        if from.is_empty() || to.is_empty() || from == to {
            return Ok(0);
        }
        let now = now_iso
            .map(str::to_string)
            .unwrap_or_else(|| self.store.now_iso());
        let c = self.store.db().write().await?;
        // Without them the slot would read as never having changed tenants under its new id.
        c.execute(
            "UPDATE credential_lifecycle_events SET slot_id = $1 WHERE slot_id = $2 AND event_type = 'owner_changed'",
            &[&to, &from],
        )
        .await?;
        Ok(match slot_code.filter(|s| !s.is_empty()) {
            Some(code) => {
                let code = clean(Some(&Value::String(code.into())));
                c.execute(
                    "UPDATE credential_lifecycles SET slot_id = $1, slot_code = $2, updated_at = $3 WHERE slot_id = $4",
                    &[&to, &code, &now, &from],
                )
                .await?
            }
            None => {
                c.execute(
                    "UPDATE credential_lifecycles SET slot_id = $1, updated_at = $2 WHERE slot_id = $3",
                    &[&to, &now, &from],
                )
                .await?
            }
        })
    }
}

#[cfg(test)]
mod overlapping_usage_tests {
    use super::*;
    use std::sync::Arc;

    async fn identity_transition_fixture() -> Option<(gateway_store::PgPool, Store)> {
        let url = gateway_store::test_pg_url()?;
        let pool = gateway_store::build_pg_pool(&url, 1).unwrap();
        let store = Store::new(
            crate::pool::Db::from_pool(pool.clone()),
            Arc::new(crate::time::SystemClock),
            crate::config::CacheConfig::from_env(),
            crate::secure::SecretBox::new(None),
        );
        let c = pool.get().await.unwrap();
        c.batch_execute(
            "CREATE TEMP TABLE lifecycle_test_anchor(id int); SET search_path=pg_temp;",
        )
        .await
        .unwrap();
        for (name, sql) in crate::migrations::EMBEDDED_MIGRATIONS {
            if name.contains("credential_lifecycle") {
                c.batch_execute(sql).await.unwrap();
            }
        }
        c.batch_execute(
            "CREATE TEMP TABLE usage_logs (
                vm_id text, account_id text, final_account_id text, usage_account_id text,
                vm_owner_user_id text, created_at text, status int, error_code text,
                input_tokens bigint, output_tokens bigint, cache_read_tokens bigint,
                cache_creation_tokens bigint, total_cost float8, actual_cost float8,
                duration_ms bigint, first_token_ms bigint);",
        )
        .await
        .unwrap();
        Some((pool, store))
    }

    #[tokio::test]
    async fn auto_opened_naming_does_not_skip_an_intermediate_lifecycle() {
        let Some((pool, store)) = identity_transition_fixture().await else {
            eprintln!("skip: VM2API_TEST_PG_URL not set");
            return;
        };
        pool.get()
            .await
            .unwrap()
            .batch_execute(
                "INSERT INTO credential_lifecycles
                    (lifecycle_id,credential_key,provider,slot_id,email,status,load_source,loaded_at,
                     ended_at,created_at,updated_at,total_cost,actual_cost)
                 VALUES
                    ('auto','openai:slot:gap','openai','gap',NULL,'swapped','traffic_auto_open',
                     '2026-12-24T00:00:00.000Z','2026-12-24T00:30:00.000Z',
                     '2026-12-24T00:00:00.000Z','2026-12-24T00:30:00.000Z',100,100),
                    ('middle','openai:member-b','openai','gap','b@example.invalid','swapped','json',
                     '2026-12-24T00:05:00.000Z','2026-12-24T00:09:00.000Z',
                     '2026-12-24T00:05:00.000Z','2026-12-24T00:09:00.000Z',50,50),
                    ('current','openai:member-a','openai','gap','a@example.invalid','active','json',
                     '2026-12-24T00:10:00.000Z',NULL,
                     '2026-12-24T00:10:00.000Z','2026-12-24T00:10:00.000Z',1,1),
                    ('reused-auto','openai:slot:reused','openai','reused',NULL,'active','traffic_auto_open',
                     '2026-12-24T00:00:00.000Z',NULL,
                     '2026-12-24T00:00:00.000Z','2026-12-24T00:00:00.000Z',100,100),
                    ('reused-middle','openai:member-b','openai','reused','b@example.invalid','swapped','json',
                     '2026-12-24T00:05:00.000Z','2026-12-24T00:09:00.000Z',
                     '2026-12-24T00:05:00.000Z','2026-12-24T00:09:00.000Z',50,50);",
            )
            .await
            .unwrap();
        let renamed = store
            .credential_lifecycles()
            .name_auto_opened_codex("gap", "openai:member-a", Some("a@example.invalid"))
            .await
            .unwrap();
        assert_eq!(renamed, 0);
        assert_eq!(
            store
                .credential_lifecycles()
                .name_auto_opened_codex("reused", "openai:member-a", Some("a@example.invalid"))
                .await
                .unwrap(),
            0
        );
        let current = store
            .credential_lifecycles()
            .get_active_by_slot("gap")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(current.total_cost, 1.0);
    }

    #[tokio::test]
    async fn same_member_reimports_accumulate_across_gaps_and_unknown_auto_rows() {
        let Some((pool, store)) = identity_transition_fixture().await else {
            eprintln!("skip: VM2API_TEST_PG_URL not set");
            return;
        };
        pool.get()
            .await
            .unwrap()
            .batch_execute(
                "INSERT INTO credential_lifecycles
                    (lifecycle_id,credential_key,provider,slot_id,email,owner_user_id,status,load_source,
                     loaded_at,ended_at,created_at,updated_at,requests,input_tokens,total_cost,actual_cost)
                 VALUES
                    ('codex-a1','openai:member-a','openai','codex-slot','a@example.invalid','tenant-a','swapped','json',
                     '2026-12-24T00:00:00.000Z','2026-12-24T00:10:00.000Z',
                     '2026-12-24T00:00:00.000Z','2026-12-24T00:10:00.000Z',1,100,10,10),
                    ('codex-auto','openai:slot:codex-slot','openai','codex-slot',NULL,NULL,'swapped','traffic_auto_open',
                     '2026-12-24T00:15:00.000Z','2026-12-24T00:16:00.000Z',
                     '2026-12-24T00:15:00.000Z','2026-12-24T00:16:00.000Z',99,9999,99,99),
                    ('codex-a2','openai:member-a','openai','codex-slot','a@example.invalid','tenant-a','swapped','json',
                     '2026-12-24T00:20:00.000Z','2026-12-24T00:21:00.000Z',
                     '2026-12-24T00:20:00.000Z','2026-12-24T00:21:00.000Z',2,200,20,20),
                    ('codex-a3','openai:member-a','openai','codex-slot','a@example.invalid','tenant-a','active','json',
                     '2026-12-24T00:40:00.000Z',NULL,
                     '2026-12-24T00:40:00.000Z','2026-12-24T00:40:00.000Z',3,300,30,30),
                    ('claude-a1','claude:member-a','anthropic','claude-slot','a@example.invalid','tenant-a','swapped','json',
                     '2026-12-24T00:00:00.000Z','2026-12-24T00:10:00.000Z',
                     '2026-12-24T00:00:00.000Z','2026-12-24T00:10:00.000Z',4,400,40,40),
                    ('claude-a2','claude:member-a','anthropic','claude-slot','a@example.invalid','tenant-a','swapped','json',
                     '2026-12-24T00:20:00.000Z','2026-12-24T00:21:00.000Z',
                     '2026-12-24T00:20:00.000Z','2026-12-24T00:21:00.000Z',5,500,50,50),
                    ('claude-a3','claude:member-a','anthropic','claude-slot','a@example.invalid','tenant-a','active','json',
                     '2026-12-24T00:40:00.000Z',NULL,
                     '2026-12-24T00:40:00.000Z','2026-12-24T00:40:00.000Z',6,600,60,60);",
            )
            .await
            .unwrap();

        let repo = store.credential_lifecycles();
        let mut active = repo
            .list_active_by_slots(&["codex-slot".to_owned(), "claude-slot".to_owned()])
            .await
            .unwrap();
        assert_eq!(active["codex-slot"].total_cost, 60.0);
        assert_eq!(active["codex-slot"].input_tokens, 600);
        assert_eq!(active["codex-slot"].requests, 6);
        assert_eq!(active["claude-slot"].total_cost, 150.0);
        assert_eq!(active["claude-slot"].input_tokens, 1500);
        assert_eq!(active["claude-slot"].requests, 15);

        pool.get()
            .await
            .unwrap()
            .batch_execute("DELETE FROM usage_logs")
            .await
            .unwrap();
        for lifecycle_id in ["codex-a3", "claude-a3"] {
            store.caches().lifecycle_recovery.remove(lifecycle_id);
        }
        active = repo
            .list_active_by_slots(&["codex-slot".to_owned(), "claude-slot".to_owned()])
            .await
            .unwrap();
        assert_eq!(active["codex-slot"].total_cost, 60.0);
        assert_eq!(active["codex-slot"].input_tokens, 600);
        assert_eq!(active["codex-slot"].requests, 6);
        assert_eq!(active["claude-slot"].total_cost, 150.0);
        assert_eq!(active["claude-slot"].input_tokens, 1500);
        assert_eq!(active["claude-slot"].requests, 15);
    }

    #[tokio::test]
    async fn member_and_tenant_transitions_stay_isolated_while_same_member_survives_log_cleanup() {
        let Some((pool, store)) = identity_transition_fixture().await else {
            eprintln!("skip: VM2API_TEST_PG_URL not set");
            return;
        };
        pool.get()
            .await
            .unwrap()
            .batch_execute(
                "INSERT INTO credential_lifecycles
                    (lifecycle_id,credential_key,provider,slot_id,email,owner_user_id,status,load_source,
                     loaded_at,ended_at,created_at,updated_at,requests,input_tokens,total_cost,actual_cost)
                 VALUES
                    ('same-auto','openai:slot:same','openai','same',NULL,'tenant-a','swapped','traffic_auto_open',
                     '2026-12-24T00:00:00.000Z','2026-12-24T00:11:00.000Z',
                     '2026-12-24T00:00:00.000Z','2026-12-24T00:11:00.000Z',10,1000,100,100),
                    ('same-current','openai:member','openai','same','member@example.invalid','tenant-a','active','json',
                     '2026-12-24T00:10:00.000Z',NULL,
                     '2026-12-24T00:10:00.000Z','2026-12-24T00:10:00.000Z',1,50,5,5),
                    ('org-auto','openai:slot:org','openai','org',NULL,'tenant-a','swapped','traffic_auto_open',
                     '2026-12-24T00:00:00.000Z','2026-12-24T00:11:00.000Z',
                     '2026-12-24T00:00:00.000Z','2026-12-24T00:11:00.000Z',10,1000,100,100),
                    ('org-current','openai:new-org','openai','org','member@example.invalid','tenant-a','active','json',
                     '2026-12-24T00:10:00.000Z',NULL,
                     '2026-12-24T00:10:00.000Z','2026-12-24T00:10:00.000Z',1,50,5,5),
                    ('member-auto','openai:slot:member','openai','member',NULL,'tenant-a','swapped','traffic_auto_open',
                     '2026-12-24T00:00:00.000Z','2026-12-24T00:11:00.000Z',
                     '2026-12-24T00:00:00.000Z','2026-12-24T00:11:00.000Z',10,1000,100,100),
                    ('member-current','openai:shared-org','openai','member','member-b@example.invalid','tenant-a','active','json',
                     '2026-12-24T00:10:00.000Z',NULL,
                     '2026-12-24T00:10:00.000Z','2026-12-24T00:10:00.000Z',1,50,5,5),
                    ('tenant-old','openai:shared-org','openai','tenant','member@example.invalid','tenant-a','swapped','json',
                     '2026-12-24T00:00:00.000Z','2026-12-24T00:20:00.000Z',
                     '2026-12-24T00:00:00.000Z','2026-12-24T00:20:00.000Z',10,1000,100,100),
                    ('tenant-current','openai:shared-org','openai','tenant','member@example.invalid','tenant-b','active','json',
                     '2026-12-24T00:10:00.000Z',NULL,
                     '2026-12-24T00:10:00.000Z','2026-12-24T00:10:00.000Z',1,50,5,5),
                    ('middle-old','openai:shared-org','openai','middle','member@example.invalid','tenant-a','swapped','json',
                     '2026-12-24T00:00:00.000Z','2026-12-24T00:20:00.000Z',
                     '2026-12-24T00:00:00.000Z','2026-12-24T00:20:00.000Z',10,1000,100,100),
                    ('middle-change','openai:shared-org','openai','middle','member@example.invalid','tenant-b','swapped','json',
                     '2026-12-24T00:05:00.000Z','2026-12-24T00:09:00.000Z',
                     '2026-12-24T00:05:00.000Z','2026-12-24T00:09:00.000Z',1,1,1,1),
                    ('middle-current','openai:shared-org','openai','middle','member@example.invalid','tenant-a','active','json',
                     '2026-12-24T00:10:00.000Z',NULL,
                     '2026-12-24T00:10:00.000Z','2026-12-24T00:10:00.000Z',1,50,5,5);
                 INSERT INTO usage_logs(vm_id,usage_account_id,created_at,status,input_tokens,total_cost,actual_cost)
                 VALUES ('same','openai:member','2026-12-24T00:20:00.000Z',200,50,5,5),
                        ('org','openai:new-org','2026-12-24T00:20:00.000Z',200,50,5,5),
                        ('member','openai:shared-org','2026-12-24T00:20:00.000Z',200,50,5,5);",
            )
            .await
            .unwrap();
        let repo = store.credential_lifecycles();
        assert_eq!(
            repo.name_auto_opened_codex("same", "openai:member", Some("member@example.invalid"))
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            repo.name_auto_opened_codex("org", "openai:old-org", Some("member@example.invalid"))
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            repo.name_auto_opened_codex(
                "member",
                "openai:shared-org",
                Some("member-a@example.invalid"),
            )
            .await
            .unwrap(),
            1
        );

        let before_cleanup = repo
            .list_active_by_slots(&[
                "same".to_owned(),
                "org".to_owned(),
                "member".to_owned(),
                "tenant".to_owned(),
                "middle".to_owned(),
            ])
            .await
            .unwrap();
        assert_eq!(before_cleanup["same"].total_cost, 105.0);
        assert_eq!(before_cleanup["org"].total_cost, 5.0);
        assert_eq!(before_cleanup["member"].total_cost, 5.0);
        assert_eq!(before_cleanup["tenant"].total_cost, 5.0);
        assert_eq!(before_cleanup["middle"].total_cost, 5.0);

        pool.get()
            .await
            .unwrap()
            .batch_execute("DELETE FROM usage_logs")
            .await
            .unwrap();
        for slot in ["same", "org", "member", "tenant", "middle"] {
            store
                .caches()
                .lifecycle_recovery
                .remove(&format!("{slot}-current"));
        }
        let after_cleanup = repo
            .list_active_by_slots(&[
                "same".to_owned(),
                "org".to_owned(),
                "member".to_owned(),
                "tenant".to_owned(),
                "middle".to_owned(),
            ])
            .await
            .unwrap();
        assert_eq!(after_cleanup["same"].total_cost, 105.0);
        assert_eq!(after_cleanup["same"].input_tokens, 1050);
        assert_eq!(after_cleanup["same"].requests, 11);
        assert_eq!(after_cleanup["org"].total_cost, 5.0);
        assert_eq!(after_cleanup["member"].total_cost, 5.0);
        assert_eq!(after_cleanup["tenant"].total_cost, 5.0);
        assert_eq!(after_cleanup["middle"].total_cost, 5.0);
    }

    #[tokio::test]
    async fn named_auto_opened_segment_survives_log_cleanup() {
        let Some(url) = gateway_store::test_pg_url() else {
            eprintln!("skip: VM2API_TEST_PG_URL not set");
            return;
        };
        let pool = gateway_store::build_pg_pool(&url, 1).unwrap();
        let store = Store::new(
            crate::pool::Db::from_pool(pool.clone()),
            Arc::new(crate::time::SystemClock),
            crate::config::CacheConfig::from_env(),
            crate::secure::SecretBox::new(None),
        );
        {
            let c = pool.get().await.unwrap();
            c.batch_execute(
                "CREATE TEMP TABLE lifecycle_test_anchor(id int); SET search_path=pg_temp;",
            )
            .await
            .unwrap();
            for (name, sql) in crate::migrations::EMBEDDED_MIGRATIONS {
                if name.contains("credential_lifecycle") {
                    c.batch_execute(sql).await.unwrap();
                }
            }
            c.batch_execute(
                "CREATE TEMP TABLE usage_logs (
                    vm_id text, account_id text, final_account_id text, usage_account_id text,
                    vm_owner_user_id text, created_at text, status int, error_code text,
                    input_tokens bigint, output_tokens bigint, cache_read_tokens bigint,
                    cache_creation_tokens bigint, total_cost float8, actual_cost float8,
                    duration_ms bigint, first_token_ms bigint);
                 INSERT INTO credential_lifecycles
                    (lifecycle_id,credential_key,provider,slot_id,email,status,load_source,loaded_at,
                     ended_at,created_at,updated_at,requests,input_tokens,total_cost,actual_cost)
                 VALUES
                    ('auto','openai:slot:slot-a','openai','slot-a',NULL,'swapped','traffic_auto_open',
                     '2026-12-24T00:00:00.000Z','2026-12-24T00:30:00.000Z',
                     '2026-12-24T00:00:00.000Z','2026-12-24T00:30:00.000Z',10,10000,100,100),
                    ('current','openai:member','openai','slot-a','member@example.invalid','active','json',
                     '2026-12-24T00:10:00.000Z',
                     NULL,'2026-12-24T00:10:00.000Z','2026-12-24T00:10:00.000Z',2,500,5,5);
                 INSERT INTO usage_logs(vm_id,usage_account_id,created_at,status,input_tokens,total_cost)
                 VALUES ('slot-a','openai:member','2026-12-24T00:20:00.000Z',200,500,5);",
            )
            .await
            .unwrap();
        }
        let repo = store.credential_lifecycles();
        let renamed = repo
            .name_auto_opened_codex("slot-a", "openai:member", Some("member@example.invalid"))
            .await
            .unwrap();
        assert_eq!(renamed, 1);
        let renamed_row = repo.get("auto").await.unwrap().unwrap();
        assert_eq!(renamed_row.credential_key, "openai:member");
        assert_eq!(renamed_row.email.as_deref(), Some("member@example.invalid"));
        let carried = repo
            .sum_same_member_rows(&["current".to_owned()])
            .await
            .unwrap();
        assert!(carried.contains_key("current"), "carried={carried:?}");

        let first = repo.get_active_by_slot("slot-a").await.unwrap().unwrap();
        assert_eq!(first.total_cost, 105.0);
        assert_eq!(first.actual_cost, 105.0);
        assert_eq!(first.input_tokens, 10500);
        assert_eq!(first.requests, 12);

        pool.get()
            .await
            .unwrap()
            .batch_execute("DELETE FROM usage_logs")
            .await
            .unwrap();
        store.caches().lifecycle_recovery.remove("current");
        let after_cleanup = repo.get_active_by_slot("slot-a").await.unwrap().unwrap();
        assert_eq!(after_cleanup.total_cost, 105.0);
        assert_eq!(after_cleanup.actual_cost, 105.0);
        assert_eq!(after_cleanup.input_tokens, 10500);
        assert_eq!(after_cleanup.requests, 12);
    }

    #[tokio::test]
    async fn overlapping_import_recovers_only_its_own_retained_usage() {
        let Some(url) = gateway_store::test_pg_url() else {
            eprintln!("skip: VM2API_TEST_PG_URL not set");
            return;
        };
        // A single pooled connection keeps all fixtures in its private temporary schema.
        let pool = gateway_store::build_pg_pool(&url, 1).unwrap();
        let store = Store::new(
            crate::pool::Db::from_pool(pool.clone()),
            Arc::new(crate::time::SystemClock),
            crate::config::CacheConfig::from_env(),
            crate::secure::SecretBox::new(None),
        );
        {
            let c = pool.get().await.unwrap();
            c.batch_execute(
                "CREATE TEMP TABLE lifecycle_test_anchor(id int); SET search_path=pg_temp;",
            )
            .await
            .unwrap();
            for (name, sql) in crate::migrations::EMBEDDED_MIGRATIONS {
                if name.contains("credential_lifecycle") {
                    c.batch_execute(sql).await.unwrap();
                }
            }
            c.batch_execute(
                "CREATE TEMP TABLE usage_logs (
                    vm_id text, account_id text, final_account_id text, usage_account_id text,
                    vm_owner_user_id text, created_at text, status int, error_code text,
                    input_tokens bigint, output_tokens bigint, cache_read_tokens bigint,
                    cache_creation_tokens bigint, total_cost float8, actual_cost float8,
                    image_cost float8, image_output_tokens bigint,
                    duration_ms bigint, first_token_ms bigint);
                 INSERT INTO credential_lifecycles
                    (lifecycle_id,credential_key,provider,slot_id,status,load_source,loaded_at,
                     first_used_at,last_used_at,created_at,updated_at,requests,total_cost)
                 SELECT slot||'-auto','openai:slot:'||slot,'openai',slot,'active','traffic_auto_open',
                    '2026-12-24T00:00:00.000Z','2026-12-24T00:01:00.000Z','2026-12-24T00:30:00.000Z',
                    '2026-12-24T00:00:00.000Z','2026-12-24T00:30:00.000Z',100,99
                 FROM unnest(ARRAY['slot-a','slot-b','swapped','durable']) slot;
                 INSERT INTO credential_lifecycles
                    (lifecycle_id,credential_key,provider,slot_id,status,load_source,loaded_at,
                     created_at,updated_at,requests,error_requests,total_cost,input_tokens)
                 SELECT slot||'-json','openai:shared-org','openai',slot,'active','json',
                    CASE WHEN slot='swapped' THEN '2026-12-24T01:00:00.000Z' ELSE '2026-12-24T00:10:00.000Z' END,
                    '2026-12-24T00:10:00.000Z','2026-12-24T02:00:00.000Z',49,49,
                    CASE WHEN slot='durable' THEN 100 ELSE 0 END,
                    CASE WHEN slot='durable' THEN 10000 ELSE 0 END
                 FROM unnest(ARRAY['slot-a','slot-b','swapped','durable']) slot;
                 INSERT INTO credential_lifecycles
                    (lifecycle_id,credential_key,provider,slot_id,email,owner_user_id,status,
                     load_source,loaded_at,first_used_at,last_used_at,created_at,updated_at,
                     requests,total_cost,input_tokens)
                 VALUES
                    ('claude-old','claude:member','anthropic','claude-slot',NULL,'tenant-a',
                     'active','json','2026-12-24T00:00:00.000Z','2026-12-24T00:01:00.000Z',
                     '2026-12-24T00:30:00.000Z','2026-12-24T00:00:00.000Z','2026-12-24T00:30:00.000Z',
                     4,4,40),
                    ('claude-current','claude:member','anthropic','claude-slot','member@x.io','tenant-a',
                     'active','json','2026-12-24T00:10:00.000Z','2026-12-24T00:11:00.000Z',
                     NULL,'2026-12-24T00:10:00.000Z','2026-12-24T00:11:00.000Z',1,1,10);
                 INSERT INTO usage_logs
                    (vm_id,usage_account_id,created_at,status,input_tokens,output_tokens,
                     cache_read_tokens,cache_creation_tokens,total_cost,actual_cost)
                 VALUES
                    ('slot-a','openai:shared-org','2026-12-24T00:20:00.000Z',200,100,20,200,30,12.5,10),
                    ('slot-b','openai:shared-org','2026-12-24T00:20:00.000Z',200,200,40,400,60,20.5,18),
                    ('slot-a','openai:shared-org','2026-12-24T00:05:00.000Z',200,999,0,0,0,999,999),
                    ('slot-a','openai:other-org','2026-12-24T00:20:00.000Z',200,777,0,0,0,777,777),
                    ('swapped','openai:shared-org','2026-12-24T00:20:00.000Z',200,888,0,0,0,888,888),
                    ('durable','openai:shared-org','2026-12-24T00:20:00.000Z',200,100,20,0,0,2,2);
                 INSERT INTO usage_logs(vm_id,final_account_id,created_at,status,total_cost,actual_cost)
                    VALUES ('slot-a','shared-org','2026-12-24T00:21:00.000Z',200,0.5,0.4),
                           ('slot-a','shared-org','2026-12-24T02:00:00.000Z',401,0,0);
                 INSERT INTO usage_logs(vm_id,usage_account_id,vm_owner_user_id,created_at,status,total_cost)
                    VALUES ('slot-a','openai:shared-org','other-owner','2026-12-24T00:20:00.000Z',200,555);"
            ).await.unwrap();
        }
        let repo = store.credential_lifecycles();
        // Re-imports of one member: `again` directly, `between` with another account in the middle.
        pool.get()
            .await
            .unwrap()
            .batch_execute(
                "INSERT INTO credential_lifecycles
                    (lifecycle_id,credential_key,provider,slot_id,email,status,load_source,loaded_at,
                     created_at,updated_at,total_cost)
                 SELECT id,key,'openai',split_part(id,'-',1),email,'active','json',at,at,at,cost FROM (VALUES
                    ('again-1','openai:org','Me@x.io','2026-12-01T00:00:00.000Z',40),
                    ('again-2','openai:org','me@x.io','2026-12-03T00:00:00.000Z',2),
                    ('between-1','openai:org','me@x.io','2026-12-01T00:00:00.000Z',40),
                    ('between-2','openai:org','other@x.io','2026-12-02T00:00:00.000Z',7),
                    ('between-3','openai:org','me@x.io','2026-12-03T00:00:00.000Z',2)
                 ) t(id,key,email,at,cost);
                 INSERT INTO usage_logs
                    (vm_id,usage_account_id,vm_owner_user_id,created_at,status,total_cost)
                 VALUES ('claude-slot','member','tenant-a','2026-12-24T00:20:00.000Z',200,2)",
            )
            .await
            .unwrap();
        let slots = [
            "slot-a",
            "slot-b",
            "swapped",
            "durable",
            "again",
            "between",
            "claude-slot",
        ]
        .map(str::to_owned);
        let rows = repo.list_active_by_slots(&slots).await.unwrap();
        let a = &rows["slot-a"];
        assert_eq!(a.lifecycle_id, "slot-a-json");
        assert_eq!(a.total_cost, 13.0);
        assert_eq!(a.usage_source.as_deref(), Some("retained_logs"));
        assert_eq!(a.actual_cost, 10.4);
        assert_eq!(
            (
                a.input_tokens,
                a.output_tokens,
                a.cache_read_tokens,
                a.cache_creation_tokens
            ),
            (100, 20, 200, 30)
        );
        assert_eq!(a.requests, 51); // 49 durable errors plus 2 recovered successes.
        assert_eq!(a.error_requests, 49);
        assert_eq!(a.success_requests, 2);
        assert_eq!(a.first_used_at.as_deref(), Some("2026-12-24T00:20:00.000Z"));
        assert_eq!(rows["slot-b"].total_cost, 20.5); // Same org, different member.
        assert_eq!(rows["swapped"].total_cost, 0.0); // Same slot/org, new credential period.
        assert_eq!(rows["durable"].total_cost, 100.0); // Pruned logs cannot erase counters.
        assert_eq!(rows["durable"].input_tokens, 10000);
        assert_eq!(rows["swapped"].usage_source, None);
        assert_eq!(rows["again"].total_cost, 42.0);
        assert_eq!(rows["between"].total_cost, 2.0);
        assert_eq!(rows["claude-slot"].total_cost, 5.0);
        assert_eq!(rows["claude-slot"].requests, 5);
        assert_eq!(rows["claude-slot"].input_tokens, 50);
        pool.get()
            .await
            .unwrap()
            .batch_execute("DELETE FROM usage_logs")
            .await
            .unwrap();
        store.caches().lifecycle_recovery.remove("claude-current");
        let after_log_cleanup = repo
            .get_active_by_slot("claude-slot")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after_log_cleanup.total_cost, 5.0);
        assert_eq!(after_log_cleanup.requests, 5);
        assert_eq!(after_log_cleanup.input_tokens, 50);
        let detail = repo.get_active_by_slot("slot-a").await.unwrap().unwrap();
        assert_eq!(detail.total_cost, a.total_cost);
        assert_eq!(detail.input_tokens, a.input_tokens);
        // The fix changes the view only; no ledger or lifecycle is merged/rewritten.
        assert_eq!(
            repo.get("slot-a-json").await.unwrap().unwrap().total_cost,
            0.0
        );
        assert_eq!(
            repo.get("slot-a-auto").await.unwrap().unwrap().total_cost,
            99.0
        );
        pool.get()
            .await
            .unwrap()
            .batch_execute("DROP TABLE usage_logs")
            .await
            .unwrap();
        // The log scan is cached: the next list poll does not read `usage_logs` again.
        let cached = repo.list_active_by_slots(&slots).await.unwrap();
        assert_eq!(cached["slot-a"].total_cost, 13.0);
        assert_eq!(cached["swapped"].usage_source, None);
        store.caches().lifecycle_recovery.remove("slot-a-json");
        let unavailable = repo.get_active_by_slot("slot-a").await.unwrap().unwrap();
        assert_eq!(unavailable.lifecycle_id, "slot-a-json");
        assert_eq!(unavailable.requests, 49);
        assert_eq!(unavailable.usage_source, None);
    }
}
