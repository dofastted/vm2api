use crate::auth::{current_time_ms, ms_to_iso, now_iso};
use crate::cache::GatewayCache;
use crate::db::StoreDatabase;
use crate::error::StoreError;
use crate::models::{
    DrainStats, InflightMeta, MAX_DEBUG_RECORD_BYTES, RequestAttemptRow, RequestDebugRow,
    ToolContinuationRecord, UsageLogRow, truncate_utf8_bytes,
};
use crate::observability::{
    LIVE_RECENT_MAX_ENTRIES, LIVE_RECENT_REQ_PREFIX, LIVE_RECENT_TRIM_INTERVAL_MS,
    LIVE_RECENT_TTL_MS, LIVE_RECENT_ZSET_KEY, live_recent_row, live_recent_row_with_mode,
};
use crate::traits::LogSink;
use async_trait::async_trait;
use compact_str::CompactString;
use dashmap::DashMap;
use parking_lot::{Mutex, RwLock};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::Notify;
use tokio_postgres::types::ToSql;

pub const DEFAULT_LOG_BATCH_SIZE: usize = 256;
pub const DEFAULT_LOG_MAX_PENDING: usize = 20_000;
pub const DEFAULT_PG_FLUSH_INTERVAL_MS: u64 = 200;
/// Hard upper bound (50 MiB) for `VM2API_PG_LOG_MAX_DEBUG_BYTES`, matching `PgLogWriter` (`#3233`).
pub const MAX_CONFIGURABLE_DEBUG_RECORD_BYTES: usize = 50 * 1024 * 1024;
/// Maximum Gemini local tool-continuation entries folded onto a single parent debug record
/// (matches `pg-log-writer.mjs` / `usage-logs-repo.mjs` cap of 64).
pub const MAX_TOOL_CONTINUATIONS_PER_PARENT: usize = 64;

/// Parse and clamp an optional `VM2API_PG_LOG_MAX_DEBUG_BYTES` override (`0..=50 MiB`),
/// falling back to `MAX_DEBUG_RECORD_BYTES` (`4 MiB`) when unset, empty, or non-numeric.
pub fn resolve_max_debug_record_bytes_from_str(raw: Option<&str>) -> usize {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return MAX_DEBUG_RECORD_BYTES;
    };
    let Ok(parsed) = trimmed.parse::<f64>() else {
        return MAX_DEBUG_RECORD_BYTES;
    };
    if !parsed.is_finite() {
        return MAX_DEBUG_RECORD_BYTES;
    }
    let truncated = parsed.trunc();
    if truncated <= 0.0 {
        0
    } else if truncated >= MAX_CONFIGURABLE_DEBUG_RECORD_BYTES as f64 {
        MAX_CONFIGURABLE_DEBUG_RECORD_BYTES
    } else {
        truncated as usize
    }
}

pub fn resolve_max_debug_record_bytes() -> usize {
    resolve_max_debug_record_bytes_from_str(
        std::env::var("VM2API_PG_LOG_MAX_DEBUG_BYTES")
            .ok()
            .as_deref(),
    )
}

const LIVE_INFLIGHT_ZSET_KEY: &str = "live:inflight";
const LIVE_REQ_KEY_PREFIX: &str = "live:req:";
const LIVE_SESS_CONC_PREFIX: &str = "live:sess:conc:";
const LIVE_REQ_TTL_SEC: u64 = 300;
const LIVE_REQ_TTL_MS: u64 = LIVE_REQ_TTL_SEC * 1000;
const LIVE_SESS_CONC_TTL_SEC: u64 = 3_600;
const LIVE_FLUSH_INTERVAL_MS: u64 = 50;
const LIVE_BATCH_SIZE: usize = 64;

// Same state index as legacy/node/src/lib/cache/live-log-cache.mjs. The owner
// survives expiry of the cache payload, even across separate Redis instances.
const SESSION_BATCH_LUA: &str = r#"
local expiry, owners = KEYS[1], KEYS[2]
local now, ttl = tonumber(ARGV[1]), tonumber(ARGV[2])
local indexTtl = 0
-- Legacy counters have no membership information. Mirror only verified members.
local function update(key, id, op)
  local members = owners .. ':v2:' .. key
  redis.call(op, members, id)
  local count = redis.call('SCARD', members)
  if count == 0 then
    redis.call('DEL', key)
  else
    local memberTtl = math.max(ttl, redis.call('PTTL', members))
    redis.call('PEXPIRE', members, memberTtl)
    redis.call('SET', key, count, 'PX', memberTtl)
    indexTtl = math.max(indexTtl, memberTtl)
  end
end
local function remove(id)
  local key = redis.call('HGET', owners, id)
  redis.call('ZREM', expiry, id)
  if key then
    redis.call('HDEL', owners, id)
    update(key, id, 'SREM')
  end
end
for _, id in ipairs(redis.call('ZRANGEBYSCORE', expiry, '-inf', now - 1)) do remove(id) end
for i = 3, #ARGV, 3 do
  local id, key, deadline = ARGV[i], ARGV[i+1], tonumber(ARGV[i+2])
  if key == '' then
    remove(id)
  else
    local prev = redis.call('HGET', owners, id)
    if prev ~= key then
      if prev then remove(id) end
      redis.call('HSET', owners, id, key)
    end
    update(key, id, 'SADD')
    redis.call('ZADD', expiry, deadline, id)
  end
end
-- Pruning can renew a surviving set. Other sessions may have longer leases.
if indexTtl > 0 then
  indexTtl = math.max(indexTtl, redis.call('PTTL', expiry), redis.call('PTTL', owners))
  redis.call('PEXPIRE', expiry, indexTtl)
  redis.call('PEXPIRE', owners, indexTtl)
end
return 1
"#;

const FINISH_REQUEST_LUA: &str = r#"
local removed = redis.call('ZREM', KEYS[1], ARGV[1])
redis.call('DEL', KEYS[2])
if ARGV[3] ~= '' then
  redis.call('SET', KEYS[4], ARGV[3], 'PX', ARGV[4])
  redis.call('ZADD', KEYS[3], ARGV[2], ARGV[1])
end
return removed
"#;

fn queue_session_batch(
    pipe: &mut redis::Pipeline,
    cache: &GatewayCache,
    ops: &HashMap<String, LiveInflightOp>,
    now_ms: u64,
) {
    pipe.cmd("EVAL")
        .arg(SESSION_BATCH_LUA)
        .arg(2)
        .arg(cache.redis_key("live:sess:expiry"))
        .arg(cache.redis_key("live:sess:owners"))
        .arg(now_ms)
        .arg(LIVE_SESS_CONC_TTL_SEC * 1000);
    for (id, op) in ops {
        match op {
            LiveInflightOp::Start {
                updated_at_ms,
                session_key: Some(sk),
                ..
            } => {
                pipe.arg(id)
                    .arg(cache.redis_key(&format!("{LIVE_SESS_CONC_PREFIX}{sk}")))
                    .arg(updated_at_ms.saturating_add(LIVE_REQ_TTL_MS));
            }
            LiveInflightOp::Finish { .. } => {
                pipe.arg(id).arg("").arg(0);
            }
            _ => {}
        }
    }
}

fn prune_inflight(pipe: &mut redis::Pipeline, key: &str, now_ms: u64) {
    pipe.cmd("ZREMRANGEBYSCORE")
        .arg(key)
        .arg("-inf")
        .arg(now_ms.saturating_sub(LIVE_REQ_TTL_MS + 1));
    pipe.cmd("PEXPIRE").arg(key).arg(LIVE_REQ_TTL_MS * 2);
}

/// Keep the legacy column order, appending the image settlement snapshot.
pub const USAGE_LOG_COLUMNS: &[(&str, &str)] = &[
    ("id", "text"),
    ("request_id", "text"),
    ("created_at", "text"),
    ("log_mode", "text"),
    ("method", "text"),
    ("path", "text"),
    ("protocol", "text"),
    ("model", "text"),
    ("stream", "integer"),
    ("status", "integer"),
    ("duration_ms", "bigint"),
    ("api_key_kind", "text"),
    ("api_key_id", "text"),
    ("vm_id", "text"),
    ("account_id", "text"),
    ("workspace", "text"),
    ("input_tokens", "bigint"),
    ("output_tokens", "bigint"),
    ("error_code", "text"),
    ("error_message", "text"),
    ("user_agent", "text"),
    ("ip_address", "text"),
    ("api_key_presented", "text"),
    ("has_tools", "integer"),
    ("via", "text"),
    ("cache_read_tokens", "bigint"),
    ("cache_creation_tokens", "bigint"),
    ("cache_creation_5m_tokens", "bigint"),
    ("cache_creation_1h_tokens", "bigint"),
    ("requested_model", "text"),
    ("upstream_model", "text"),
    ("model_mismatch", "integer"),
    ("first_token_ms", "bigint"),
    ("first_byte_ms", "bigint"),
    ("generation_ms", "bigint"),
    ("stop_reason", "text"),
    ("attempt_count", "integer"),
    ("final_state", "text"),
    ("final_account_id", "text"),
    ("usage_account_id", "text"),
    ("input_cost", "double precision"),
    ("output_cost", "double precision"),
    ("cache_read_cost", "double precision"),
    ("cache_creation_cost", "double precision"),
    ("web_search_requests", "integer"),
    ("web_search_cost", "double precision"),
    ("total_cost", "double precision"),
    ("pricing_model", "text"),
    ("price_source", "text"),
    ("price_version", "text"),
    ("user_id", "text"),
    ("group_id", "bigint"),
    ("actual_cost", "double precision"),
    ("rate_multiplier", "double precision"),
    ("service_tier", "text"),
    ("upstream_service_tier", "text"),
    ("speed", "text"),
    ("long_context", "integer"),
    ("session_id", "text"),
    ("outbound_session_id", "text"),
    ("scheduler_session_id", "text"),
    ("reasoning_effort", "text"),
    ("actual_reasoning_effort", "text"),
    ("inbound_device_id", "text"),
    ("upstream_status", "integer"),
    ("upstream_400_message", "text"),
    ("intercept", "text"),
    ("jev_state", "text"),
    ("vm_owner_user_id", "text"),
    ("image_model", "text"),
    ("image_usage", "text"),
    ("image_input_tokens", "bigint"),
    ("image_output_tokens", "bigint"),
    ("image_cost", "double precision"),
    ("advisor_usage", "text"),
    ("advisor_cost", "double precision"),
    ("upstream_type", "text"),
    ("error_details", "text"),
    ("image_billing_snapshot", "jsonb"),
];

/// Exact 29 columns matching `REQUEST_ATTEMPT_COLUMN_SPECS` in `src/lib/db/pg/pg-log-writer.mjs`.
pub const REQUEST_ATTEMPT_COLUMNS: &[(&str, &str)] = &[
    ("request_id", "text"),
    ("attempt_no", "integer"),
    ("vm_id", "text"),
    ("account_id", "text"),
    ("model", "text"),
    ("selection_reason", "text"),
    ("selection_notes_json", "text"),
    ("started_at", "text"),
    ("completed_at", "text"),
    ("upstream_status", "integer"),
    ("error_scope", "text"),
    ("action", "text"),
    ("cooldown_until", "bigint"),
    ("downstream_committed", "integer"),
    ("terminal_state", "text"),
    ("usage_json", "text"),
    ("wait_ms", "bigint"),
    ("ttft_ms", "bigint"),
    ("latency_ms", "bigint"),
    ("queue_wait_ms", "bigint"),
    ("scheduling_ms", "bigint"),
    ("error_code", "text"),
    ("upstream_type", "text"),
    ("error_details_json", "text"),
    ("hop_request_id", "text"),
    ("provider_run_id", "text"),
    ("provider_turn_id", "text"),
    ("provider_attempt_id", "bigint"),
    ("provider_request_id", "text"),
];

/// Exact 3 columns matching `REQUEST_DEBUG_COLUMN_SPECS` in `src/lib/db/pg/pg-log-writer.mjs`.
pub const REQUEST_DEBUG_COLUMNS: &[(&str, &str)] = &[
    ("request_id", "text"),
    ("ts", "text"),
    ("record_json", "text"),
];

const USAGE_CONFLICT_PG: &str = "ON CONFLICT (request_id) DO NOTHING";

const ATTEMPT_CONFLICT_PG: &str = r#"ON CONFLICT (request_id, attempt_no) DO UPDATE SET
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
  provider_request_id = COALESCE(EXCLUDED.provider_request_id, request_attempts.provider_request_id)"#;

const DEBUG_CONFLICT_PG: &str = r#"ON CONFLICT (request_id) DO UPDATE SET
  ts = EXCLUDED.ts,
  record_json = EXCLUDED.record_json"#;

/// Build fixed-parameter PG `UNNEST($1::type[], ...)` INSERT SQL for any spec list.
pub fn build_unnest_insert_sql(
    table: &str,
    specs: &[(&str, &str)],
    conflict_clause: &str,
) -> String {
    let cols: Vec<&str> = specs.iter().map(|(c, _)| *c).collect();
    let args: Vec<String> = specs
        .iter()
        .enumerate()
        .map(|(i, (_, ty))| format!("${}::{ty}[]", i + 1))
        .collect();
    format!(
        "INSERT INTO {table} ({}) SELECT * FROM UNNEST({}) {conflict_clause}",
        cols.join(", "),
        args.join(", ")
    )
}

fn usage_unnest_sql() -> &'static str {
    static SQL: OnceLock<String> = OnceLock::new();
    SQL.get_or_init(|| build_unnest_insert_sql("usage_logs", USAGE_LOG_COLUMNS, USAGE_CONFLICT_PG))
}

fn attempts_unnest_sql() -> &'static str {
    static SQL: OnceLock<String> = OnceLock::new();
    SQL.get_or_init(|| {
        build_unnest_insert_sql(
            "request_attempts",
            REQUEST_ATTEMPT_COLUMNS,
            ATTEMPT_CONFLICT_PG,
        )
    })
}

fn debug_unnest_sql() -> &'static str {
    static SQL: OnceLock<String> = OnceLock::new();
    SQL.get_or_init(|| {
        build_unnest_insert_sql(
            "request_log_debug",
            REQUEST_DEBUG_COLUMNS,
            DEBUG_CONFLICT_PG,
        )
    })
}

/// Strip NUL bytes (PostgreSQL TEXT rejects `0x00`).
pub fn strip_nul(s: &str) -> String {
    if s.contains('\0') {
        s.replace('\0', "")
    } else {
        s.to_string()
    }
}

fn strip_nul_opt(opt: &Option<String>) -> Option<String> {
    opt.as_deref().map(strip_nul)
}

const MAX_TRUNCATED_DEBUG_HEADERS_BYTES: usize = 8 * 1024;

#[derive(Default)]
struct TruncatedDebugMeta {
    id: Option<serde_json::Value>,
    request_id: Option<serde_json::Value>,
    ts: Option<serde_json::Value>,
    status: Option<serde_json::Value>,
    model: Option<serde_json::Value>,
    path: Option<serde_json::Value>,
    method: Option<serde_json::Value>,
    error_code: Option<serde_json::Value>,
    headers: Option<serde_json::Value>,
}

fn parse_truncated_debug_meta(raw: &str) -> Option<TruncatedDebugMeta> {
    struct MetaVisitor;

    impl<'de> serde::de::Visitor<'de> for MetaVisitor {
        type Value = TruncatedDebugMeta;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a JSON object")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            let mut out = TruncatedDebugMeta::default();
            while let Some(key) = map.next_key::<String>()? {
                match key.as_str() {
                    "id" => out.id = Some(map.next_value()?),
                    "request_id" => out.request_id = Some(map.next_value()?),
                    "ts" => out.ts = Some(map.next_value()?),
                    "status" => out.status = Some(map.next_value()?),
                    "model" => out.model = Some(map.next_value()?),
                    "path" => out.path = Some(map.next_value()?),
                    "method" => out.method = Some(map.next_value()?),
                    "error_code" => out.error_code = Some(map.next_value()?),
                    "headers" => out.headers = Some(map.next_value()?),
                    _ => {
                        let _: serde::de::IgnoredAny = map.next_value()?;
                    }
                }
            }
            Ok(out)
        }
    }

    if !raw.trim_start().starts_with('{') {
        return None;
    }
    let mut de = serde_json::Deserializer::from_str(raw);
    let meta = serde::Deserializer::deserialize_map(&mut de, MetaVisitor).ok()?;
    de.end().ok()?;
    Some(meta)
}

fn strip_nul_json_value(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::String(s) => serde_json::Value::String(strip_nul(&s)),
        serde_json::Value::Array(arr) => {
            serde_json::Value::Array(arr.into_iter().map(strip_nul_json_value).collect())
        }
        serde_json::Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(strip_nul(&k), strip_nul_json_value(v));
            }
            serde_json::Value::Object(out)
        }
        other => other,
    }
}

/// Truncate a debug JSON payload to at most `max_bytes` UTF-8 bytes while always
/// producing valid JSON (matching `normalizeDebugRecord` in `pg-log-writer.mjs`),
/// retaining compact scalar metadata and `headers` (<= 8 KiB) when they fit.
pub fn truncate_debug_record_json(raw: &str, max_bytes: usize) -> String {
    let cleaned = strip_nul(raw);
    if max_bytes == 0 || cleaned.len() <= max_bytes {
        return cleaned;
    }
    let original_bytes = cleaned.len();
    let mut base = serde_json::Map::new();
    base.insert("_truncated".to_string(), serde_json::Value::Bool(true));
    base.insert(
        "_original_bytes".to_string(),
        serde_json::Value::Number(original_bytes.into()),
    );
    base.insert(
        "_max_bytes".to_string(),
        serde_json::Value::Number(max_bytes.into()),
    );

    let fits_with_preview = |map: &serde_json::Map<String, serde_json::Value>| -> bool {
        let mut probe = map.clone();
        probe.insert(
            "preview".to_string(),
            serde_json::Value::String(String::new()),
        );
        serde_json::to_string(&probe).is_ok_and(|s| s.len() < max_bytes)
    };
    if let Some(meta) = parse_truncated_debug_meta(&cleaned) {
        // Reserve compact `headers` (<= 8 KiB) first so a single large scalar (e.g. `path`)
        // that fits alone under `max_bytes` cannot crowd out inbound header diagnostics.
        if let Some(hdr) = meta.headers.filter(serde_json::Value::is_object) {
            let sanitized_headers = strip_nul_json_value(hdr);
            if serde_json::to_string(&sanitized_headers)
                .is_ok_and(|s| s.len() <= MAX_TRUNCATED_DEBUG_HEADERS_BYTES)
            {
                base.insert("headers".to_string(), sanitized_headers);
                if !fits_with_preview(&base) {
                    base.remove("headers");
                }
            }
        }
        for (key, value) in [
            ("id", meta.id),
            ("request_id", meta.request_id),
            ("ts", meta.ts),
            ("status", meta.status),
            ("model", meta.model),
            ("path", meta.path),
            ("method", meta.method),
            ("error_code", meta.error_code),
        ] {
            if let Some(val) = value.filter(|v| {
                matches!(
                    v,
                    serde_json::Value::Bool(_)
                        | serde_json::Value::Number(_)
                        | serde_json::Value::String(_)
                )
            }) {
                base.insert(key.to_string(), strip_nul_json_value(val));
                if !fits_with_preview(&base) {
                    base.remove(key);
                }
            }
        }
    }

    let mut probe = base.clone();
    probe.insert(
        "preview".to_string(),
        serde_json::Value::String(String::new()),
    );
    let base_bytes = serde_json::to_string(&probe)
        .map(|s| s.len())
        .unwrap_or(max_bytes);
    if base_bytes < max_bytes {
        let room = max_bytes - base_bytes;
        let mut preview = truncate_utf8_bytes(&cleaned, room).to_string();
        loop {
            let mut obj = base.clone();
            obj.insert(
                "preview".to_string(),
                serde_json::Value::String(preview.clone()),
            );
            if let Ok(candidate) = serde_json::to_string(&obj) {
                if candidate.len() <= max_bytes || preview.is_empty() {
                    return candidate;
                }
            }
            let next_len = (preview.len() * 3) / 4;
            preview = truncate_utf8_bytes(&preview, next_len).to_string();
        }
    }

    let minimal = format!(r#"{{"_truncated":true,"_original_bytes":{original_bytes}}}"#);
    if minimal.len() <= max_bytes {
        minimal
    } else {
        r#"{"_truncated":true}"#.to_string()
    }
}

/// Append a Gemini local tool-continuation entry onto an existing `request_log_debug.record_json`
/// payload (adding `delta_ms` to `duration_ms` and pushing onto `hop_meta.tool_continuations`
/// up to `MAX_TOOL_CONTINUATIONS_PER_PARENT`). Returns `None` if `raw_json` is not a JSON object
/// or was already truncated (`_truncated: true`), matching `pg-log-writer.mjs::mergeToolContinuationInQueue`.
pub fn apply_tool_continuation_to_debug_json(
    raw_json: &str,
    delta_ms: i64,
    continuation: &ToolContinuationRecord,
    max_debug_bytes: usize,
) -> Option<String> {
    let mut rec: serde_json::Map<String, serde_json::Value> =
        match serde_json::from_str::<serde_json::Value>(raw_json).ok()? {
            serde_json::Value::Object(map) => map,
            _ => return None,
        };
    if rec.get("_truncated").and_then(serde_json::Value::as_bool) == Some(true) {
        return None;
    }
    if delta_ms > 0 {
        let prev = rec
            .get("duration_ms")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0);
        rec.insert(
            "duration_ms".to_string(),
            serde_json::Value::Number(prev.saturating_add(delta_ms).into()),
        );
    }
    let mut hop_meta = match rec.remove("hop_meta") {
        Some(serde_json::Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };
    let mut list = match hop_meta.remove("tool_continuations") {
        Some(serde_json::Value::Array(arr)) => arr,
        _ => Vec::new(),
    };
    if list.len() < MAX_TOOL_CONTINUATIONS_PER_PARENT {
        if let Ok(item_val) = serde_json::to_value(continuation) {
            list.push(item_val);
        }
    }
    hop_meta.insert(
        "tool_continuations".to_string(),
        serde_json::Value::Array(list),
    );
    rec.insert("hop_meta".to_string(), serde_json::Value::Object(hop_meta));
    let serialized = serde_json::to_string(&serde_json::Value::Object(rec)).ok()?;
    Some(truncate_debug_record_json(&serialized, max_debug_bytes))
}

/// Build a compact `request_log_debug.record_json` row carrying `hop_meta.tool_continuations`
/// for a normal-mode parent request that had no prior debug record.
pub fn build_compact_tool_continuation_debug_json(
    parent_request_id: &str,
    ts: &str,
    duration_ms: i64,
    continuation: &ToolContinuationRecord,
    max_debug_bytes: usize,
) -> String {
    let val = serde_json::json!({
        "request_id": strip_nul(parent_request_id),
        "ts": strip_nul(ts),
        "duration_ms": duration_ms.max(0),
        "hop_meta": {
            "tool_continuations": [continuation],
        },
    });
    let raw = serde_json::to_string(&val).unwrap_or_else(|_| "{}".to_string());
    truncate_debug_record_json(&raw, max_debug_bytes)
}

/// Merge two `RequestAttemptRow`s for the same `(request_id, attempt_no)`,
/// preserving `GREATEST(downstream_committed)` and non-regressing `terminal_state`.
pub fn merge_attempt_rows(prev: RequestAttemptRow, next: RequestAttemptRow) -> RequestAttemptRow {
    let committed = prev
        .downstream_committed
        .unwrap_or(0)
        .max(next.downstream_committed.unwrap_or(0));
    let terminal_state = match next.terminal_state.as_deref() {
        Some(ts) if ts != "started" => Some(ts.to_string()),
        _ => prev.terminal_state.or(next.terminal_state),
    };
    RequestAttemptRow {
        request_id: prev.request_id,
        attempt_no: prev.attempt_no,
        vm_id: next.vm_id.or(prev.vm_id),
        account_id: next.account_id.or(prev.account_id),
        model: next.model.or(prev.model),
        selection_reason: next.selection_reason.or(prev.selection_reason),
        selection_notes_json: next.selection_notes_json.or(prev.selection_notes_json),
        started_at: prev.started_at.or(next.started_at),
        completed_at: next.completed_at.or(prev.completed_at),
        upstream_status: next.upstream_status.or(prev.upstream_status),
        error_scope: next.error_scope.or(prev.error_scope),
        action: next.action.or(prev.action),
        cooldown_until: next.cooldown_until.or(prev.cooldown_until),
        downstream_committed: Some(if committed > 0 { 1 } else { 0 }),
        terminal_state,
        usage_json: next.usage_json.or(prev.usage_json),
        wait_ms: next.wait_ms.or(prev.wait_ms),
        ttft_ms: next.ttft_ms.or(prev.ttft_ms),
        latency_ms: next.latency_ms.or(prev.latency_ms),
        queue_wait_ms: next.queue_wait_ms.or(prev.queue_wait_ms),
        scheduling_ms: next.scheduling_ms.or(prev.scheduling_ms),
        error_code: next.error_code.or(prev.error_code),
        upstream_type: next.upstream_type.or(prev.upstream_type),
        error_details_json: next.error_details_json.or(prev.error_details_json),
        hop_request_id: next.hop_request_id.or(prev.hop_request_id),
        provider_run_id: next.provider_run_id.or(prev.provider_run_id),
        provider_turn_id: next.provider_turn_id.or(prev.provider_turn_id),
        provider_attempt_id: next.provider_attempt_id.or(prev.provider_attempt_id),
        provider_request_id: next.provider_request_id.or(prev.provider_request_id),
    }
}

/// Deduplicate and merge attempt rows by `(request_id, attempt_no)`, then sort deterministically
/// to prevent PG `21000` errors and cross-channel `ON CONFLICT DO UPDATE` deadlocks.
pub fn prepare_attempt_batch(items: Vec<RequestAttemptRow>) -> Vec<RequestAttemptRow> {
    let mut by_key: BTreeMap<(String, i32), RequestAttemptRow> = BTreeMap::new();
    for item in items {
        let key = (item.request_id.clone(), item.attempt_no);
        match by_key.remove(&key) {
            Some(prev) => {
                by_key.insert(key, merge_attempt_rows(prev, item));
            }
            None => {
                by_key.insert(key, item);
            }
        }
    }
    by_key.into_values().collect()
}

fn prepare_usage_batch(items: Vec<UsageLogRow>) -> Vec<UsageLogRow> {
    let mut seen: HashMap<String, ()> = HashMap::with_capacity(items.len());
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if !item.request_id.is_empty() && seen.insert(item.request_id.clone(), ()).is_some() {
            continue;
        }
        out.push(item);
    }
    out
}

fn prepare_debug_batch(items: Vec<QueuedDebugRow>, max_debug_bytes: usize) -> Vec<QueuedDebugRow> {
    let mut by_req: BTreeMap<String, QueuedDebugRow> = BTreeMap::new();
    for mut item in items {
        item.row.request_id = strip_nul(&item.row.request_id);
        item.row.ts = if item.row.ts.is_empty() {
            now_iso()
        } else {
            strip_nul(&item.row.ts)
        };
        item.row.record_json = truncate_debug_record_json(&item.row.record_json, max_debug_bytes);
        let key = item.row.request_id.clone();
        if let Some(prev) = by_req.get(&key) {
            item.notify_parent = item.notify_parent || prev.notify_parent;
        }
        by_req.insert(key, item);
    }
    by_req.into_values().collect()
}

#[derive(Clone, Debug)]
pub struct LogSinkConfig {
    pub batch_size: usize,
    pub max_pending: usize,
    pub flush_interval: Duration,
    pub synchronous_commit: bool,
    pub max_debug_bytes: usize,
    pub auto_spawn_worker: bool,
}

impl Default for LogSinkConfig {
    fn default() -> Self {
        Self {
            batch_size: DEFAULT_LOG_BATCH_SIZE,
            max_pending: DEFAULT_LOG_MAX_PENDING,
            flush_interval: Duration::from_millis(DEFAULT_PG_FLUSH_INTERVAL_MS),
            synchronous_commit: false,
            max_debug_bytes: resolve_max_debug_record_bytes(),
            auto_spawn_worker: true,
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LogSinkStats {
    pub pending_usage: usize,
    pub pending_attempts: usize,
    pub pending_debug: usize,
    pub flushed_usage: usize,
    pub flushed_attempts: usize,
    pub flushed_debug: usize,
    pub dropped_usage: usize,
    pub dropped_attempts: usize,
    pub dropped_debug: usize,
    pub errors: usize,
    pub inflight: usize,
}

struct PendingToolContinuationMerge {
    parent_request_id: String,
    duration_ms: i64,
    continuation: ToolContinuationRecord,
}

struct QueuedDebugRow {
    row: RequestDebugRow,
    /// Set when a queued `merge_tool_continuation` wrote or updated this debug row so committing
    /// it in a later batch still notifies observers of the parent `request_id`.
    notify_parent: bool,
}

struct Queues {
    in_flight: usize,
    usage: VecDeque<UsageLogRow>,
    attempts: VecDeque<RequestAttemptRow>,
    debug: VecDeque<QueuedDebugRow>,
    merges: VecDeque<PendingToolContinuationMerge>,
}

impl Queues {
    fn total_len(&self) -> usize {
        self.usage.len() + self.attempts.len() + self.debug.len() + self.merges.len()
    }
}

/// Batch of request IDs (and primary-key `row_ids` for rows committed with `request_id IS NULL`)
/// confirmed committed to PostgreSQL in a single `COMMIT`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommittedLogBatch {
    pub request_ids: Vec<String>,
    pub row_ids: Vec<String>,
    pub committed_at_ms: u64,
}

/// Non-blocking local live-request lifecycle event emitted by [`GatewayLogSink`].
#[derive(Clone, Debug)]
pub enum LocalLogLifecycleEvent {
    Inflight {
        request_id: String,
        meta: InflightMeta,
        started_at_ms: u64,
        entry_json: String,
    },
    ClearInflight {
        request_id: String,
    },
    LiveRecentOnly {
        request_id: String,
        completed_at_ms: u64,
        payload_json: String,
    },
}

/// Coarse event kind passed to an optional lifecycle observer interest gate so hot-path
/// callers (`mark_inflight` / `clear_inflight` / `record_live_recent`) can skip JSON
/// serialization, cloning, and observer dispatch when no consumer is interested.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LifecycleEventKind {
    Inflight,
    ClearInflight,
    LiveRecentOnly,
}

pub type LogCommitObserver = Arc<dyn Fn(CommittedLogBatch) + Send + Sync>;
pub type LogLifecycleObserver = Arc<dyn Fn(LocalLogLifecycleEvent) + Send + Sync>;
pub type LifecycleInterestGate = Arc<dyn Fn(LifecycleEventKind) -> bool + Send + Sync>;

struct LifecycleObserverEntry {
    observer: LogLifecycleObserver,
    should_emit: Option<LifecycleInterestGate>,
}

const REDIS_HINT_CHANNEL_CAP: usize = 256;

struct Counters {
    flushed_usage: AtomicUsize,
    flushed_attempts: AtomicUsize,
    flushed_debug: AtomicUsize,
    dropped_usage: AtomicUsize,
    dropped_attempts: AtomicUsize,
    dropped_debug: AtomicUsize,
    live_recent_enqueued: AtomicUsize,
    redis_hint_dropped: AtomicUsize,
    errors: AtomicUsize,
}

impl Default for Counters {
    fn default() -> Self {
        Self {
            flushed_usage: AtomicUsize::new(0),
            flushed_attempts: AtomicUsize::new(0),
            flushed_debug: AtomicUsize::new(0),
            dropped_usage: AtomicUsize::new(0),
            dropped_attempts: AtomicUsize::new(0),
            dropped_debug: AtomicUsize::new(0),
            live_recent_enqueued: AtomicUsize::new(0),
            redis_hint_dropped: AtomicUsize::new(0),
            errors: AtomicUsize::new(0),
        }
    }
}

enum LiveInflightOp {
    Start {
        updated_at_ms: u64,
        payload_json: String,
        session_key: Option<String>,
    },
    Finish {
        session_key: Option<String>,
        recent: Option<(u64, String, bool)>,
    },
    RecentOnly {
        completed_at_ms: u64,
        payload_json: String,
        notify_hint: bool,
    },
}

#[derive(Default)]
struct LiveSyncState {
    pending: HashMap<String, LiveInflightOp>,
    flushed_in_redis: HashSet<String>,
    flushed_sessions: HashMap<String, String>,
    pending_recent: HashMap<String, (u64, String, bool)>,
    last_recent_trim_ms: u64,
    recent_writes_since_trim: usize,
}

fn normalize_session_key(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn live_inflight_row(req_id: &str, meta: &InflightMeta, started_at_ms: u64) -> serde_json::Value {
    let created_at = ms_to_iso(started_at_ms);
    let phase = if meta.phase.is_empty() {
        "routing"
    } else {
        meta.phase.as_str()
    };
    let vm_owner_user_id = meta
        .vm_owner_user_id
        .as_deref()
        .filter(|id| !id.is_empty() && *id != crate::models::PLATFORM_OWNER_SENTINEL);
    let owner_user_id = meta.owner_id.as_deref().or(vm_owner_user_id);
    let session_key = meta
        .session_id
        .as_deref()
        .or(meta.outbound_session_id.as_deref());
    serde_json::json!({
        "request_id": req_id,
        "log_mode": meta.log_mode.as_deref().unwrap_or("normal"),
        "method": meta.method.as_deref(),
        "path": meta.path.as_deref(),
        "endpoint": meta.path.as_deref(),
        "api_key_id": meta.api_key_id.as_deref(),
        "group_id": meta.group_id,
        "user_id": meta.owner_id.as_deref(),
        "owner_user_id": owner_user_id,
        "vm_owner_user_id": vm_owner_user_id,
        "protocol": meta.protocol.as_str(),
        "model": meta.model.as_str(),
        "requested_model": meta.model.as_str(),
        "stream": meta.stream,
        "has_tools": meta.has_tools,
        "session_key": session_key,
        "session_id": meta.session_id.as_deref(),
        "outbound_session_id": meta.outbound_session_id.as_deref(),
        "client_ip": meta.client_ip.as_deref(),
        "ip_address": meta.client_ip.as_deref(),
        "user_agent": meta.user_agent.as_deref(),
        "vm_id": meta.vm_id.as_deref(),
        "account_id": meta.account_id.as_deref(),
        "started_at": started_at_ms,
        "created_at": created_at,
        "phase": phase,
        "attempt_count": meta.attempt_count,
        "ttft_ms": meta.ttft_ms,
        "status": serde_json::Value::Null,
        "in_flight": true,
        "_live": {
            "phase": phase,
            "attempt_count": meta.attempt_count,
            "started_at": started_at_ms,
            "ttft_ms": meta.ttft_ms,
            "vm_id": meta.vm_id.as_deref(),
            "account_id": meta.account_id.as_deref(),
            "active_provider": serde_json::Value::Null,
        }
    })
}

fn format_live_inflight_json(req_id: &str, meta: &InflightMeta, updated_at_ms: u64) -> String {
    let started_at_ms = if meta.started_at_ms == 0 {
        updated_at_ms
    } else {
        meta.started_at_ms
    };
    let mut row = live_inflight_row(req_id, meta, started_at_ms);
    row["updated_at"] = serde_json::json!(updated_at_ms);
    row.to_string()
}

#[derive(Clone, Debug)]
struct StoredInflight {
    meta: InflightMeta,
    updated_at_ms: u64,
}

fn schedule_stale_finishes(
    inflight: &DashMap<CompactString, StoredInflight>,
    flushed_in_redis: &HashSet<String>,
    flushed_sessions: &HashMap<String, String>,
    pending_recent: &mut HashMap<String, (u64, String, bool)>,
    target: &mut HashMap<String, LiveInflightOp>,
) {
    let mut stale_ids: HashSet<String> = flushed_in_redis
        .iter()
        .filter(|id| !inflight.contains_key(id.as_str()))
        .cloned()
        .collect();
    for id in flushed_sessions.keys() {
        if !inflight.contains_key(id.as_str()) {
            stale_ids.insert(id.clone());
        }
    }
    for id in stale_ids {
        let sess = flushed_sessions.get(&id).cloned();
        let recent = pending_recent.remove(&id);
        match target.get_mut(&id) {
            Some(LiveInflightOp::Finish {
                session_key: existing_sess,
                recent: existing_recent,
            }) => {
                if existing_sess.is_none() {
                    *existing_sess = sess;
                }
                if existing_recent.is_none() {
                    *existing_recent = recent;
                } else if let (Some((_, _, ex_hint)), Some((_, _, new_hint))) =
                    (existing_recent.as_mut(), recent.as_ref())
                {
                    *ex_hint = *ex_hint || *new_hint;
                }
            }
            Some(LiveInflightOp::RecentOnly {
                completed_at_ms,
                payload_json,
                notify_hint,
            }) => {
                let upgraded_recent =
                    Some((*completed_at_ms, std::mem::take(payload_json), *notify_hint));
                target.insert(
                    id,
                    LiveInflightOp::Finish {
                        session_key: sess,
                        recent: upgraded_recent.or(recent),
                    },
                );
            }
            None => {
                target.insert(
                    id,
                    LiveInflightOp::Finish {
                        session_key: sess,
                        recent,
                    },
                );
            }
            Some(LiveInflightOp::Start { .. }) => {}
        }
    }
}

/// Concrete async `LogSink` supporting PG18 (`UNNEST` with `SET LOCAL synchronous_commit = off`,
/// debug `SAVEPOINT` isolation, and poison-row fallback) and optional micro-batched Redis
/// `live:inflight` / `live:req:*` / `live:recent` (`redis-cache`) + `live:sess:conc:*`
/// (`redis-state`) synchronization aligned with Node.
pub struct GatewayLogSink {
    weak_self: std::sync::Weak<Self>,
    db: StoreDatabase,
    cache: Option<Arc<GatewayCache>>,
    batch_size: usize,
    max_pending: usize,
    flush_interval: Duration,
    synchronous_commit: bool,
    max_debug_bytes: usize,
    queues: Mutex<Queues>,
    inflight: DashMap<CompactString, StoredInflight>,
    pub panel_recent: OnceLock<PanelRecent>,
    live_sync: Mutex<LiveSyncState>,
    live_wake: Arc<Notify>,
    live_flush_lock: tokio::sync::Mutex<()>,
    commit_observers: RwLock<Vec<LogCommitObserver>>,
    lifecycle_observers: RwLock<Vec<LifecycleObserverEntry>>,
    redis_hint_tx: Option<tokio::sync::mpsc::Sender<RedisHintMessage>>,
    redis_hint_gap_pending: AtomicBool,
    redis_hint_gap_wake: Arc<Notify>,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    worker_handles: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    counters: Counters,
    wake: Arc<Notify>,
    flush_done: Notify,
    flush_lock: Arc<tokio::sync::Mutex<()>>,
    closing: AtomicBool,
    closed: AtomicBool,
}

type RedisHintMessage = (Vec<String>, Vec<String>, u64, bool);

pub type PanelRecent =
    Box<dyn Fn(&str, &serde_json::Map<String, serde_json::Value>, u64) + Send + Sync>;

impl Drop for GatewayLogSink {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
        let _ = self.shutdown_tx.send(true);
        self.wake.notify_waiters();
        self.live_wake.notify_waiters();
        self.redis_hint_gap_wake.notify_waiters();
        for h in self.worker_handles.get_mut().drain(..) {
            h.abort();
        }
    }
}

impl GatewayLogSink {
    pub fn new(db: StoreDatabase, config: LogSinkConfig) -> Arc<Self> {
        Self::new_with_cache(db, None, config)
    }

    pub fn new_with_cache(
        db: StoreDatabase,
        cache: Option<Arc<GatewayCache>>,
        config: LogSinkConfig,
    ) -> Arc<Self> {
        let has_cache = cache.is_some();
        let (redis_hint_tx, redis_hint_rx) = if has_cache
            && config.auto_spawn_worker
            && tokio::runtime::Handle::try_current().is_ok()
        {
            let (tx, rx) = tokio::sync::mpsc::channel(REDIS_HINT_CHANNEL_CAP);
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let (shutdown_tx, _) = tokio::sync::watch::channel(false);
        let sink = Arc::new_cyclic(|weak_self| Self {
            weak_self: weak_self.clone(),
            db,
            cache,
            batch_size: config.batch_size.clamp(1, 10_000),
            max_pending: config.max_pending.clamp(1, 500_000),
            flush_interval: config.flush_interval.max(Duration::from_millis(5)),
            synchronous_commit: config.synchronous_commit,
            max_debug_bytes: config.max_debug_bytes,
            queues: Mutex::new(Queues {
                in_flight: 0,
                usage: VecDeque::new(),
                attempts: VecDeque::new(),
                debug: VecDeque::new(),
                merges: VecDeque::new(),
            }),
            inflight: DashMap::new(),
            panel_recent: OnceLock::new(),
            live_sync: Mutex::new(LiveSyncState::default()),
            live_wake: Arc::new(Notify::new()),
            live_flush_lock: tokio::sync::Mutex::new(()),
            commit_observers: RwLock::new(Vec::new()),
            lifecycle_observers: RwLock::new(Vec::new()),
            redis_hint_tx,
            redis_hint_gap_pending: AtomicBool::new(false),
            redis_hint_gap_wake: Arc::new(Notify::new()),
            shutdown_tx,
            worker_handles: Mutex::new(Vec::new()),
            counters: Counters::default(),
            wake: Arc::new(Notify::new()),
            flush_done: Notify::new(),
            flush_lock: Arc::new(tokio::sync::Mutex::new(())),
            closing: AtomicBool::new(false),
            closed: AtomicBool::new(false),
        });

        if config.auto_spawn_worker && tokio::runtime::Handle::try_current().is_ok() {
            let mut handles = Vec::new();
            let weak_flush = Arc::downgrade(&sink);
            let flush_wake = Arc::clone(&sink.wake);
            let flush_interval = sink.flush_interval;
            let flush_shutdown = sink.shutdown_tx.subscribe();
            handles.push(tokio::spawn(async move {
                Self::run_flush_loop(weak_flush, flush_wake, flush_interval, flush_shutdown).await;
            }));
            if has_cache {
                let weak_live = Arc::downgrade(&sink);
                let live_wake = Arc::clone(&sink.live_wake);
                let live_shutdown = sink.shutdown_tx.subscribe();
                handles.push(tokio::spawn(async move {
                    Self::run_live_flush_loop(weak_live, live_wake, live_shutdown).await;
                }));
                if let Some(rx) = redis_hint_rx {
                    let weak_hint = Arc::downgrade(&sink);
                    let gap_wake = Arc::clone(&sink.redis_hint_gap_wake);
                    let hint_shutdown = sink.shutdown_tx.subscribe();
                    handles.push(tokio::spawn(async move {
                        Self::run_redis_hint_loop(weak_hint, rx, gap_wake, hint_shutdown).await;
                    }));
                }
            }
            *sink.worker_handles.lock() = handles;
        }
        sink
    }

    /// Attach a non-blocking observer invoked after a PG `COMMIT` succeeds with the exact set of
    /// request IDs that became visible in PostgreSQL.
    pub fn attach_commit_observer(&self, observer: LogCommitObserver) {
        self.commit_observers.write().push(observer);
    }

    /// Attach a non-blocking observer for local `mark_inflight` / `clear_inflight` /
    /// `record_live_recent` lifecycle events.
    pub fn attach_lifecycle_observer(&self, observer: LogLifecycleObserver) {
        self.lifecycle_observers
            .write()
            .push(LifecycleObserverEntry {
                observer,
                should_emit: None,
            });
    }

    /// Attach a non-blocking lifecycle observer guarded by a fast interest gate checked before
    /// serializing payloads or cloning `InflightMeta`.
    pub fn attach_lifecycle_observer_with_gate(
        &self,
        should_emit: LifecycleInterestGate,
        observer: LogLifecycleObserver,
    ) {
        self.lifecycle_observers
            .write()
            .push(LifecycleObserverEntry {
                observer,
                should_emit: Some(should_emit),
            });
    }

    fn has_lifecycle_interest(&self, kind: LifecycleEventKind) -> bool {
        let observers = self.lifecycle_observers.read();
        observers
            .iter()
            .any(|entry| entry.should_emit.as_ref().is_none_or(|gate| gate(kind)))
    }

    /// Number of Redis Pub/Sub commit hint batches dropped due to channel backpressure.
    pub fn redis_hint_dropped_count(&self) -> usize {
        self.counters.redis_hint_dropped.load(Ordering::Relaxed)
    }

    fn emit_committed_batch(&self, ids: Vec<String>, row_ids: Vec<String>) {
        if ids.is_empty() && row_ids.is_empty() {
            return;
        }
        let committed_at_ms = current_time_ms();
        let observers = self.commit_observers.read().clone();
        if !observers.is_empty() {
            let batch = CommittedLogBatch {
                request_ids: ids.clone(),
                row_ids: row_ids.clone(),
                committed_at_ms,
            };
            for obs in observers {
                obs(batch.clone());
            }
        }
        self.enqueue_redis_hint(ids, row_ids, committed_at_ms, false);
    }

    fn emit_lifecycle_event(&self, kind: LifecycleEventKind, event: LocalLogLifecycleEvent) {
        let observers: Vec<LogLifecycleObserver> = {
            let guard = self.lifecycle_observers.read();
            guard
                .iter()
                .filter(|entry| entry.should_emit.as_ref().is_none_or(|gate| gate(kind)))
                .map(|entry| Arc::clone(&entry.observer))
                .collect()
        };
        for obs in observers {
            obs(event.clone());
        }
    }

    fn mark_redis_hint_gap(&self) {
        self.redis_hint_gap_pending.store(true, Ordering::Release);
        self.redis_hint_gap_wake.notify_one();
    }

    fn enqueue_redis_hint(
        &self,
        ids: Vec<String>,
        row_ids: Vec<String>,
        ts_ms: u64,
        live_recent_only: bool,
    ) {
        if ids.is_empty() && row_ids.is_empty() {
            return;
        }
        let Some(ref tx) = self.redis_hint_tx else {
            return;
        };
        if tx
            .try_send((ids, row_ids, ts_ms, live_recent_only))
            .is_err()
        {
            self.counters
                .redis_hint_dropped
                .fetch_add(1, Ordering::Relaxed);
            self.mark_redis_hint_gap();
        }
    }

    async fn run_redis_hint_loop(
        weak_sink: std::sync::Weak<Self>,
        mut rx: tokio::sync::mpsc::Receiver<RedisHintMessage>,
        gap_wake: Arc<Notify>,
        mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
    ) {
        const HINT_CHUNK_MAX_IDS: usize = 128;
        const GAP_RETRY_BASE_MS: u64 = 200;
        const GAP_RETRY_MAX_MS: u64 = 5_000;
        let mut gap_retry_failures: u32 = 0;

        loop {
            if *shutdown_rx.borrow() {
                break;
            }
            let gap_pending = {
                let Some(sink) = weak_sink.upgrade() else {
                    break;
                };
                if sink.closed.load(Ordering::Acquire) || sink.cache.is_none() {
                    break;
                }
                sink.redis_hint_gap_pending.load(Ordering::Acquire)
            };

            let item: Option<RedisHintMessage> = if gap_pending {
                let delay_ms =
                    (GAP_RETRY_BASE_MS << gap_retry_failures.min(5)).min(GAP_RETRY_MAX_MS);
                tokio::select! {
                    biased;
                    res = shutdown_rx.changed() => {
                        if res.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                        continue;
                    }
                    msg = rx.recv() => {
                        match msg {
                            Some(m) => Some(m),
                            None => break,
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => None,
                }
            } else {
                tokio::select! {
                    biased;
                    res = shutdown_rx.changed() => {
                        if res.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                        continue;
                    }
                    msg = rx.recv() => {
                        match msg {
                            Some(m) => Some(m),
                            None => break,
                        }
                    }
                    _ = gap_wake.notified() => None,
                }
            };

            let Some(sink) = weak_sink.upgrade() else {
                break;
            };
            if sink.closed.load(Ordering::Acquire) {
                break;
            }
            let Some(ref cache) = sink.cache else {
                break;
            };

            let mut gap_flag = sink.redis_hint_gap_pending.swap(false, Ordering::AcqRel);
            if let Some((ids, row_ids, ts_ms, live_recent_only)) = item {
                let mut id_chunks = ids.chunks(HINT_CHUNK_MAX_IDS).peekable();
                let mut row_chunks = row_ids.chunks(HINT_CHUNK_MAX_IDS).peekable();
                let mut published_any = false;
                let mut failed = false;
                while id_chunks.peek().is_some() || row_chunks.peek().is_some() {
                    let id_slice = id_chunks.next().unwrap_or(&[]);
                    let row_slice = row_chunks.next().unwrap_or(&[]);
                    let ok = cache
                        .publish_usage_logs_event(
                            id_slice,
                            row_slice,
                            ts_ms as i64,
                            live_recent_only,
                            gap_flag,
                        )
                        .await
                        .is_some();
                    published_any = true;
                    if ok {
                        gap_flag = false;
                    } else {
                        sink.redis_hint_gap_pending.store(true, Ordering::Release);
                        failed = true;
                        break;
                    }
                }
                if !published_any && gap_flag {
                    if cache
                        .publish_usage_logs_event(&[], &[], ts_ms as i64, false, true)
                        .await
                        .is_none()
                    {
                        sink.redis_hint_gap_pending.store(true, Ordering::Release);
                        failed = true;
                    }
                }
                if failed {
                    gap_retry_failures = gap_retry_failures.saturating_add(1);
                } else {
                    gap_retry_failures = 0;
                }
            } else if gap_flag {
                // Independent gap retry backoff: notify remote subscribers without waiting for
                // subsequent traffic after a failed last-batch publish.
                if cache
                    .publish_usage_logs_event(&[], &[], current_time_ms() as i64, false, true)
                    .await
                    .is_some()
                {
                    gap_retry_failures = 0;
                } else {
                    sink.redis_hint_gap_pending.store(true, Ordering::Release);
                    gap_retry_failures = gap_retry_failures.saturating_add(1);
                }
            }
        }
    }

    async fn run_live_flush_loop(
        weak_sink: std::sync::Weak<Self>,
        live_wake: Arc<Notify>,
        mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
    ) {
        let interval = Duration::from_millis(LIVE_FLUSH_INTERVAL_MS);
        loop {
            if *shutdown_rx.borrow() {
                break;
            }
            let waited_shutdown = tokio::select! {
                biased;
                res = shutdown_rx.changed() => res.is_err() || *shutdown_rx.borrow(),
                _ = tokio::time::timeout(interval, live_wake.notified()) => false,
            };
            if waited_shutdown {
                break;
            }
            let Some(sink) = weak_sink.upgrade() else {
                break;
            };
            if sink.closed.load(Ordering::Acquire) {
                break;
            }
            let _ = sink.flush_live_inflight().await;
        }
    }

    /// Flush all coalesced live request operations to Redis in micro-batched pipelines.
    /// Session membership and counters share the state pipeline in split Redis mode.
    /// Fail-open: returns 0 without blocking when Redis is absent or circuit breaker is open.
    pub async fn flush_live_inflight(&self) -> usize {
        let _guard = self.live_flush_lock.lock().await;
        let Some(ref cache) = self.cache else {
            let mut state = self.live_sync.lock();
            state.pending.clear();
            state.pending_recent.clear();
            return 0;
        };
        if cache.has_separate_state_redis() {
            return self.flush_live_inflight_split(cache).await;
        }
        let Some(mut conn) = cache.redis_connection() else {
            // Redis unavailable / circuit open: drop pending Start/recent ops to prevent unbounded
            // memory growth during an outage, but preserve `flushed_in_redis` + `flushed_sessions`
            // so any request that ALREADY succeeded `ZADD` gets atomic `ZREM`+`DEL`+`DECR` on recovery.
            let mut state = self.live_sync.lock();
            let dropped_notify_hint =
                state.pending.values().any(|op| {
                    matches!(
                        op,
                        LiveInflightOp::Finish {
                            recent: Some((_, _, true)),
                            ..
                        } | LiveInflightOp::RecentOnly {
                            notify_hint: true,
                            ..
                        }
                    )
                }) || state.pending_recent.values().any(|(_, _, notify)| *notify);
            state.pending.clear();
            state.pending_recent.clear();
            drop(state);
            if dropped_notify_hint {
                self.mark_redis_hint_gap();
            }
            return 0;
        };
        let now_ms = current_time_ms();
        let (ops, last_trim_ms, prev_recent_writes) = {
            let mut state = self.live_sync.lock();
            let mut ops = std::mem::take(&mut state.pending);
            // Re-schedule Finish for any ID previously flushed to Redis that is no longer
            // locally in-flight (e.g. completed while Redis was restarting / circuit was open).
            let LiveSyncState {
                ref flushed_in_redis,
                ref flushed_sessions,
                ref mut pending_recent,
                ..
            } = *state;
            schedule_stale_finishes(
                &self.inflight,
                flushed_in_redis,
                flushed_sessions,
                pending_recent,
                &mut ops,
            );
            if ops.is_empty() {
                return 0;
            }
            (
                ops,
                state.last_recent_trim_ms,
                state.recent_writes_since_trim,
            )
        };
        let count = ops.len();

        let inflight_zset = cache.redis_key(LIVE_INFLIGHT_ZSET_KEY);
        let recent_zset = cache.redis_key(LIVE_RECENT_ZSET_KEY);
        let mut pipe = redis::pipe();
        queue_session_batch(&mut pipe, cache, &ops, now_ms);
        let mut has_start = false;
        let mut recent_writes = 0usize;
        let mut started_ids: Vec<(String, Option<String>)> = Vec::new();
        let mut finished_ids = Vec::new();
        let mut notify_recent_ids: Vec<String> = Vec::new();

        for (req_id, op) in ops {
            let req_key = cache.redis_key(&format!("{LIVE_REQ_KEY_PREFIX}{req_id}"));
            match op {
                LiveInflightOp::Start {
                    updated_at_ms,
                    payload_json,
                    session_key,
                } => {
                    pipe.cmd("SETEX")
                        .arg(&req_key)
                        .arg(LIVE_REQ_TTL_SEC)
                        .arg(&payload_json);
                    pipe.cmd("ZADD")
                        .arg(&inflight_zset)
                        .arg(updated_at_ms)
                        .arg(&req_id);
                    has_start = true;
                    started_ids.push((req_id, session_key));
                }
                LiveInflightOp::Finish { recent, .. } => {
                    let recent_req_key =
                        cache.redis_key(&format!("{LIVE_RECENT_REQ_PREFIX}{req_id}"));
                    let (completed_at_ms, recent_json) = match recent {
                        Some((ts, json, notify_hint)) => {
                            recent_writes += 1;
                            if notify_hint {
                                notify_recent_ids.push(req_id.clone());
                            }
                            (ts, json)
                        }
                        None => (now_ms, String::new()),
                    };
                    pipe.cmd("EVAL")
                        .arg(FINISH_REQUEST_LUA)
                        .arg(4)
                        .arg(&inflight_zset)
                        .arg(&req_key)
                        .arg(&recent_zset)
                        .arg(&recent_req_key)
                        .arg(&req_id)
                        .arg(completed_at_ms)
                        .arg(&recent_json)
                        .arg(LIVE_RECENT_TTL_MS);
                    finished_ids.push(req_id);
                }
                LiveInflightOp::RecentOnly {
                    completed_at_ms,
                    payload_json,
                    notify_hint,
                } => {
                    let recent_req_key =
                        cache.redis_key(&format!("{LIVE_RECENT_REQ_PREFIX}{req_id}"));
                    pipe.cmd("SET")
                        .arg(&recent_req_key)
                        .arg(&payload_json)
                        .arg("PX")
                        .arg(LIVE_RECENT_TTL_MS);
                    pipe.cmd("ZADD")
                        .arg(&recent_zset)
                        .arg(completed_at_ms)
                        .arg(&req_id);
                    recent_writes += 1;
                    if notify_hint {
                        notify_recent_ids.push(req_id);
                    }
                }
            }
        }
        if has_start {
            prune_inflight(&mut pipe, &inflight_zset, now_ms);
        }
        let mut did_trim = false;
        if recent_writes > 0 {
            let total_since = prev_recent_writes.saturating_add(recent_writes);
            if last_trim_ms == 0
                || now_ms.saturating_sub(last_trim_ms) >= LIVE_RECENT_TRIM_INTERVAL_MS
                || total_since >= (LIVE_RECENT_MAX_ENTRIES as usize)
            {
                did_trim = true;
                let cutoff = now_ms.saturating_sub(LIVE_RECENT_TTL_MS);
                let stop_rank = -(LIVE_RECENT_MAX_ENTRIES + 1);
                pipe.cmd("ZREMRANGEBYSCORE")
                    .arg(&recent_zset)
                    .arg("-inf")
                    .arg(cutoff);
                pipe.cmd("ZREMRANGEBYRANK")
                    .arg(&recent_zset)
                    .arg(0)
                    .arg(stop_rank);
                pipe.cmd("PEXPIRE")
                    .arg(&recent_zset)
                    .arg(LIVE_RECENT_TTL_MS * 2);
            }
        }

        let ok: Option<()> = cache
            .redis_op(async { pipe.query_async(&mut conn).await })
            .await;

        let mut state = self.live_sync.lock();
        if ok.is_some() {
            if recent_writes > 0 {
                if did_trim {
                    state.last_recent_trim_ms = now_ms;
                    state.recent_writes_since_trim = 0;
                } else {
                    state.recent_writes_since_trim =
                        state.recent_writes_since_trim.saturating_add(recent_writes);
                }
            }
            for (id, incremented_sess) in started_ids {
                if let Some(sk) = incremented_sess {
                    state.flushed_sessions.entry(id.clone()).or_insert(sk);
                }
                if self.inflight.contains_key(id.as_str()) {
                    state.flushed_in_redis.insert(id);
                } else {
                    // Cleared concurrently while Start pipeline was in flight: schedule Finish so 0 residual!
                    let tracked_sess = state.flushed_sessions.get(&id).cloned();
                    let recent = state.pending_recent.remove(&id);
                    state.flushed_in_redis.insert(id.clone());
                    match state.pending.get_mut(&id) {
                        Some(LiveInflightOp::Finish {
                            session_key: existing_sess,
                            recent: existing_recent,
                        }) => {
                            if existing_sess.is_none() {
                                *existing_sess = tracked_sess;
                            }
                            if existing_recent.is_none() {
                                *existing_recent = recent;
                            }
                        }
                        Some(LiveInflightOp::RecentOnly {
                            completed_at_ms,
                            payload_json,
                            notify_hint,
                        }) => {
                            let upgraded_recent = Some((
                                *completed_at_ms,
                                std::mem::take(payload_json),
                                *notify_hint,
                            ));
                            state.pending.insert(
                                id,
                                LiveInflightOp::Finish {
                                    session_key: tracked_sess,
                                    recent: upgraded_recent.or(recent),
                                },
                            );
                        }
                        _ => {
                            state.pending.insert(
                                id,
                                LiveInflightOp::Finish {
                                    session_key: tracked_sess,
                                    recent,
                                },
                            );
                        }
                    }
                }
            }
            for id in finished_ids {
                state.flushed_in_redis.remove(&id);
                state.flushed_sessions.remove(&id);
                state.pending_recent.remove(&id);
            }
            drop(state);
            if !notify_recent_ids.is_empty() {
                self.enqueue_redis_hint(notify_recent_ids, Vec::new(), now_ms, true);
            }
            count
        } else {
            if !notify_recent_ids.is_empty() {
                self.mark_redis_hint_gap();
            }
            // Pipeline failed (e.g. Redis mid-restart): preserve `flushed_in_redis` and record
            // uncertain `started_ids` (bounded by circuit-breaker threshold) so idempotent
            // ZREM+DEL+DECR cleans up any half-committed ZADD once Redis reconnects.
            for (id, incremented_sess) in started_ids {
                state.flushed_in_redis.insert(id.clone());
                if let Some(sk) = incremented_sess {
                    if let Some(LiveInflightOp::Finish {
                        session_key: existing_sess,
                        ..
                    }) = state.pending.get_mut(&id)
                    {
                        if existing_sess.is_none() {
                            *existing_sess = Some(sk.clone());
                        }
                    }
                    state.flushed_sessions.entry(id).or_insert(sk);
                }
            }
            0
        }
    }

    async fn flush_live_inflight_split(&self, cache: &GatewayCache) -> usize {
        let cache_conn = cache.redis_connection();
        let state_conn = cache.state_redis_connection();
        if cache_conn.is_none() && state_conn.is_none() {
            let mut state = self.live_sync.lock();
            state.pending.clear();
            state.pending_recent.clear();
            return 0;
        }
        let now_ms = current_time_ms();
        let (
            ops,
            already_flushed_inflight,
            already_incremented_sessions,
            last_trim_ms,
            prev_recent_writes,
        ) = {
            let mut state = self.live_sync.lock();
            let mut ops = std::mem::take(&mut state.pending);
            let LiveSyncState {
                ref flushed_in_redis,
                ref flushed_sessions,
                ref mut pending_recent,
                ..
            } = *state;
            schedule_stale_finishes(
                &self.inflight,
                flushed_in_redis,
                flushed_sessions,
                pending_recent,
                &mut ops,
            );
            if ops.is_empty() {
                return 0;
            }
            let already_inf: HashSet<String> = ops
                .keys()
                .filter(|id| state.flushed_in_redis.contains(id.as_str()))
                .cloned()
                .collect();
            let already_inc: HashSet<String> = ops
                .keys()
                .filter(|id| state.flushed_sessions.contains_key(id.as_str()))
                .cloned()
                .collect();
            (
                ops,
                already_inf,
                already_inc,
                state.last_recent_trim_ms,
                state.recent_writes_since_trim,
            )
        };
        let count = ops.len();

        let inflight_zset = cache.redis_key(LIVE_INFLIGHT_ZSET_KEY);
        let recent_zset = cache.redis_key(LIVE_RECENT_ZSET_KEY);
        let mut cache_pipe = redis::pipe();
        let mut state_pipe = redis::pipe();
        let mut cache_has_cmds = false;
        queue_session_batch(&mut state_pipe, cache, &ops, now_ms);
        let mut has_cache_start = false;
        let mut recent_writes = 0usize;
        let mut cache_started_ids: Vec<String> = Vec::new();
        let mut cache_finished_ids: Vec<String> = Vec::new();
        let mut notify_recent_ids: Vec<String> = Vec::new();
        let mut state_started_sessions: Vec<(String, String)> = Vec::new();
        let mut state_finished_sessions: Vec<String> = Vec::new();

        for (req_id, op) in ops {
            let req_key = cache.redis_key(&format!("{LIVE_REQ_KEY_PREFIX}{req_id}"));
            match op {
                LiveInflightOp::Start {
                    updated_at_ms,
                    payload_json,
                    session_key,
                } => {
                    if cache_conn.is_some() {
                        cache_pipe
                            .cmd("SETEX")
                            .arg(&req_key)
                            .arg(LIVE_REQ_TTL_SEC)
                            .arg(&payload_json);
                        cache_pipe
                            .cmd("ZADD")
                            .arg(&inflight_zset)
                            .arg(updated_at_ms)
                            .arg(&req_id);
                        has_cache_start = true;
                        cache_has_cmds = true;
                        cache_started_ids.push(req_id.clone());
                    }
                    if let Some(sk) = session_key {
                        state_started_sessions.push((req_id, sk));
                    }
                }
                LiveInflightOp::Finish { recent, .. } => {
                    if cache_conn.is_some()
                        && (already_flushed_inflight.contains(&req_id) || recent.is_some())
                    {
                        let recent_req_key =
                            cache.redis_key(&format!("{LIVE_RECENT_REQ_PREFIX}{req_id}"));
                        let (completed_at_ms, recent_json) = match recent {
                            Some((ts, json, notify_hint)) => {
                                recent_writes += 1;
                                if notify_hint {
                                    notify_recent_ids.push(req_id.clone());
                                }
                                (ts, json)
                            }
                            None => (now_ms, String::new()),
                        };
                        cache_pipe
                            .cmd("EVAL")
                            .arg(FINISH_REQUEST_LUA)
                            .arg(4)
                            .arg(&inflight_zset)
                            .arg(&req_key)
                            .arg(&recent_zset)
                            .arg(&recent_req_key)
                            .arg(&req_id)
                            .arg(completed_at_ms)
                            .arg(&recent_json)
                            .arg(LIVE_RECENT_TTL_MS);
                        cache_has_cmds = true;
                        cache_finished_ids.push(req_id.clone());
                    }
                    if already_incremented_sessions.contains(&req_id) {
                        state_finished_sessions.push(req_id);
                    }
                }
                LiveInflightOp::RecentOnly {
                    completed_at_ms,
                    payload_json,
                    notify_hint,
                } => {
                    if cache_conn.is_some() {
                        let recent_req_key =
                            cache.redis_key(&format!("{LIVE_RECENT_REQ_PREFIX}{req_id}"));
                        cache_pipe
                            .cmd("SET")
                            .arg(&recent_req_key)
                            .arg(&payload_json)
                            .arg("PX")
                            .arg(LIVE_RECENT_TTL_MS);
                        cache_pipe
                            .cmd("ZADD")
                            .arg(&recent_zset)
                            .arg(completed_at_ms)
                            .arg(&req_id);
                        recent_writes += 1;
                        cache_has_cmds = true;
                        if notify_hint {
                            notify_recent_ids.push(req_id);
                        }
                    }
                }
            }
        }

        if has_cache_start {
            prune_inflight(&mut cache_pipe, &inflight_zset, now_ms);
        }
        let mut did_trim = false;
        if recent_writes > 0 {
            let total_since = prev_recent_writes.saturating_add(recent_writes);
            if last_trim_ms == 0
                || now_ms.saturating_sub(last_trim_ms) >= LIVE_RECENT_TRIM_INTERVAL_MS
                || total_since >= (LIVE_RECENT_MAX_ENTRIES as usize)
            {
                did_trim = true;
                let cutoff = now_ms.saturating_sub(LIVE_RECENT_TTL_MS);
                let stop_rank = -(LIVE_RECENT_MAX_ENTRIES + 1);
                cache_pipe
                    .cmd("ZREMRANGEBYSCORE")
                    .arg(&recent_zset)
                    .arg("-inf")
                    .arg(cutoff);
                cache_pipe
                    .cmd("ZREMRANGEBYRANK")
                    .arg(&recent_zset)
                    .arg(0)
                    .arg(stop_rank);
                cache_pipe
                    .cmd("PEXPIRE")
                    .arg(&recent_zset)
                    .arg(LIVE_RECENT_TTL_MS * 2);
            }
        }

        let cache_fut = async {
            match (cache_conn, cache_has_cmds) {
                (Some(mut c), true) => {
                    let res: Option<()> = cache
                        .redis_op(async { cache_pipe.query_async(&mut c).await })
                        .await;
                    Some(res.is_some())
                }
                _ => None,
            }
        };
        let state_fut = async {
            match state_conn {
                Some(mut c) => {
                    let res: Option<()> = cache
                        .state_redis_op(async { state_pipe.query_async(&mut c).await })
                        .await;
                    Some(res.is_some())
                }
                _ => None,
            }
        };
        let (cache_res, state_res) = tokio::join!(cache_fut, state_fut);

        let mut state = self.live_sync.lock();
        let mut recheck_ids: HashSet<String> = HashSet::new();

        match cache_res {
            Some(true) => {
                if recent_writes > 0 {
                    if did_trim {
                        state.last_recent_trim_ms = now_ms;
                        state.recent_writes_since_trim = 0;
                    } else {
                        state.recent_writes_since_trim =
                            state.recent_writes_since_trim.saturating_add(recent_writes);
                    }
                }
                for id in cache_started_ids {
                    state.flushed_in_redis.insert(id.clone());
                    if !self.inflight.contains_key(id.as_str()) {
                        recheck_ids.insert(id);
                    }
                }
                for id in cache_finished_ids {
                    state.flushed_in_redis.remove(&id);
                    state.pending_recent.remove(&id);
                }
            }
            Some(false) => {
                for id in cache_started_ids {
                    state.flushed_in_redis.insert(id);
                }
            }
            None => {}
        }

        match state_res {
            Some(true) => {
                for (id, sk) in state_started_sessions {
                    state.flushed_sessions.entry(id.clone()).or_insert(sk);
                    if !self.inflight.contains_key(id.as_str()) {
                        recheck_ids.insert(id);
                    }
                }
                for id in state_finished_sessions {
                    state.flushed_sessions.remove(&id);
                }
            }
            Some(false) => {
                for (id, sk) in state_started_sessions {
                    if let Some(LiveInflightOp::Finish {
                        session_key: existing_sess,
                        ..
                    }) = state.pending.get_mut(&id)
                    {
                        if existing_sess.is_none() {
                            *existing_sess = Some(sk.clone());
                        }
                    }
                    state.flushed_sessions.entry(id).or_insert(sk);
                }
            }
            None => {}
        }

        for id in recheck_ids {
            let tracked_sess = state.flushed_sessions.get(&id).cloned();
            let recent = state.pending_recent.remove(&id);
            match state.pending.get_mut(&id) {
                Some(LiveInflightOp::Finish {
                    session_key: existing_sess,
                    recent: existing_recent,
                }) => {
                    if existing_sess.is_none() {
                        *existing_sess = tracked_sess;
                    }
                    if existing_recent.is_none() {
                        *existing_recent = recent;
                    }
                }
                Some(LiveInflightOp::RecentOnly {
                    completed_at_ms,
                    payload_json,
                    notify_hint,
                }) => {
                    let upgraded_recent =
                        Some((*completed_at_ms, std::mem::take(payload_json), *notify_hint));
                    state.pending.insert(
                        id,
                        LiveInflightOp::Finish {
                            session_key: tracked_sess,
                            recent: upgraded_recent.or(recent),
                        },
                    );
                }
                _ => {
                    state.pending.insert(
                        id,
                        LiveInflightOp::Finish {
                            session_key: tracked_sess,
                            recent,
                        },
                    );
                }
            }
        }
        drop(state);
        if cache_res == Some(true) && !notify_recent_ids.is_empty() {
            self.enqueue_redis_hint(notify_recent_ids, Vec::new(), now_ms, true);
        } else if cache_res == Some(false) && !notify_recent_ids.is_empty() {
            self.mark_redis_hint_gap();
        }

        if cache_res == Some(true) || state_res == Some(true) {
            count
        } else {
            0
        }
    }

    pub fn stats(&self) -> LogSinkStats {
        let q = self.queues.lock();
        LogSinkStats {
            pending_usage: q.usage.len(),
            pending_attempts: q.attempts.len(),
            pending_debug: q.debug.len(),
            flushed_usage: self.counters.flushed_usage.load(Ordering::Relaxed),
            flushed_attempts: self.counters.flushed_attempts.load(Ordering::Relaxed),
            flushed_debug: self.counters.flushed_debug.load(Ordering::Relaxed),
            dropped_usage: self.counters.dropped_usage.load(Ordering::Relaxed),
            dropped_attempts: self.counters.dropped_attempts.load(Ordering::Relaxed),
            dropped_debug: self.counters.dropped_debug.load(Ordering::Relaxed),
            errors: self.counters.errors.load(Ordering::Relaxed),
            inflight: self.inflight.len(),
        }
    }

    pub fn inflight_snapshot(&self) -> Vec<InflightMeta> {
        self.inflight
            .iter()
            .map(|e| e.value().meta.clone())
            .collect()
    }

    pub fn panel_inflight(&self) -> Vec<serde_json::Value> {
        let mut items: Vec<(u64, String, serde_json::Value)> = self
            .inflight
            .iter()
            .map(|entry| {
                let id = entry.key().to_string();
                let stored = entry.value();
                let started_at_ms = if stored.meta.started_at_ms == 0 {
                    stored.updated_at_ms
                } else {
                    stored.meta.started_at_ms
                };
                let mut row = live_inflight_row(&id, &stored.meta, started_at_ms);
                row["updated_at"] = serde_json::json!(stored.updated_at_ms);
                (started_at_ms, id, row)
            })
            .collect();
        items.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        items.into_iter().map(|(_, _, row)| row).collect()
    }

    async fn run_flush_loop(
        weak_sink: std::sync::Weak<Self>,
        wake: Arc<Notify>,
        flush_interval: Duration,
        mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
    ) {
        let mut consecutive_failures: u32 = 0;
        loop {
            if *shutdown_rx.borrow() {
                break;
            }
            let waited_shutdown = tokio::select! {
                biased;
                res = shutdown_rx.changed() => res.is_err() || *shutdown_rx.borrow(),
                _ = tokio::time::timeout(flush_interval, wake.notified()) => false,
            };
            if waited_shutdown {
                break;
            }
            let Some(sink) = weak_sink.upgrade() else {
                break;
            };
            if sink.closed.load(Ordering::Acquire) {
                break;
            }
            let mut made_progress = false;
            let mut saw_error = false;
            loop {
                let flushed = sink.flush_one_batch_inner().await;
                if flushed.0 + flushed.1 + flushed.2 + flushed.3 > 0 {
                    made_progress = true;
                } else {
                    if flushed.4 > 0 {
                        saw_error = true;
                    }
                    break;
                }
            }
            drop(sink);
            if made_progress {
                consecutive_failures = 0;
            } else if saw_error {
                consecutive_failures = consecutive_failures.saturating_add(1);
                let base_ms = flush_interval.as_millis().clamp(50, 1_000) as u64;
                let shift = (consecutive_failures - 1).min(6);
                let backoff = Duration::from_millis((base_ms << shift).min(5_000));
                tokio::select! {
                    biased;
                    res = shutdown_rx.changed() => {
                        if res.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    _ = tokio::time::sleep(backoff) => {}
                }
            } else {
                consecutive_failures = 0;
            }
        }
    }

    fn requeue_uncommitted_batch(
        &self,
        usage_batch: Vec<UsageLogRow>,
        attempt_batch: Vec<RequestAttemptRow>,
        debug_batch: Vec<QueuedDebugRow>,
        merge_items: Vec<PendingToolContinuationMerge>,
    ) {
        let mut q = self.queues.lock();
        q.in_flight = 0;
        // Restore highest-priority billing/usage rows first at the front (FIFO order preserved).
        for row in usage_batch.into_iter().rev() {
            if q.total_len() >= self.max_pending {
                // Merge entries are accounted as debug drops, like the other eviction paths.
                if q.debug.pop_back().is_some() || q.merges.pop_back().is_some() {
                    self.counters.dropped_debug.fetch_add(1, Ordering::Relaxed);
                } else if q.attempts.pop_back().is_some() {
                    self.counters
                        .dropped_attempts
                        .fetch_add(1, Ordering::Relaxed);
                } else {
                    self.counters.dropped_usage.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
            }
            q.usage.push_front(row);
        }
        for row in attempt_batch.into_iter().rev() {
            if q.total_len() >= self.max_pending {
                if q.debug.pop_back().is_some() {
                    self.counters.dropped_debug.fetch_add(1, Ordering::Relaxed);
                } else {
                    self.counters
                        .dropped_attempts
                        .fetch_add(1, Ordering::Relaxed);
                    continue;
                }
            }
            q.attempts.push_front(row);
        }
        for item in merge_items.into_iter().rev() {
            if q.total_len() >= self.max_pending {
                if q.debug.pop_back().is_some() {
                    self.counters.dropped_debug.fetch_add(1, Ordering::Relaxed);
                } else {
                    self.counters.dropped_debug.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
            }
            q.merges.push_front(item);
        }
        for row in debug_batch.into_iter().rev() {
            if q.total_len() >= self.max_pending {
                self.counters.dropped_debug.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            q.debug.push_front(row);
        }
    }

    /// Flush a single micro-batch across usage/attempts/debug queues (and any queued tool-continuation merges).
    /// Returns `(usage_flushed, attempts_flushed, debug_flushed, errors)`.
    pub async fn flush_one_batch(&self) -> (usize, usize, usize, usize) {
        let (u, a, d, _m, e, _ids) = self.flush_one_batch_inner().await;
        (u, a, d, e)
    }

    /// Flush a single micro-batch and also return the deduplicated list of `request_id`s
    /// confirmed committed to PostgreSQL in this batch.
    pub async fn flush_one_batch_with_ids(&self) -> (usize, usize, usize, usize, Vec<String>) {
        let (u, a, d, _m, e, ids) = self.flush_one_batch_inner().await;
        (u, a, d, e, ids)
    }

    async fn flush_one_batch_inner(&self) -> (usize, usize, usize, usize, usize, Vec<String>) {
        let _guard = self.flush_lock.lock().await;
        self.flush_one_batch_locked().await
    }

    async fn flush_one_batch_locked(&self) -> (usize, usize, usize, usize, usize, Vec<String>) {
        let (usage_items, attempt_items, debug_items, merge_items) = {
            let mut q = self.queues.lock();
            let mut u = Vec::with_capacity(q.usage.len().min(self.batch_size));
            let mut a = Vec::with_capacity(q.attempts.len().min(self.batch_size));
            let mut d = Vec::with_capacity(q.debug.len().min(self.batch_size));
            let mut m = Vec::with_capacity(q.merges.len().min(self.batch_size));
            for _ in 0..self.batch_size {
                if let Some(item) = q.usage.pop_front() {
                    u.push(item);
                } else {
                    break;
                }
            }
            for _ in 0..self.batch_size {
                if let Some(item) = q.attempts.pop_front() {
                    a.push(item);
                } else {
                    break;
                }
            }
            for _ in 0..self.batch_size {
                if let Some(item) = q.debug.pop_front() {
                    d.push(item);
                } else {
                    break;
                }
            }
            for _ in 0..self.batch_size {
                if let Some(item) = q.merges.pop_front() {
                    m.push(item);
                } else {
                    break;
                }
            }
            q.in_flight = u.len() + a.len() + d.len() + m.len();
            (u, a, d, m)
        };

        if usage_items.is_empty()
            && attempt_items.is_empty()
            && debug_items.is_empty()
            && merge_items.is_empty()
        {
            self.flush_done.notify_waiters();
            return (0, 0, 0, 0, 0, Vec::new());
        }

        let usage_batch = prepare_usage_batch(usage_items);
        let attempt_batch = prepare_attempt_batch(attempt_items);
        let debug_batch = prepare_debug_batch(debug_items, self.max_debug_bytes);

        let outcome = match &self.db {
            StoreDatabase::Postgres(pool) => {
                flush_batch_pg(
                    pool,
                    &usage_batch,
                    &attempt_batch,
                    &debug_batch,
                    &merge_items,
                    self.max_debug_bytes,
                    self.synchronous_commit,
                )
                .await
            }
        };

        if !outcome.committed {
            self.requeue_uncommitted_batch(usage_batch, attempt_batch, debug_batch, merge_items);
            let err_count = outcome.errors.max(1);
            self.counters.errors.fetch_add(err_count, Ordering::Relaxed);
            self.flush_done.notify_waiters();
            return (0, 0, 0, 0, err_count, Vec::new());
        }

        self.queues.lock().in_flight = 0;
        self.counters
            .flushed_usage
            .fetch_add(outcome.usage_ok, Ordering::Relaxed);
        self.counters
            .flushed_attempts
            .fetch_add(outcome.attempts_ok, Ordering::Relaxed);
        self.counters
            .flushed_debug
            .fetch_add(outcome.debug_ok, Ordering::Relaxed);
        self.counters
            .errors
            .fetch_add(outcome.errors, Ordering::Relaxed);
        let committed_ids = outcome.committed_request_ids;
        let committed_row_ids = outcome.committed_row_ids;
        self.emit_committed_batch(committed_ids.clone(), committed_row_ids);
        self.flush_done.notify_waiters();
        (
            outcome.usage_ok,
            outcome.attempts_ok,
            outcome.debug_ok,
            outcome.merges_ok,
            outcome.errors,
            committed_ids,
        )
    }
    /// Total `live:recent` entries enqueued into this sink's single-writer Redis bridge.
    pub fn live_recent_enqueued_count(&self) -> usize {
        self.counters.live_recent_enqueued.load(Ordering::Relaxed)
    }

    fn enqueue_live_recent_entry(
        &self,
        req_id: String,
        completed_at_ms: u64,
        summary: &serde_json::Map<String, serde_json::Value>,
        notify_hint: bool,
    ) {
        if req_id.trim().is_empty() {
            return;
        }
        if let Some(publish) = self.panel_recent.get() {
            publish(&req_id, summary, completed_at_ms);
        }
        if self.cache.is_none() {
            return;
        }
        self.counters
            .live_recent_enqueued
            .fetch_add(1, Ordering::Relaxed);
        let payload_json = serde_json::to_string(summary).unwrap_or_else(|_| "{}".to_owned());
        let should_wake_live = {
            let mut state = self.live_sync.lock();
            if let Some(LiveInflightOp::Finish { recent, .. }) = state.pending.get_mut(&req_id) {
                *recent = Some((completed_at_ms, payload_json, notify_hint));
                notify_hint
            } else if self.inflight.contains_key(req_id.as_str()) {
                state
                    .pending_recent
                    .insert(req_id, (completed_at_ms, payload_json, notify_hint));
                false
            } else {
                state.pending.insert(
                    req_id,
                    LiveInflightOp::RecentOnly {
                        completed_at_ms,
                        payload_json,
                        notify_hint,
                    },
                );
                notify_hint || state.pending.len() >= LIVE_BATCH_SIZE
            }
        };
        if should_wake_live {
            self.live_wake.notify_one();
        }
    }
}

#[async_trait]
impl LogSink for GatewayLogSink {
    fn enqueue_usage(&self, row: UsageLogRow) {
        if self.closed.load(Ordering::Acquire) {
            self.counters.dropped_usage.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let recent_bridge = if (self.cache.is_some() || self.panel_recent.get().is_some())
            && (!row.request_id.trim().is_empty() || !row.id.trim().is_empty())
        {
            Some(live_recent_row(&row, current_time_ms()))
        } else {
            None
        };
        let should_wake = {
            let mut q = self.queues.lock();
            if q.total_len() >= self.max_pending {
                // Backpressure: shed low-value debug rows before dropping usage rows.
                if q.debug.pop_front().is_some() {
                    self.counters.dropped_debug.fetch_add(1, Ordering::Relaxed);
                } else {
                    self.counters.dropped_usage.fetch_add(1, Ordering::Relaxed);
                    drop(q);
                    self.wake.notify_one();
                    return;
                }
            }
            q.usage.push_back(row);
            q.total_len() >= self.batch_size
        };
        if let Some((req_id, completed_at_ms, summary)) = recent_bridge {
            self.enqueue_live_recent_entry(req_id, completed_at_ms, &summary, false);
        }
        if should_wake {
            self.wake.notify_one();
        }
    }

    fn record_live_recent(&self, row: &UsageLogRow, completed_at_ms: u64) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        if row.request_id.trim().is_empty() && row.id.trim().is_empty() {
            return;
        }
        let (req_id, entry_ts, summary) = live_recent_row_with_mode(row, completed_at_ms, true);
        // 1. Publish to `panel_recent` / Redis queue FIRST so concurrent first-subscriber
        //    snapshots observe the entry before checking lifecycle/SSE observer interest.
        if self.cache.is_some() || self.panel_recent.get().is_some() {
            // Two-phase ordering: publish Redis Pub/Sub hint ONLY after `flush_live_inflight`
            // successfully commits `live:recent:req:{id}` to Redis.
            self.enqueue_live_recent_entry(req_id.clone(), entry_ts, &summary, true);
        }
        // 2. Check lifecycle interest STRICTLY AFTER publishing.
        if self.has_lifecycle_interest(LifecycleEventKind::LiveRecentOnly) {
            let payload_json = serde_json::Value::Object(summary).to_string();
            self.emit_lifecycle_event(
                LifecycleEventKind::LiveRecentOnly,
                LocalLogLifecycleEvent::LiveRecentOnly {
                    request_id: req_id,
                    completed_at_ms: entry_ts,
                    payload_json,
                },
            );
        }
    }

    fn enqueue_attempt(&self, row: RequestAttemptRow) {
        if self.closed.load(Ordering::Acquire) {
            self.counters
                .dropped_attempts
                .fetch_add(1, Ordering::Relaxed);
            return;
        }
        let should_wake = {
            let mut q = self.queues.lock();
            if q.total_len() >= self.max_pending {
                // Backpressure: shed low-value debug rows before dropping attempt rows.
                if q.debug.pop_front().is_some() {
                    self.counters.dropped_debug.fetch_add(1, Ordering::Relaxed);
                } else {
                    self.counters
                        .dropped_attempts
                        .fetch_add(1, Ordering::Relaxed);
                    drop(q);
                    self.wake.notify_one();
                    return;
                }
            }
            q.attempts.push_back(row);
            q.total_len() >= self.batch_size
        };
        if should_wake {
            self.wake.notify_one();
        }
    }

    fn enqueue_debug(&self, row: RequestDebugRow) {
        if self.closed.load(Ordering::Acquire) {
            self.counters.dropped_debug.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let should_wake = {
            let mut q = self.queues.lock();
            if q.total_len() >= self.max_pending {
                self.counters.dropped_debug.fetch_add(1, Ordering::Relaxed);
                drop(q);
                self.wake.notify_one();
                return;
            }
            let notify_parent = row.record_json.contains("\"tool_continuations\"");
            q.debug.push_back(QueuedDebugRow { row, notify_parent });
            q.total_len() >= self.batch_size
        };
        if should_wake {
            self.wake.notify_one();
        }
    }

    fn merge_tool_continuation(
        &self,
        parent_request_id: &str,
        duration_ms: i64,
        continuation: ToolContinuationRecord,
    ) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        let target_id = parent_request_id.trim();
        if target_id.is_empty() {
            return;
        }
        let delta_ms = duration_ms.max(0);
        {
            let mut q = self.queues.lock();
            let usage_idx = q.usage.iter().position(|item| item.request_id == target_id);
            if let Some(u_idx) = usage_idx {
                let debug_idx = q
                    .debug
                    .iter()
                    .rposition(|item| item.row.request_id == target_id);
                let is_debug_parent = q.usage[u_idx].log_mode.as_deref() == Some("debug");
                // If parent was logged in debug mode but its debug row already left the queue,
                // fall back to the queued DB merge path so debug continuation is not lost.
                if !(is_debug_parent && debug_idx.is_none()) {
                    if delta_ms > 0 {
                        let prev = q.usage[u_idx].duration_ms.unwrap_or(0);
                        q.usage[u_idx].duration_ms = Some(prev.saturating_add(delta_ms));
                    }
                    if let Some(d_idx) = debug_idx {
                        if let Some(updated) = apply_tool_continuation_to_debug_json(
                            &q.debug[d_idx].row.record_json,
                            delta_ms,
                            &continuation,
                            self.max_debug_bytes,
                        ) {
                            q.debug[d_idx].row.record_json = updated;
                            q.debug[d_idx].notify_parent = true;
                        }
                    } else {
                        let ts = if !q.usage[u_idx].created_at.is_empty() {
                            q.usage[u_idx].created_at.clone()
                        } else if !continuation.ts.is_empty() {
                            continuation.ts.clone()
                        } else {
                            now_iso()
                        };
                        let dur = q.usage[u_idx].duration_ms.unwrap_or(delta_ms);
                        let record_json = build_compact_tool_continuation_debug_json(
                            target_id,
                            &ts,
                            dur,
                            &continuation,
                            self.max_debug_bytes,
                        );
                        q.debug.push_back(QueuedDebugRow {
                            row: RequestDebugRow {
                                request_id: target_id.to_owned(),
                                ts,
                                record_json,
                            },
                            notify_parent: true,
                        });
                    }
                    return;
                }
            }
            if q.total_len() >= self.max_pending {
                if q.debug.pop_front().is_some() {
                    self.counters.dropped_debug.fetch_add(1, Ordering::Relaxed);
                } else {
                    self.counters.dropped_debug.fetch_add(1, Ordering::Relaxed);
                    drop(q);
                    self.wake.notify_one();
                    return;
                }
            }
            q.merges.push_back(PendingToolContinuationMerge {
                parent_request_id: target_id.to_owned(),
                duration_ms: delta_ms,
                continuation,
            });
        }
        self.wake.notify_one();
    }

    fn mark_inflight(&self, req_id: &str, meta: &InflightMeta) {
        if req_id.is_empty() {
            return;
        }
        // Redis orphan pruning uses the last update; duration and pagination
        // keep using the original start time carried in the payload.
        let updated_at_ms = current_time_ms();
        let started_at_ms = if meta.started_at_ms > 0 {
            meta.started_at_ms
        } else {
            updated_at_ms
        };
        let stored = StoredInflight {
            meta: meta.clone(),
            updated_at_ms,
        };
        // 1. Make the entry visible in `self.inflight` (and enqueue Redis sync if enabled)
        //    STRICTLY BEFORE checking lifecycle/SSE interest so a concurrent first `subscribe()`
        //    + snapshot can never miss the entry while this producer reads an old zero-sub flag.
        let cached_payload = if self.cache.is_some() {
            let redis_payload = format_live_inflight_json(req_id, meta, updated_at_ms);
            let session_key = normalize_session_key(meta.session_id.as_deref());
            let should_wake = {
                let mut state = self.live_sync.lock();
                self.inflight.insert(CompactString::from(req_id), stored);
                state.pending.insert(
                    req_id.to_string(),
                    LiveInflightOp::Start {
                        updated_at_ms,
                        payload_json: redis_payload.clone(),
                        session_key,
                    },
                );
                state.pending.len() >= LIVE_BATCH_SIZE
            };
            if should_wake {
                self.live_wake.notify_one();
            }
            Some(redis_payload)
        } else {
            self.inflight.insert(CompactString::from(req_id), stored);
            None
        };
        // 2. Check lifecycle observer interest STRICTLY AFTER `self.inflight` is published.
        if self.has_lifecycle_interest(LifecycleEventKind::Inflight) {
            let entry_json = cached_payload
                .unwrap_or_else(|| format_live_inflight_json(req_id, meta, updated_at_ms));
            self.emit_lifecycle_event(
                LifecycleEventKind::Inflight,
                LocalLogLifecycleEvent::Inflight {
                    request_id: req_id.to_owned(),
                    meta: meta.clone(),
                    started_at_ms,
                    entry_json,
                },
            );
        }
    }

    fn clear_inflight(&self, req_id: &str) {
        if req_id.is_empty() {
            return;
        }
        if self.cache.is_some() {
            let should_wake = {
                let mut state = self.live_sync.lock();
                let was_inflight = self.inflight.remove(req_id).is_some();
                let was_flushed = state.flushed_in_redis.contains(req_id)
                    || state.flushed_sessions.contains_key(req_id);
                let recent = state.pending_recent.remove(req_id);
                let prev_op = state.pending.remove(req_id);
                if !was_flushed && matches!(prev_op, Some(LiveInflightOp::Start { .. })) {
                    // Coalesce start + finish within the same micro-batch window (zero inflight/session churn);
                    // keep recent bridge write if usage was recorded.
                    if let Some((completed_at_ms, payload_json, notify_hint)) = recent {
                        state.pending.insert(
                            req_id.to_string(),
                            LiveInflightOp::RecentOnly {
                                completed_at_ms,
                                payload_json,
                                notify_hint,
                            },
                        );
                        notify_hint || state.pending.len() >= LIVE_BATCH_SIZE
                    } else {
                        false
                    }
                } else if !was_inflight && !was_flushed {
                    // Idempotent duplicate clear or clear after un-marked `record_live_recent`:
                    // preserve any already-queued Finish/RecentOnly payload without spurious EVAL.
                    match prev_op {
                        Some(LiveInflightOp::Finish {
                            session_key: prev_sess,
                            recent: prev_recent,
                        }) => {
                            let session_key =
                                prev_sess.or_else(|| state.flushed_sessions.get(req_id).cloned());
                            let merged_recent = recent.or(prev_recent);
                            let wake_hint = merged_recent.as_ref().is_some_and(|(_, _, h)| *h);
                            state.pending.insert(
                                req_id.to_string(),
                                LiveInflightOp::Finish {
                                    session_key,
                                    recent: merged_recent,
                                },
                            );
                            wake_hint || state.pending.len() >= LIVE_BATCH_SIZE
                        }
                        Some(LiveInflightOp::RecentOnly {
                            completed_at_ms,
                            payload_json,
                            notify_hint,
                        }) => {
                            let (ts, json, hint) =
                                recent.unwrap_or((completed_at_ms, payload_json, notify_hint));
                            state.pending.insert(
                                req_id.to_string(),
                                LiveInflightOp::RecentOnly {
                                    completed_at_ms: ts,
                                    payload_json: json,
                                    notify_hint: hint,
                                },
                            );
                            hint || state.pending.len() >= LIVE_BATCH_SIZE
                        }
                        _ => {
                            if let Some((completed_at_ms, payload_json, notify_hint)) = recent {
                                state.pending.insert(
                                    req_id.to_string(),
                                    LiveInflightOp::RecentOnly {
                                        completed_at_ms,
                                        payload_json,
                                        notify_hint,
                                    },
                                );
                                notify_hint || state.pending.len() >= LIVE_BATCH_SIZE
                            } else {
                                false
                            }
                        }
                    }
                } else {
                    // Only DECR a session key that was actually INCR'd in Redis; if a Start
                    // pipeline is currently in flight, its completion handler patches `session_key`.
                    let (prev_sess, prev_recent) = match prev_op {
                        Some(LiveInflightOp::Finish {
                            session_key,
                            recent,
                        }) => (session_key, recent),
                        Some(LiveInflightOp::RecentOnly {
                            completed_at_ms,
                            payload_json,
                            notify_hint,
                        }) => (None, Some((completed_at_ms, payload_json, notify_hint))),
                        _ => (None, None),
                    };
                    let session_key = state.flushed_sessions.get(req_id).cloned().or(prev_sess);
                    let merged_recent = recent.or(prev_recent);
                    let wake_hint = merged_recent.as_ref().is_some_and(|(_, _, h)| *h);
                    state.pending.insert(
                        req_id.to_string(),
                        LiveInflightOp::Finish {
                            session_key,
                            recent: merged_recent,
                        },
                    );
                    wake_hint || state.pending.len() >= LIVE_BATCH_SIZE
                }
            };
            if should_wake {
                self.live_wake.notify_one();
            }
        } else {
            self.inflight.remove(req_id);
        }
        if self.has_lifecycle_interest(LifecycleEventKind::ClearInflight) {
            self.emit_lifecycle_event(
                LifecycleEventKind::ClearInflight,
                LocalLogLifecycleEvent::ClearInflight {
                    request_id: req_id.to_owned(),
                },
            );
        }
    }

    async fn drain(&self, timeout: Duration) -> Result<DrainStats, StoreError> {
        self.closing.store(true, Ordering::Release);
        let stats = self.flush_queued(timeout).await;
        self.closed.store(true, Ordering::Release);
        let _ = self.shutdown_tx.send(true);
        self.wake.notify_waiters();
        self.live_wake.notify_waiters();
        self.redis_hint_gap_wake.notify_waiters();
        stats
    }

    async fn flush_pending(&self, timeout: Duration) -> Result<DrainStats, StoreError> {
        self.flush_queued(timeout).await
    }
}

impl GatewayLogSink {
    // Acquire before spawning so concurrent timeouts cannot accumulate detached writers.
    // Once started, the writer owns the lock through COMMIT or requeue, even if the
    // handover deadline drops the JoinHandle. Replaying a merge could add its duration twice.
    async fn flush_drain_batch(&self) -> Result<(usize, usize), StoreError> {
        let guard = Arc::clone(&self.flush_lock).lock_owned().await;
        if self.queues.lock().total_len() == 0 {
            return Ok((0, 0));
        }
        let sink = self.weak_self.upgrade().ok_or_else(|| {
            StoreError::Config("log drain requires a shared sink owner".to_owned())
        })?;
        tokio::spawn(async move {
            let _guard = guard;
            let (u, a, d, merges, errors, _) = sink.flush_one_batch_locked().await;
            (u + a + d + merges, errors)
        })
        .await
        .map_err(|err| StoreError::Database(format!("log drain writer failed: {err}")))
    }

    /// Write out the queued usage/attempt/debug rows and pending Redis live removals within
    /// `timeout`, without closing the sink.
    async fn flush_queued(&self, timeout: Duration) -> Result<DrainStats, StoreError> {
        let deadline = tokio::time::Instant::now() + timeout;
        let before = self.stats();
        let mut timed_out = false;

        let mut consecutive_failures: u32 = 0;
        loop {
            // An empty queue is conclusive only under flush_lock: the previous writer may
            // still be committing, or may put its whole batch back before releasing it.
            if tokio::time::Instant::now() >= deadline {
                timed_out = match self.flush_lock.try_lock() {
                    Ok(_guard) => self.queues.lock().total_len() != 0,
                    Err(_) => true,
                };
                break;
            }

            match tokio::time::timeout_at(deadline, self.flush_drain_batch()).await {
                Ok(batch) => {
                    let (flushed, errors) = batch?;
                    if flushed > 0 {
                        consecutive_failures = 0;
                    } else if errors > 0 {
                        consecutive_failures = consecutive_failures.saturating_add(1);
                        let after = deadline.saturating_duration_since(tokio::time::Instant::now());
                        if after.is_zero() {
                            timed_out = true;
                            break;
                        }
                        let backoff = Duration::from_millis(
                            (50u64 << (consecutive_failures - 1).min(5)).min(1_000),
                        )
                        .min(after);
                        tokio::time::sleep(backoff).await;
                    } else {
                        break;
                    }
                }
                Err(_) => {
                    timed_out = true;
                    break;
                }
            }
        }

        // Include commits, isolated row failures and queue evictions by concurrent writers.
        let unconfirmed = if timed_out {
            let q = self.queues.lock();
            q.total_len() + q.in_flight
        } else {
            0
        };
        let after = self.stats();
        let stats = DrainStats {
            usage_flushed: after.flushed_usage - before.flushed_usage,
            attempts_flushed: after.flushed_attempts - before.flushed_attempts,
            debug_flushed: after.flushed_debug - before.flushed_debug,
            errors: (after.errors - before.errors)
                + (after.dropped_usage - before.dropped_usage)
                + (after.dropped_attempts - before.dropped_attempts)
                + (after.dropped_debug - before.dropped_debug),
            unconfirmed,
            timed_out,
        };

        // Flush any pending Redis `live:inflight` / `live:sess:conc:*` removals before exit.
        if self.cache.is_some() {
            {
                let mut state = self.live_sync.lock();
                let LiveSyncState {
                    ref mut pending,
                    ref flushed_in_redis,
                    ref flushed_sessions,
                    ref mut pending_recent,
                    ..
                } = *state;
                schedule_stale_finishes(
                    &self.inflight,
                    flushed_in_redis,
                    flushed_sessions,
                    pending_recent,
                    pending,
                );
            }
            for _ in 0..4 {
                let has_pending = {
                    let state = self.live_sync.lock();
                    !state.pending.is_empty()
                        || state
                            .flushed_in_redis
                            .iter()
                            .any(|id| !self.inflight.contains_key(id.as_str()))
                        || state
                            .flushed_sessions
                            .keys()
                            .any(|id| !self.inflight.contains_key(id.as_str()))
                };
                if !has_pending {
                    break;
                }
                let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                if left.is_zero() {
                    break;
                }
                let _ = tokio::time::timeout(left, self.flush_live_inflight()).await;
            }
        }

        Ok(stats)
    }
}

// ============================================================================
// PostgreSQL 18 UNNEST batch writer with SAVEPOINT debug isolation & poison-row fallback
// ============================================================================

pub(crate) async fn exec_usage_unnest_pg(
    client: &impl deadpool_postgres::GenericClient,
    rows: &[UsageLogRow],
) -> Result<u64, tokio_postgres::Error> {
    let stmt = client.prepare_cached(usage_unnest_sql()).await?;
    let n = rows.len();
    let mut id = Vec::with_capacity(n);
    let mut request_id = Vec::with_capacity(n);
    let mut created_at = Vec::with_capacity(n);
    let mut log_mode = Vec::with_capacity(n);
    let mut method = Vec::with_capacity(n);
    let mut path = Vec::with_capacity(n);
    let mut protocol = Vec::with_capacity(n);
    let mut model = Vec::with_capacity(n);
    let mut stream = Vec::with_capacity(n);
    let mut status = Vec::with_capacity(n);
    let mut duration_ms = Vec::with_capacity(n);
    let mut api_key_kind = Vec::with_capacity(n);
    let mut api_key_id = Vec::with_capacity(n);
    let mut vm_id = Vec::with_capacity(n);
    let mut account_id = Vec::with_capacity(n);
    let mut workspace = Vec::with_capacity(n);
    let mut input_tokens = Vec::with_capacity(n);
    let mut output_tokens = Vec::with_capacity(n);
    let mut error_code = Vec::with_capacity(n);
    let mut error_message = Vec::with_capacity(n);
    let mut user_agent = Vec::with_capacity(n);
    let mut ip_address = Vec::with_capacity(n);
    let mut api_key_presented = Vec::with_capacity(n);
    let mut has_tools = Vec::with_capacity(n);
    let mut via = Vec::with_capacity(n);
    let mut cache_read_tokens = Vec::with_capacity(n);
    let mut cache_creation_tokens = Vec::with_capacity(n);
    let mut cache_creation_5m_tokens = Vec::with_capacity(n);
    let mut cache_creation_1h_tokens = Vec::with_capacity(n);
    let mut requested_model = Vec::with_capacity(n);
    let mut upstream_model = Vec::with_capacity(n);
    let mut model_mismatch = Vec::with_capacity(n);
    let mut first_token_ms = Vec::with_capacity(n);
    let mut first_byte_ms = Vec::with_capacity(n);
    let mut generation_ms = Vec::with_capacity(n);
    let mut stop_reason = Vec::with_capacity(n);
    let mut attempt_count = Vec::with_capacity(n);
    let mut final_state = Vec::with_capacity(n);
    let mut final_account_id = Vec::with_capacity(n);
    let mut usage_account_id = Vec::with_capacity(n);
    let mut input_cost = Vec::with_capacity(n);
    let mut output_cost = Vec::with_capacity(n);
    let mut cache_read_cost = Vec::with_capacity(n);
    let mut cache_creation_cost = Vec::with_capacity(n);
    let mut web_search_requests = Vec::with_capacity(n);
    let mut web_search_cost = Vec::with_capacity(n);
    let mut total_cost = Vec::with_capacity(n);
    let mut pricing_model = Vec::with_capacity(n);
    let mut price_source = Vec::with_capacity(n);
    let mut price_version = Vec::with_capacity(n);
    let mut user_id = Vec::with_capacity(n);
    let mut group_id = Vec::with_capacity(n);
    let mut actual_cost = Vec::with_capacity(n);
    let mut rate_multiplier = Vec::with_capacity(n);
    let mut service_tier = Vec::with_capacity(n);
    let mut upstream_service_tier = Vec::with_capacity(n);
    let mut speed = Vec::with_capacity(n);
    let mut long_context = Vec::with_capacity(n);
    let mut session_id = Vec::with_capacity(n);
    let mut outbound_session_id = Vec::with_capacity(n);
    let mut scheduler_session_id = Vec::with_capacity(n);
    let mut reasoning_effort = Vec::with_capacity(n);
    let mut actual_reasoning_effort = Vec::with_capacity(n);
    let mut inbound_device_id = Vec::with_capacity(n);
    let mut upstream_status = Vec::with_capacity(n);
    let mut upstream_400_message = Vec::with_capacity(n);
    let mut intercept = Vec::with_capacity(n);
    let mut jev_state = Vec::with_capacity(n);
    let mut vm_owner_user_id = Vec::with_capacity(n);
    let mut image_model = Vec::with_capacity(n);
    let mut image_usage = Vec::with_capacity(n);
    let mut image_input_tokens = Vec::with_capacity(n);
    let mut image_output_tokens = Vec::with_capacity(n);
    let mut image_cost = Vec::with_capacity(n);
    let mut advisor_usage = Vec::with_capacity(n);
    let mut advisor_cost = Vec::with_capacity(n);
    let mut upstream_type = Vec::with_capacity(n);
    let mut error_details = Vec::with_capacity(n);

    for r in rows {
        let row_id = if r.id.is_empty() {
            strip_nul(&r.request_id)
        } else {
            strip_nul(&r.id)
        };
        let req_id = if r.request_id.is_empty() {
            None
        } else {
            Some(strip_nul(&r.request_id))
        };
        let ts = if r.created_at.is_empty() {
            now_iso()
        } else {
            strip_nul(&r.created_at)
        };
        id.push(row_id);
        request_id.push(req_id);
        created_at.push(ts);
        log_mode.push(strip_nul_opt(&r.log_mode));
        method.push(strip_nul_opt(&r.method));
        path.push(strip_nul_opt(&r.path));
        protocol.push(strip_nul_opt(&r.protocol));
        model.push(strip_nul_opt(&r.model));
        stream.push(r.stream);
        status.push(r.status);
        duration_ms.push(r.duration_ms);
        api_key_kind.push(strip_nul_opt(&r.api_key_kind));
        api_key_id.push(strip_nul_opt(&r.api_key_id));
        vm_id.push(strip_nul_opt(&r.vm_id));
        account_id.push(strip_nul_opt(&r.account_id));
        workspace.push(strip_nul_opt(&r.workspace));
        input_tokens.push(r.input_tokens);
        output_tokens.push(r.output_tokens);
        error_code.push(strip_nul_opt(&r.error_code));
        error_message.push(strip_nul_opt(&r.error_message));
        user_agent.push(strip_nul_opt(&r.user_agent));
        ip_address.push(strip_nul_opt(&r.ip_address));
        api_key_presented.push(strip_nul_opt(&r.api_key_presented));
        has_tools.push(r.has_tools);
        via.push(strip_nul_opt(&r.via));
        cache_read_tokens.push(r.cache_read_tokens);
        cache_creation_tokens.push(r.cache_creation_tokens);
        cache_creation_5m_tokens.push(r.cache_creation_5m_tokens);
        cache_creation_1h_tokens.push(r.cache_creation_1h_tokens);
        requested_model.push(strip_nul_opt(&r.requested_model));
        upstream_model.push(strip_nul_opt(&r.upstream_model));
        model_mismatch.push(r.model_mismatch);
        first_token_ms.push(r.first_token_ms);
        first_byte_ms.push(r.first_byte_ms);
        generation_ms.push(r.generation_ms);
        stop_reason.push(strip_nul_opt(&r.stop_reason));
        attempt_count.push(r.attempt_count);
        final_state.push(strip_nul_opt(&r.final_state));
        final_account_id.push(strip_nul_opt(&r.final_account_id));
        usage_account_id.push(strip_nul_opt(&r.usage_account_id));
        input_cost.push(r.input_cost);
        output_cost.push(r.output_cost);
        cache_read_cost.push(r.cache_read_cost);
        cache_creation_cost.push(r.cache_creation_cost);
        web_search_requests.push(r.web_search_requests);
        web_search_cost.push(r.web_search_cost);
        total_cost.push(r.total_cost);
        pricing_model.push(strip_nul_opt(&r.pricing_model));
        price_source.push(strip_nul_opt(&r.price_source));
        price_version.push(strip_nul_opt(&r.price_version));
        user_id.push(strip_nul_opt(&r.user_id));
        group_id.push(r.group_id);
        actual_cost.push(r.actual_cost);
        rate_multiplier.push(r.rate_multiplier);
        service_tier.push(strip_nul_opt(&r.service_tier));
        upstream_service_tier.push(strip_nul_opt(&r.upstream_service_tier));
        speed.push(strip_nul_opt(&r.speed));
        long_context.push(r.long_context);
        session_id.push(strip_nul_opt(&r.session_id));
        outbound_session_id.push(strip_nul_opt(&r.outbound_session_id));
        scheduler_session_id.push(strip_nul_opt(&r.scheduler_session_id));
        reasoning_effort.push(strip_nul_opt(&r.reasoning_effort));
        actual_reasoning_effort.push(strip_nul_opt(&r.actual_reasoning_effort));
        inbound_device_id.push(strip_nul_opt(&r.inbound_device_id));
        upstream_status.push(r.upstream_status);
        upstream_400_message.push(strip_nul_opt(&r.upstream_400_message));
        intercept.push(strip_nul_opt(&r.intercept));
        jev_state.push(strip_nul_opt(&r.jev_state));
        vm_owner_user_id.push(strip_nul_opt(&r.vm_owner_user_id));
        image_model.push(strip_nul_opt(&r.image_model));
        image_usage.push(strip_nul_opt(&r.image_usage));
        image_input_tokens.push(r.image_input_tokens);
        image_output_tokens.push(r.image_output_tokens);
        image_cost.push(r.image_cost);
        advisor_usage.push(strip_nul_opt(&r.advisor_usage));
        advisor_cost.push(r.advisor_cost);
        upstream_type.push(strip_nul_opt(&r.upstream_type));
        error_details.push(strip_nul_opt(&r.error_details));
    }

    let snapshots: Vec<_> = rows
        .iter()
        .map(|r| r.image_billing_snapshot.as_ref())
        .collect();
    let params: [&(dyn ToSql + Sync); 79] = [
        &id,
        &request_id,
        &created_at,
        &log_mode,
        &method,
        &path,
        &protocol,
        &model,
        &stream,
        &status,
        &duration_ms,
        &api_key_kind,
        &api_key_id,
        &vm_id,
        &account_id,
        &workspace,
        &input_tokens,
        &output_tokens,
        &error_code,
        &error_message,
        &user_agent,
        &ip_address,
        &api_key_presented,
        &has_tools,
        &via,
        &cache_read_tokens,
        &cache_creation_tokens,
        &cache_creation_5m_tokens,
        &cache_creation_1h_tokens,
        &requested_model,
        &upstream_model,
        &model_mismatch,
        &first_token_ms,
        &first_byte_ms,
        &generation_ms,
        &stop_reason,
        &attempt_count,
        &final_state,
        &final_account_id,
        &usage_account_id,
        &input_cost,
        &output_cost,
        &cache_read_cost,
        &cache_creation_cost,
        &web_search_requests,
        &web_search_cost,
        &total_cost,
        &pricing_model,
        &price_source,
        &price_version,
        &user_id,
        &group_id,
        &actual_cost,
        &rate_multiplier,
        &service_tier,
        &upstream_service_tier,
        &speed,
        &long_context,
        &session_id,
        &outbound_session_id,
        &scheduler_session_id,
        &reasoning_effort,
        &actual_reasoning_effort,
        &inbound_device_id,
        &upstream_status,
        &upstream_400_message,
        &intercept,
        &jev_state,
        &vm_owner_user_id,
        &image_model,
        &image_usage,
        &image_input_tokens,
        &image_output_tokens,
        &image_cost,
        &advisor_usage,
        &advisor_cost,
        &upstream_type,
        &error_details,
        &snapshots,
    ];
    client.execute(&stmt, &params).await
}

async fn exec_attempts_unnest_pg(
    client: &deadpool_postgres::Transaction<'_>,
    rows: &[RequestAttemptRow],
) -> Result<(), tokio_postgres::Error> {
    let stmt = client.prepare_cached(attempts_unnest_sql()).await?;
    let n = rows.len();
    let mut request_id = Vec::with_capacity(n);
    let mut attempt_no = Vec::with_capacity(n);
    let mut vm_id = Vec::with_capacity(n);
    let mut account_id = Vec::with_capacity(n);
    let mut model = Vec::with_capacity(n);
    let mut selection_reason = Vec::with_capacity(n);
    let mut selection_notes_json = Vec::with_capacity(n);
    let mut started_at = Vec::with_capacity(n);
    let mut completed_at = Vec::with_capacity(n);
    let mut upstream_status = Vec::with_capacity(n);
    let mut error_scope = Vec::with_capacity(n);
    let mut action = Vec::with_capacity(n);
    let mut cooldown_until = Vec::with_capacity(n);
    let mut downstream_committed = Vec::with_capacity(n);
    let mut terminal_state = Vec::with_capacity(n);
    let mut usage_json = Vec::with_capacity(n);
    let mut wait_ms = Vec::with_capacity(n);
    let mut ttft_ms = Vec::with_capacity(n);
    let mut latency_ms = Vec::with_capacity(n);
    let mut queue_wait_ms = Vec::with_capacity(n);
    let mut scheduling_ms = Vec::with_capacity(n);
    let mut error_code = Vec::with_capacity(n);
    let mut upstream_type = Vec::with_capacity(n);
    let mut error_details_json = Vec::with_capacity(n);
    let mut hop_request_id = Vec::with_capacity(n);
    let mut provider_run_id = Vec::with_capacity(n);
    let mut provider_turn_id = Vec::with_capacity(n);
    let mut provider_attempt_id = Vec::with_capacity(n);
    let mut provider_request_id = Vec::with_capacity(n);

    for r in rows {
        let start = r
            .started_at
            .clone()
            .or_else(|| r.completed_at.clone())
            .unwrap_or_else(now_iso);
        request_id.push(strip_nul(&r.request_id));
        attempt_no.push(r.attempt_no);
        vm_id.push(strip_nul_opt(&r.vm_id));
        account_id.push(strip_nul_opt(&r.account_id));
        model.push(strip_nul_opt(&r.model));
        selection_reason.push(strip_nul_opt(&r.selection_reason));
        selection_notes_json.push(strip_nul_opt(&r.selection_notes_json));
        started_at.push(strip_nul(&start));
        completed_at.push(strip_nul_opt(&r.completed_at));
        upstream_status.push(r.upstream_status);
        error_scope.push(strip_nul_opt(&r.error_scope));
        action.push(strip_nul_opt(&r.action));
        cooldown_until.push(r.cooldown_until);
        downstream_committed.push(if r.downstream_committed.unwrap_or(0) > 0 {
            1i32
        } else {
            0i32
        });
        terminal_state.push(strip_nul_opt(&r.terminal_state));
        usage_json.push(strip_nul_opt(&r.usage_json));
        wait_ms.push(r.wait_ms);
        ttft_ms.push(r.ttft_ms);
        latency_ms.push(r.latency_ms);
        queue_wait_ms.push(r.queue_wait_ms);
        scheduling_ms.push(r.scheduling_ms);
        error_code.push(strip_nul_opt(&r.error_code));
        upstream_type.push(strip_nul_opt(&r.upstream_type));
        error_details_json.push(strip_nul_opt(&r.error_details_json));
        hop_request_id.push(strip_nul_opt(&r.hop_request_id));
        provider_run_id.push(strip_nul_opt(&r.provider_run_id));
        provider_turn_id.push(strip_nul_opt(&r.provider_turn_id));
        provider_attempt_id.push(r.provider_attempt_id);
        provider_request_id.push(strip_nul_opt(&r.provider_request_id));
    }

    let params: [&(dyn ToSql + Sync); 29] = [
        &request_id,
        &attempt_no,
        &vm_id,
        &account_id,
        &model,
        &selection_reason,
        &selection_notes_json,
        &started_at,
        &completed_at,
        &upstream_status,
        &error_scope,
        &action,
        &cooldown_until,
        &downstream_committed,
        &terminal_state,
        &usage_json,
        &wait_ms,
        &ttft_ms,
        &latency_ms,
        &queue_wait_ms,
        &scheduling_ms,
        &error_code,
        &upstream_type,
        &error_details_json,
        &hop_request_id,
        &provider_run_id,
        &provider_turn_id,
        &provider_attempt_id,
        &provider_request_id,
    ];
    client.execute(&stmt, &params).await?;
    Ok(())
}

async fn exec_debug_unnest_pg(
    client: &deadpool_postgres::Transaction<'_>,
    rows: &[RequestDebugRow],
) -> Result<(), tokio_postgres::Error> {
    let stmt = client.prepare_cached(debug_unnest_sql()).await?;
    let n = rows.len();
    let mut request_id = Vec::with_capacity(n);
    let mut ts = Vec::with_capacity(n);
    let mut record_json = Vec::with_capacity(n);
    for r in rows {
        request_id.push(strip_nul(&r.request_id));
        ts.push(strip_nul(&r.ts));
        record_json.push(strip_nul(&r.record_json));
    }
    let params: [&(dyn ToSql + Sync); 3] = [&request_id, &ts, &record_json];
    client.execute(&stmt, &params).await?;
    Ok(())
}

async fn exec_tool_continuation_merge_pg(
    client: &deadpool_postgres::Transaction<'_>,
    merge: &PendingToolContinuationMerge,
    max_debug_bytes: usize,
) -> Result<(), tokio_postgres::Error> {
    let parent_id = strip_nul(&merge.parent_request_id);
    let delta_ms = merge.duration_ms.max(0);
    if delta_ms > 0 {
        let upd = client
            .prepare_cached(
                "UPDATE usage_logs SET duration_ms = COALESCE(duration_ms, 0) + $1::bigint WHERE request_id = $2::text",
            )
            .await?;
        client.execute(&upd, &[&delta_ms, &parent_id]).await?;
    }
    let get_dbg = client
        .prepare_cached("SELECT ts, record_json FROM request_log_debug WHERE request_id = $1::text")
        .await?;
    let upsert_dbg = client
        .prepare_cached(
            "INSERT INTO request_log_debug (request_id, ts, record_json) VALUES ($1::text, $2::text, $3::text) \
             ON CONFLICT (request_id) DO UPDATE SET ts = EXCLUDED.ts, record_json = EXCLUDED.record_json",
        )
        .await?;
    if let Some(dbg_row) = client.query_opt(&get_dbg, &[&parent_id]).await? {
        let existing_ts: String = dbg_row.get(0);
        let existing_json: String = dbg_row.get(1);
        if let Some(updated_json) = apply_tool_continuation_to_debug_json(
            &existing_json,
            delta_ms,
            &merge.continuation,
            max_debug_bytes,
        ) {
            let ts = if existing_ts.is_empty() {
                now_iso()
            } else {
                strip_nul(&existing_ts)
            };
            client
                .execute(&upsert_dbg, &[&parent_id, &ts, &strip_nul(&updated_json)])
                .await?;
        }
    } else {
        let get_usage = client
            .prepare_cached(
                "SELECT created_at, duration_ms FROM usage_logs WHERE request_id = $1::text",
            )
            .await?;
        if let Some(parent_row) = client.query_opt(&get_usage, &[&parent_id]).await? {
            let created_at: Option<String> = parent_row.get(0);
            let total_dur: Option<i64> = parent_row.get(1);
            let ts = created_at
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(strip_nul)
                .or_else(|| {
                    (!merge.continuation.ts.trim().is_empty())
                        .then(|| strip_nul(merge.continuation.ts.trim()))
                })
                .unwrap_or_else(now_iso);
            let dur = total_dur.unwrap_or(delta_ms);
            let compact_json = build_compact_tool_continuation_debug_json(
                &parent_id,
                &ts,
                dur,
                &merge.continuation,
                max_debug_bytes,
            );
            client
                .execute(&upsert_dbg, &[&parent_id, &ts, &strip_nul(&compact_json)])
                .await?;
        }
    }
    Ok(())
}

struct PgBatchFlushOutcome {
    usage_ok: usize,
    attempts_ok: usize,
    debug_ok: usize,
    merges_ok: usize,
    errors: usize,
    committed: bool,
    committed_request_ids: Vec<String>,
    committed_row_ids: Vec<String>,
}

impl PgBatchFlushOutcome {
    fn uncommitted(errors: usize) -> Self {
        Self {
            usage_ok: 0,
            attempts_ok: 0,
            debug_ok: 0,
            merges_ok: 0,
            errors: errors.max(1),
            committed: false,
            committed_request_ids: Vec::new(),
            committed_row_ids: Vec::new(),
        }
    }
}

fn push_committed_id(out: &mut Vec<String>, seen: &mut HashSet<String>, raw_id: &str) {
    let trimmed = raw_id.trim();
    if trimmed.is_empty() {
        return;
    }
    if seen.insert(trimmed.to_owned()) {
        out.push(trimmed.to_owned());
    }
}

fn record_usage_row_locator(
    row: &UsageLogRow,
    req_ids: &mut Vec<String>,
    req_seen: &mut HashSet<String>,
    row_ids: &mut Vec<String>,
    row_seen: &mut HashSet<String>,
) {
    let rid = row.request_id.trim();
    if !rid.is_empty() {
        push_committed_id(req_ids, req_seen, rid);
    } else {
        push_committed_id(row_ids, row_seen, &row.id);
    }
}

async fn flush_batch_pg(
    pool: &deadpool_postgres::Pool,
    usage_rows: &[UsageLogRow],
    attempt_rows: &[RequestAttemptRow],
    debug_rows: &[QueuedDebugRow],
    merge_items: &[PendingToolContinuationMerge],
    max_debug_bytes: usize,
    synchronous_commit: bool,
) -> PgBatchFlushOutcome {
    let mut connection = match pool.get().await {
        Ok(c) => c,
        Err(err) => {
            tracing::warn!(error = %err, "pg log sink pool acquire failed");
            return PgBatchFlushOutcome::uncommitted(1);
        }
    };

    let mut usage_ok = 0usize;
    let mut attempts_ok = 0usize;
    let mut debug_ok = 0usize;
    let mut merges_ok = 0usize;
    let mut errors = 0usize;
    let mut committed_request_ids: Vec<String> = Vec::new();
    let mut committed_seen: HashSet<String> = HashSet::new();
    let mut committed_row_ids: Vec<String> = Vec::new();
    let mut committed_row_seen: HashSet<String> = HashSet::new();

    // Fast recycling does not reset transactions. Drop queues ROLLBACK before any
    // subsequent borrower can issue a query, including on cancellation or early return.
    let client = match connection.transaction().await {
        Ok(tx) => tx,
        Err(err) => {
            tracing::warn!(error = %err, "pg log sink BEGIN failed");
            return PgBatchFlushOutcome::uncommitted(1);
        }
    };
    if !synchronous_commit {
        if let Err(err) = client
            .batch_execute("SET LOCAL synchronous_commit = off")
            .await
        {
            tracing::warn!(error = %err, "pg log sink SET LOCAL failed");
            return PgBatchFlushOutcome::uncommitted(1);
        }
    } else if let Err(err) = client
        .batch_execute("SET LOCAL synchronous_commit = on")
        .await
    {
        tracing::warn!(error = %err, "pg log sink SET LOCAL failed");
        return PgBatchFlushOutcome::uncommitted(1);
    }

    // 1. usage_logs inside SAVEPOINT so poison-row fallback preserves remaining tables.
    if !usage_rows.is_empty() {
        if let Err(err) = client.batch_execute("SAVEPOINT sp_usage").await {
            tracing::warn!(error = %err, "pg log sink SAVEPOINT sp_usage failed");
            return PgBatchFlushOutcome::uncommitted(errors + 1);
        }
        match exec_usage_unnest_pg(&client, usage_rows).await.map(|_| ()) {
            Ok(()) => {
                if let Err(err) = client.batch_execute("RELEASE SAVEPOINT sp_usage").await {
                    tracing::warn!(error = %err, "pg log sink RELEASE sp_usage failed");
                    return PgBatchFlushOutcome::uncommitted(errors + 1);
                }
                usage_ok = usage_rows.len();
                for row in usage_rows {
                    record_usage_row_locator(
                        row,
                        &mut committed_request_ids,
                        &mut committed_seen,
                        &mut committed_row_ids,
                        &mut committed_row_seen,
                    );
                }
            }
            Err(err) => {
                errors += 1;
                if client.client().is_closed()
                    || client
                        .batch_execute("ROLLBACK TO SAVEPOINT sp_usage; RELEASE SAVEPOINT sp_usage")
                        .await
                        .is_err()
                {
                    tracing::warn!(error = %err, count = usage_rows.len(), "usage_logs batch aborted due to connection/tx failure; requeuing batch");
                    return PgBatchFlushOutcome::uncommitted(errors);
                }
                tracing::warn!(error = %err, count = usage_rows.len(), "usage_logs batch failed, isolating poison rows");
                for row in usage_rows {
                    if client
                        .batch_execute("SAVEPOINT sp_usage_row")
                        .await
                        .is_err()
                    {
                        return PgBatchFlushOutcome::uncommitted(errors + 1);
                    }
                    match exec_usage_unnest_pg(&client, std::slice::from_ref(row))
                        .await
                        .map(|_| ())
                    {
                        Ok(()) => {
                            if client
                                .batch_execute("RELEASE SAVEPOINT sp_usage_row")
                                .await
                                .is_err()
                            {
                                return PgBatchFlushOutcome::uncommitted(errors + 1);
                            }
                            usage_ok += 1;
                            record_usage_row_locator(
                                row,
                                &mut committed_request_ids,
                                &mut committed_seen,
                                &mut committed_row_ids,
                                &mut committed_row_seen,
                            );
                        }
                        Err(_) => {
                            errors += 1;
                            if client.client().is_closed()
                                || client
                                    .batch_execute("ROLLBACK TO SAVEPOINT sp_usage_row; RELEASE SAVEPOINT sp_usage_row")
                                    .await
                                    .is_err()
                            {
                                return PgBatchFlushOutcome::uncommitted(errors);
                            }
                        }
                    }
                }
            }
        }
    }

    // 2. request_attempts inside SAVEPOINT.
    if !attempt_rows.is_empty() {
        if let Err(err) = client.batch_execute("SAVEPOINT sp_attempts").await {
            tracing::warn!(error = %err, "pg log sink SAVEPOINT sp_attempts failed");
            return PgBatchFlushOutcome::uncommitted(errors + 1);
        }
        match exec_attempts_unnest_pg(&client, attempt_rows).await {
            Ok(()) => {
                if let Err(err) = client.batch_execute("RELEASE SAVEPOINT sp_attempts").await {
                    tracing::warn!(error = %err, "pg log sink RELEASE sp_attempts failed");
                    return PgBatchFlushOutcome::uncommitted(errors + 1);
                }
                attempts_ok = attempt_rows.len();
                for row in attempt_rows {
                    push_committed_id(
                        &mut committed_request_ids,
                        &mut committed_seen,
                        &row.request_id,
                    );
                }
            }
            Err(err) => {
                errors += 1;
                if client.client().is_closed()
                    || client
                        .batch_execute(
                            "ROLLBACK TO SAVEPOINT sp_attempts; RELEASE SAVEPOINT sp_attempts",
                        )
                        .await
                        .is_err()
                {
                    tracing::warn!(error = %err, count = attempt_rows.len(), "request_attempts batch aborted due to connection/tx failure; requeuing batch");
                    return PgBatchFlushOutcome::uncommitted(errors);
                }
                tracing::warn!(error = %err, count = attempt_rows.len(), "request_attempts batch failed, isolating poison rows");
                for row in attempt_rows {
                    if client.batch_execute("SAVEPOINT sp_att_row").await.is_err() {
                        return PgBatchFlushOutcome::uncommitted(errors + 1);
                    }
                    match exec_attempts_unnest_pg(&client, std::slice::from_ref(row)).await {
                        Ok(()) => {
                            if client
                                .batch_execute("RELEASE SAVEPOINT sp_att_row")
                                .await
                                .is_err()
                            {
                                return PgBatchFlushOutcome::uncommitted(errors + 1);
                            }
                            attempts_ok += 1;
                            push_committed_id(
                                &mut committed_request_ids,
                                &mut committed_seen,
                                &row.request_id,
                            );
                        }
                        Err(_) => {
                            errors += 1;
                            if client.client().is_closed()
                                || client
                                    .batch_execute("ROLLBACK TO SAVEPOINT sp_att_row; RELEASE SAVEPOINT sp_att_row")
                                    .await
                                    .is_err()
                            {
                                return PgBatchFlushOutcome::uncommitted(errors);
                            }
                        }
                    }
                }
            }
        }
    }

    // 3. request_log_debug strictly isolated inside SAVEPOINT so debug errors never abort usage/attempts.
    if !debug_rows.is_empty() {
        let plain_debug: Vec<RequestDebugRow> = debug_rows.iter().map(|d| d.row.clone()).collect();
        if let Err(err) = client.batch_execute("SAVEPOINT sp_debug").await {
            tracing::warn!(error = %err, "pg log sink SAVEPOINT sp_debug failed");
            return PgBatchFlushOutcome::uncommitted(errors + 1);
        }
        match exec_debug_unnest_pg(&client, &plain_debug).await {
            Ok(()) => {
                if let Err(err) = client.batch_execute("RELEASE SAVEPOINT sp_debug").await {
                    tracing::warn!(error = %err, "pg log sink RELEASE sp_debug failed");
                    return PgBatchFlushOutcome::uncommitted(errors + 1);
                }
                debug_ok = debug_rows.len();
                for item in debug_rows {
                    if item.notify_parent {
                        push_committed_id(
                            &mut committed_request_ids,
                            &mut committed_seen,
                            &item.row.request_id,
                        );
                    }
                }
            }
            Err(err) => {
                errors += 1;
                if client.client().is_closed()
                    || client
                        .batch_execute("ROLLBACK TO SAVEPOINT sp_debug; RELEASE SAVEPOINT sp_debug")
                        .await
                        .is_err()
                {
                    tracing::warn!(error = %err, count = debug_rows.len(), "request_log_debug batch aborted due to connection/tx failure; requeuing batch");
                    return PgBatchFlushOutcome::uncommitted(errors);
                }
                tracing::warn!(error = %err, count = debug_rows.len(), "request_log_debug batch failed, isolating poison rows");
                for item in debug_rows {
                    if client.batch_execute("SAVEPOINT sp_dbg_row").await.is_err() {
                        return PgBatchFlushOutcome::uncommitted(errors + 1);
                    }
                    match exec_debug_unnest_pg(&client, std::slice::from_ref(&item.row)).await {
                        Ok(()) => {
                            if client
                                .batch_execute("RELEASE SAVEPOINT sp_dbg_row")
                                .await
                                .is_err()
                            {
                                return PgBatchFlushOutcome::uncommitted(errors + 1);
                            }
                            debug_ok += 1;
                            if item.notify_parent {
                                push_committed_id(
                                    &mut committed_request_ids,
                                    &mut committed_seen,
                                    &item.row.request_id,
                                );
                            }
                        }
                        Err(_) => {
                            errors += 1;
                            if client.client().is_closed()
                                || client
                                    .batch_execute("ROLLBACK TO SAVEPOINT sp_dbg_row; RELEASE SAVEPOINT sp_dbg_row")
                                    .await
                                    .is_err()
                            {
                                return PgBatchFlushOutcome::uncommitted(errors);
                            }
                        }
                    }
                }
            }
        }
    }

    // 4. Gemini tool-continuation merges isolated inside per-item SAVEPOINTs.
    for merge in merge_items {
        if client
            .batch_execute("SAVEPOINT sp_merge_row")
            .await
            .is_err()
        {
            return PgBatchFlushOutcome::uncommitted(errors + 1);
        }
        match exec_tool_continuation_merge_pg(&client, merge, max_debug_bytes).await {
            Ok(()) => {
                if client
                    .batch_execute("RELEASE SAVEPOINT sp_merge_row")
                    .await
                    .is_err()
                {
                    return PgBatchFlushOutcome::uncommitted(errors + 1);
                }
                merges_ok += 1;
                push_committed_id(
                    &mut committed_request_ids,
                    &mut committed_seen,
                    &merge.parent_request_id,
                );
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    parent_request_id = %merge.parent_request_id,
                    "tool_continuation merge failed"
                );
                errors += 1;
                if client.client().is_closed()
                    || client
                        .batch_execute(
                            "ROLLBACK TO SAVEPOINT sp_merge_row; RELEASE SAVEPOINT sp_merge_row",
                        )
                        .await
                        .is_err()
                {
                    return PgBatchFlushOutcome::uncommitted(errors);
                }
            }
        }
    }

    if let Err(err) = client.commit().await {
        tracing::warn!(error = %err, "pg log sink COMMIT failed");
        return PgBatchFlushOutcome::uncommitted(errors + 1);
    }

    PgBatchFlushOutcome {
        usage_ok,
        attempts_ok,
        debug_ok,
        merges_ok,
        errors,
        committed: true,
        committed_request_ids,
        committed_row_ids,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::GatewayCacheConfig;
    use crate::db::build_pg_pool;

    fn lazy_test_pg_db() -> StoreDatabase {
        StoreDatabase::Postgres(
            build_pg_pool("postgresql://vm2api:test@127.0.0.1:1/vm2api", 2)
                .expect("build lazy pg pool"),
        )
    }

    #[tokio::test]
    async fn live_inflight_preserves_flushed_ids_across_redis_outage() {
        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let sink = GatewayLogSink::new_with_cache(
            lazy_test_pg_db(),
            Some(Arc::clone(&cache)),
            LogSinkConfig {
                auto_spawn_worker: false,
                ..LogSinkConfig::default()
            },
        );

        // Simulate a request whose Start was previously ZADD'd to Redis before a Redis restart.
        sink.mark_inflight(
            "req_pre_restart",
            &InflightMeta {
                request_id: CompactString::from("req_pre_restart"),
                model: CompactString::from("claude-sonnet-4-6"),
                ..InflightMeta::default()
            },
        );
        {
            let mut state = sink.live_sync.lock();
            state.pending.clear();
            state.flushed_in_redis.insert("req_pre_restart".to_string());
        }

        // Request completes while Redis is unavailable (`cache.redis_connection()` is `None`),
        // and a brand-new request also starts during the outage.
        sink.clear_inflight("req_pre_restart");
        sink.mark_inflight("req_during_outage", &InflightMeta::default());

        // Flush while Redis is disconnected must fail-open, clear `pending` (bounded memory),
        // AND preserve `req_pre_restart` in `flushed_in_redis` so Redis recovery emits ZREM+DEL.
        assert_eq!(sink.flush_live_inflight().await, 0);
        {
            let state = sink.live_sync.lock();
            assert!(
                state.pending.is_empty(),
                "pending ops must be cleared during outage to bound memory"
            );
            assert!(
                state.flushed_in_redis.contains("req_pre_restart"),
                "pre-outage ZADD'd request must stay tracked until Redis ZREM succeeds"
            );
            assert!(
                !state.flushed_in_redis.contains("req_during_outage"),
                "request started during outage was never ZADD'd and must not enter flushed_in_redis"
            );
        }
    }

    fn usage_row(id: &str) -> UsageLogRow {
        UsageLogRow {
            id: id.to_string(),
            request_id: id.to_string(),
            ..UsageLogRow::default()
        }
    }

    #[tokio::test]
    async fn timed_out_flush_finishes_once_and_releases_the_pg_transaction() {
        let Some(pg) = crate::db::test_pg::IsolatedPgSchema::open("log_timeout", 2).await else {
            eprintln!("skip: VM2API_TEST_PG_URL not set");
            return;
        };
        let mut admin = pg.pool.get().await.unwrap();
        let columns = USAGE_LOG_COLUMNS
            .iter()
            .map(|(name, ty)| format!("{name} {ty}"))
            .collect::<Vec<_>>()
            .join(", ");
        admin
            .batch_execute(&format!(
                "CREATE TABLE usage_logs ({columns}, PRIMARY KEY (id), UNIQUE (request_id));
                 CREATE TABLE request_log_debug (request_id TEXT PRIMARY KEY, ts TEXT, record_json TEXT);
                 CREATE TABLE reuse_probe (id INT)"
            ))
            .await
            .unwrap();
        let sink = GatewayLogSink::new(
            pg.db(),
            LogSinkConfig {
                auto_spawn_worker: false,
                ..LogSinkConfig::default()
            },
        );
        // Queue the non-idempotent duration update separately from its parent row.
        sink.merge_tool_continuation("parent", 7, ToolContinuationRecord::default());
        for id in ["parent", "second", "third"] {
            sink.enqueue_usage(usage_row(id));
        }
        let lock = admin.transaction().await.unwrap();
        lock.batch_execute("LOCK TABLE usage_logs IN ACCESS EXCLUSIVE MODE")
            .await
            .unwrap();
        let stats = tokio::time::timeout(
            Duration::from_secs(3),
            sink.flush_pending(Duration::from_millis(500)),
        )
        .await
        .expect("flush must return while the lock is still held")
        .unwrap();
        assert!(stats.timed_out);
        assert_eq!(stats.unconfirmed, 4);
        let blocked: bool = lock
            .query_one(
                "SELECT EXISTS (SELECT FROM pg_locks WHERE relation = 'usage_logs'::regclass AND NOT granted)",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert!(blocked, "the batch must have reached the locked table");
        lock.commit().await.unwrap();

        let recovered = sink.flush_pending(Duration::from_secs(5)).await.unwrap();
        assert!(!recovered.timed_out);
        assert_eq!(recovered.errors, 0);
        // The only other pooled connection must now commit an unrelated write on its own.
        let reused = pg.pool.get().await.unwrap();
        let pid: i32 = reused
            .query_one(
                "INSERT INTO reuse_probe VALUES (1) RETURNING pg_backend_pid()",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        let row = admin
            .query_one(
                "SELECT count(*), sum(duration_ms)::bigint, (SELECT count(*) FROM reuse_probe),
                        (SELECT xact_start IS NULL FROM pg_stat_activity WHERE pid = $1)
                 FROM usage_logs",
                &[&pid],
            )
            .await
            .unwrap();
        assert_eq!(row.get::<_, i64>(2), 1, "pooled write left uncommitted");
        assert!(
            row.get::<_, bool>(3),
            "pooled connection still in transaction"
        );
        assert_eq!(row.get::<_, i64>(0), 3);
        assert_eq!(row.get::<_, i64>(1), 7);
        assert_eq!(sink.stats().flushed_usage, 3);
        drop(reused);

        // The handed-over sink still accepts writes. SIGTERM must count queued and
        // in-flight entries even if the process cannot stay up to see their commit.
        let lock = admin.transaction().await.unwrap();
        lock.batch_execute("LOCK TABLE usage_logs IN ACCESS EXCLUSIVE MODE")
            .await
            .unwrap();
        for id in ["fourth", "fifth", "sixth"] {
            sink.enqueue_usage(usage_row(id));
        }
        let shutdown = tokio::time::timeout(
            Duration::from_secs(3),
            sink.drain(Duration::from_millis(500)),
        )
        .await
        .expect("shutdown must return while the lock is still held")
        .unwrap();
        assert!(shutdown.timed_out);
        assert_eq!(shutdown.unconfirmed, 3);
        lock.commit().await.unwrap();
        let guard = tokio::time::timeout(Duration::from_secs(5), sink.flush_lock.lock())
            .await
            .expect("the original writer must complete after unlock");
        assert_eq!(sink.stats().flushed_usage, 6);
        drop(guard);
        drop(admin);
        pg.cleanup().await;
    }

    #[tokio::test]
    async fn drain_waits_for_dequeued_batch_and_retries_after_requeue() {
        let StoreDatabase::Postgres(pool) = lazy_test_pg_db();
        // Block the writer at pool acquisition, after dequeue and before BEGIN.
        pool.resize(0);
        let sink = GatewayLogSink::new(
            StoreDatabase::Postgres(pool.clone()),
            LogSinkConfig {
                auto_spawn_worker: false,
                ..LogSinkConfig::default()
            },
        );
        sink.enqueue_usage(usage_row("req_in_flight"));
        let mut writer = std::pin::pin!(sink.flush_one_batch());
        tokio::select! {
            biased;
            _ = &mut writer => panic!("writer should be blocked on the pool"),
            _ = std::future::ready(()) => {}
        }
        assert_eq!(sink.stats().pending_usage, 0);
        assert!(sink.flush_lock.try_lock().is_err());

        let mut drain = std::pin::pin!(sink.drain(Duration::from_millis(100)));
        tokio::select! {
            biased;
            result = &mut drain => panic!("drain returned before the writer: {result:?}"),
            _ = std::future::ready(()) => {}
        }
        assert!(sink.flush_pending(Duration::ZERO).await.unwrap().timed_out);
        pool.close();
        assert_eq!(writer.await, (0, 0, 0, 1));
        let stats = drain.await.unwrap();
        assert!(stats.timed_out);
        assert_eq!(stats.unconfirmed, 1);
        assert!(stats.errors >= 2, "expected the writer and retry errors");
        assert_eq!(sink.stats().pending_usage, 1);
    }

    // Blue/green SIGUSR1: the handed-over instance keeps finishing in-flight streams, so a flush
    // at handover must leave the sink open; only SIGTERM's `drain` closes it.
    #[tokio::test]
    async fn flush_pending_keeps_sink_open_but_drain_closes_it() {
        let cfg = || LogSinkConfig {
            auto_spawn_worker: false,
            ..LogSinkConfig::default()
        };
        let handed_over = GatewayLogSink::new(lazy_test_pg_db(), cfg());
        handed_over
            .flush_pending(Duration::from_millis(100))
            .await
            .expect("flush_pending");
        handed_over.enqueue_usage(usage_row("req_after_handover"));
        let st = handed_over.stats();
        assert_eq!(
            st.pending_usage, 1,
            "row finished after handover must be queued"
        );
        assert_eq!(st.dropped_usage, 0);

        let shut_down = GatewayLogSink::new(lazy_test_pg_db(), cfg());
        shut_down
            .drain(Duration::from_millis(100))
            .await
            .expect("drain");
        shut_down.enqueue_usage(usage_row("req_after_sigterm"));
        let st = shut_down.stats();
        assert_eq!(st.pending_usage, 0);
        assert_eq!(st.dropped_usage, 1);
    }

    #[test]
    fn truncate_debug_record_json_preserves_compact_headers_and_metadata() {
        let cap = 1024;
        let compact_raw = serde_json::json!({
            "request_id": "req_trunc_hdr_1",
            "status": 200,
            "model": "gemini-4-hydrogen-medium",
            "path": "/v1beta/models/gemini-4:generateContent",
            "method": "POST",
            "inbound_body": "x".repeat(4000),
            "headers": {
                "user-agent": "Go-http-client/1.1",
                "content-type": "application/json"
            }
        })
        .to_string();
        let compact = truncate_debug_record_json(&compact_raw, cap);
        assert!(compact.len() <= cap);
        let parsed: serde_json::Value = serde_json::from_str(&compact).unwrap();
        assert_eq!(parsed["_truncated"], serde_json::Value::Bool(true));
        assert_eq!(parsed["request_id"], "req_trunc_hdr_1");
        assert_eq!(parsed["status"], 200);
        assert_eq!(parsed["model"], "gemini-4-hydrogen-medium");
        assert_eq!(parsed["headers"]["user-agent"], "Go-http-client/1.1");
        assert_eq!(parsed["headers"]["content-type"], "application/json");
        assert!(parsed["preview"].is_string());

        // Empty object headers `{}` is preserved to distinguish headerless callers from dropped snapshots.
        let empty_hdr_raw = serde_json::json!({
            "request_id": "req_empty_hdr",
            "headers": {},
            "inbound_body": "x".repeat(4000),
        })
        .to_string();
        let empty_hdr = truncate_debug_record_json(&empty_hdr_raw, cap);
        assert!(empty_hdr.len() <= cap);
        let parsed_empty: serde_json::Value = serde_json::from_str(&empty_hdr).unwrap();
        assert_eq!(parsed_empty["headers"], serde_json::json!({}));

        // Oversized headers (> 8 KiB) are dropped cleanly while keeping record valid and bounded.
        let huge_hdr_raw = serde_json::json!({
            "request_id": "req_trunc_hdr_2",
            "status": 200,
            "headers": { "x-huge": "h".repeat(9000) },
            "inbound_body": "x".repeat(10_000),
        })
        .to_string();
        let huge_hdr = truncate_debug_record_json(&huge_hdr_raw, 16_384);
        assert!(huge_hdr.len() <= 16_384);
        let parsed_huge: serde_json::Value = serde_json::from_str(&huge_hdr).unwrap();
        assert!(parsed_huge.get("headers").is_none());
        assert_eq!(parsed_huge["request_id"], "req_trunc_hdr_2");

        // Non-object headers (array) and non-scalar metadata (object model) are skipped.
        let non_obj_raw = serde_json::json!({
            "model": { "nested": true },
            "headers": ["not-an-object"],
            "inbound_body": "x".repeat(4000),
        })
        .to_string();
        let non_obj = truncate_debug_record_json(&non_obj_raw, cap);
        let parsed_non_obj: serde_json::Value = serde_json::from_str(&non_obj).unwrap();
        assert!(parsed_non_obj.get("headers").is_none());
        assert!(parsed_non_obj.get("model").is_none());

        // Raw NUL bytes and JSON-escaped `\u0000` in header keys/values and scalar metadata are stripped.
        let nul_raw = format!(
            "{{\"request_id\":\"req_\\u00003\",\"headers\":{{\"x-k\\u0000ey\":\"v\\u0000al\",\"x-r\0aw\":\"a\0b\"}},\"inbound_body\":\"{}\"}}",
            "x".repeat(4000)
        );
        let nul_out = truncate_debug_record_json(&nul_raw, 512);
        assert!(nul_out.len() <= 512);
        assert!(!nul_out.contains('\0'));
        let parsed_nul: serde_json::Value = serde_json::from_str(&nul_out).unwrap();
        assert_eq!(parsed_nul["request_id"], "req_3");
        assert_eq!(parsed_nul["headers"]["x-key"], "val");
        assert_eq!(parsed_nul["headers"]["x-raw"], "ab");
        assert!(
            !serde_json::to_string(&parsed_nul["headers"])
                .unwrap()
                .contains("\\u0000")
        );

        // Oversized scalar field does not crowd out compact headers.
        let big_path_raw = serde_json::json!({
            "request_id": "req_big_path",
            "path": "/".repeat(2000),
            "headers": { "user-agent": "Go-http-client/1.1" },
            "inbound_body": "x".repeat(4000),
        })
        .to_string();
        let big_path_out = truncate_debug_record_json(&big_path_raw, 512);
        assert!(big_path_out.len() <= 512);
        let parsed_big_path: serde_json::Value = serde_json::from_str(&big_path_out).unwrap();
        assert!(parsed_big_path.get("path").is_none());
        assert_eq!(
            parsed_big_path["headers"]["user-agent"],
            "Go-http-client/1.1"
        );

        // A scalar field that fits under `max_bytes` alone (385 bytes under cap=512) must not evict compact headers.
        let med_path_raw = serde_json::json!({
            "request_id": "req_med_path",
            "path": "/".repeat(385),
            "headers": { "user-agent": "Go-http-client/1.1" },
            "inbound_body": "x".repeat(4000),
        })
        .to_string();
        let med_path_out = truncate_debug_record_json(&med_path_raw, 512);
        assert!(med_path_out.len() <= 512);
        let parsed_med_path: serde_json::Value = serde_json::from_str(&med_path_out).unwrap();
        assert_eq!(parsed_med_path["request_id"], "req_med_path");
        assert_eq!(
            parsed_med_path["headers"]["user-agent"],
            "Go-http-client/1.1"
        );

        // `RequestDebugRow::with_truncated_json` reuses `truncate_debug_record_json` (valid JSON + headers).
        let huge_row_raw = serde_json::json!({
            "request_id": "req_row_helper",
            "headers": { "user-agent": "Go-http-client/1.1" },
            "inbound_body": "x".repeat(MAX_DEBUG_RECORD_BYTES + 4096),
        })
        .to_string();
        let row = RequestDebugRow::with_truncated_json(
            "req_row_helper".to_string(),
            "2026-12-07T00:00:00Z".to_string(),
            &huge_row_raw,
        );
        assert!(row.record_json.len() <= MAX_DEBUG_RECORD_BYTES);
        let parsed_row: serde_json::Value = serde_json::from_str(&row.record_json).unwrap();
        assert_eq!(parsed_row["_truncated"], serde_json::Value::Bool(true));
        assert_eq!(parsed_row["headers"]["user-agent"], "Go-http-client/1.1");

        // Tight cap boundary around `base + headers + preview:""` never overflows `max_bytes`.
        let tight_hdr = serde_json::json!({ "user-agent": "Go-http-client/1.1" });
        let tight_raw = serde_json::json!({
            "headers": tight_hdr,
            "inbound_body": "\"".repeat(4000),
        })
        .to_string();
        let mut probe_map = serde_json::Map::new();
        probe_map.insert("_truncated".to_string(), serde_json::Value::Bool(true));
        probe_map.insert(
            "_original_bytes".to_string(),
            serde_json::Value::Number(tight_raw.len().into()),
        );
        probe_map.insert(
            "_max_bytes".to_string(),
            serde_json::Value::Number(200.into()),
        );
        probe_map.insert("headers".to_string(), tight_hdr);
        probe_map.insert(
            "preview".to_string(),
            serde_json::Value::String(String::new()),
        );
        let probe_len = serde_json::to_string(&probe_map).unwrap().len();
        for delta in 0..=4 {
            let tight_cap = probe_len + delta;
            let out = truncate_debug_record_json(&tight_raw, tight_cap);
            assert!(out.len() <= tight_cap, "delta={delta} len={}", out.len());
            let parsed_tight: serde_json::Value = serde_json::from_str(&out).unwrap();
            assert_eq!(parsed_tight["_truncated"], serde_json::Value::Bool(true));
        }

        // Duplicate top-level keys (last wins) and tiny caps degrade gracefully.
        let dup_raw = format!(
            r#"{{"model":"old","model":"new","headers":{{"a":"1"}},"body":"{}"}}"#,
            "z".repeat(4000)
        );
        let dup_out = truncate_debug_record_json(&dup_raw, 512);
        let parsed_dup: serde_json::Value = serde_json::from_str(&dup_out).unwrap();
        assert_eq!(parsed_dup["model"], "new");
        assert_eq!(parsed_dup["headers"]["a"], "1");

        let tiny = truncate_debug_record_json(&compact_raw, 20);
        assert_eq!(tiny, r#"{"_truncated":true}"#);
    }

    #[tokio::test]
    async fn clear_inflight_preserves_queued_live_recent_when_idempotent_or_unmarked() {
        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let sink = GatewayLogSink::new_with_cache(
            lazy_test_pg_db(),
            Some(Arc::clone(&cache)),
            LogSinkConfig {
                auto_spawn_worker: false,
                ..LogSinkConfig::default()
            },
        );

        let mk_row = |id: &str| UsageLogRow {
            id: id.to_string(),
            request_id: id.to_string(),
            user_id: Some("u-1".to_string()),
            status: Some(400),
            final_state: Some("refusal".to_string()),
            ..UsageLogRow::default()
        };

        // 1. Un-marked `record_live_recent` followed by `clear_inflight` keeps RecentOnly.
        sink.record_live_recent(&mk_row("req-unmarked"), 1_796_612_400_000);
        sink.clear_inflight("req-unmarked");
        {
            let state = sink.live_sync.lock();
            assert!(
                matches!(
                    state.pending.get("req-unmarked"),
                    Some(LiveInflightOp::RecentOnly { payload_json, .. }) if !payload_json.is_empty()
                ),
                "clear_inflight after un-marked record_live_recent must preserve RecentOnly"
            );
        }

        // 2. Coalesced same-batch mark -> clear -> enqueue_usage -> duplicate clear keeps RecentOnly.
        sink.mark_inflight("req-fast-idem", &InflightMeta::default());
        sink.clear_inflight("req-fast-idem");
        sink.enqueue_usage(mk_row("req-fast-idem"));
        sink.clear_inflight("req-fast-idem");
        {
            let state = sink.live_sync.lock();
            assert!(
                matches!(
                    state.pending.get("req-fast-idem"),
                    Some(LiveInflightOp::RecentOnly { payload_json, .. }) if !payload_json.is_empty()
                ),
                "duplicate clear_inflight must not overwrite RecentOnly with Finish(recent: None)"
            );
        }

        // 3. Flushed Start (with session) -> clear -> enqueue_usage -> duplicate clear keeps Finish{sess, Some(recent)}.
        sink.mark_inflight(
            "req-flushed-idem",
            &InflightMeta {
                session_id: Some(CompactString::from("sess-idem")),
                ..InflightMeta::default()
            },
        );
        {
            let mut state = sink.live_sync.lock();
            state.pending.remove("req-flushed-idem");
            state
                .flushed_in_redis
                .insert("req-flushed-idem".to_string());
            state
                .flushed_sessions
                .insert("req-flushed-idem".to_string(), "sess-idem".to_string());
        }
        sink.clear_inflight("req-flushed-idem");
        sink.enqueue_usage(mk_row("req-flushed-idem"));
        sink.clear_inflight("req-flushed-idem");
        {
            let state = sink.live_sync.lock();
            assert!(
                matches!(
                    state.pending.get("req-flushed-idem"),
                    Some(LiveInflightOp::Finish {
                        session_key: Some(sk),
                        recent: Some((_, json, _)),
                    }) if sk == "sess-idem" && !json.is_empty()
                ),
                "duplicate clear_inflight on flushed request must preserve session_key and recent payload"
            );
        }

        // 4. Clearing an unknown/never-marked request is a no-op (no spurious Finish op).
        sink.clear_inflight("req-never-seen");
        {
            let state = sink.live_sync.lock();
            assert!(!state.pending.contains_key("req-never-seen"));
        }
    }

    #[test]
    fn format_live_inflight_json_includes_full_streaming_telemetry_fields() {
        let meta = InflightMeta {
            request_id: CompactString::from("gw_live_1"),
            api_key_id: Some(CompactString::from("key_9")),
            owner_id: Some(CompactString::from("usr_7")),
            group_id: Some(46),
            protocol: CompactString::from("anthropic.messages"),
            model: CompactString::from("claude-sonnet-4-6"),
            session_id: Some(CompactString::from("sess_in_1")),
            vm_id: Some(CompactString::from("vm_42")),
            started_at_ms: 1_796_612_400_000,
            phase: CompactString::from("streaming"),
            attempt_count: 2,
            ttft_ms: Some(412),
            account_id: Some(CompactString::from("acct_42")),
            outbound_session_id: Some(CompactString::from("sess_out_1")),
            vm_owner_user_id: Some(CompactString::from("usr_vm_owner")),
            stream: Some(true),
            has_tools: Some(true),
            method: Some(CompactString::from("POST")),
            path: Some(CompactString::from("/v1/messages")),
            user_agent: Some("claude-cli/2.1.337".to_owned()),
            client_ip: Some(CompactString::from("203.0.113.5")),
            log_mode: Some(CompactString::from("debug")),
        };
        let raw = format_live_inflight_json("gw_live_1", &meta, meta.started_at_ms);
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["request_id"], "gw_live_1");
        assert_eq!(v["log_mode"], "debug");
        assert_eq!(v["in_flight"], true);
        assert_eq!(v["phase"], "streaming");
        assert_eq!(v["attempt_count"], 2);
        assert_eq!(v["ttft_ms"], 412);
        assert_eq!(v["account_id"], "acct_42");
        assert_eq!(v["outbound_session_id"], "sess_out_1");
        assert_eq!(v["vm_owner_user_id"], "usr_vm_owner");
        assert_eq!(v["group_id"], 46);

        let mut platform_meta = meta.clone();
        platform_meta.owner_id = None;
        platform_meta.vm_owner_user_id =
            Some(CompactString::from(crate::models::PLATFORM_OWNER_SENTINEL));
        let platform_raw =
            format_live_inflight_json("gw_live_2", &platform_meta, platform_meta.started_at_ms);
        let pv: serde_json::Value = serde_json::from_str(&platform_raw).unwrap();
        assert!(pv["vm_owner_user_id"].is_null());
        assert!(pv["owner_user_id"].is_null());
        assert_eq!(v["stream"], true);
        assert_eq!(v["has_tools"], true);
        assert_eq!(v["method"], "POST");
        assert_eq!(v["path"], "/v1/messages");
        assert_eq!(v["user_agent"], "claude-cli/2.1.337");
        assert_eq!(v["ip_address"], "203.0.113.5");
        assert_eq!(v["_live"]["phase"], "streaming");
        assert_eq!(v["_live"]["attempt_count"], 2);
        assert_eq!(v["_live"]["ttft_ms"], 412);
        assert_eq!(v["_live"]["vm_id"], "vm_42");
        assert_eq!(v["_live"]["account_id"], "acct_42");
    }

    #[test]
    fn max_debug_record_bytes_defaults_to_4mib_and_clamps_env_override() {
        assert_eq!(MAX_DEBUG_RECORD_BYTES, 4 * 1024 * 1024);
        assert_eq!(
            resolve_max_debug_record_bytes_from_str(None),
            4 * 1024 * 1024
        );
        assert_eq!(
            resolve_max_debug_record_bytes_from_str(Some("  ")),
            4 * 1024 * 1024
        );
        assert_eq!(
            resolve_max_debug_record_bytes_from_str(Some("not-a-number")),
            4 * 1024 * 1024
        );
        assert_eq!(
            resolve_max_debug_record_bytes_from_str(Some("8388608")),
            8 * 1024 * 1024
        );
        assert_eq!(resolve_max_debug_record_bytes_from_str(Some("0")), 0);
        assert_eq!(resolve_max_debug_record_bytes_from_str(Some("-100")), 0);
        assert_eq!(
            resolve_max_debug_record_bytes_from_str(Some("999999999")),
            50 * 1024 * 1024
        );

        // 600 KiB multi-turn payload must stay intact (untruncated) under the 4 MiB default cap.
        let medium = serde_json::json!({
            "id": "log_medium",
            "request_id": "req-medium",
            "ts": "2026-12-07T08:00:00.000Z",
            "inbound_body": { "text": "a".repeat(600 * 1024) },
        })
        .to_string();
        let kept = truncate_debug_record_json(&medium, MAX_DEBUG_RECORD_BYTES);
        let kept_parsed: serde_json::Value = serde_json::from_str(&kept).unwrap();
        assert!(kept_parsed.get("_truncated").is_none());
        assert_eq!(
            kept_parsed["inbound_body"]["text"].as_str().unwrap().len(),
            600 * 1024
        );
    }

    #[test]
    fn merge_tool_continuation_updates_in_queue_normal_and_debug_and_falls_back_when_flushed() {
        let sink = GatewayLogSink::new(
            lazy_test_pg_db(),
            LogSinkConfig {
                auto_spawn_worker: false,
                ..LogSinkConfig::default()
            },
        );

        // 1. Normal-mode parent still in queue -> adds duration_ms and synthesizes compact debug row;
        //    second continuation appends onto the same hop_meta.tool_continuations list.
        sink.enqueue_usage(UsageLogRow {
            id: "log_parent_norm".to_string(),
            request_id: "req_parent_norm".to_string(),
            created_at: "2026-12-09T03:00:00.000Z".to_string(),
            log_mode: Some("normal".to_string()),
            via: Some("craggemini".to_string()),
            duration_ms: Some(1200),
            ..UsageLogRow::default()
        });
        sink.merge_tool_continuation(
            "req_parent_norm",
            350,
            ToolContinuationRecord {
                request_id: "req_drain_1".to_string(),
                ts: "2026-12-09T03:00:01.000Z".to_string(),
                duration_ms: 350,
                conversation_id: Some("cs_abc123".to_string()),
                tools: vec!["Read".to_string()],
            },
        );
        sink.merge_tool_continuation(
            "req_parent_norm",
            150,
            ToolContinuationRecord {
                request_id: "req_drain_2".to_string(),
                ts: "2026-12-09T03:00:02.000Z".to_string(),
                duration_ms: 150,
                conversation_id: Some("cs_abc123".to_string()),
                tools: vec!["Grep".to_string()],
            },
        );
        {
            let q = sink.queues.lock();
            assert_eq!(q.usage.len(), 1);
            assert_eq!(q.usage[0].duration_ms, Some(1700));
            assert!(q.merges.is_empty());
            assert_eq!(q.debug.len(), 1);
            let dbg: serde_json::Value = serde_json::from_str(&q.debug[0].row.record_json).unwrap();
            assert_eq!(dbg["request_id"], "req_parent_norm");
            assert_eq!(dbg["duration_ms"], 1700);
            let list = dbg["hop_meta"]["tool_continuations"].as_array().unwrap();
            assert_eq!(list.len(), 2);
            assert_eq!(list[0]["request_id"], "req_drain_1");
            assert_eq!(list[0]["tools"], serde_json::json!(["Read"]));
            assert_eq!(list[0]["conversation_id"], "cs_abc123");
            assert_eq!(list[1]["request_id"], "req_drain_2");
            assert_eq!(list[1]["tools"], serde_json::json!(["Grep"]));
        }

        // 2. Debug-mode parent in queue WITH debug row -> preserves existing debug fields + appends continuation.
        sink.enqueue_usage(UsageLogRow {
            id: "log_parent_dbg".to_string(),
            request_id: "req_parent_dbg".to_string(),
            created_at: "2026-12-09T03:01:00.000Z".to_string(),
            log_mode: Some("debug".to_string()),
            via: Some("craggemini".to_string()),
            duration_ms: Some(900),
            ..UsageLogRow::default()
        });
        sink.enqueue_debug(RequestDebugRow {
            request_id: "req_parent_dbg".to_string(),
            ts: "2026-12-09T03:01:00.000Z".to_string(),
            record_json: serde_json::json!({
                "request_id": "req_parent_dbg",
                "duration_ms": 900,
                "inbound_body": { "hello": "world" },
                "hop_meta": { "via": "craggemini" }
            })
            .to_string(),
        });
        sink.merge_tool_continuation(
            "req_parent_dbg",
            200,
            ToolContinuationRecord {
                request_id: "req_drain_dbg_1".to_string(),
                ts: "2026-12-09T03:01:01.000Z".to_string(),
                duration_ms: 200,
                conversation_id: Some("cs_dbg".to_string()),
                tools: vec!["Bash".to_string()],
            },
        );
        {
            let q = sink.queues.lock();
            let usage = q
                .usage
                .iter()
                .find(|u| u.request_id == "req_parent_dbg")
                .unwrap();
            assert_eq!(usage.duration_ms, Some(1100));
            let dbg_row = q
                .debug
                .iter()
                .find(|d| d.row.request_id == "req_parent_dbg")
                .unwrap();
            let dbg: serde_json::Value = serde_json::from_str(&dbg_row.row.record_json).unwrap();
            assert_eq!(dbg["inbound_body"]["hello"], "world");
            assert_eq!(dbg["hop_meta"]["via"], "craggemini");
            assert_eq!(dbg["duration_ms"], 1100);
            assert_eq!(
                dbg["hop_meta"]["tool_continuations"][0]["tools"],
                serde_json::json!(["Bash"])
            );
            assert!(q.merges.is_empty());
        }

        // 3. Debug-mode parent in queue whose debug row already left queue -> falls back to `merges` queue.
        sink.enqueue_usage(UsageLogRow {
            id: "log_parent_dbg_flushed".to_string(),
            request_id: "req_parent_dbg_flushed".to_string(),
            log_mode: Some("debug".to_string()),
            duration_ms: Some(500),
            ..UsageLogRow::default()
        });
        sink.merge_tool_continuation(
            "req_parent_dbg_flushed",
            120,
            ToolContinuationRecord {
                request_id: "req_drain_dbg_flushed".to_string(),
                ts: "2026-12-09T03:02:00.000Z".to_string(),
                duration_ms: 120,
                conversation_id: None,
                tools: vec!["Edit".to_string()],
            },
        );
        {
            let q = sink.queues.lock();
            let usage = q
                .usage
                .iter()
                .find(|u| u.request_id == "req_parent_dbg_flushed")
                .unwrap();
            assert_eq!(usage.duration_ms, Some(500));
            assert_eq!(q.merges.len(), 1);
            assert_eq!(q.merges[0].parent_request_id, "req_parent_dbg_flushed");
            assert_eq!(q.merges[0].duration_ms, 120);
        }

        // 4. Parent already flushed (absent from `q.usage`) -> queued in `merges`.
        sink.merge_tool_continuation(
            "req_parent_already_in_pg",
            80,
            ToolContinuationRecord {
                request_id: "req_drain_pg".to_string(),
                ts: "2026-12-09T03:03:00.000Z".to_string(),
                duration_ms: 80,
                conversation_id: Some("cs_pg".to_string()),
                tools: vec!["Write".to_string()],
            },
        );
        {
            let q = sink.queues.lock();
            assert_eq!(q.merges.len(), 2);
            assert_eq!(q.merges[1].parent_request_id, "req_parent_already_in_pg");
        }

        // 5. Truncated debug record is untouched, and cap at 64 entries is enforced.
        let truncated_raw = r#"{"_truncated":true,"_original_bytes":999999}"#;
        assert!(
            apply_tool_continuation_to_debug_json(
                truncated_raw,
                50,
                &ToolContinuationRecord::default(),
                MAX_DEBUG_RECORD_BYTES,
            )
            .is_none()
        );
        let mut raw_capped = serde_json::json!({
            "request_id": "req_cap",
            "duration_ms": 100,
            "hop_meta": { "tool_continuations": [] }
        })
        .to_string();
        for i in 0..(MAX_TOOL_CONTINUATIONS_PER_PARENT + 5) {
            raw_capped = apply_tool_continuation_to_debug_json(
                &raw_capped,
                10,
                &ToolContinuationRecord {
                    request_id: format!("req_c_{i}"),
                    ts: "2026-12-09T03:04:00.000Z".to_string(),
                    duration_ms: 10,
                    conversation_id: None,
                    tools: vec![format!("tool_{i}")],
                },
                MAX_DEBUG_RECORD_BYTES,
            )
            .unwrap();
        }
        let parsed_cap: serde_json::Value = serde_json::from_str(&raw_capped).unwrap();
        assert_eq!(
            parsed_cap["hop_meta"]["tool_continuations"]
                .as_array()
                .unwrap()
                .len(),
            MAX_TOOL_CONTINUATIONS_PER_PARENT
        );
    }

    #[tokio::test]
    async fn flush_one_batch_requeues_uncommitted_rows_on_pg_failure_and_respects_max_pending() {
        let sink = GatewayLogSink::new(
            lazy_test_pg_db(),
            LogSinkConfig {
                batch_size: 2,
                max_pending: 10,
                auto_spawn_worker: false,
                ..LogSinkConfig::default()
            },
        );
        sink.enqueue_usage(usage_row("req_fail_1"));
        sink.enqueue_usage(usage_row("req_fail_2"));
        sink.enqueue_attempt(RequestAttemptRow {
            request_id: "req_fail_1".to_string(),
            attempt_no: 1,
            ..RequestAttemptRow::default()
        });
        sink.enqueue_debug(RequestDebugRow {
            request_id: "req_fail_1".to_string(),
            ts: "2026-12-17T00:00:00.000Z".to_string(),
            record_json: "{}".to_string(),
        });

        // PG is unreachable (127.0.0.1:1): batch must NOT be dropped; all rows return to front.
        let (u, a, d, e) = sink.flush_one_batch().await;
        assert_eq!((u, a, d), (0, 0, 0));
        assert!(e >= 1);
        let st = sink.stats();
        assert_eq!(st.flushed_usage, 0);
        assert_eq!(st.pending_usage, 2);
        assert_eq!(st.pending_attempts, 1);
        assert_eq!(st.pending_debug, 1);
        assert!(st.errors >= 1);

        // New row enqueued after failure goes behind restored rows; another failed flush keeps FIFO order.
        sink.enqueue_usage(usage_row("req_fail_3"));
        let _ = sink.flush_one_batch().await;
        {
            let q = sink.queues.lock();
            let ids: Vec<&str> = q.usage.iter().map(|r| r.request_id.as_str()).collect();
            assert_eq!(ids, vec!["req_fail_1", "req_fail_2", "req_fail_3"]);
        }

        // Strict `max_pending` bound: requeue sheds debug rows before dropping usage rows and never exceeds cap.
        let bounded = GatewayLogSink::new(
            lazy_test_pg_db(),
            LogSinkConfig {
                batch_size: 4,
                max_pending: 3,
                auto_spawn_worker: false,
                ..LogSinkConfig::default()
            },
        );
        bounded.enqueue_usage(usage_row("req_new_1"));
        bounded.enqueue_debug(RequestDebugRow {
            request_id: "req_new_dbg_1".to_string(),
            ts: "2026-12-17T00:00:00.000Z".to_string(),
            record_json: "{}".to_string(),
        });
        bounded.enqueue_debug(RequestDebugRow {
            request_id: "req_new_dbg_2".to_string(),
            ts: "2026-12-17T00:00:00.000Z".to_string(),
            record_json: "{}".to_string(),
        });
        bounded.requeue_uncommitted_batch(
            vec![usage_row("req_old_1"), usage_row("req_old_2")],
            vec![],
            vec![QueuedDebugRow {
                row: RequestDebugRow {
                    request_id: "req_old_dbg".to_string(),
                    ts: "2026-12-17T00:00:00.000Z".to_string(),
                    record_json: "{}".to_string(),
                },
                notify_parent: false,
            }],
            vec![],
        );
        let b_stats = bounded.stats();
        assert_eq!(
            b_stats.pending_usage + b_stats.pending_attempts + b_stats.pending_debug,
            3
        );
        assert_eq!(b_stats.pending_usage, 3);
        assert_eq!(b_stats.pending_debug, 0);
        assert_eq!(b_stats.dropped_usage, 0);
        assert_eq!(b_stats.dropped_debug, 3);
        {
            let q = bounded.queues.lock();
            let ids: Vec<&str> = q.usage.iter().map(|r| r.request_id.as_str()).collect();
            assert_eq!(ids, vec!["req_old_1", "req_old_2", "req_new_1"]);
        }
    }

    #[tokio::test]
    async fn lifecycle_observer_and_redis_usage_logs_pubsub_channel() {
        let sink = GatewayLogSink::new(
            lazy_test_pg_db(),
            LogSinkConfig {
                auto_spawn_worker: false,
                ..LogSinkConfig::default()
            },
        );
        let events = Arc::new(Mutex::new(Vec::<String>::new()));
        let ev_clone = Arc::clone(&events);
        sink.attach_lifecycle_observer(Arc::new(move |ev| match ev {
            LocalLogLifecycleEvent::Inflight { request_id, .. } => {
                ev_clone.lock().push(format!("inflight:{request_id}"));
            }
            LocalLogLifecycleEvent::ClearInflight { request_id } => {
                ev_clone.lock().push(format!("clear:{request_id}"));
            }
            LocalLogLifecycleEvent::LiveRecentOnly { request_id, .. } => {
                ev_clone.lock().push(format!("recent:{request_id}"));
            }
        }));

        sink.mark_inflight(
            "req-obs-1",
            &InflightMeta {
                request_id: CompactString::from("req-obs-1"),
                model: CompactString::from("claude-sonnet-4-6"),
                protocol: CompactString::from("anthropic"),
                ..InflightMeta::default()
            },
        );
        sink.clear_inflight("req-obs-1");
        sink.record_live_recent(
            &UsageLogRow {
                id: "row-obs-2".into(),
                request_id: "req-obs-2".into(),
                status: Some(429),
                ..UsageLogRow::default()
            },
            1_796_612_400_000,
        );
        assert_eq!(
            *events.lock(),
            vec![
                "inflight:req-obs-1".to_owned(),
                "clear:req-obs-1".to_owned(),
                "recent:req-obs-2".to_owned()
            ]
        );

        let Some(redis_url) = ["TEST_REDIS_URL", "VM2API_TEST_REDIS_URL"]
            .iter()
            .find_map(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty()))
        else {
            return;
        };
        let prefix = format!("test-ul-sse-{}:", std::process::id());
        let cache = Arc::new(
            GatewayCache::connect(GatewayCacheConfig {
                key_prefix: prefix,
                redis_url: Some(redis_url.clone()),
                ..GatewayCacheConfig::default()
            })
            .await,
        );
        assert!(
            cache
                .usage_logs_notify_channel()
                .ends_with("usage_logs:committed")
        );

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (shut_tx, shut_rx) = tokio::sync::watch::channel(false);
        let sub = crate::cache::spawn_redis_usage_logs_subscriber(
            redis_url,
            Arc::clone(&cache),
            Arc::new(move |ev| {
                let _ = tx.send(ev);
            }),
            shut_rx,
        );

        // Wait for Connected.
        let conn_ev = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("connected timeout")
            .expect("connected ev");
        assert_eq!(
            conn_ev,
            crate::cache::RedisUsageLogsEvent::Connected { reconnected: false }
        );

        // Publish a hint and verify subscriber receives it.
        let payload = serde_json::json!({
            "source": "peer-instance",
            "ts": 1_796_612_400_123i64,
            "ids": ["req-peer-1", "req-peer-2"],
            "live_recent_only": false
        })
        .to_string();
        assert!(cache.publish_usage_logs_hint(&payload).await);

        let hint_ev = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("hint timeout")
            .expect("hint ev");
        assert_eq!(
            hint_ev,
            crate::cache::RedisUsageLogsEvent::Hint {
                source: "peer-instance".into(),
                generation: None,
                seq: None,
                ts_ms: 1_796_612_400_123,
                ids: vec!["req-peer-1".into(), "req-peer-2".into()],
                row_ids: Vec::new(),
                live_recent_only: false,
                gap: false,
            }
        );

        let _ = shut_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), sub).await;
    }

    #[tokio::test]
    async fn p2_3_log_sink_drop_terminates_redis_hint_loop_without_arc_leak() {
        let pool = crate::build_pg_pool("postgres://localhost/unused", 1).expect("pool");
        let cache = Arc::new(
            GatewayCache::connect(GatewayCacheConfig {
                key_prefix: format!("test-leak-{}:", std::process::id()),
                redis_url: None,
                ..GatewayCacheConfig::default()
            })
            .await,
        );
        let sink = GatewayLogSink::new_with_cache(
            StoreDatabase::Postgres(pool),
            Some(cache),
            LogSinkConfig {
                auto_spawn_worker: true,
                ..LogSinkConfig::default()
            },
        );
        let weak = Arc::downgrade(&sink);
        let _ = sink.drain(Duration::from_millis(100)).await;
        drop(sink);
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(
            weak.strong_count(),
            0,
            "dropping GatewayLogSink must terminate run_redis_hint_loop without self-sender Arc cycle leak"
        );
    }

    #[tokio::test]
    async fn p1_6_redis_live_recent_write_completes_before_pubsub_hint() {
        let Some(redis_url) = ["TEST_REDIS_URL", "VM2API_TEST_REDIS_URL"]
            .iter()
            .find_map(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty()))
        else {
            eprintln!("skip: TEST_REDIS_URL not set");
            return;
        };
        let prefix = format!("test-p1-6-order-{}:", std::process::id());
        let cache = Arc::new(
            GatewayCache::connect(GatewayCacheConfig {
                key_prefix: prefix,
                redis_url: Some(redis_url.clone()),
                ..GatewayCacheConfig::default()
            })
            .await,
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (shut_tx, shut_rx) = tokio::sync::watch::channel(false);
        let sub = crate::cache::spawn_redis_usage_logs_subscriber(
            redis_url,
            Arc::clone(&cache),
            Arc::new(move |ev| {
                let _ = tx.send(ev);
            }),
            shut_rx,
        );
        let _ = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("connected timeout");

        let pool = crate::build_pg_pool("postgres://localhost/unused", 1).expect("pool");
        let sink = GatewayLogSink::new_with_cache(
            StoreDatabase::Postgres(pool),
            Some(Arc::clone(&cache)),
            LogSinkConfig {
                auto_spawn_worker: true,
                ..LogSinkConfig::default()
            },
        );
        let req_id = format!("req-p1-6-order-{}", current_time_ms());
        sink.record_live_recent(
            &UsageLogRow {
                id: req_id.clone(),
                request_id: req_id.clone(),
                model: Some("claude-sonnet-4-6".into()),
                status: Some(200),
                ..UsageLogRow::default()
            },
            current_time_ms(),
        );

        // The instant the Pub/Sub hint arrives, MGET MUST already see the written live:recent key!
        let hint_ev = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match rx.recv().await {
                    Some(crate::cache::RedisUsageLogsEvent::Hint {
                        ids,
                        live_recent_only,
                        ..
                    }) if ids.contains(&req_id) => return (ids, live_recent_only),
                    Some(_) => continue,
                    None => panic!("subscriber closed"),
                }
            }
        })
        .await
        .expect("hint timeout");
        assert!(hint_ev.1, "expected live_recent_only=true hint");

        let mget = cache
            .mget_live_recent_entries(std::slice::from_ref(&req_id))
            .await
            .expect("mget ok");
        assert!(
            mget.contains_key(&req_id),
            "Redis live:recent:req:{req_id} MUST be written BEFORE Pub/Sub hint is published; mget was empty!"
        );

        let _ = shut_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), sub).await;
    }

    #[tokio::test]
    async fn p2_2_pg_queued_tool_continuation_in_later_debug_batch_notifies_parent_id() {
        let Some(base_url) = ["VM2API_TEST_PG_URL", "TEST_PG_URL"].iter().find_map(|k| {
            std::env::var(k)
                .ok()
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        }) else {
            eprintln!("skip: VM2API_TEST_PG_URL not set");
            return;
        };
        let schema = format!("log_sink_p2_2_{}_{}", std::process::id(), current_time_ms());
        let (admin_client, admin_conn) = tokio_postgres::connect(&base_url, tokio_postgres::NoTls)
            .await
            .expect("connect pg");
        tokio::spawn(async move {
            let _ = admin_conn.await;
        });
        admin_client
            .batch_execute(&format!("CREATE SCHEMA \"{schema}\""))
            .await
            .expect("create schema");
        let sep = if base_url.contains('?') { '&' } else { '?' };
        let scoped_url = format!("{base_url}{sep}options=-csearch_path%3D{schema}");
        let pool = crate::build_pg_pool(&scoped_url, 2).expect("pg pool");
        let c = pool.get().await.expect("pg client");
        let cols_ddl: String = USAGE_LOG_COLUMNS
            .iter()
            .map(|(name, ty)| format!("{name} {ty}"))
            .collect::<Vec<_>>()
            .join(", ");
        c.batch_execute(&format!(
            "CREATE TABLE usage_logs ({cols_ddl}, PRIMARY KEY (id), UNIQUE (request_id));
             CREATE TABLE request_log_debug (
                 request_id TEXT PRIMARY KEY,
                 ts TEXT,
                 record_json TEXT
             );"
        ))
        .await
        .expect("create minimal tables");

        let sink = GatewayLogSink::new(
            StoreDatabase::Postgres(pool),
            LogSinkConfig {
                batch_size: 2,
                auto_spawn_worker: false,
                ..LogSinkConfig::default()
            },
        );
        sink.enqueue_usage(UsageLogRow {
            id: "ul-p22-parent".into(),
            request_id: "req-p22-parent".into(),
            created_at: "2026-12-19T09:22:00.000Z".into(),
            model: Some("gemini-2.5-pro".into()),
            status: Some(200),
            ..UsageLogRow::default()
        });
        // Fill batch 1 of q.debug with 2 unrelated rows so parent's continuation debug lands in batch 2!
        sink.enqueue_debug(RequestDebugRow {
            request_id: "req-other-1".into(),
            ts: "2026-12-19T09:22:00.001Z".into(),
            record_json: "{}".into(),
        });
        sink.enqueue_debug(RequestDebugRow {
            request_id: "req-other-2".into(),
            ts: "2026-12-19T09:22:00.002Z".into(),
            record_json: "{}".into(),
        });
        sink.merge_tool_continuation(
            "req-p22-parent",
            50,
            ToolContinuationRecord {
                request_id: "req-p22-child".into(),
                ts: "2026-12-19T09:22:00.050Z".into(),
                duration_ms: 50,
                ..ToolContinuationRecord::default()
            },
        );

        let (u1, _, d1, e1, ids1) = sink.flush_one_batch_with_ids().await;
        assert_eq!((u1, d1, e1), (1, 2, 0));
        assert!(ids1.contains(&"req-p22-parent".to_owned()));

        // Batch 2 commits parent's continuation debug row -> MUST emit parent request_id again!
        let (u2, _, d2, e2, ids2) = sink.flush_one_batch_with_ids().await;
        assert_eq!((u2, d2, e2), (0, 1, 0));
        assert!(
            ids2.contains(&"req-p22-parent".to_owned()),
            "later debug batch containing queued tool continuation must notify parent_request_id, got {ids2:?}"
        );

        let _ = admin_client
            .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
            .await;
    }
}
