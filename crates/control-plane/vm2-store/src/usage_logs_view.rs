//! Keyset-paginated reads of `usage_logs` for the scrolling log page. Port of the PostgreSQL list
//! path of `src/lib/db/repos/usage-logs-view.mjs` (`buildFilter` pg dialect, `_listBatchPgAsync`,
//! `finalizeListPage`): newest first on `(created_at, id)`, rows enriched with the read-time
//! error class (`vm2_core::errors::class::enrich_log_row`), classes / model-mismatch filtered in
//! Rust with at most 2000 rows scanned per call (the cursor then points at the last scanned row).
//!
//! Panel shaping (`toUsageLogRow`, display names, live-log merge) belongs to the panel package; this
//! returns the raw rows + attempts exactly like Node's `{ _rawRows: true, rows, attempts, … }`.

use crate::Store;
use crate::error::Result;
use crate::jscompat_local::{
    iso_from_ms, js_trim, parse_date_ms, to_js_string, truthy, utf16_prefix,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio_postgres::types::ToSql;
use vm2_core::errors::class as ec;

pub const LIST_LIMIT_DEFAULT: i64 = 50;
pub const LIST_LIMIT_MAX: i64 = 100;
pub const SCAN_CHUNK: i64 = 500;
pub const SCAN_CAP: usize = 2000;

/// Query-string filters (`UsageLogFilters`, snake_case) as a JSON object.
pub type Filters = Map<String, Value>;

/// `{ _rawRows: true, rows, attempts, nextCursor, hasMore }`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RawPage {
    #[serde(rename = "_rawRows")]
    pub raw_rows: bool,
    pub rows: Vec<Value>,
    pub attempts: Vec<Value>,
    #[serde(rename = "nextCursor")]
    pub next_cursor: Option<Cursor>,
    #[serde(rename = "hasMore")]
    pub has_more: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Cursor {
    #[serde(rename = "createdAt")]
    pub created_at: Value,
    pub id: Value,
}

/// Batch-fetched committed rows + attempts + current authoritative `api_key_id -> user_id`
/// ownership map for a set of `request_id`s (shared across all usage-logs SSE subscribers).
#[derive(Clone, Debug, Default)]
pub struct CommittedBatchRows {
    /// Enriched `usage_logs` rows sorted deterministically by `(created_at ASC, id ASC)`.
    pub rows: Vec<Value>,
    /// Matching `request_attempts` rows sorted by `(request_id, attempt_no)`.
    pub attempts: Vec<Value>,
    /// Authoritative `api_key_id -> user_id` for every active key referenced by `rows`.
    pub api_key_owners: std::collections::HashMap<String, String>,
}

/// Current authoritative `api_keys` state for a batch of key IDs, queried in a single SQL statement:
/// - `owners`: `id -> user_id` where `deleted_at IS NULL AND user_id IS NOT NULL`.
/// - `names`: `id -> COALESCE(NULLIF(name, ''), id)` for every existing row in `api_keys`
///   (matching `logview::load_entity_names("api_keys")`; deleted keys are absent -> `keyName: null`).
#[derive(Clone, Debug, Default)]
pub struct ApiKeyStates {
    pub owners: std::collections::HashMap<String, String>,
    pub names: std::collections::HashMap<String, String>,
}

fn f<'a>(m: &'a Filters, k: &str) -> Option<&'a Value> {
    m.get(k).filter(|v| truthy(v))
}

/// `clampInt(v, min, max, fallback)`.
fn clamp_int(v: Option<&Value>, min: i64, max: i64) -> Option<i64> {
    match v {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(v) => {
            let n = crate::jscompat_local::to_number(v).trunc();
            n.is_finite().then(|| (n as i64).clamp(min, max))
        }
    }
}

/// `isoOrNull(v)`.
fn iso_or_null(v: Option<&Value>) -> Option<String> {
    match v {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(v) => parse_date_ms(&to_js_string(v)).map(iso_from_ms),
    }
}

fn uniq(values: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for v in values {
        if !v.is_empty() && !out.contains(&v) {
            out.push(v);
        }
    }
    out
}

/// `sessionFilterIds(value)`.
fn session_filter_ids(v: &Value) -> Vec<String> {
    let raw = to_js_string(v);
    let mut all = vec![raw.clone()];
    all.extend(raw.split(',').map(|s| js_trim(s).to_string()));
    uniq(all)
}

/// `splitClasses(raw)`.
fn split_classes(v: Option<&Value>) -> Vec<String> {
    let raw = v
        .filter(|v| truthy(v))
        .map(to_js_string)
        .unwrap_or_default();
    uniq(raw.split(',').map(|s| js_trim(s).to_string()).collect())
}

/// `mutedClasses(filters, defaults)`.
fn muted_classes(fl: &Filters, defaults: &[String]) -> Vec<String> {
    if f(fl, "error_class").is_some() || f(fl, "include_muted").is_some() {
        return Vec::new();
    }
    let explicit = split_classes(fl.get("exclude_error_class"));
    if explicit.is_empty() {
        defaults.to_vec()
    } else {
        explicit
    }
}

/// SQLite-dialect fragments → PostgreSQL (the `sql-compat.mjs` rewrites these fragments need).
fn pg_sql(s: &str) -> String {
    let mut out = s.replace("IFNULL(", "COALESCE(");
    out = out.replace("instr(", "strpos(");
    out
}

const RISK_REJECT_CODES: &[&str] = &[
    "policy_blocked",
    "distill_blocked",
    "refusal_guard",
    "policy_judge_busy",
    "policy_review_incomplete",
    "sensitive_capture_blocked",
    "sensitive_population_blocked",
];
const RISK_REJECT_VIAS: &[&str] = &["hard-regex", "jev", "distill-detect", "refusal-guard"];
const RISK_REJECT_STATES: &[&str] = &[
    "policy_blocked",
    "policy_review_incomplete",
    "distill_blocked",
    "refusal_guard",
    "refusal_similar",
    "refusal_device",
];
const UPSTREAM_RISK_STATUSES: [f64; 4] = [400.0, 401.0, 403.0, 422.0];

/// `RISK_EVENTS_SQL` (protocol/intercept-stats.mjs:62) translated to PostgreSQL.
fn risk_events_sql() -> String {
    let stored = |field: &str| {
        format!(
            "COALESCE(CASE WHEN pg_input_is_valid((intercept)::text, 'jsonb') THEN ((intercept)::jsonb #>> '{{{field}}}') END, '')"
        )
    };
    let list = |v: &[&str]| {
        v.iter()
            .map(|x| format!("'{x}'"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let gate = format!(
        "(\n  {} = 'block'\n  OR COALESCE(error_code, '') IN ({})\n  OR COALESCE(via, '') IN ({})\n  OR COALESCE(final_state, '') IN ({})\n)",
        stored("kind"),
        list(RISK_REJECT_CODES),
        list(RISK_REJECT_VIAS),
        list(RISK_REJECT_STATES)
    );
    let legacy = "(COALESCE(error_code, '') = 'upstream_invalid_request'\n  AND strpos(COALESCE(error_message, ''), 'appears to violate our Usage Policy') > 0)";
    format!("({gate} OR COALESCE(error_code, '') = 'content_filter_refusal' OR {legacy})")
}

/// In-memory mirror of [`risk_events_sql`] using the exact same rejection tables.
fn matches_risk_event(row: &Value) -> bool {
    let s_of = |k: &str| -> String {
        row.get(k)
            .filter(|v| !v.is_null())
            .map(to_js_string)
            .unwrap_or_default()
    };
    let intercept_kind = match row.get("intercept") {
        Some(Value::Object(m)) => m.get("kind").and_then(Value::as_str).unwrap_or(""),
        Some(Value::String(raw)) => {
            if let Ok(Value::Object(m)) = serde_json::from_str::<Value>(raw) {
                if m.get("kind").and_then(Value::as_str) == Some("block") {
                    return true;
                }
            }
            ""
        }
        _ => "",
    };
    if intercept_kind == "block" {
        return true;
    }
    let err_code = s_of("error_code");
    let via = s_of("via");
    let final_state = s_of("final_state");
    if RISK_REJECT_CODES.contains(&err_code.as_str())
        || RISK_REJECT_VIAS.contains(&via.as_str())
        || RISK_REJECT_STATES.contains(&final_state.as_str())
    {
        return true;
    }
    if err_code == "content_filter_refusal" {
        return true;
    }
    err_code == "upstream_invalid_request"
        && s_of("error_message").contains("appears to violate our Usage Policy")
}

/// `ERROR_PRED` (usage-log-preds.mjs).
pub fn error_pred() -> String {
    format!(
        "(status >= 400 OR (error_code IS NOT NULL AND error_code != '' AND error_code NOT IN ({})))",
        ec::ignored_error_sql_list()
    )
}

/// In-memory mirror of [`error_pred`]: matches status >= 400 OR any non-empty, non-ignored
/// `error_code` (including HTTP 2xx rows carrying an `error_code`).
pub fn matches_error_pred(row: &Value) -> bool {
    let status_ge_400 = row
        .get("status")
        .filter(|v| !v.is_null())
        .map(crate::jscompat_local::to_number)
        .is_some_and(|s| s >= 400.0);
    if status_ge_400 {
        return true;
    }
    let err_code = row
        .get("error_code")
        .filter(|v| !v.is_null())
        .map(to_js_string)
        .unwrap_or_default();
    !err_code.is_empty() && !ec::IGNORED_ERROR_CODES.contains(&err_code.as_str())
}

pub fn failed_only_pred() -> String {
    format!(
        "((status IS NULL OR status < 200 OR status >= 300) OR (final_state IS NOT NULL AND final_state != '' AND final_state NOT IN ({})) OR {})",
        ec::ok_final_state_sql_list(),
        error_pred()
    )
}

/// In-memory mirror of [`failed_only_pred`].
pub fn matches_failed_only_pred(row: &Value) -> bool {
    let status = row
        .get("status")
        .filter(|v| !v.is_null())
        .map(crate::jscompat_local::to_number);
    let non_2xx = status.is_none_or(|s| !(200.0..300.0).contains(&s));
    if non_2xx {
        return true;
    }
    let fs = row
        .get("final_state")
        .filter(|v| !v.is_null())
        .map(to_js_string)
        .unwrap_or_default();
    if !fs.is_empty() && !ec::is_ok_final_state(&fs) {
        return true;
    }
    matches_error_pred(row)
}

/// PostgreSQL `LIKE` matcher (default escape `\`, `%` matches 0+ chars, `_` matches 1 char).
pub fn pg_like_match(haystack: &str, pattern: &str) -> bool {
    #[derive(Clone, Copy)]
    enum Tok {
        AnySeq,
        AnyChar,
        Lit(char),
    }
    let mut toks: Vec<Tok> = Vec::with_capacity(pattern.len());
    let mut chars = pattern.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => match chars.next() {
                Some(esc) => toks.push(Tok::Lit(esc)),
                None => toks.push(Tok::Lit('\\')),
            },
            '%' => {
                if !matches!(toks.last(), Some(Tok::AnySeq)) {
                    toks.push(Tok::AnySeq);
                }
            }
            '_' => toks.push(Tok::AnyChar),
            other => toks.push(Tok::Lit(other)),
        }
    }
    let hay: Vec<char> = haystack.chars().collect();
    let (mut hi, mut pi) = (0usize, 0usize);
    let (mut star_pi, mut star_hi) = (None::<usize>, 0usize);
    while hi < hay.len() {
        if pi < toks.len() {
            match toks[pi] {
                Tok::AnySeq => {
                    star_pi = Some(pi);
                    star_hi = hi;
                    pi += 1;
                    continue;
                }
                Tok::AnyChar => {
                    hi += 1;
                    pi += 1;
                    continue;
                }
                Tok::Lit(c) if c == hay[hi] => {
                    hi += 1;
                    pi += 1;
                    continue;
                }
                Tok::Lit(_) => {}
            }
        }
        if let Some(sp) = star_pi {
            star_hi += 1;
            hi = star_hi;
            pi = sp + 1;
        } else {
            return false;
        }
    }
    while pi < toks.len() && matches!(toks[pi], Tok::AnySeq) {
        pi += 1;
    }
    pi == toks.len()
}

/// `parseGeminiModelForAudit` (protocol/log-fields.mjs:251).
fn parse_gemini_model(raw: &str) -> Option<(String, Option<&'static str>)> {
    let last = js_trim(raw)
        .split('/')
        .rfind(|s| !s.is_empty())?
        .to_string();
    let mut work = strip_1m(&last).to_lowercase();
    if !work.starts_with("gemini-") {
        return None;
    }
    let mut effort = None;
    if work.ends_with(')') {
        if let Some(open) = work.rfind('(') {
            let inner = &work[open + 1..work.len() - 1];
            if open > 0 && !inner.contains('(') && !inner.contains(')') && !inner.is_empty() {
                if let Some(p) = gemini_tier(inner) {
                    effort = Some(p);
                    work.truncate(open);
                }
            }
        }
    }
    if let Some(w) = work.strip_suffix("-thinking") {
        work = w.to_string();
    }
    for t in [
        "minimal",
        "low",
        "medium",
        "high",
        "xhigh",
        "extra-high",
        "max",
        "ultra",
    ] {
        let suf = format!("-{t}");
        if work.len() > suf.len() && work.ends_with(&suf) {
            if effort.is_none() {
                effort = gemini_tier(t);
            }
            work.truncate(work.len() - suf.len());
            break;
        }
    }
    if let Some(w) = work.strip_suffix("-thinking") {
        work = w.to_string();
    }
    Some((work, effort))
}

fn strip_1m(s: &str) -> &str {
    if s.len() >= 4 && s[s.len() - 4..].eq_ignore_ascii_case("[1m]") {
        &s[..s.len() - 4]
    } else {
        s
    }
}

/// `normalizeGeminiTierToken`.
fn gemini_tier(raw: &str) -> Option<&'static str> {
    let s = js_trim(raw).to_lowercase();
    let s = s.strip_prefix("thinking_level_").unwrap_or(&s).to_string();
    match s.as_str() {
        "" => None,
        "none" | "off" | "disabled" | "0" => Some("none"),
        "minimal" | "min" => Some("minimal"),
        "low" => Some("low"),
        "medium" | "med" | "auto" | "adaptive" => Some("medium"),
        "high" => Some("high"),
        "xhigh" | "extra_high" | "extra-high" | "max" | "ultra" => Some("xhigh"),
        d if d.bytes().all(|b| b.is_ascii_digit()) => {
            let n: f64 = d.parse().unwrap_or(0.0);
            Some(if n == 0.0 {
                "none"
            } else if n <= 1024.0 {
                "minimal"
            } else if n <= 4096.0 {
                "low"
            } else if n <= 12288.0 {
                "medium"
            } else if n <= 24576.0 {
                "high"
            } else {
                "xhigh"
            })
        }
        _ => None,
    }
}

/// `modelMismatch(requested, upstream)`: `None` when either side is missing.
pub fn model_mismatch(requested: &str, upstream: &str) -> Option<i64> {
    if requested.is_empty() || upstream.is_empty() {
        return None;
    }
    let norm =
        |m: &str| strip_1m(m.split('/').rfind(|s| !s.is_empty()).unwrap_or("")).to_lowercase();
    let (r, u) = (norm(requested), norm(upstream));
    if r == u {
        return Some(0);
    }
    if let (Some(a), Some(b)) = (parse_gemini_model(&r), parse_gemini_model(&u)) {
        if a.0 == b.0 && (a.1.is_none() || b.1.is_none() || a.1 == b.1) {
            return Some(0);
        }
    }
    Some(1)
}

/// `effectiveModelMismatch(row)`.
fn effective_model_mismatch(row: &Value) -> Option<f64> {
    let mm = row.get("model_mismatch").filter(|v| !v.is_null())?;
    let stored = crate::jscompat_local::to_number(mm);
    if stored != 1.0 {
        return Some(stored);
    }
    let requested = row
        .get("requested_model")
        .filter(|v| truthy(v))
        .or_else(|| row.get("model").filter(|v| truthy(v)))
        .map(to_js_string);
    let upstream = row
        .get("upstream_model")
        .filter(|v| truthy(v))
        .map(to_js_string);
    if let (Some(r), Some(u)) = (requested, upstream) {
        if model_mismatch(&r, &u) == Some(0) {
            return Some(0.0);
        }
    }
    Some(stored)
}

/// Structured parsed predicates shared verbatim by SQL generation (`Built::where_`) and
/// in-memory row matching (`Built::matches_row`) so SSE and `GET /api/panel/usage-logs` share one
/// single source of truth.
#[derive(Clone, Debug, Default)]
struct BuiltFilterSpec {
    owner_user_id: Option<String>,
    risk_events: bool,
    user_id: Option<String>,
    key_id: Option<String>,
    vm_id: Option<String>,
    session_ids: Option<Vec<String>>,
    endpoint: Option<String>,
    protocol: Option<String>,
    via: Option<String>,
    final_state: Option<String>,
    upstream_risk_errors: bool,
    upstream_400: bool,
    request_id: Option<String>,
    account_id: Option<String>,
    model: Option<String>,
    status_code: Option<f64>,
    exclude_status_200: bool,
    min_attempt_count: Option<f64>,
    debug_only: bool,
    errors_only: bool,
    failed_only: bool,
    start_time_iso: Option<String>,
    end_time_iso: Option<String>,
    q_like_pattern: Option<String>,
}

/// `buildFilter(...)` result (PostgreSQL dialect): WHERE fragments + bound parameters, the optional
/// UNION split of the list query, and the per-row predicate for classes SQL cannot decide.
pub struct Built {
    pub where_: Vec<String>,
    pub params: Vec<Box<dyn ToSql + Sync + Send>>,
    or_split: Option<(&'static str, &'static str, String)>,
    error_class: Option<String>,
    blocked: Vec<String>,
    model_mismatch: bool,
    spec: BuiltFilterSpec,
}

impl Built {
    /// Owner scope (`owner_user_id`) compiled into this filter, if tenant-scoped.
    pub fn owner_user_id(&self) -> Option<&str> {
        self.spec.owner_user_id.as_deref()
    }

    /// Returns `true` when `row` belongs directly to `owner_user_id` via `user_id` or
    /// `vm_owner_user_id` (without requiring an `api_keys` lookup).
    pub fn is_directly_owned(&self, row: &Value, in_flight: bool) -> bool {
        let Some(ref owner) = self.spec.owner_user_id else {
            return true;
        };
        let field_matches = |k: &str| {
            row.get(k)
                .filter(|v| !v.is_null())
                .is_some_and(|v| to_js_string(v) == *owner)
        };
        let has_api_key = row.get("api_key_id").is_some_and(truthy);
        field_matches("user_id")
            || field_matches("vm_owner_user_id")
            || (in_flight && !has_api_key && field_matches("owner_user_id"))
    }

    /// Evaluate every SQL WHERE clause + [`Self::keep`] in-memory against an enriched raw row,
    /// matching [`UsageLogsView::list_batch`] semantics 1-for-1 (including 2xx-with-error_code,
    /// PostgreSQL `LIKE` wildcards, `risk_events`, and muted classes).
    pub fn matches_row(
        &self,
        row: &Value,
        in_flight: bool,
        key_owner_matches: impl FnOnce(&str) -> bool,
    ) -> bool {
        let sp = &self.spec;
        if sp.owner_user_id.is_some() && !self.is_directly_owned(row, in_flight) {
            let key_ok = row
                .get("api_key_id")
                .filter(|v| truthy(v))
                .map(to_js_string)
                .is_some_and(|kid| key_owner_matches(&kid));
            if !key_ok {
                return false;
            }
        }
        if sp.risk_events && (in_flight || !matches_risk_event(row)) {
            return false;
        }
        let s_of = |k: &str| -> String {
            row.get(k)
                .filter(|v| truthy(v))
                .map(to_js_string)
                .unwrap_or_default()
        };
        let eq = |want: &Option<String>, col: &str| want.as_ref().is_none_or(|w| s_of(col) == *w);
        if !eq(&sp.user_id, "user_id")
            || !eq(&sp.key_id, "api_key_id")
            || !eq(&sp.vm_id, "vm_id")
            || !eq(&sp.endpoint, "path")
            || !eq(&sp.protocol, "protocol")
            || !eq(&sp.via, "via")
            || !eq(&sp.request_id, "request_id")
        {
            return false;
        }
        if let Some(ref a) = sp.account_id {
            if s_of("account_id") != *a && s_of("final_account_id") != *a {
                return false;
            }
        }
        if let Some(ref ids) = sp.session_ids {
            let cands = [
                row.get("outbound_session_id"),
                row.get("session_id"),
                row.get("session_key"),
            ];
            let hit = cands.iter().any(|c| {
                c.filter(|v| truthy(v))
                    .map(to_js_string)
                    .is_some_and(|s| ids.iter().any(|want| want == &s))
            });
            if !hit {
                return false;
            }
        }
        if let Some(ref m) = sp.model {
            if s_of("model") != *m && s_of("requested_model") != *m {
                return false;
            }
        }
        if let Some(ref fs) = sp.final_state {
            if in_flight || s_of("final_state") != *fs {
                return false;
            }
        }
        let status_n = row
            .get("status")
            .filter(|v| !v.is_null())
            .map(crate::jscompat_local::to_number);
        if let Some(code) = sp.status_code {
            if in_flight || status_n != Some(code) {
                return false;
            }
        } else if sp.exclude_status_200 {
            if in_flight || status_n.is_some_and(|s| (200.0..300.0).contains(&s)) {
                return false;
            }
        }
        let up = row
            .get("upstream_status")
            .filter(|v| !v.is_null())
            .map(crate::jscompat_local::to_number)
            .unwrap_or(f64::NAN);
        if sp.upstream_risk_errors {
            if in_flight || !UPSTREAM_RISK_STATUSES.contains(&up) {
                return false;
            }
        } else if sp.upstream_400 && (in_flight || up != 400.0) {
            return false;
        }
        if let Some(min) = sp.min_attempt_count {
            let a = row
                .get("attempt_count")
                .map(crate::jscompat_local::to_number)
                .filter(|n| n.is_finite())
                .unwrap_or(0.0);
            if a < min {
                return false;
            }
        }
        if sp.debug_only && row.get("log_mode").and_then(Value::as_str) != Some("debug") {
            return false;
        }
        if sp.errors_only && (in_flight || !matches_error_pred(row)) {
            return false;
        }
        if sp.failed_only && (in_flight || !matches_failed_only_pred(row)) {
            return false;
        }
        if sp.start_time_iso.is_some() || sp.end_time_iso.is_some() {
            let Some(created_iso) = row
                .get("created_at")
                .filter(|v| truthy(v))
                .map(to_js_string)
            else {
                return false;
            };
            let created_ms = parse_date_ms(&created_iso);
            if let Some(ref s) = sp.start_time_iso {
                let too_early = match (created_ms, parse_date_ms(s)) {
                    (Some(cm), Some(sm)) => cm < sm,
                    _ => created_iso < *s,
                };
                if too_early {
                    return false;
                }
            }
            if let Some(ref e) = sp.end_time_iso {
                let too_late = match (created_ms, parse_date_ms(e)) {
                    (Some(cm), Some(em)) => cm >= em,
                    _ => created_iso >= *e,
                };
                if too_late {
                    return false;
                }
            }
        }
        if let Some(ref like_pat) = sp.q_like_pattern {
            let hay = [
                "path",
                "error_code",
                "error_message",
                "request_id",
                "upstream_type",
            ];
            let hit = hay.iter().any(|k| {
                row.get(*k)
                    .filter(|v| !v.is_null() && v.as_str() != Some(""))
                    .is_some_and(|v| pg_like_match(&to_js_string(v).to_lowercase(), like_pat))
            });
            if !hit {
                return false;
            }
        }
        if self.error_class.is_some() && (in_flight || !matches_error_pred(row)) {
            return false;
        }
        if in_flight {
            if self.model_mismatch {
                return false;
            }
            return true;
        }
        self.keep(row)
    }

    /// Bind one more parameter; returns its `$n` placeholder.
    pub fn bind<T: ToSql + Sync + Send + 'static>(&mut self, v: T) -> String {
        self.params.push(Box::new(v));
        format!("${}", self.params.len())
    }
    /// Parameters as the slice tokio-postgres wants.
    pub fn param_refs(&self) -> Vec<&(dyn ToSql + Sync)> {
        self.params
            .iter()
            .map(|p| p.as_ref() as &(dyn ToSql + Sync))
            .collect()
    }
    /// `WHERE ...` (or empty).
    pub fn where_sql(&self) -> String {
        where_sql(&self.where_)
    }
    /// `sqlOnlySummary`: no class / model-mismatch decision left for Rust.
    pub fn sql_only_summary(&self) -> bool {
        self.error_class.is_none()
            && !self.model_mismatch
            && self.blocked.iter().all(|c| c == "auth")
    }
    /// `keep != null`.
    pub fn has_keep(&self) -> bool {
        self.filters_in_rust()
    }
    /// The `keep(row)` predicate on an `enrichLogRow`-ed row.
    pub fn keep(&self, row: &Value) -> bool {
        let class = row.get("error_class").and_then(Value::as_str);
        let class_ok = match &self.error_class {
            Some(ec) => class == Some(ec.as_str()),
            None => !class
                .filter(|c| !c.is_empty())
                .is_some_and(|c| self.blocked.iter().any(|b| b == c)),
        };
        class_ok && (!self.model_mismatch || effective_model_mismatch(row) == Some(1.0))
    }
    pub fn filters_in_rust(&self) -> bool {
        self.error_class.is_some() || !self.blocked.is_empty() || self.model_mismatch
    }
}

/// `buildFilter(filters, defaultMuted, { splitOr: true, pg: true })`.
fn build_filter(fl: &Filters, default_muted: &[String]) -> Built {
    build_filter_with(fl, default_muted, true)
}

/// `buildFilter(filters, defaultMuted, { splitOr, pg: true })` (summary / export use `splitOr: false`).
pub fn build_filter_with(fl: &Filters, default_muted: &[String], split_or: bool) -> Built {
    let mut b = Built {
        where_: Vec::new(),
        params: Vec::new(),
        or_split: None,
        error_class: None,
        blocked: Vec::new(),
        model_mismatch: false,
        spec: BuiltFilterSpec::default(),
    };
    let owner = fl
        .get("owner_user_id")
        .filter(|v| truthy(v))
        .map(|v| js_trim(&to_js_string(v)).to_string())
        .unwrap_or_default();
    if !owner.is_empty() {
        b.spec.owner_user_id = Some(owner.clone());
        let p = b.bind(owner);
        b.where_.push(format!(
            "(user_id = {p} OR api_key_id IN (SELECT id FROM api_keys WHERE user_id = {p} AND deleted_at IS NULL) OR vm_owner_user_id = {p})"
        ));
    }
    if f(fl, "risk_events").is_some() {
        b.spec.risk_events = true;
        b.where_.push(risk_events_sql());
    }
    let eq = |b: &mut Built, col: &str, key: &str| -> Option<String> {
        if let Some(v) = fl
            .get(key)
            .filter(|v| !v.is_null() && v.as_str() != Some(""))
        {
            let s = to_js_string(v);
            let p = b.bind(s.clone());
            b.where_.push(format!("{col} = {p}"));
            Some(s)
        } else {
            None
        }
    };
    b.spec.user_id = eq(&mut b, "user_id", "user_id");
    b.spec.key_id = eq(&mut b, "api_key_id", "key_id").or_else(|| {
        fl.get("api_key_id")
            .filter(|v| !v.is_null() && v.as_str() != Some(""))
            .map(to_js_string)
    });
    b.spec.vm_id = eq(&mut b, "vm_id", "vm_id");
    if let Some(v) = f(fl, "session_id").or_else(|| f(fl, "session_key")) {
        let ids = session_filter_ids(v);
        b.spec.session_ids = Some(ids.clone());
        if f(fl, "session_id").is_some() {
            if ids.len() > 1 {
                let p = b.bind(ids);
                b.where_.push(format!(
                    "(outbound_session_id = ANY({p}::text[]) OR session_id = ANY({p}::text[]))"
                ));
            } else {
                let p = b.bind(ids.into_iter().next().unwrap_or_default());
                b.where_
                    .push(format!("(outbound_session_id = {p} OR session_id = {p})"));
            }
        }
    }
    b.spec.endpoint = eq(&mut b, "path", "endpoint");
    b.spec.protocol = eq(&mut b, "protocol", "protocol");
    b.spec.via = eq(&mut b, "via", "via");
    b.spec.final_state = eq(&mut b, "final_state", "final_state");
    if f(fl, "upstream_risk_errors").is_some() {
        b.spec.upstream_risk_errors = true;
        b.where_
            .push("upstream_status IN (400, 401, 403, 422)".into());
    } else if f(fl, "upstream_400").is_some() {
        b.spec.upstream_400 = true;
        b.where_.push("upstream_status = 400".into());
    }
    b.spec.request_id = eq(&mut b, "request_id", "request_id");
    if let Some(v) = f(fl, "account_id") {
        let s = to_js_string(v);
        b.spec.account_id = Some(s.clone());
        if split_or {
            b.or_split = Some(("account_id", "final_account_id", s));
        } else {
            let p = b.bind(s);
            b.where_
                .push(format!("(account_id = {p} OR final_account_id = {p})"));
        }
    }
    if let Some(v) = f(fl, "model") {
        let s = to_js_string(v);
        b.spec.model = Some(s.clone());
        if split_or && b.or_split.is_none() {
            b.or_split = Some(("model", "requested_model", s));
        } else {
            let p = b.bind(s);
            b.where_
                .push(format!("(model = {p} OR requested_model = {p})"));
        }
    }
    match clamp_int(fl.get("status_code"), 0, 999) {
        Some(code) => {
            b.spec.status_code = Some(code as f64);
            let p = b.bind(code as i32);
            b.where_.push(format!("status = {p}"));
        }
        None => {
            if f(fl, "exclude_status_200").is_some() {
                b.spec.exclude_status_200 = true;
                b.where_
                    .push("(status IS NULL OR status < 200 OR status >= 300)".into());
            }
        }
    }
    if f(fl, "model_mismatch").is_some() {
        b.where_.push("model_mismatch = 1".into());
        b.model_mismatch = true;
    }
    if let Some(n) = clamp_int(fl.get("min_attempt_count"), 0, 1000) {
        b.spec.min_attempt_count = Some(n as f64);
        let p = b.bind(n as i32);
        b.where_.push(format!("COALESCE(attempt_count, 0) >= {p}"));
    }
    if f(fl, "debug_only").is_some() {
        b.spec.debug_only = true;
        b.where_.push("log_mode = 'debug'".into());
    }
    if f(fl, "errors_only").is_some() {
        b.spec.errors_only = true;
        b.where_.push(error_pred());
    }
    if f(fl, "failed_only").is_some() {
        b.spec.failed_only = true;
        b.where_.push(failed_only_pred());
    }
    if let Some(s) = iso_or_null(fl.get("start_time")) {
        b.spec.start_time_iso = Some(s.clone());
        let p = b.bind(s);
        b.where_.push(format!("created_at >= {p}"));
    }
    if let Some(e) = iso_or_null(fl.get("end_time")) {
        b.spec.end_time_iso = Some(e.clone());
        let p = b.bind(e);
        b.where_.push(format!("created_at < {p}"));
    }
    if let Some(q) = f(fl, "q") {
        let like = format!("%{}%", utf16_prefix(&to_js_string(q), 100).to_lowercase());
        b.spec.q_like_pattern = Some(like.clone());
        let p = b.bind(like);
        b.where_.push(format!(
            "(LOWER(path) LIKE {p} OR LOWER(error_code) LIKE {p} OR LOWER(error_message) LIKE {p} OR LOWER(request_id) LIKE {p} OR LOWER(upstream_type) LIKE {p})"
        ));
    }
    b.error_class = f(fl, "error_class").map(to_js_string);
    if b.error_class.is_some() {
        b.where_.push(error_pred());
    }
    let muted = muted_classes(fl, default_muted);
    let excl = ec::exclude_error_class_sql(Some(&Value::Array(
        muted.iter().map(|m| Value::String(m.clone())).collect(),
    )));
    if !excl.is_empty() {
        b.where_.push(pg_sql(&excl));
    }
    b.blocked = muted;
    b
}

pub fn where_sql(w: &[String]) -> String {
    if w.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", w.join(" AND "))
    }
}

pub struct UsageLogsView {
    store: Store,
    muted_error_classes: Vec<String>,
}

impl UsageLogsView {
    /// `new UsageLogsView(db, { mutedErrorClasses })` (default `['auth']`).
    pub fn new(store: Store, muted_error_classes: Option<Vec<String>>) -> Self {
        Self {
            store,
            muted_error_classes: muted_error_classes.unwrap_or_else(|| {
                ec::DEFAULT_MUTED_ERROR_CLASSES
                    .iter()
                    .map(|s| s.to_string())
                    .collect()
            }),
        }
    }

    /// `_listBatchPgAsync(pool, filters)`: one page of raw rows (enriched with the error class)
    /// plus their attempts; refusal-evidence fallback for a single `request_id`.
    pub async fn list_batch(&self, fl: &Filters) -> Result<RawPage> {
        let limit =
            clamp_int(fl.get("limit"), 1, LIST_LIMIT_MAX).unwrap_or(LIST_LIMIT_DEFAULT) as usize;
        let mut cursor: Option<(String, String)> =
            match (f(fl, "cursor_created_at"), f(fl, "cursor_id")) {
                (Some(c), Some(i)) => Some((to_js_string(c), to_js_string(i))),
                _ => None,
            };
        let had_cursor = cursor.is_some();
        let mut matches: Vec<Value> = Vec::new();
        let mut scanned = 0usize;
        let mut last_scanned: Option<Value> = None;
        let mut exhausted = false;
        let c = self.store.db().heavy().await?;
        while matches.len() <= limit {
            let mut b = build_filter(fl, &self.muted_error_classes);
            let want: i64 = if b.filters_in_rust() {
                SCAN_CHUNK
            } else {
                (limit + 1 - matches.len()) as i64
            };
            if let Some((ts, id)) = &cursor {
                let pt = b.bind(ts.clone());
                let pi = b.bind(id.clone());
                b.where_.push(format!("(created_at, id) < ({pt}, {pi})"));
            }
            let sql = match b.or_split.clone() {
                Some((col_a, col_b, val)) => {
                    let pv = b.bind(val);
                    let pw = b.bind(want);
                    let mut wa = b.where_.clone();
                    wa.push(format!("{col_a} = {pv}"));
                    let mut wb = b.where_.clone();
                    wb.push(format!("{col_b} = {pv}"));
                    wb.push(format!("({col_a} IS NULL OR {col_a} <> {pv})"));
                    format!(
                        "SELECT * FROM (SELECT * FROM usage_logs {} ORDER BY created_at DESC, id DESC LIMIT {pw}) AS u1 UNION ALL \
                         SELECT * FROM (SELECT * FROM usage_logs {} ORDER BY created_at DESC, id DESC LIMIT {pw}) AS u2 \
                         ORDER BY created_at DESC, id DESC LIMIT {pw}",
                        where_sql(&wa),
                        where_sql(&wb)
                    )
                }
                None => {
                    let pw = b.bind(want);
                    format!(
                        "SELECT * FROM usage_logs {} ORDER BY created_at DESC, id DESC LIMIT {pw}",
                        where_sql(&b.where_)
                    )
                }
            };
            let refs: Vec<&(dyn ToSql + Sync)> = b
                .params
                .iter()
                .map(|p| p.as_ref() as &(dyn ToSql + Sync))
                .collect();
            let rows = c.query(&sql, &refs).await?;
            let n = rows.len();
            for r in &rows {
                scanned += 1;
                let raw = Value::Object(crate::repos::row_json(r));
                last_scanned = Some(raw.clone());
                let row = ec::enrich_log_row(&raw);
                if !b.keep(&row) {
                    continue;
                }
                matches.push(row);
                if matches.len() > limit {
                    break;
                }
            }
            if matches.len() > limit {
                break;
            }
            if (n as i64) < want {
                exhausted = true;
                break;
            }
            if scanned >= SCAN_CAP {
                break;
            }
            let ls = last_scanned.as_ref();
            cursor = ls.map(|r| {
                (
                    r.get("created_at").map(to_js_string).unwrap_or_default(),
                    r.get("id").map(to_js_string).unwrap_or_default(),
                )
            });
        }
        let mut evidence_attempts: Vec<Value> = Vec::new();
        if matches.is_empty() && !had_cursor && cursor.is_none() {
            if let Some(req) = f(fl, "request_id")
                .map(|v| js_trim(&to_js_string(v)).to_string())
                .filter(|s| !s.is_empty())
            {
                if let Some((summary, attempts)) = self.refusal_evidence(&req).await? {
                    if self.evidence_belongs(&summary, fl).await?
                        && self.evidence_matches(&summary, fl)
                    {
                        let row = ec::enrich_log_row(&summary);
                        let b = build_filter(fl, &self.muted_error_classes);
                        if b.keep(&row) {
                            matches.push(row);
                            evidence_attempts = attempts;
                        }
                    }
                }
            }
        }
        // `finalizeListPage`.
        let (page, next, has_more) = if matches.len() > limit {
            matches.truncate(limit);
            let n = matches.last().cloned();
            (matches, n, true)
        } else if exhausted {
            (matches, None, false)
        } else {
            (matches, last_scanned, true)
        };
        let next_cursor = next.map(|r| Cursor {
            created_at: r.get("created_at").cloned().unwrap_or(Value::Null),
            id: r.get("id").cloned().unwrap_or(Value::Null),
        });
        let ids = uniq(
            page.iter()
                .filter_map(|r| {
                    r.get("request_id")
                        .filter(|v| !v.is_null())
                        .map(to_js_string)
                })
                .collect(),
        );
        let mut attempts: Vec<Value> = if ids.is_empty() {
            Vec::new()
        } else {
            c.query(
                "SELECT * FROM request_attempts WHERE request_id = ANY($1::text[]) ORDER BY request_id, attempt_no",
                &[&ids],
            )
            .await?
            .iter()
            .map(|r| Value::Object(crate::repos::row_json(r)))
            .collect()
        };
        if attempts.is_empty() && !evidence_attempts.is_empty() {
            attempts = evidence_attempts;
        }
        Ok(RawPage {
            raw_rows: true,
            rows: page,
            attempts,
            next_cursor,
            has_more,
        })
    }

    /// `getRefusalEvidencePgAsync(requestId)` → `(summary, attempts)`.
    async fn refusal_evidence(&self, request_id: &str) -> Result<Option<(Value, Vec<Value>)>> {
        let c = self.store.db().heavy().await?;
        let Some(r) = c
            .query_opt(
                "SELECT request_id, summary_json, attempts_json FROM refusal_evidence_logs WHERE request_id = $1",
                &[&request_id],
            )
            .await?
        else {
            return Ok(None);
        };
        let summary = r
            .get::<_, Option<String>>(1)
            .filter(|s| !s.is_empty())
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .filter(Value::is_object);
        let Some(summary) = summary else {
            return Ok(None);
        };
        let attempts = r
            .get::<_, Option<String>>(2)
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
        Ok(Some((summary, attempts)))
    }

    async fn evidence_belongs(&self, s: &Value, fl: &Filters) -> Result<bool> {
        let owner = f(fl, "owner_user_id")
            .map(|v| js_trim(&to_js_string(v)).to_string())
            .unwrap_or_default();
        if owner.is_empty() {
            return Ok(true);
        }
        let is = |k: &str| {
            s.get(k)
                .filter(|v| !v.is_null())
                .is_some_and(|v| to_js_string(v) == owner)
        };
        if is("user_id") || is("vm_owner_user_id") {
            return Ok(true);
        }
        if let Some(k) = s.get("api_key_id").filter(|v| truthy(v)) {
            let c = self.store.db().hot().await?;
            return Ok(c
                .query_opt(
                    "SELECT 1 AS ok FROM api_keys WHERE id = $1 AND user_id = $2 AND deleted_at IS NULL LIMIT 1",
                    &[&to_js_string(k), &owner],
                )
                .await
                .ok()
                .flatten()
                .is_some());
        }
        Ok(false)
    }

    /// Batch-fetch committed `usage_logs` rows, their `request_attempts`, and current
    /// authoritative `api_keys.user_id` ownership for `request_ids` on a single PG connection.
    ///
    /// Rows are returned enriched with `ec::enrich_log_row` (identical to [`Self::list_batch`])
    /// and deterministically ordered by `(created_at ASC, id ASC)`.
    pub async fn fetch_by_request_ids(&self, request_ids: &[String]) -> Result<CommittedBatchRows> {
        self.fetch_by_locators(request_ids, &[]).await
    }

    /// Batch-fetch committed `usage_logs` rows by separate `request_id` and primary-key `id`
    /// locators (for rows committed with `request_id IS NULL`), plus attempts and current
    /// authoritative `api_keys.user_id` ownership on a single PG connection.
    pub async fn fetch_by_locators(
        &self,
        request_ids: &[String],
        row_ids: &[String],
    ) -> Result<CommittedBatchRows> {
        let req_ids = uniq(
            request_ids
                .iter()
                .map(|s| js_trim(s).to_owned())
                .filter(|s| !s.is_empty())
                .collect(),
        );
        let pk_ids = uniq(
            row_ids
                .iter()
                .map(|s| js_trim(s).to_owned())
                .filter(|s| !s.is_empty())
                .collect(),
        );
        if req_ids.is_empty() && pk_ids.is_empty() {
            return Ok(CommittedBatchRows::default());
        }
        let c = self.store.db().heavy().await?;
        let pg_rows = match (req_ids.is_empty(), pk_ids.is_empty()) {
            (false, true) => {
                c.query(
                    "SELECT * FROM usage_logs WHERE request_id = ANY($1::text[]) ORDER BY created_at ASC, id ASC",
                    &[&req_ids],
                )
                .await?
            }
            (true, false) => {
                c.query(
                    "SELECT * FROM usage_logs WHERE id = ANY($1::text[]) ORDER BY created_at ASC, id ASC",
                    &[&pk_ids],
                )
                .await?
            }
            (false, false) => {
                c.query(
                    "SELECT * FROM usage_logs WHERE request_id = ANY($1::text[]) OR id = ANY($2::text[]) ORDER BY created_at ASC, id ASC",
                    &[&req_ids, &pk_ids],
                )
                .await?
            }
            (true, true) => Vec::new(),
        };
        if pg_rows.is_empty() {
            return Ok(CommittedBatchRows::default());
        }
        let mut rows: Vec<Value> = Vec::with_capacity(pg_rows.len());
        let mut found_req_ids: Vec<String> = Vec::with_capacity(pg_rows.len());
        let mut key_ids: Vec<String> = Vec::new();
        for r in &pg_rows {
            let raw = Value::Object(crate::repos::row_json(r));
            let enriched = ec::enrich_log_row(&raw);
            if let Some(rid) = enriched
                .get("request_id")
                .filter(|v| truthy(v))
                .map(to_js_string)
            {
                if !found_req_ids.contains(&rid) {
                    found_req_ids.push(rid);
                }
            }
            if let Some(kid) = enriched
                .get("api_key_id")
                .filter(|v| truthy(v))
                .map(to_js_string)
            {
                if !key_ids.contains(&kid) {
                    key_ids.push(kid);
                }
            }
            rows.push(enriched);
        }
        let attempts: Vec<Value> = if found_req_ids.is_empty() {
            Vec::new()
        } else {
            c.query(
                "SELECT * FROM request_attempts WHERE request_id = ANY($1::text[]) ORDER BY request_id, attempt_no",
                &[&found_req_ids],
            )
            .await?
            .iter()
            .map(|r| Value::Object(crate::repos::row_json(r)))
            .collect()
        };
        let mut api_key_owners = std::collections::HashMap::new();
        if !key_ids.is_empty() {
            let owner_rows = c
                .query(
                    "SELECT id, user_id FROM api_keys WHERE id = ANY($1::text[]) AND deleted_at IS NULL AND user_id IS NOT NULL",
                    &[&key_ids],
                )
                .await?;
            for r in owner_rows {
                if let (Ok(id), Ok(Some(uid))) =
                    (r.try_get::<_, String>(0), r.try_get::<_, Option<String>>(1))
                {
                    let uid = js_trim(&uid).to_owned();
                    if !uid.is_empty() {
                        api_key_owners.insert(id, uid);
                    }
                }
            }
        }
        Ok(CommittedBatchRows {
            rows,
            attempts,
            api_key_owners,
        })
    }

    /// Batch-lookup current authoritative `api_key_id -> user_id` ownership for `key_ids`
    /// (`deleted_at IS NULL`). Used for tenant replay & live-entry ownership checks.
    pub async fn lookup_api_key_owners(
        &self,
        key_ids: &[String],
    ) -> Result<std::collections::HashMap<String, String>> {
        let ids = uniq(
            key_ids
                .iter()
                .map(|s| js_trim(s).to_owned())
                .filter(|s| !s.is_empty())
                .collect(),
        );
        let mut out = std::collections::HashMap::new();
        if ids.is_empty() {
            return Ok(out);
        }
        let c = self.store.db().heavy().await?;
        let rows = c
            .query(
                "SELECT id, user_id FROM api_keys WHERE id = ANY($1::text[]) AND deleted_at IS NULL AND user_id IS NOT NULL",
                &[&ids],
            )
            .await?;
        for r in rows {
            if let (Ok(id), Ok(Some(uid))) =
                (r.try_get::<_, String>(0), r.try_get::<_, Option<String>>(1))
            {
                let uid = js_trim(&uid).to_owned();
                if !uid.is_empty() {
                    out.insert(id, uid);
                }
            }
        }
        Ok(out)
    }

    /// Batch-lookup current `api_keys` ownership AND display names in ONE SQL query for SSE
    /// replay (authoritative ownership where `deleted_at IS NULL`, display name matching
    /// `logview::load_entity_names("api_keys")`).
    pub async fn lookup_api_key_states(&self, key_ids: &[String]) -> Result<ApiKeyStates> {
        let ids = uniq(
            key_ids
                .iter()
                .map(|s| js_trim(s).to_owned())
                .filter(|s| !s.is_empty())
                .collect(),
        );
        let mut out = ApiKeyStates::default();
        if ids.is_empty() {
            return Ok(out);
        }
        let c = self.store.db().heavy().await?;
        let rows = c
            .query(
                "SELECT id, user_id, name, deleted_at FROM api_keys WHERE id = ANY($1::text[])",
                &[&ids],
            )
            .await?;
        for r in rows {
            let Ok(id) = r.try_get::<_, String>(0) else {
                continue;
            };
            let user_id: Option<String> = r.try_get(1).ok().flatten();
            let name: Option<String> = r.try_get(2).ok().flatten();
            let deleted_at: Option<String> = r.try_get(3).ok().flatten();
            let is_deleted = deleted_at
                .as_deref()
                .is_some_and(|s| !js_trim(s).is_empty());
            if !is_deleted {
                if let Some(uid) = user_id
                    .map(|u| js_trim(&u).to_owned())
                    .filter(|u| !u.is_empty())
                {
                    out.owners.insert(id.clone(), uid);
                }
            }
            let display_name = name.filter(|s| !s.is_empty()).unwrap_or_else(|| id.clone());
            out.names.insert(id, display_name);
        }
        Ok(out)
    }

    /// The subset of `matchAndNormalizeLiveEntry` a stored evidence summary can fail (exact field
    /// filters on a finished row).
    fn evidence_matches(&self, row: &Value, fl: &Filters) -> bool {
        let s = |k: &str| {
            row.get(k)
                .filter(|v| truthy(v))
                .map(to_js_string)
                .unwrap_or_default()
        };
        for (fk, rk) in [
            ("user_id", "user_id"),
            ("vm_id", "vm_id"),
            ("endpoint", "path"),
            ("protocol", "protocol"),
            ("via", "via"),
            ("final_state", "final_state"),
            ("request_id", "request_id"),
        ] {
            if let Some(v) = f(fl, fk) {
                if s(rk) != to_js_string(v) {
                    return false;
                }
            }
        }
        if let Some(v) = f(fl, "key_id").or_else(|| f(fl, "api_key_id")) {
            if s("api_key_id") != to_js_string(v) {
                return false;
            }
        }
        if let Some(v) = f(fl, "account_id") {
            let t = to_js_string(v);
            if s("account_id") != t && s("final_account_id") != t {
                return false;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_only_pred_exempts_verified_and_legacy_short_circuit_finals() {
        let pred = failed_only_pred();
        assert!(pred.contains("final_state NOT IN ("));
        for s in ec::OK_FINAL_STATES {
            assert!(pred.contains(&format!("'{s}'")), "missing {s} in {pred}");
        }
    }
}
