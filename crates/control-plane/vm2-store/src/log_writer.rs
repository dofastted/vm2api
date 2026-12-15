//! Asynchronous micro-batch writer for `usage_logs`, `request_attempts` and `request_log_debug`,
//! ported from `src/lib/db/pg/pg-log-writer.mjs` (`PgLogWriter`, :667-1473):
//! - bounded queues (batch 256, flush every 200 ms, `maxPending` 20 000), `concurrency`
//!   (default 2, max 4) writer channels; every row of one request id (usage, attempts, debug,
//!   continuation merges) is routed to the same channel ("lane", hash of the id) and a lane runs
//!   one batch at a time, so a request's writes land in order (architecture §4.4);
//! - one transaction per channel batch with `SET LOCAL synchronous_commit = off`
//!   (`VM2API_LOG_SYNC_COMMIT=on` keeps it on); `usage_logs` first, `request_attempts` in a
//!   `SAVEPOINT sp_attempts` when usage rows share the transaction, `request_log_debug` always in
//!   `SAVEPOINT sp_debug`; failed chunks fall back row by row (`sp_*_row` savepoints) so one
//!   poison row never loses a batch; an aborted transaction is replayed outside it;
//! - fixed-parameter `UNNEST($1::type[], …)` inserts with the same conflict clauses as Node;
//! - backpressure: at `maxPending` the writer dispatches idle channels at once, then sheds
//!   queued debug rows first and finally rejects new rows (queue memory stays bounded);
//! - `flush()` / `close()` drain every queued row and wait for in-flight channels.
//!
//! Records are JSON objects exactly as the Node callers pass them; the row conversion
//! (`usageLogToRow`, `normalizeAttemptRecord`, `normalizeDebugRecord`, …) is a line-by-line port
//! covered by golden samples.

use crate::config::{Env, ProcessEnv};
use crate::jscompat_local::{
    cmp_utf16, js_trim, js_trim_start, json_stringify, number_value, string_to_number, strip_nul,
    to_js_string, to_number, truthy, utf16_len,
};
use crate::pool::Db;
use crate::time::SharedClock;
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio_postgres::types::ToSql;

pub const DEFAULT_BATCH_SIZE: usize = 256;
pub const DEFAULT_FLUSH_INTERVAL_MS: u64 = 200;
pub const DEFAULT_MAX_PENDING: usize = 20_000;
pub const DEFAULT_CONCURRENCY: usize = 2;
pub const MAX_CONCURRENCY: usize = 4;
pub const DEFAULT_MAX_DEBUG_BYTES: i64 = 4 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColType {
    Text,
    Integer,
    Bigint,
    Double,
}

impl ColType {
    fn sql(self) -> &'static str {
        match self {
            ColType::Text => "text",
            ColType::Integer => "integer",
            ColType::Bigint => "bigint",
            ColType::Double => "double precision",
        }
    }
}

use ColType::{Bigint as B, Double as D, Integer as I, Text as T};

/// `USAGE_LOG_COLUMN_SPECS`.
pub const USAGE_LOG_COLUMNS: &[(&str, ColType)] = &[
    ("id", T),
    ("request_id", T),
    ("created_at", T),
    ("log_mode", T),
    ("method", T),
    ("path", T),
    ("protocol", T),
    ("model", T),
    ("stream", I),
    ("status", I),
    ("duration_ms", B),
    ("api_key_kind", T),
    ("api_key_id", T),
    ("vm_id", T),
    ("account_id", T),
    ("workspace", T),
    ("input_tokens", B),
    ("output_tokens", B),
    ("error_code", T),
    ("error_message", T),
    ("user_agent", T),
    ("ip_address", T),
    ("api_key_presented", T),
    ("has_tools", I),
    ("via", T),
    ("cache_read_tokens", B),
    ("cache_creation_tokens", B),
    ("cache_creation_5m_tokens", B),
    ("cache_creation_1h_tokens", B),
    ("requested_model", T),
    ("upstream_model", T),
    ("model_mismatch", I),
    ("first_token_ms", B),
    ("first_byte_ms", B),
    ("generation_ms", B),
    ("stop_reason", T),
    ("attempt_count", I),
    ("final_state", T),
    ("final_account_id", T),
    ("usage_account_id", T),
    ("input_cost", D),
    ("output_cost", D),
    ("cache_read_cost", D),
    ("cache_creation_cost", D),
    ("web_search_requests", I),
    ("web_search_cost", D),
    ("total_cost", D),
    ("pricing_model", T),
    ("price_source", T),
    ("price_version", T),
    ("user_id", T),
    ("group_id", B),
    ("actual_cost", D),
    ("rate_multiplier", D),
    ("service_tier", T),
    ("upstream_service_tier", T),
    ("speed", T),
    ("long_context", I),
    ("session_id", T),
    ("outbound_session_id", T),
    ("scheduler_session_id", T),
    ("reasoning_effort", T),
    ("actual_reasoning_effort", T),
    ("inbound_device_id", T),
    ("upstream_status", I),
    ("upstream_400_message", T),
    ("intercept", T),
    ("jev_state", T),
    ("vm_owner_user_id", T),
    ("image_model", T),
    ("image_usage", T),
    ("image_input_tokens", B),
    ("image_output_tokens", B),
    ("image_cost", D),
    ("advisor_usage", T),
    ("advisor_cost", D),
    ("upstream_type", T),
    ("error_details", T),
];

/// `REQUEST_ATTEMPT_COLUMN_SPECS`.
pub const REQUEST_ATTEMPT_COLUMNS: &[(&str, ColType)] = &[
    ("request_id", T),
    ("attempt_no", I),
    ("vm_id", T),
    ("account_id", T),
    ("model", T),
    ("selection_reason", T),
    ("selection_notes_json", T),
    ("started_at", T),
    ("completed_at", T),
    ("upstream_status", I),
    ("error_scope", T),
    ("action", T),
    ("cooldown_until", B),
    ("downstream_committed", I),
    ("terminal_state", T),
    ("usage_json", T),
    ("wait_ms", B),
    ("ttft_ms", B),
    ("latency_ms", B),
    ("queue_wait_ms", B),
    ("scheduling_ms", B),
    ("error_code", T),
    ("upstream_type", T),
    ("error_details_json", T),
    ("hop_request_id", T),
    ("provider_run_id", T),
    ("provider_turn_id", T),
    ("provider_attempt_id", B),
    ("provider_request_id", T),
];

/// `REQUEST_DEBUG_COLUMN_SPECS`.
pub const REQUEST_DEBUG_COLUMNS: &[(&str, ColType)] =
    &[("request_id", T), ("ts", T), ("record_json", T)];

const ZERO_DEFAULT_USAGE_COLUMNS: &[&str] = &[
    "input_tokens",
    "output_tokens",
    "cache_read_tokens",
    "cache_creation_5m_tokens",
    "cache_creation_1h_tokens",
    "web_search_requests",
    "image_input_tokens",
    "image_output_tokens",
];
const JSON_TEXT_USAGE_COLUMNS: &[&str] = &["error_details", "advisor_usage", "image_usage"];

pub const USAGE_LOG_CONFLICT_SQL: &str = "ON CONFLICT (request_id) DO NOTHING";
pub const REQUEST_ATTEMPT_CONFLICT_SQL: &str = "ON CONFLICT (request_id, attempt_no) DO UPDATE SET
  vm_id = COALESCE(EXCLUDED.vm_id, request_attempts.vm_id),
  account_id = COALESCE(EXCLUDED.account_id, request_attempts.account_id),
  model = COALESCE(EXCLUDED.model, request_attempts.model),
  selection_reason = COALESCE(EXCLUDED.selection_reason, request_attempts.selection_reason),
  selection_notes_json = COALESCE(EXCLUDED.selection_notes_json, request_attempts.selection_notes_json),
  completed_at = COALESCE(EXCLUDED.completed_at, request_attempts.completed_at),
  upstream_status = COALESCE(EXCLUDED.upstream_status, request_attempts.upstream_status),
  error_scope = COALESCE(EXCLUDED.error_scope, request_attempts.error_scope),
  action = COALESCE(EXCLUDED.action, request_attempts.action),
  cooldown_until = COALESCE(EXCLUDED.cooldown_until, request_attempts.cooldown_until),
  downstream_committed = GREATEST(request_attempts.downstream_committed, EXCLUDED.downstream_committed),
  terminal_state = CASE
    WHEN EXCLUDED.terminal_state IS NOT NULL AND EXCLUDED.terminal_state <> 'started' THEN EXCLUDED.terminal_state
    ELSE COALESCE(request_attempts.terminal_state, EXCLUDED.terminal_state)
  END,
  usage_json = COALESCE(EXCLUDED.usage_json, request_attempts.usage_json),
  wait_ms = COALESCE(EXCLUDED.wait_ms, request_attempts.wait_ms),
  ttft_ms = COALESCE(EXCLUDED.ttft_ms, request_attempts.ttft_ms),
  latency_ms = COALESCE(EXCLUDED.latency_ms, request_attempts.latency_ms),
  queue_wait_ms = COALESCE(EXCLUDED.queue_wait_ms, request_attempts.queue_wait_ms),
  scheduling_ms = COALESCE(EXCLUDED.scheduling_ms, request_attempts.scheduling_ms),
  error_code = COALESCE(EXCLUDED.error_code, request_attempts.error_code),
  upstream_type = COALESCE(EXCLUDED.upstream_type, request_attempts.upstream_type),
  error_details_json = COALESCE(EXCLUDED.error_details_json, request_attempts.error_details_json),
  hop_request_id = COALESCE(EXCLUDED.hop_request_id, request_attempts.hop_request_id),
  provider_run_id = COALESCE(EXCLUDED.provider_run_id, request_attempts.provider_run_id),
  provider_turn_id = COALESCE(EXCLUDED.provider_turn_id, request_attempts.provider_turn_id),
  provider_attempt_id = COALESCE(EXCLUDED.provider_attempt_id, request_attempts.provider_attempt_id),
  provider_request_id = COALESCE(EXCLUDED.provider_request_id, request_attempts.provider_request_id)";
pub const REQUEST_DEBUG_CONFLICT_SQL: &str = "ON CONFLICT (request_id) DO UPDATE SET
  ts = EXCLUDED.ts,
  record_json = EXCLUDED.record_json";

// ------------------------------------------------------------------ value helpers (Node parity)

/// `a ?? b` over object fields (missing and null both fall through).
fn first<'a>(rec: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    keys.iter()
        .find_map(|k| rec.get(*k).filter(|v| !v.is_null()))
}

/// `a || b` over object fields (first truthy value).
fn first_truthy<'a>(rec: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().find_map(|k| rec.get(*k).filter(|v| truthy(v)))
}

/// `stripNul(v)` on a JS value (non-strings unchanged).
fn strip_nul_value(v: &Value) -> Value {
    match v {
        Value::String(s) => Value::String(strip_nul(s).into_owned()),
        other => other.clone(),
    }
}

fn strip_nul_deep(v: &Value) -> Value {
    match v {
        Value::String(s) => Value::String(strip_nul(s).into_owned()),
        Value::Array(a) => Value::Array(a.iter().map(strip_nul_deep).collect()),
        Value::Object(o) => {
            let mut m = Map::new();
            for (k, val) in o {
                m.insert(strip_nul(k).into_owned(), strip_nul_deep(val));
            }
            Value::Object(m)
        }
        other => other.clone(),
    }
}

/// `safeJsonStringify(value)`: NUL-free strings and keys, JS number formatting.
pub fn safe_json_stringify(v: &Value) -> String {
    strip_nul(&json_stringify(&strip_nul_deep(v))).into_owned()
}

fn bytes(s: &str) -> usize {
    s.len()
}

/// `truncateUtf8ByBytes(str, maxBytes)`: longest whole-character prefix within `max` UTF-8 bytes.
pub fn truncate_utf8_by_bytes(s: &str, max: usize) -> &str {
    if max == 0 || s.is_empty() {
        return "";
    }
    if s.len() <= max {
        return s;
    }
    let mut end = 0;
    for (i, c) in s.char_indices() {
        if i + c.len_utf8() > max {
            break;
        }
        end = i + c.len_utf8();
    }
    &s[..end]
}

/// `str.slice(0, n)` in UTF-16 units, dropping a split surrogate pair.
fn utf16_head(s: &str, n: usize) -> &str {
    let mut units = 0;
    for (i, c) in s.char_indices() {
        let w = c.len_utf16();
        if units + w > n {
            return &s[..i];
        }
        units += w;
    }
    s
}

/// `usageLogToRow(rec)` (`pg-log-writer.mjs:352`); `now_iso` / `uuid` stand in for
/// `new Date().toISOString()` / `crypto.randomUUID()`.
pub fn usage_log_to_row(
    rec: &Map<String, Value>,
    now_iso: &str,
    uuid: &dyn Fn() -> String,
) -> Vec<Value> {
    USAGE_LOG_COLUMNS
        .iter()
        .map(|&(c, _)| match c {
            "id" => strip_nul_value(
                &first(rec, &["id", "request_id"])
                    .cloned()
                    .unwrap_or_else(|| Value::String(uuid())),
            ),
            "created_at" => strip_nul_value(
                &first(rec, &["created_at", "ts"])
                    .cloned()
                    .unwrap_or_else(|| Value::String(now_iso.to_string())),
            ),
            "ip_address" => first(rec, &["ip_address", "ip"])
                .map(strip_nul_value)
                .unwrap_or(Value::Null),
            "stream" => Value::from(truthy(rec.get("stream").unwrap_or(&Value::Null)) as i64),
            "has_tools" | "model_mismatch" | "long_context" => {
                match rec.get(c).filter(|v| !v.is_null()) {
                    None => Value::Null,
                    Some(v) => Value::from(truthy(v) as i64),
                }
            }
            c if JSON_TEXT_USAGE_COLUMNS.contains(&c) => match rec.get(c) {
                None | Some(Value::Null) => Value::Null,
                Some(Value::String(s)) if s.is_empty() => Value::Null,
                Some(Value::String(s)) => Value::String(strip_nul(s).into_owned()),
                Some(v) => Value::String(safe_json_stringify(v)),
            },
            "cache_creation_tokens" => match rec.get(c).filter(|v| !v.is_null()) {
                None => Value::Null,
                Some(v) => number_or_zero_value(v),
            },
            c if ZERO_DEFAULT_USAGE_COLUMNS.contains(&c) => match rec.get(c) {
                None => Value::from(0),
                Some(v) => number_or_zero_value(v),
            },
            c => rec
                .get(c)
                .filter(|v| !v.is_null())
                .map(strip_nul_value)
                .unwrap_or(Value::Null),
        })
        .collect()
}

fn number_or_zero_value(v: &Value) -> Value {
    let n = to_number(v);
    if n.is_nan() || n == 0.0 {
        Value::from(0)
    } else {
        number_value(n)
    }
}

/// `normalizeCooldownUntilMs`.
fn normalize_cooldown_until(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::Null => None,
        Value::Number(n) => {
            let f = n.as_f64()?;
            f.is_finite().then(|| f.trunc())
        }
        Value::String(s) => {
            let t = js_trim(s);
            if t.is_empty() {
                return None;
            }
            let numeric = {
                let b = t.strip_prefix('-').unwrap_or(t);
                let (a, frac) = b.split_once('.').unwrap_or((b, ""));
                !a.is_empty()
                    && a.bytes().all(|c| c.is_ascii_digit())
                    && (b.find('.').is_none()
                        || (!frac.is_empty() && frac.bytes().all(|c| c.is_ascii_digit())))
            };
            if numeric {
                let n = string_to_number(t);
                n.is_finite().then(|| n.trunc())
            } else {
                crate::jscompat_local::parse_date_ms(t).map(|ms| ms as f64)
            }
        }
        _ => None,
    }
}

/// `normalizeProviderAttemptId`.
fn normalize_provider_attempt_id(v: Option<&Value>) -> Option<f64> {
    const MAX_SAFE: f64 = 9_007_199_254_740_991.0;
    match v? {
        Value::Number(n) => {
            let f = n.as_f64()?;
            (f.fract() == 0.0 && f.abs() <= MAX_SAFE && f >= 0.0).then_some(f)
        }
        Value::String(s) => {
            let t = js_trim(s);
            if t.is_empty() || !t.bytes().all(|c| c.is_ascii_digit()) {
                return None;
            }
            let n: f64 = t.parse().ok()?;
            (n <= MAX_SAFE).then_some(n)
        }
        _ => None,
    }
}

/// A normalised `request_attempts` record (`normalizeAttemptRecord`).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AttemptRecord {
    /// Column values in `REQUEST_ATTEMPT_COLUMNS` order (JS values; `attempt_no` may be NaN,
    /// kept in `attempt_no_raw`).
    pub fields: Map<String, Value>,
    #[serde(skip)]
    pub attempt_no_raw: Option<f64>,
}

impl AttemptRecord {
    fn get(&self, k: &str) -> &Value {
        self.fields.get(k).unwrap_or(&Value::Null)
    }
    fn request_id(&self) -> &Value {
        self.get("request_id")
    }
}

/// `x == null ? null : typeof x === 'string' ? stripNul(x) : safeJsonStringify(x)`.
fn json_text_value(v: &Value) -> Value {
    match v {
        Value::Null => Value::Null,
        Value::String(s) => Value::String(strip_nul(s).into_owned()),
        other => Value::String(safe_json_stringify(other)),
    }
}

/// `normalizeAttemptRecord(rec)` (`pg-log-writer.mjs:379`).
pub fn normalize_attempt_record(rec: &Map<String, Value>) -> AttemptRecord {
    let sn = |keys: &[&str]| first(rec, keys).map(strip_nul_value).unwrap_or(Value::Null);
    let raw_no = first(rec, &["attempt_no", "attemptNo"]);
    let attempt_no = raw_no.map(to_number);
    let usage_json = if let Some(v) = rec.get("usage_json") {
        json_text_value(v)
    } else if let Some(u) = rec.get("usage") {
        if u.is_null() {
            Value::Null
        } else {
            Value::String(safe_json_stringify(u))
        }
    } else {
        Value::Null
    };
    let error_details_json = if let Some(v) = rec.get("error_details_json") {
        json_text_value(v)
    } else {
        match first(rec, &["error_details", "errorDetails"]) {
            None => Value::Null,
            Some(Value::String(s)) => Value::String(strip_nul(s).into_owned()),
            Some(v) => Value::String(safe_json_stringify(v)),
        }
    };
    let provider_turn_id = match first(rec, &["provider_turn_id", "providerTurnId"]) {
        None => Value::Null,
        Some(Value::Number(n))
            if n.as_f64().is_some_and(|f| {
                f.fract() == 0.0 && (0.0..=9_007_199_254_740_991.0).contains(&f)
            }) =>
        {
            Value::String(to_js_string(&Value::Number(n.clone())))
        }
        Some(v) => Value::String(strip_nul(&to_js_string(v)).into_owned()),
    };
    let committed =
        first(rec, &["downstream_committed", "downstreamCommitted"]).is_some_and(truthy);
    let num = |keys: &[&str]| first(rec, keys).cloned().unwrap_or(Value::Null);
    let mut f = Map::new();
    f.insert("request_id".into(), sn(&["request_id", "requestId"]));
    f.insert(
        "attempt_no".into(),
        match attempt_no {
            None => Value::Null,
            Some(n) if n.is_nan() => Value::Null,
            Some(n) => number_value(n),
        },
    );
    f.insert("vm_id".into(), sn(&["vm_id", "vmId"]));
    f.insert("account_id".into(), sn(&["account_id", "accountId"]));
    f.insert("model".into(), sn(&["model"]));
    f.insert(
        "selection_reason".into(),
        sn(&["selection_reason", "selectionReason"]),
    );
    f.insert("selection_notes_json".into(), sn(&["selection_notes_json"]));
    f.insert("started_at".into(), sn(&["started_at", "startedAt"]));
    f.insert("completed_at".into(), sn(&["completed_at", "completedAt"]));
    f.insert(
        "upstream_status".into(),
        num(&["upstream_status", "upstreamStatus"]),
    );
    f.insert("error_scope".into(), sn(&["error_scope", "errorScope"]));
    f.insert("action".into(), sn(&["action"]));
    f.insert(
        "cooldown_until".into(),
        normalize_cooldown_until(first(rec, &["cooldown_until", "cooldownUntil"]))
            .map(number_value)
            .unwrap_or(Value::Null),
    );
    f.insert("downstream_committed".into(), Value::from(committed as i64));
    f.insert(
        "terminal_state".into(),
        sn(&["terminal_state", "terminalState"]),
    );
    f.insert("usage_json".into(), usage_json);
    f.insert("wait_ms".into(), num(&["wait_ms", "waitMs"]));
    f.insert("ttft_ms".into(), num(&["ttft_ms", "ttftMs"]));
    f.insert("latency_ms".into(), num(&["latency_ms", "latencyMs"]));
    f.insert(
        "queue_wait_ms".into(),
        num(&["queue_wait_ms", "queueWaitMs"]),
    );
    f.insert(
        "scheduling_ms".into(),
        num(&["scheduling_ms", "schedulingMs"]),
    );
    f.insert("error_code".into(), sn(&["error_code", "errorCode"]));
    f.insert(
        "upstream_type".into(),
        sn(&["upstream_type", "upstreamType"]),
    );
    f.insert("error_details_json".into(), error_details_json);
    f.insert(
        "hop_request_id".into(),
        sn(&["hop_request_id", "hopRequestId"]),
    );
    f.insert(
        "provider_run_id".into(),
        sn(&["provider_run_id", "providerRunId"]),
    );
    f.insert("provider_turn_id".into(), provider_turn_id);
    f.insert(
        "provider_attempt_id".into(),
        normalize_provider_attempt_id(first(rec, &["provider_attempt_id", "providerAttemptId"]))
            .map(number_value)
            .unwrap_or(Value::Null),
    );
    f.insert(
        "provider_request_id".into(),
        sn(&["provider_request_id", "providerRequestId"]),
    );
    AttemptRecord {
        fields: f,
        attempt_no_raw: attempt_no,
    }
}

/// `mergeAttemptRecords(prev, next)`.
fn merge_attempt_records(prev: &AttemptRecord, next: &AttemptRecord) -> AttemptRecord {
    let mut out = prev.clone();
    let started = if truthy(prev.get("started_at")) {
        prev.get("started_at").clone()
    } else if truthy(next.get("started_at")) {
        next.get("started_at").clone()
    } else {
        Value::Null
    };
    out.fields.insert("started_at".into(), started);
    let committed = (truthy(prev.get("downstream_committed"))
        || truthy(next.get("downstream_committed"))) as i64;
    out.fields
        .insert("downstream_committed".into(), Value::from(committed));
    let nts = next.get("terminal_state");
    let ts = if !nts.is_null() && nts != &Value::String("started".into()) {
        nts.clone()
    } else if !prev.get("terminal_state").is_null() {
        prev.get("terminal_state").clone()
    } else {
        nts.clone()
    };
    out.fields.insert("terminal_state".into(), ts);
    for &(col, _) in REQUEST_ATTEMPT_COLUMNS {
        if matches!(
            col,
            "request_id" | "attempt_no" | "started_at" | "downstream_committed" | "terminal_state"
        ) {
            continue;
        }
        let v = if !next.get(col).is_null() {
            next.get(col).clone()
        } else {
            prev.get(col).clone()
        };
        out.fields.insert(col.into(), v);
    }
    out
}

/// `attemptToRow(norm)`.
fn attempt_to_row(norm: &AttemptRecord, now_iso: &str) -> Vec<Value> {
    let started = if truthy(norm.get("started_at")) {
        norm.get("started_at").clone()
    } else if truthy(norm.get("completed_at")) {
        norm.get("completed_at").clone()
    } else {
        Value::String(now_iso.to_string())
    };
    REQUEST_ATTEMPT_COLUMNS
        .iter()
        .map(|&(c, _)| match c {
            "started_at" => started.clone(),
            "downstream_committed" => Value::from(truthy(norm.get(c)) as i64),
            "attempt_no" => match norm.attempt_no_raw {
                Some(n) if n.is_nan() => Value::String("NaN".into()),
                _ => norm.get(c).clone(),
            },
            _ => norm.get(c).clone(),
        })
        .collect()
}

/// A normalised `request_log_debug` row (`normalizeDebugRecord`).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DebugRecord {
    pub request_id: String,
    pub ts: String,
    pub record_json: String,
}

/// `normalizeDebugRecord(requestId, ts, record, maxDebugBytes)` (`pg-log-writer.mjs:490`).
pub fn normalize_debug_record(
    request_id: &Value,
    ts: Option<&str>,
    record: &Value,
    max_debug_bytes: i64,
    now_iso: &str,
) -> DebugRecord {
    let request_id = strip_nul(&match request_id {
        Value::Null => String::new(),
        v => to_js_string(v),
    })
    .into_owned();
    let final_ts = strip_nul(ts.filter(|t| !t.is_empty()).unwrap_or(now_iso)).into_owned();
    let mut record_json = match record {
        Value::String(s) => strip_nul(s).into_owned(),
        Value::Null => safe_json_stringify(&Value::Object(Map::new())),
        v => safe_json_stringify(v),
    };
    let cap = max_debug_bytes.max(0) as usize;
    let byte_len = bytes(&record_json);
    if cap > 0 && byte_len > cap {
        let mut base = Map::new();
        base.insert("_truncated".into(), Value::Bool(true));
        base.insert("_original_bytes".into(), Value::from(byte_len as u64));
        base.insert("_max_bytes".into(), Value::from(cap as u64));
        let parsed;
        let meta: Option<&Map<String, Value>> = match record {
            Value::Object(o) => Some(o),
            Value::String(_)
                if byte_len <= 8 * 1024 * 1024 && js_trim_start(&record_json).starts_with('{') =>
            {
                parsed = serde_json::from_str::<Value>(&record_json).ok();
                parsed.as_ref().and_then(Value::as_object)
            }
            _ => None,
        };
        let with = |b: &Map<String, Value>, k: &str, v: Value| {
            let mut m = b.clone();
            m.insert(k.into(), v);
            m
        };
        let fits = |o: &Map<String, Value>| {
            bytes(&safe_json_stringify(&Value::Object(with(
                o,
                "preview",
                Value::String(String::new()),
            )))) < cap
        };
        if let Some(meta) = meta {
            if let Some(Value::Object(h)) = meta.get("headers") {
                let hdr = strip_nul(&safe_json_stringify(&Value::Object(h.clone()))).into_owned();
                if bytes(&hdr) <= 8192 {
                    if let Ok(Value::Object(cloned)) = serde_json::from_str::<Value>(&hdr) {
                        if fits(&with(&base, "headers", Value::Object(cloned.clone()))) {
                            base.insert("headers".into(), Value::Object(cloned));
                        }
                    }
                }
            }
            for k in [
                "id",
                "request_id",
                "ts",
                "status",
                "model",
                "path",
                "method",
                "error_code",
            ] {
                if let Some(v) = meta
                    .get(k)
                    .filter(|v| !v.is_null() && !v.is_object() && !v.is_array())
                {
                    let val = strip_nul_value(v);
                    if fits(&with(&base, k, val.clone())) {
                        base.insert(k.into(), val);
                    }
                }
            }
        }
        let base_json = safe_json_stringify(&Value::Object(with(
            &base,
            "preview",
            Value::String(String::new()),
        )));
        let base_bytes = bytes(&base_json);
        if base_bytes < cap {
            let room = cap - base_bytes;
            let mut preview: String = truncate_utf8_by_bytes(&record_json, room).to_string();
            let mut candidate = safe_json_stringify(&Value::Object(with(
                &base,
                "preview",
                Value::String(preview.clone()),
            )));
            while bytes(&candidate) > cap && !preview.is_empty() {
                let target = (utf16_len(&preview) as f64 * 0.75).floor() as usize;
                preview = utf16_head(&preview, target).to_string();
                candidate = safe_json_stringify(&Value::Object(with(
                    &base,
                    "preview",
                    Value::String(preview.clone()),
                )));
            }
            record_json = candidate;
        } else {
            let mut m = Map::new();
            m.insert("_truncated".into(), Value::Bool(true));
            m.insert("_original_bytes".into(), Value::from(byte_len as u64));
            let minimal = safe_json_stringify(&Value::Object(m));
            record_json = if bytes(&minimal) <= cap {
                minimal
            } else {
                "{\"_truncated\":true}".to_string()
            };
        }
    }
    DebugRecord {
        request_id,
        ts: final_ts,
        record_json,
    }
}

// ------------------------------------------------------------------ typed UNNEST parameters

/// A row value that cannot be sent (e.g. an integer beyond int8); Node's batch would fail on it
/// and its row-by-row fallback would drop exactly that row.
#[derive(Debug)]
struct Unsendable;

enum ColumnArray {
    Text(Vec<Option<String>>),
    Int4(Vec<Option<i32>>),
    Int8(Vec<Option<i64>>),
    Double(Vec<Option<f64>>),
}

/// `coerceUnnestValue(value, pgType)` for integer columns. Values PG would reject for the column
/// type (Node's batch then fails and its row fallback drops that row) are `Unsendable`.
fn coerce_int(v: &Value, t: ColType) -> Result<Option<i64>, Unsendable> {
    let n = match v {
        Value::Null => return Ok(None),
        Value::String(s) if s.is_empty() => return Ok(None),
        Value::Bool(b) => return Ok(Some(*b as i64)),
        Value::String(s) if s == "NaN" => return Ok(None),
        other => to_number(other),
    };
    if !n.is_finite() {
        return Ok(None);
    }
    let n = n.trunc();
    let in_range = match t {
        ColType::Integer => (i32::MIN as f64..=i32::MAX as f64).contains(&n),
        // 2^63 is the first f64 beyond i64::MAX.
        _ => (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&n),
    };
    if !in_range {
        return Err(Unsendable);
    }
    Ok(Some(n as i64))
}

fn coerce_double(v: &Value) -> Option<f64> {
    match v {
        Value::Null => None,
        Value::String(s) if s.is_empty() => None,
        other => {
            let n = to_number(other);
            n.is_finite().then_some(n)
        }
    }
}

fn coerce_text(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        Value::String(s) => Some(strip_nul(s).into_owned()),
        other => Some(strip_nul(&to_js_string(other)).into_owned()),
    }
}

fn check_row(cols: &[(&str, ColType)], row: &[Value]) -> Result<(), Unsendable> {
    for (i, &(_, t)) in cols.iter().enumerate() {
        if matches!(t, ColType::Integer | ColType::Bigint) {
            coerce_int(&row[i], t)?;
        }
    }
    Ok(())
}

fn build_arrays(cols: &[(&str, ColType)], rows: &[&[Value]]) -> Vec<ColumnArray> {
    cols.iter()
        .enumerate()
        .map(|(i, &(_, t))| match t {
            ColType::Text => ColumnArray::Text(rows.iter().map(|r| coerce_text(&r[i])).collect()),
            ColType::Integer => ColumnArray::Int4(
                rows.iter()
                    .map(|r| coerce_int(&r[i], t).unwrap_or(None).map(|n| n as i32))
                    .collect(),
            ),
            ColType::Bigint => ColumnArray::Int8(
                rows.iter()
                    .map(|r| coerce_int(&r[i], t).unwrap_or(None))
                    .collect(),
            ),
            ColType::Double => {
                ColumnArray::Double(rows.iter().map(|r| coerce_double(&r[i])).collect())
            }
        })
        .collect()
}

/// `buildUnnestInsert` SQL text.
pub fn unnest_insert_sql(table: &str, cols: &[(&str, ColType)], conflict: &str) -> String {
    let names: Vec<&str> = cols.iter().map(|c| c.0).collect();
    let args: Vec<String> = cols
        .iter()
        .enumerate()
        .map(|(i, c)| format!("${}::{}[]", i + 1, c.1.sql()))
        .collect();
    let suffix = if conflict.is_empty() {
        String::new()
    } else {
        format!(" {conflict}")
    };
    format!(
        "INSERT INTO {table} ({}) SELECT * FROM UNNEST({}){suffix}",
        names.join(", "),
        args.join(", ")
    )
}

fn prepare_usage(items: Vec<Map<String, Value>>, now: &str) -> Vec<Entry> {
    let mut out: Vec<Entry> = Vec::new();
    let mut by_id: HashMap<String, usize> = HashMap::new();
    for item in items {
        let req = item
            .get("request_id")
            .filter(|v| !v.is_null() && v.as_str() != Some(""))
            .map(to_js_string);
        if let Some(r) = &req {
            if let Some(&i) = by_id.get(r) {
                out[i].count += 1;
                continue;
            }
        }
        let row = usage_log_to_row(&item, now, &new_uuid);
        if let Some(r) = &req {
            by_id.insert(r.clone(), out.len());
        }
        out.push(Entry {
            row,
            count: 1,
            request_id: req,
        });
    }
    out
}

fn prepare_attempts(items: Vec<AttemptRecord>, now: &str) -> Vec<Entry> {
    let mut merged: Vec<(AttemptRecord, u64)> = Vec::new();
    let mut by_key: HashMap<String, usize> = HashMap::new();
    for item in items {
        let rid = item.request_id().clone();
        let no = item.attempt_no_raw;
        let key = format!(
            "{}\u{0}{}",
            if rid.is_null() {
                String::new()
            } else {
                to_js_string(&rid)
            },
            match no {
                None => String::new(),
                Some(n) => crate::jscompat_local::number_to_string(n),
            }
        );
        let keyed = truthy(&rid) && no.is_some();
        if keyed {
            if let Some(&i) = by_key.get(&key) {
                merged[i].0 = merge_attempt_records(&merged[i].0, &item);
                merged[i].1 += 1;
                continue;
            }
            by_key.insert(key, merged.len());
        }
        merged.push((item, 1));
    }
    merged.sort_by(|a, b| {
        let ra = if a.0.request_id().is_null() {
            String::new()
        } else {
            to_js_string(a.0.request_id())
        };
        let rb = if b.0.request_id().is_null() {
            String::new()
        } else {
            to_js_string(b.0.request_id())
        };
        match cmp_utf16(&ra, &rb) {
            std::cmp::Ordering::Equal => {
                let na = a.0.attempt_no_raw.filter(|n| !n.is_nan()).unwrap_or(0.0);
                let nb = b.0.attempt_no_raw.filter(|n| !n.is_nan()).unwrap_or(0.0);
                na.partial_cmp(&nb).unwrap_or(std::cmp::Ordering::Equal)
            }
            o => o,
        }
    });
    merged
        .into_iter()
        .map(|(rec, count)| Entry {
            request_id: rec.request_id().as_str().map(str::to_string),
            row: attempt_to_row(&rec, now),
            count,
        })
        .collect()
}

fn prepare_debug(items: Vec<DebugRecord>) -> Vec<Entry> {
    let mut by_id: HashMap<String, (DebugRecord, u64)> = HashMap::new();
    for it in items {
        match by_id.get_mut(&it.request_id) {
            Some(e) => {
                e.0 = it;
                e.1 += 1;
            }
            None => {
                by_id.insert(it.request_id.clone(), (it, 1));
            }
        }
    }
    let mut v: Vec<(DebugRecord, u64)> = by_id.into_values().collect();
    v.sort_by(|a, b| cmp_utf16(&a.0.request_id, &b.0.request_id));
    v.into_iter()
        .map(|(d, count)| Entry {
            request_id: Some(d.request_id.clone()),
            row: vec![
                Value::String(d.request_id),
                Value::String(d.ts),
                Value::String(d.record_json),
            ],
            count,
        })
        .collect()
}

fn array_json(a: &ColumnArray) -> Value {
    match a {
        ColumnArray::Text(v) => Value::Array(
            v.iter()
                .map(|x| x.clone().map(Value::String).unwrap_or(Value::Null))
                .collect(),
        ),
        ColumnArray::Int4(v) => Value::Array(
            v.iter()
                .map(|x| x.map(Value::from).unwrap_or(Value::Null))
                .collect(),
        ),
        ColumnArray::Int8(v) => Value::Array(
            v.iter()
                .map(|x| x.map(Value::from).unwrap_or(Value::Null))
                .collect(),
        ),
        ColumnArray::Double(v) => Value::Array(
            v.iter()
                .map(|x| x.map(number_value).unwrap_or(Value::Null))
                .collect(),
        ),
    }
}

/// The INSERT statements (SQL text + UNNEST parameter arrays as JSON) one channel batch sends
/// for the given queued records, in Node's order (usage_logs, request_attempts,
/// request_log_debug). Used by the golden tests against Node's `PgLogWriter`.
pub fn batch_statements(
    usage: Vec<Map<String, Value>>,
    attempts: &[Map<String, Value>],
    debug: Vec<DebugRecord>,
    now_iso: &str,
) -> Vec<(String, Value)> {
    let mut out = Vec::new();
    let tables = [
        (Table::Usage, prepare_usage(usage, now_iso)),
        (
            Table::Attempts,
            prepare_attempts(
                attempts.iter().map(normalize_attempt_record).collect(),
                now_iso,
            ),
        ),
        (Table::Debug, prepare_debug(debug)),
    ];
    for (table, entries) in tables {
        if entries.is_empty() {
            continue;
        }
        let rows: Vec<&[Value]> = entries.iter().map(|e| e.row.as_slice()).collect();
        let arrays = build_arrays(table.cols(), &rows);
        out.push((
            unnest_insert_sql(table.name(), table.cols(), table.conflict()),
            Value::Array(arrays.iter().map(array_json).collect()),
        ));
    }
    out
}

// ------------------------------------------------------------------ writer

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Table {
    Usage,
    Attempts,
    Debug,
}

impl Table {
    fn name(self) -> &'static str {
        match self {
            Table::Usage => "usage_logs",
            Table::Attempts => "request_attempts",
            Table::Debug => "request_log_debug",
        }
    }
    fn cols(self) -> &'static [(&'static str, ColType)] {
        match self {
            Table::Usage => USAGE_LOG_COLUMNS,
            Table::Attempts => REQUEST_ATTEMPT_COLUMNS,
            Table::Debug => REQUEST_DEBUG_COLUMNS,
        }
    }
    fn conflict(self) -> &'static str {
        match self {
            Table::Usage => USAGE_LOG_CONFLICT_SQL,
            Table::Attempts => REQUEST_ATTEMPT_CONFLICT_SQL,
            Table::Debug => REQUEST_DEBUG_CONFLICT_SQL,
        }
    }
}

/// One prepared row (+ how many queued records it stands for after de-duplication).
#[derive(Clone, Debug)]
struct Entry {
    row: Vec<Value>,
    count: u64,
    request_id: Option<String>,
}

/// Writer options (`PgLogWriter` constructor options; defaults = Node defaults).
#[derive(Clone, Debug)]
pub struct LogWriterOptions {
    pub batch_size: usize,
    pub flush_interval_ms: u64,
    pub max_pending: usize,
    pub concurrency: usize,
    pub synchronous_commit: bool,
    pub max_debug_bytes: i64,
    pub max_rows_per_query: usize,
}

impl LogWriterOptions {
    /// Node defaults plus `VM2API_LOG_SYNC_COMMIT` / `VM2API_PG_LOG_MAX_DEBUG_BYTES`.
    pub fn from_env(env: &dyn Env) -> Self {
        let max_debug = env
            .get("VM2API_PG_LOG_MAX_DEBUG_BYTES")
            .map(|v| string_to_number(&v))
            .filter(|n| n.is_finite())
            .map(|n| (n.trunc() as i64).clamp(0, 50 * 1024 * 1024))
            .unwrap_or(DEFAULT_MAX_DEBUG_BYTES);
        Self {
            batch_size: DEFAULT_BATCH_SIZE,
            flush_interval_ms: DEFAULT_FLUSH_INTERVAL_MS,
            max_pending: DEFAULT_MAX_PENDING,
            concurrency: DEFAULT_CONCURRENCY,
            synchronous_commit: crate::config::log_sync_commit_from_env(env),
            max_debug_bytes: max_debug,
            max_rows_per_query: DEFAULT_BATCH_SIZE.max(10_000),
        }
    }
}

impl Default for LogWriterOptions {
    fn default() -> Self {
        Self::from_env(&ProcessEnv)
    }
}

/// `stats()`.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LogWriterStats {
    pub queued: usize,
    pub enqueued: u64,
    pub flushed: u64,
    pub batches: u64,
    pub fallbacks: u64,
    pub overflow_direct: u64,
    pub dropped: u64,
    pub errors: u64,
    pub last_flush_ms: f64,
    pub last_flush_at: Option<String>,
    pub concurrency: usize,
    pub active_channels: usize,
    pub synchronous_commit: bool,
    pub queue_usage_logs: usize,
    pub queue_attempts: usize,
    pub queue_debug_records: usize,
    pub closed: bool,
}

#[derive(Default)]
struct Counters {
    enqueued: u64,
    flushed: u64,
    batches: u64,
    fallbacks: u64,
    overflow_direct: u64,
    dropped: u64,
    errors: u64,
    last_flush_ms: f64,
    last_flush_at: Option<String>,
}

/// One writer channel's queues. Every row of a request (its usage row, attempts, debug row and
/// later continuation merges) hashes to the same lane by request id, and a lane runs at most one
/// batch at a time, so writes for one request are applied in enqueue order (data.md 难点 7).
#[derive(Default)]
struct Lane {
    usage: VecDeque<(u64, Map<String, Value>)>,
    attempts: VecDeque<(u64, AttemptRecord)>,
    debug: VecDeque<(u64, DebugRecord)>,
    active: bool,
    /// Smallest enqueue sequence number in the running batch.
    batch_min: u64,
}

impl Lane {
    fn pending(&self) -> usize {
        self.usage.len() + self.attempts.len() + self.debug.len()
    }
    /// Smallest queued sequence number (`u64::MAX` when empty).
    fn front_seq(&self) -> u64 {
        [
            self.usage.front().map(|x| x.0),
            self.attempts.front().map(|x| x.0),
            self.debug.front().map(|x| x.0),
        ]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(u64::MAX)
    }
}

struct Queues {
    lanes: Vec<Lane>,
    seq: u64,
    active: usize,
    armed_at: Option<Instant>,
    urgent: bool,
    closing: bool,
    closed: bool,
    last_overflow_warn: Option<Instant>,
}

impl Queues {
    fn pending(&self) -> usize {
        self.lanes.iter().map(Lane::pending).sum()
    }
    fn count(&self, f: impl Fn(&Lane) -> usize) -> usize {
        self.lanes.iter().map(f).sum()
    }
    /// A lane is free to take a batch.
    fn idle_with_work(&self) -> bool {
        self.lanes.iter().any(|l| !l.active && l.pending() > 0)
    }
}

/// Lane of a request id (FNV-1a over the id bytes).
pub fn lane_of(request_id: &str, lanes: usize) -> usize {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in request_id.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    (h % lanes.max(1) as u64) as usize
}

/// `onError(table, phase, message)`.
pub type ErrorHook = Arc<dyn Fn(&str, &str, &str) + Send + Sync>;
/// `onFlushed(usageLogs, attempts, debugRecords)`.
pub type FlushedHook = Arc<dyn Fn(u64, u64, u64) + Send + Sync>;
/// Queued usage records, normalised attempts, normalised debug rows.
pub type QueuedRows = (
    Vec<Map<String, Value>>,
    Vec<Map<String, Value>>,
    Vec<DebugRecord>,
);

struct Inner {
    rt: tokio::runtime::Handle,
    db: Db,
    clock: SharedClock,
    opts: LogWriterOptions,
    q: Mutex<Queues>,
    counters: Mutex<Counters>,
    wake: Notify,
    idle: Notify,
    on_error: ErrorHook,
    on_flushed: Option<FlushedHook>,
}

/// Handle to the writer (cheap to clone).
#[derive(Clone)]
pub struct LogWriter {
    inner: Arc<Inner>,
}

pub(crate) fn new_uuid() -> String {
    use aes_gcm::aead::OsRng;
    use aes_gcm::aead::rand_core::RngCore;
    let mut b = [0u8; 16];
    OsRng.fill_bytes(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = hex::encode(b);
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

impl LogWriter {
    /// Start the writer (spawns its dispatcher on the current tokio runtime).
    pub fn start(db: Db, clock: SharedClock, opts: LogWriterOptions) -> LogWriter {
        Self::start_with_hooks(db, clock, opts, None, None)
    }

    /// `start` with `onError(table, phase, message)` / `onFlushed(usage, attempts, debug)` hooks.
    pub fn start_with_hooks(
        db: Db,
        clock: SharedClock,
        opts: LogWriterOptions,
        on_error: Option<ErrorHook>,
        on_flushed: Option<FlushedHook>,
    ) -> LogWriter {
        let opts = LogWriterOptions {
            batch_size: opts.batch_size.clamp(1, 10_000),
            flush_interval_ms: opts.flush_interval_ms.clamp(5, 60_000),
            max_pending: opts.max_pending.clamp(1, 500_000),
            concurrency: opts.concurrency.clamp(1, MAX_CONCURRENCY),
            max_rows_per_query: opts.max_rows_per_query.clamp(1, 50_000),
            ..opts
        };
        let lanes = opts.concurrency;
        let w = LogWriter {
            inner: Arc::new(Inner {
                rt: tokio::runtime::Handle::current(),
                db,
                clock,
                opts,
                q: Mutex::new(Queues {
                    lanes: (0..lanes).map(|_| Lane::default()).collect(),
                    seq: 0,
                    active: 0,
                    armed_at: None,
                    urgent: false,
                    closing: false,
                    closed: false,
                    last_overflow_warn: None,
                }),
                counters: Mutex::new(Counters::default()),
                wake: Notify::new(),
                idle: Notify::new(),
                on_error: on_error.unwrap_or_else(|| {
                    Arc::new(|table, phase, msg| {
                        tracing::warn!(table, phase, "pg-log-writer: {msg}");
                    })
                }),
                on_flushed,
            }),
        };
        let bg = w.clone();
        w.inner.rt.spawn(async move { bg.dispatcher().await });
        w
    }

    fn now_iso(&self) -> String {
        self.inner.clock.now_iso()
    }

    fn report(&self, table: &str, phase: &str, msg: &str) {
        (self.inner.on_error)(table, phase, msg);
    }

    pub fn pending(&self) -> usize {
        self.inner.q.lock().pending()
    }

    pub fn stats(&self) -> LogWriterStats {
        let q = self.inner.q.lock();
        let c = self.inner.counters.lock();
        LogWriterStats {
            queued: q.pending(),
            enqueued: c.enqueued,
            flushed: c.flushed,
            batches: c.batches,
            fallbacks: c.fallbacks,
            overflow_direct: c.overflow_direct,
            dropped: c.dropped,
            errors: c.errors,
            last_flush_ms: c.last_flush_ms,
            last_flush_at: c.last_flush_at.clone(),
            concurrency: self.inner.opts.concurrency,
            active_channels: q.active,
            synchronous_commit: self.inner.opts.synchronous_commit,
            queue_usage_logs: q.count(|l| l.usage.len()),
            queue_attempts: q.count(|l| l.attempts.len()),
            queue_debug_records: q.count(|l| l.debug.len()),
            closed: q.closed,
        }
    }

    /// `enqueueUsageLog(record, debugRecord)`.
    pub fn enqueue_usage_log(&self, record: Map<String, Value>, debug: Option<Value>) -> bool {
        let debug_row = debug.filter(|d| !d.is_null()).map(|d| {
            let req = first_truthy(&record, &["request_id"])
                .or_else(|| record.get("id"))
                .cloned()
                .unwrap_or(Value::Null);
            let ts = first_truthy(&record, &["created_at", "ts"]).map(to_js_string);
            normalize_debug_record(
                &req,
                ts.as_deref(),
                &d,
                self.inner.opts.max_debug_bytes,
                &self.now_iso(),
            )
        });
        let ok = self.enqueue(Table::Usage, Item::Usage(record));
        if let Some(d) = debug_row {
            self.enqueue(Table::Debug, Item::Debug(d));
        }
        ok
    }

    /// `enqueueAttempt(attempt)`.
    pub fn enqueue_attempt(&self, attempt: &Map<String, Value>) -> bool {
        self.enqueue(
            Table::Attempts,
            Item::Attempt(normalize_attempt_record(attempt)),
        )
    }

    /// `mergeToolContinuationInQueue(parentRequestId, { durationMs, continuation })`: merge into a
    /// parent row still queued; `false` when the parent already left the queue.
    pub fn merge_tool_continuation_in_queue(
        &self,
        parent_request_id: &str,
        duration_ms: f64,
        continuation: Option<Value>,
    ) -> bool {
        let target = js_trim(parent_request_id).to_string();
        if target.is_empty() {
            return false;
        }
        let max_debug = self.inner.opts.max_debug_bytes;
        let now_iso = self.now_iso();
        let mut guard = self.inner.q.lock();
        if guard.closed {
            return false;
        }
        let lane_ix = lane_of(&target, guard.lanes.len());
        let q = &mut guard.lanes[lane_ix];
        let Some(ui) = q.usage.iter().position(|(_, it)| {
            it.get("request_id").map(to_js_string_or_empty).as_deref() == Some(target.as_str())
        }) else {
            return false;
        };
        let has_cont = continuation
            .as_ref()
            .is_some_and(|c| c.is_object() || c.is_array());
        let mut debug_idx: Option<usize> = None;
        if has_cont {
            debug_idx = q.debug.iter().rposition(|(_, d)| d.request_id == target);
            if q.usage[ui].1.get("log_mode").and_then(Value::as_str) == Some("debug")
                && debug_idx.is_none()
            {
                return false;
            }
        }
        let delta = if duration_ms.is_finite() && duration_ms > 0.0 {
            duration_ms.trunc()
        } else {
            0.0
        };
        if delta > 0.0 {
            let cur = crate::jscompat_local::number_or_zero(q.usage[ui].1.get("duration_ms"));
            q.usage[ui]
                .1
                .insert("duration_ms".into(), number_value(cur + delta));
        }
        if has_cont {
            let cont = continuation.unwrap_or(Value::Null);
            match debug_idx {
                Some(di) => {
                    let dbg = q.debug[di].1.clone();
                    if !dbg.record_json.is_empty() {
                        if let Ok(Value::Object(mut rec)) =
                            serde_json::from_str::<Value>(&dbg.record_json)
                        {
                            if !rec.get("_truncated").is_some_and(truthy) {
                                if delta > 0.0 {
                                    let cur = crate::jscompat_local::number_or_zero(
                                        rec.get("duration_ms"),
                                    );
                                    rec.insert("duration_ms".into(), number_value(cur + delta));
                                }
                                let mut hop = rec
                                    .get("hop_meta")
                                    .and_then(Value::as_object)
                                    .cloned()
                                    .unwrap_or_default();
                                let mut list = hop
                                    .get("tool_continuations")
                                    .and_then(Value::as_array)
                                    .cloned()
                                    .unwrap_or_default();
                                if list.len() < 64 {
                                    list.push(cont);
                                }
                                hop.insert("tool_continuations".into(), Value::Array(list));
                                rec.insert("hop_meta".into(), Value::Object(hop));
                                let ts = rec
                                    .get("ts")
                                    .filter(|v| truthy(v))
                                    .map(to_js_string)
                                    .unwrap_or_else(|| {
                                        if dbg.ts.is_empty() {
                                            now_iso.clone()
                                        } else {
                                            dbg.ts.clone()
                                        }
                                    });
                                q.debug[di].1 = normalize_debug_record(
                                    &Value::String(target.clone()),
                                    Some(&ts),
                                    &Value::Object(rec),
                                    max_debug,
                                    &now_iso,
                                );
                            }
                        }
                    }
                }
                None => {
                    let parent = &q.usage[ui].1;
                    let ts = first_truthy(parent, &["created_at", "ts"])
                        .map(to_js_string)
                        .or_else(|| cont.get("ts").filter(|v| truthy(v)).map(to_js_string))
                        .unwrap_or_else(|| now_iso.clone());
                    let dur = crate::jscompat_local::number_or_zero(parent.get("duration_ms"));
                    let dur = if dur == 0.0 { delta } else { dur };
                    let mut rec = Map::new();
                    rec.insert("request_id".into(), Value::String(target.clone()));
                    rec.insert("ts".into(), Value::String(ts.clone()));
                    rec.insert("duration_ms".into(), number_value(dur));
                    let mut hop = Map::new();
                    hop.insert("tool_continuations".into(), Value::Array(vec![cont]));
                    rec.insert("hop_meta".into(), Value::Object(hop));
                    let row = normalize_debug_record(
                        &Value::String(target.clone()),
                        Some(&ts),
                        &Value::Object(rec),
                        max_debug,
                        &now_iso,
                    );
                    drop(guard);
                    self.enqueue(Table::Debug, Item::Debug(row));
                }
            }
        }
        true
    }

    /// Tool-continuation merge with Node's fallback chain (`admin/request-log.mjs:1381-1411`):
    /// in-queue merge when the parent is still buffered; otherwise wait for the flush barrier
    /// and merge into the stored rows. The stored-row merge runs in one transaction holding a
    /// per-parent advisory lock, so concurrent continuations of one parent never overwrite each
    /// other (Node's read→modify→write here had no lock; data.md 难点 7).
    pub async fn merge_tool_continuation(
        &self,
        parent_request_id: &str,
        duration_ms: f64,
        continuation: Option<Value>,
    ) -> crate::Result<bool> {
        if self.merge_tool_continuation_in_queue(
            parent_request_id,
            duration_ms,
            continuation.clone(),
        ) {
            return Ok(true);
        }
        // The parent's rows all live in one lane: wait for that lane only (not the whole writer).
        self.flush_request(js_trim(parent_request_id)).await;
        self.merge_tool_continuation_db(parent_request_id, duration_ms, continuation)
            .await
    }

    /// `UsageLogsRepo.mergeToolContinuation` (`db/repos/usage-logs-repo.mjs:674`), serialised per parent.
    pub async fn merge_tool_continuation_db(
        &self,
        parent_request_id: &str,
        duration_ms: f64,
        continuation: Option<Value>,
    ) -> crate::Result<bool> {
        if parent_request_id.is_empty() {
            return Ok(false);
        }
        let delta = if duration_ms.is_finite() && duration_ms > 0.0 {
            duration_ms.trunc() as i64
        } else {
            0
        };
        let now_iso = self.now_iso();
        let mut conn = self.inner.db.write().await?;
        let tx = conn.transaction().await?;
        tx.execute(
            "SELECT pg_advisory_xact_lock(hashtext('vm2store:tool_continuation'), hashtext($1))",
            &[&parent_request_id],
        )
        .await?;
        let mut updated = false;
        if delta > 0 {
            updated = tx
                .execute(
                    "UPDATE usage_logs SET duration_ms = COALESCE(duration_ms, 0) + $1 WHERE request_id = $2",
                    &[&delta, &parent_request_id],
                )
                .await?
                > 0;
        }
        if let Some(cont) = continuation.filter(|c| c.is_object() || c.is_array()) {
            let dbg: Option<String> = tx
                .query_opt(
                    "SELECT record_json FROM request_log_debug WHERE request_id = $1",
                    &[&parent_request_id],
                )
                .await?
                .and_then(|r| r.get::<_, Option<String>>(0))
                .filter(|s| !s.is_empty());
            let upsert = "INSERT INTO request_log_debug (request_id, ts, record_json) VALUES ($1, $2, $3) \
                          ON CONFLICT(request_id) DO UPDATE SET ts = excluded.ts, record_json = excluded.record_json";
            match dbg {
                Some(raw) => {
                    if let Ok(Value::Object(mut rec)) = serde_json::from_str::<Value>(&raw) {
                        if delta > 0 {
                            let cur = crate::jscompat_local::number_or_zero(rec.get("duration_ms"));
                            rec.insert("duration_ms".into(), number_value(cur + delta as f64));
                        }
                        let mut hop = rec
                            .get("hop_meta")
                            .and_then(Value::as_object)
                            .cloned()
                            .unwrap_or_default();
                        let mut list = hop
                            .get("tool_continuations")
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default();
                        if list.len() < 64 {
                            list.push(cont);
                        }
                        hop.insert("tool_continuations".into(), Value::Array(list));
                        rec.insert("hop_meta".into(), Value::Object(hop));
                        let ts = rec
                            .get("ts")
                            .filter(|v| truthy(v))
                            .map(to_js_string)
                            .unwrap_or_else(|| now_iso.clone());
                        let text = json_stringify(&Value::Object(rec));
                        tx.execute(upsert, &[&parent_request_id, &ts, &text])
                            .await?;
                        updated = true;
                    }
                }
                None => {
                    let parent = tx
                        .query_opt(
                            "SELECT created_at, duration_ms FROM usage_logs WHERE request_id = $1",
                            &[&parent_request_id],
                        )
                        .await?;
                    if let Some(p) = parent {
                        let created: String = p.get(0);
                        let dur: Option<i64> = p.get(1);
                        let ts = if !created.is_empty() {
                            created
                        } else {
                            cont.get("ts")
                                .filter(|v| truthy(v))
                                .map(to_js_string)
                                .unwrap_or_else(|| now_iso.clone())
                        };
                        let mut rec = Map::new();
                        rec.insert(
                            "request_id".into(),
                            Value::String(parent_request_id.to_string()),
                        );
                        rec.insert("ts".into(), Value::String(ts.clone()));
                        rec.insert(
                            "duration_ms".into(),
                            Value::from(dur.filter(|d| *d != 0).unwrap_or(delta)),
                        );
                        let mut hop = Map::new();
                        hop.insert("tool_continuations".into(), Value::Array(vec![cont]));
                        rec.insert("hop_meta".into(), Value::Object(hop));
                        tx.execute(
                            upsert,
                            &[
                                &parent_request_id,
                                &ts,
                                &json_stringify(&Value::Object(rec)),
                            ],
                        )
                        .await?;
                        updated = true;
                    }
                }
            }
        }
        tx.commit().await?;
        Ok(updated)
    }

    /// Copy of the queued rows (diagnostics and tests): usage records, normalised attempts,
    /// normalised debug rows.
    pub fn queued_snapshot(&self) -> QueuedRows {
        let q = self.inner.q.lock();
        fn ordered<T: Clone, U>(
            q: &Queues,
            pick: impl Fn(&Lane) -> &VecDeque<(u64, T)>,
            map: impl Fn(&T) -> U,
        ) -> Vec<U> {
            let mut all: Vec<(u64, U)> = q
                .lanes
                .iter()
                .flat_map(|l| {
                    pick(l)
                        .iter()
                        .map(|(s, v)| (*s, map(v)))
                        .collect::<Vec<_>>()
                })
                .collect();
            all.sort_by_key(|(s, _)| *s);
            all.into_iter().map(|(_, v)| v).collect()
        }
        (
            ordered(&q, |l| &l.usage, |u| u.clone()),
            ordered(&q, |l| &l.attempts, |a| a.fields.clone()),
            ordered(&q, |l| &l.debug, |d| d.clone()),
        )
    }

    fn enqueue(&self, table: Table, item: Item) -> bool {
        let mut q = self.inner.q.lock();
        if q.closed {
            self.inner.counters.lock().dropped += 1;
            return false;
        }
        let overflowing = q.pending() >= self.inner.opts.max_pending;
        if overflowing {
            self.dispatch_locked(&mut q, true);
            self.inner.counters.lock().overflow_direct += 1;
            if q.pending() >= self.inner.opts.max_pending {
                if table == Table::Debug {
                    self.inner.counters.lock().dropped += 1;
                    self.warn_overflow(&mut q, table);
                    return false;
                }
                // Shed the oldest queued debug row (any lane) before refusing a usage/attempt row.
                let oldest = q
                    .lanes
                    .iter()
                    .enumerate()
                    .filter_map(|(i, l)| l.debug.front().map(|(s, _)| (*s, i)))
                    .min();
                if let Some((_, li)) = oldest {
                    q.lanes[li].debug.pop_front();
                    self.inner.counters.lock().dropped += 1;
                    self.warn_overflow(&mut q, Table::Debug);
                } else {
                    self.inner.counters.lock().dropped += 1;
                    self.warn_overflow(&mut q, table);
                    return false;
                }
            }
        }
        self.inner.counters.lock().enqueued += 1;
        q.seq += 1;
        let seq = q.seq;
        let lanes = q.lanes.len();
        match item {
            Item::Usage(r) => {
                let key = first_truthy(&r, &["request_id", "id"])
                    .map(to_js_string)
                    .unwrap_or_default();
                q.lanes[lane_of(&key, lanes)].usage.push_back((seq, r))
            }
            Item::Attempt(a) => {
                let key = a
                    .fields
                    .get("request_id")
                    .map(to_js_string_or_empty)
                    .unwrap_or_default();
                q.lanes[lane_of(&key, lanes)].attempts.push_back((seq, a))
            }
            Item::Debug(d) => {
                let li = lane_of(&d.request_id, lanes);
                q.lanes[li].debug.push_back((seq, d))
            }
        }
        if q.armed_at.is_none() {
            q.armed_at = Some(Instant::now());
        }
        if overflowing || q.pending() >= self.inner.opts.batch_size {
            q.urgent = true;
        }
        drop(q);
        self.inner.wake.notify_one();
        true
    }

    fn warn_overflow(&self, q: &mut Queues, table: Table) {
        let now = Instant::now();
        if q.last_overflow_warn
            .is_some_and(|t| now.duration_since(t) < Duration::from_secs(5))
        {
            return;
        }
        q.last_overflow_warn = Some(now);
        self.report(
            table.name(),
            "overflow_drop",
            &format!(
                "PgLogWriter queue full (maxPending={}), dropping {} row",
                self.inner.opts.max_pending,
                table.name()
            ),
        );
    }

    /// `_dispatchFlushChannels`: start channels while some are free and rows are queued.
    fn dispatch_locked(&self, q: &mut Queues, force: bool) {
        let due = force
            || q.urgent
            || q.closing
            || q.armed_at.is_some_and(|t| {
                t.elapsed() >= Duration::from_millis(self.inner.opts.flush_interval_ms)
            });
        if !due {
            return;
        }
        let bs = self.inner.opts.batch_size;
        for li in 0..q.lanes.len() {
            let lane = &mut q.lanes[li];
            if lane.active || lane.pending() == 0 {
                continue;
            }
            lane.batch_min = lane.front_seq();
            let usage: Vec<_> = lane
                .usage
                .drain(..lane.usage.len().min(bs))
                .map(|x| x.1)
                .collect();
            let attempts: Vec<_> = lane
                .attempts
                .drain(..lane.attempts.len().min(bs))
                .map(|x| x.1)
                .collect();
            let debug: Vec<_> = lane
                .debug
                .drain(..lane.debug.len().min(bs))
                .map(|x| x.1)
                .collect();
            lane.active = true;
            q.active += 1;
            let w = self.clone();
            self.inner.rt.spawn(async move {
                w.execute_flush_channel(usage, attempts, debug).await;
                let mut q = w.inner.q.lock();
                q.lanes[li].active = false;
                q.active -= 1;
                if q.pending() > 0 {
                    if q.pending() >= w.inner.opts.batch_size
                        || q.pending() >= w.inner.opts.max_pending
                    {
                        q.urgent = true;
                    } else {
                        q.armed_at = Some(Instant::now());
                    }
                }
                drop(q);
                w.inner.wake.notify_one();
                w.inner.idle.notify_waiters();
            });
        }
        q.urgent = false;
        q.armed_at = if q.pending() > 0 {
            Some(Instant::now())
        } else {
            None
        };
    }

    async fn dispatcher(&self) {
        loop {
            let wait = {
                let mut q = self.inner.q.lock();
                if q.closed && q.pending() == 0 {
                    return;
                }
                self.dispatch_locked(&mut q, false);
                match q.armed_at {
                    Some(t) if q.idle_with_work() => {
                        let due = t + Duration::from_millis(self.inner.opts.flush_interval_ms);
                        Some(due.saturating_duration_since(Instant::now()))
                    }
                    _ => None,
                }
            };
            match wait {
                Some(d) => {
                    tokio::select! {
                        _ = self.inner.wake.notified() => {}
                        _ = tokio::time::sleep(d) => {}
                    }
                }
                None => self.inner.wake.notified().await,
            }
        }
    }

    /// Drain barrier: dispatch everything queued and wait until no channel is running.
    pub async fn flush(&self) -> LogWriterStats {
        loop {
            let notified = self.inner.idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut q = self.inner.q.lock();
                if q.pending() > 0 && !q.closed {
                    self.dispatch_locked(&mut q, true);
                }
                if q.active == 0 && (q.pending() == 0 || q.closed) {
                    break;
                }
            }
            notified.await;
        }
        self.stats()
    }

    /// Drain barrier for one request: dispatch its lane and wait until that lane has written
    /// everything queued before the call (other lanes keep running).
    pub async fn flush_request(&self, request_id: &str) {
        // Only rows enqueued before this call: a busy lane that keeps receiving rows must not
        // keep the caller waiting.
        let target = self.inner.q.lock().seq;
        loop {
            let notified = self.inner.idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut q = self.inner.q.lock();
                let li = lane_of(request_id, q.lanes.len());
                let queued_old = q.lanes[li].front_seq() <= target;
                if queued_old && !q.closed {
                    self.dispatch_locked(&mut q, true);
                }
                let lane = &q.lanes[li];
                let active_old = lane.active && lane.batch_min <= target;
                let queued_old = lane.front_seq() <= target && !q.closed;
                if !active_old && !queued_old {
                    break;
                }
            }
            notified.await;
        }
    }

    /// Graceful shutdown: stop timers, drain, then reject further rows.
    pub async fn close(&self) -> LogWriterStats {
        {
            let mut q = self.inner.q.lock();
            if q.closed {
                drop(q);
                return self.stats();
            }
            q.closing = true;
        }
        self.flush().await;
        {
            let mut q = self.inner.q.lock();
            q.closed = true;
            q.closing = false;
        }
        self.inner.wake.notify_one();
        self.stats()
    }

    // -------------------------------------------------------------- channel execution

    /// Drop rows that can never be sent (Node's row fallback would drop them).
    fn drop_unsendable(&self, table: Table, entries: Vec<Entry>) -> Vec<Entry> {
        let mut keep = Vec::with_capacity(entries.len());
        for e in entries {
            if check_row(table.cols(), &e.row).is_ok() {
                keep.push(e);
            } else {
                {
                    let mut c = self.inner.counters.lock();
                    c.errors += 1;
                    c.dropped += e.count;
                }
                self.report(
                    table.name(),
                    "fallback_row",
                    &format!(
                        "value out of range for column type (request {:?})",
                        e.request_id
                    ),
                );
            }
        }
        keep
    }

    async fn exec_insert<C: deadpool_postgres::GenericClient>(
        &self,
        client: &C,
        table: Table,
        rows: &[&Entry],
    ) -> Result<u64, tokio_postgres::Error> {
        let row_refs: Vec<&[Value]> = rows.iter().map(|e| e.row.as_slice()).collect();
        let arrays = build_arrays(table.cols(), &row_refs);
        let params: Vec<&(dyn ToSql + Sync)> = arrays
            .iter()
            .map(|a| match a {
                ColumnArray::Text(v) => v as &(dyn ToSql + Sync),
                ColumnArray::Int4(v) => v as &(dyn ToSql + Sync),
                ColumnArray::Int8(v) => v as &(dyn ToSql + Sync),
                ColumnArray::Double(v) => v as &(dyn ToSql + Sync),
            })
            .collect();
        let sql = unnest_insert_sql(table.name(), table.cols(), table.conflict());
        client.execute(sql.as_str(), &params).await
    }

    /// `_queryWithSyncCommit` for one insert outside the channel transaction.
    async fn exec_standalone(&self, table: Table, rows: &[&Entry]) -> Result<(), String> {
        let mut conn = self.inner.db.log().await.map_err(|e| e.to_string())?;
        if self.inner.opts.synchronous_commit {
            return self
                .exec_insert(&conn, table, rows)
                .await
                .map(|_| ())
                .map_err(|e| db_msg(&e));
        }
        let tx = conn.transaction().await.map_err(|e| db_msg(&e))?;
        tx.batch_execute("SET LOCAL synchronous_commit = off")
            .await
            .map_err(|e| db_msg(&e))?;
        self.exec_insert(&tx, table, rows)
            .await
            .map_err(|e| db_msg(&e))?;
        tx.commit().await.map_err(|e| db_msg(&e))
    }

    /// `_executeRowsFallback`.
    async fn rows_fallback(&self, table: Table, chunk: &[Entry]) -> u64 {
        let mut total = 0;
        for e in chunk {
            match self.exec_standalone(table, &[e]).await {
                Ok(()) => {
                    self.inner.counters.lock().flushed += e.count;
                    total += e.count;
                }
                Err(msg) => {
                    {
                        let mut c = self.inner.counters.lock();
                        c.errors += 1;
                        c.dropped += e.count;
                    }
                    self.report(table.name(), "fallback_row", &msg);
                }
            }
        }
        total
    }

    /// `_executeChunkedBatch`.
    async fn chunked_batch(&self, table: Table, entries: &[Entry]) -> u64 {
        let max_rows = self.inner.opts.max_rows_per_query;
        let mut total = 0;
        for chunk in entries.chunks(max_rows) {
            let refs: Vec<&Entry> = chunk.iter().collect();
            match self.exec_standalone(table, &refs).await {
                Ok(()) => {
                    let n: u64 = chunk.iter().map(|e| e.count).sum();
                    self.inner.counters.lock().flushed += n;
                    total += n;
                }
                Err(msg) => {
                    {
                        let mut c = self.inner.counters.lock();
                        c.errors += 1;
                        c.fallbacks += 1;
                    }
                    self.report(table.name(), "batch", &msg);
                    total += self.rows_fallback(table, chunk).await;
                }
            }
        }
        total
    }

    /// `_replayAfterTxAbort`.
    async fn replay_after_abort(
        &self,
        table: Table,
        entries: &[Entry],
        failed_offset: usize,
    ) -> u64 {
        let max_rows = self.inner.opts.max_rows_per_query;
        let mut total = 0;
        if failed_offset > 0 {
            total += self.chunked_batch(table, &entries[..failed_offset]).await;
        }
        let end = (failed_offset + max_rows).min(entries.len());
        total += self
            .rows_fallback(table, &entries[failed_offset..end])
            .await;
        if end < entries.len() {
            total += self.chunked_batch(table, &entries[end..]).await;
        }
        total
    }

    /// `_runChunksOnClient`: `Ok(flushed)` or `Err(offset)` when a chunk failed without savepoint.
    async fn run_chunks_on_client(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        table: Table,
        entries: &[Entry],
        savepoint: Option<&str>,
    ) -> Result<Result<u64, usize>, tokio_postgres::Error> {
        let max_rows = self.inner.opts.max_rows_per_query;
        let mut flushed = 0;
        for (ci, chunk) in entries.chunks(max_rows).enumerate() {
            let offset = ci * max_rows;
            let refs: Vec<&Entry> = chunk.iter().collect();
            if let Some(sp) = savepoint {
                tx.batch_execute(&format!("SAVEPOINT {sp}")).await?;
            }
            match self.exec_insert(tx, table, &refs).await {
                Ok(_) => {
                    if let Some(sp) = savepoint {
                        tx.batch_execute(&format!("RELEASE SAVEPOINT {sp}")).await?;
                    }
                    flushed += chunk.iter().map(|e| e.count).sum::<u64>();
                }
                Err(err) => {
                    {
                        let mut c = self.inner.counters.lock();
                        c.errors += 1;
                        c.fallbacks += 1;
                    }
                    self.report(table.name(), "batch", &db_msg(&err));
                    let Some(sp) = savepoint else {
                        return Ok(Err(offset));
                    };
                    tx.batch_execute(&format!("ROLLBACK TO SAVEPOINT {sp}"))
                        .await?;
                    tx.batch_execute(&format!("RELEASE SAVEPOINT {sp}")).await?;
                    let row_sp = format!("{sp}_row");
                    for e in chunk {
                        tx.batch_execute(&format!("SAVEPOINT {row_sp}")).await?;
                        match self.exec_insert(tx, table, &[e]).await {
                            Ok(_) => {
                                tx.batch_execute(&format!("RELEASE SAVEPOINT {row_sp}"))
                                    .await?;
                                flushed += e.count;
                            }
                            Err(row_err) => {
                                tx.batch_execute(&format!("ROLLBACK TO SAVEPOINT {row_sp}"))
                                    .await?;
                                tx.batch_execute(&format!("RELEASE SAVEPOINT {row_sp}"))
                                    .await?;
                                {
                                    let mut c = self.inner.counters.lock();
                                    c.errors += 1;
                                    c.dropped += e.count;
                                }
                                self.report(table.name(), "fallback_row", &db_msg(&row_err));
                            }
                        }
                    }
                }
            }
        }
        Ok(Ok(flushed))
    }

    /// `_executeChannelTx`.
    async fn channel_tx(
        &self,
        usage: &[Entry],
        attempts: &[Entry],
        debug: &[Entry],
    ) -> (u64, u64, u64) {
        let (mut uf, mut af, mut df) = (0u64, 0u64, 0u64);
        let mut failed_usage: Option<usize> = None;
        let mut failed_attempt: Option<usize> = None;
        let mut tx_failed_early: Option<String> = None;
        let res: Result<(), tokio_postgres::Error> = async {
            let mut conn = match self.inner.db.log().await {
                Ok(c) => c,
                Err(e) => {
                    tx_failed_early = Some(e.to_string());
                    return Ok(());
                }
            };
            let tx = conn.transaction().await?;
            if !self.inner.opts.synchronous_commit {
                tx.batch_execute("SET LOCAL synchronous_commit = off")
                    .await?;
            }
            if !usage.is_empty() {
                match self
                    .run_chunks_on_client(&tx, Table::Usage, usage, None)
                    .await?
                {
                    Ok(n) => uf = n,
                    Err(off) => {
                        failed_usage = Some(off);
                        let _ = tx.rollback().await;
                        return Ok(());
                    }
                }
            }
            if !attempts.is_empty() {
                let sp = (!usage.is_empty()).then_some("sp_attempts");
                match self
                    .run_chunks_on_client(&tx, Table::Attempts, attempts, sp)
                    .await?
                {
                    Ok(n) => af = n,
                    Err(off) => {
                        failed_attempt = Some(off);
                        let _ = tx.rollback().await;
                        return Ok(());
                    }
                }
            }
            if !debug.is_empty() {
                if let Ok(n) = self
                    .run_chunks_on_client(&tx, Table::Debug, debug, Some("sp_debug"))
                    .await?
                {
                    df = n;
                }
            }
            tx.commit().await?;
            self.inner.counters.lock().flushed += uf + af + df;
            Ok(())
        }
        .await;
        let tx_err = match (res, tx_failed_early) {
            (Err(e), _) => Some(db_msg(&e)),
            (Ok(()), Some(msg)) => Some(msg),
            (Ok(()), None) => None,
        };
        if let Some(msg) = tx_err {
            uf = 0;
            af = 0;
            df = 0;
            if failed_usage.is_none() && failed_attempt.is_none() {
                {
                    let mut c = self.inner.counters.lock();
                    c.errors += 1;
                    c.fallbacks += 1;
                }
                if !usage.is_empty() {
                    self.report("usage_logs", "tx", &msg);
                    failed_usage = Some(0);
                } else if !attempts.is_empty() {
                    self.report("request_attempts", "tx", &msg);
                    failed_attempt = Some(0);
                } else if !debug.is_empty() {
                    self.report("request_log_debug", "tx", &msg);
                    df = self.rows_fallback(Table::Debug, debug).await;
                }
            }
        }
        if let Some(off) = failed_usage {
            uf = self.replay_after_abort(Table::Usage, usage, off).await;
            af = if attempts.is_empty() {
                0
            } else {
                self.chunked_batch(Table::Attempts, attempts).await
            };
            df = if debug.is_empty() {
                0
            } else {
                self.chunked_batch(Table::Debug, debug).await
            };
        } else if let Some(off) = failed_attempt {
            af = self
                .replay_after_abort(Table::Attempts, attempts, off)
                .await;
            df = if debug.is_empty() {
                0
            } else {
                self.chunked_batch(Table::Debug, debug).await
            };
        }
        (uf, af, df)
    }

    /// `_executeFlushChannel`.
    async fn execute_flush_channel(
        &self,
        usage: Vec<Map<String, Value>>,
        attempts: Vec<AttemptRecord>,
        debug: Vec<DebugRecord>,
    ) {
        let started = Instant::now();
        let now = self.now_iso();
        let usage = self.drop_unsendable(
            Table::Usage,
            if usage.is_empty() {
                Vec::new()
            } else {
                prepare_usage(usage, &now)
            },
        );
        let attempts = self.drop_unsendable(
            Table::Attempts,
            if attempts.is_empty() {
                Vec::new()
            } else {
                prepare_attempts(attempts, &now)
            },
        );
        let debug = if debug.is_empty() {
            Vec::new()
        } else {
            prepare_debug(debug)
        };
        let tables = (!usage.is_empty()) as usize
            + (!attempts.is_empty()) as usize
            + (!debug.is_empty()) as usize;
        let (mut uf, mut af, mut df) = self.write_tables(&usage, &attempts, &debug, tables).await;
        // V4c (PG restart): Node's row fallback drops a batch whose writes failed because
        // PostgreSQL went away. When the database is unreachable and the batch did not land in
        // full, hold it (the lane stays busy; newer rows queue behind it, bounded by
        // `max_pending`) until PostgreSQL answers again, then write it once more. Every insert is
        // idempotent (`ON CONFLICT (request_id) DO NOTHING` / `(request_id, attempt_no) DO
        // UPDATE` / `(request_id) DO UPDATE`), so rows that did land are not written twice.
        let total = (usage.len() + attempts.len() + debug.len()) as u64;
        if tables > 0 && uf + af + df < total && !self.db_alive().await && self.wait_for_db().await
        {
            (uf, af, df) = self.write_tables(&usage, &attempts, &debug, tables).await;
        }
        {
            let mut c = self.inner.counters.lock();
            c.batches += 1;
            c.last_flush_ms = (started.elapsed().as_secs_f64() * 1_000_000.0).round() / 1000.0;
            c.last_flush_at = Some(self.now_iso());
        }
        if uf + af + df > 0 {
            if let Some(h) = &self.inner.on_flushed {
                h(uf, af, df);
            }
        }
    }

    /// One `SELECT 1` on a log connection (bounded): is PostgreSQL answering?
    async fn db_alive(&self) -> bool {
        let probe = async {
            match self.inner.db.log().await {
                Ok(c) => c.simple_query("SELECT 1").await.is_ok(),
                Err(_) => false,
            }
        };
        tokio::time::timeout(Duration::from_secs(5), probe)
            .await
            .unwrap_or(false)
    }

    /// Wait (1 s polls) until PostgreSQL answers again: at most [`DB_WAIT_MAX`], or
    /// [`DB_WAIT_CLOSING`] once the writer is closing (shutdown keeps its own drain deadline).
    /// Returns whether the database is back.
    async fn wait_for_db(&self) -> bool {
        let started = Instant::now();
        self.report(
            "usage_logs",
            "db_wait",
            "PostgreSQL unreachable: holding the batch until it is back",
        );
        loop {
            let closing = {
                let q = self.inner.q.lock();
                q.closing || q.closed
            };
            let limit = if closing {
                DB_WAIT_CLOSING
            } else {
                DB_WAIT_MAX
            };
            if started.elapsed() >= limit {
                return false;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
            if self.db_alive().await {
                return true;
            }
        }
    }

    async fn write_tables(
        &self,
        usage: &[Entry],
        attempts: &[Entry],
        debug: &[Entry],
        tables: usize,
    ) -> (u64, u64, u64) {
        let use_tx = !self.inner.opts.synchronous_commit || tables > 1;
        if tables == 0 {
            (0, 0, 0)
        } else if use_tx {
            self.channel_tx(usage, attempts, debug).await
        } else {
            let uf = if usage.is_empty() {
                0
            } else {
                self.chunked_batch(Table::Usage, usage).await
            };
            let af = if attempts.is_empty() {
                0
            } else {
                self.chunked_batch(Table::Attempts, attempts).await
            };
            let df = if debug.is_empty() {
                0
            } else {
                self.chunked_batch(Table::Debug, debug).await
            };
            (uf, af, df)
        }
    }
}

/// How long a batch is held while PostgreSQL is unreachable (V4c), and the bound once closing.
pub const DB_WAIT_MAX: Duration = Duration::from_secs(600);
pub const DB_WAIT_CLOSING: Duration = Duration::from_secs(3);

enum Item {
    Usage(Map<String, Value>),
    Attempt(AttemptRecord),
    Debug(DebugRecord),
}

/// `String(v || '')`.
fn to_js_string_or_empty(v: &Value) -> String {
    if truthy(v) {
        to_js_string(v)
    } else {
        String::new()
    }
}

fn db_msg(e: &tokio_postgres::Error) -> String {
    e.as_db_error()
        .map(|d| d.message().to_string())
        .unwrap_or_else(|| e.to_string())
}
