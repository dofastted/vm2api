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
use std::collections::{HashMap, HashSet};
use tokio_postgres::types::ToSql;
use vm2_core::errors::class as ec;

pub const LIST_LIMIT_DEFAULT: i64 = 50;
pub const LIST_LIMIT_MAX: i64 = 100;
pub const SCAN_CHUNK: i64 = 500;
pub const SCAN_CAP: usize = 2000;
/// At equal timestamps in-flight rows precede every persisted row. Mark that
/// boundary in the existing opaque cursor so the next PG read includes ties.
pub const INFLIGHT_CURSOR: &str = "~inflight:";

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

/// Parse a row's `created_at` value into epoch milliseconds, supporting JSON numbers,
/// numeric millisecond strings (e.g. `"1700000000000"`), and ISO-8601 date strings.
fn parse_row_timestamp_ms(val: &Value) -> Option<i64> {
    match val {
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f as i64)),
        Value::String(s) => {
            let t = js_trim(s);
            if t.is_empty() {
                return None;
            }
            let is_int = t.bytes().all(|b| b.is_ascii_digit())
                || t.strip_prefix('-')
                    .is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit()));
            if is_int {
                t.parse::<i64>().ok()
            } else {
                parse_date_ms(t)
            }
        }
        _ => None,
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

// Visibility (including VM owners) and the principal of a request are different.
// Never join two users through a shared VM, even on an administrator's page.
const SESSION_SCOPE_SQL: &str = "COALESCE('u:' || NULLIF(user_id, ''), 'k:' || NULLIF(api_key_id, ''), 'v:' || NULLIF(vm_owner_user_id, ''), 'platform')";

/// Complete set of all 25 Unicode `White_Space` scalar values trimmed by Rust `str::trim()`,
/// bound as `$2` in PostgreSQL `BTRIM(col, $2)` so SQL pre-`LIMIT` filtering and Rust
/// `alias.trim()` have identical whitespace semantics across ASCII (`\v`, `\f`, etc.) and Unicode.
const RUST_TRIM_WHITESPACE: &str = "\u{0009}\u{000A}\u{000B}\u{000C}\u{000D}\u{0020}\u{0085}\u{00A0}\u{1680}\u{2000}\u{2001}\u{2002}\u{2003}\u{2004}\u{2005}\u{2006}\u{2007}\u{2008}\u{2009}\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}";

fn session_scope(row: &Value) -> String {
    for (field, prefix) in [
        ("user_id", "u"),
        ("api_key_id", "k"),
        ("vm_owner_user_id", "v"),
        ("owner_user_id", "u"),
    ] {
        if let Some(id) = row
            .get(field)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return format!("{prefix}:{id}");
        }
    }
    "platform".into()
}

type ScopedIds = HashMap<String, HashSet<String>>;

const SESSION_ALIAS_KEY_OVERHEAD_BYTES: usize = 64;
const SESSION_ALIAS_SCOPE_OVERHEAD_BYTES: usize = 32;

fn alias_insert_delta(map: &ScopedIds, alias: &str, scope: &str) -> (usize, usize) {
    match map.get(alias) {
        Some(scopes) if scopes.contains(scope) => (0, 0),
        Some(_) => (1, scope.len() + SESSION_ALIAS_SCOPE_OVERHEAD_BYTES),
        None => (
            1,
            alias.len()
                + SESSION_ALIAS_KEY_OVERHEAD_BYTES
                + scope.len()
                + SESSION_ALIAS_SCOPE_OVERHEAD_BYTES,
        ),
    }
}

#[derive(Clone, Debug, Default)]
pub struct SessionFilter {
    direct: HashSet<String>,
    clients: ScopedIds,
    outbound: ScopedIds,
    alias_entries: usize,
    alias_bytes: usize,
}

impl SessionFilter {
    pub fn from_filters(fl: &Filters) -> Self {
        Self {
            direct: f(fl, "session_id")
                .or_else(|| f(fl, "session_key"))
                .map(session_filter_ids)
                .unwrap_or_default()
                .into_iter()
                .collect(),
            ..Self::default()
        }
    }

    pub fn active(&self) -> bool {
        !self.direct.is_empty()
    }

    /// Number of distinct learned `(alias, scope)` pairs across `clients` and `outbound`.
    pub fn alias_entry_count(&self) -> usize {
        self.alias_entries
    }

    /// Approximate memory footprint in bytes of learned aliases across `clients` and `outbound`.
    pub fn alias_approx_bytes(&self) -> usize {
        self.alias_bytes
    }

    fn insert_alias_unchecked(&mut self, is_client: bool, alias: &str, scope: &str) {
        let map = if is_client {
            &mut self.clients
        } else {
            &mut self.outbound
        };
        let (de, db) = alias_insert_delta(map, alias, scope);
        if de > 0 {
            map.entry(alias.into()).or_default().insert(scope.into());
            self.alias_entries = self.alias_entries.saturating_add(de);
            self.alias_bytes = self.alias_bytes.saturating_add(db);
        }
    }

    fn insert_alias_bounded(
        &mut self,
        is_client: bool,
        alias: &str,
        scope: &str,
        max_entries: usize,
        max_bytes: usize,
    ) -> bool {
        let map = if is_client {
            &self.clients
        } else {
            &self.outbound
        };
        let (de, db) = alias_insert_delta(map, alias, scope);
        if de == 0 {
            return true;
        }
        if self.alias_entries.saturating_add(de) > max_entries
            || self.alias_bytes.saturating_add(db) > max_bytes
        {
            return false;
        }
        self.insert_alias_unchecked(is_client, alias, scope);
        true
    }

    // Only explicit filter ids can introduce an alias. In particular, a client-supplied
    // comma or a collision between the two namespaces cannot introduce another hop.
    pub fn learn(&mut self, row: &Value) {
        let (Some(client), Some(out)) = (
            client_id(row),
            row.get("outbound_session_id").and_then(Value::as_str),
        ) else {
            return;
        };
        if client == out
            || matches!(client.trim(), "" | "第三方")
            || matches!(out.trim(), "" | "第三方")
        {
            return;
        }
        let add_client = self.direct.contains(out);
        let add_out = self.direct.contains(client);
        if !add_client && !add_out {
            return;
        }
        let scope = session_scope(row);
        if add_client {
            self.insert_alias_unchecked(true, client, &scope);
        }
        if add_out {
            self.insert_alias_unchecked(false, out, &scope);
        }
    }

    /// Bounded variant of [`Self::learn`] for long-lived SSE connections.
    /// Returns `true` if within `(max_entries, max_bytes)` (including when no new alias pair
    /// needed to be inserted), or `false` without mutating the map when inserting a new pair
    /// would exceed either cap.
    pub fn learn_bounded(&mut self, row: &Value, max_entries: usize, max_bytes: usize) -> bool {
        let (Some(client), Some(out)) = (
            client_id(row),
            row.get("outbound_session_id").and_then(Value::as_str),
        ) else {
            return true;
        };
        if client == out
            || matches!(client.trim(), "" | "第三方")
            || matches!(out.trim(), "" | "第三方")
        {
            return true;
        }
        let add_client = self.direct.contains(out);
        let add_out = self.direct.contains(client);
        if !add_client && !add_out {
            return true;
        }
        let scope = session_scope(row);
        let (ce, cb) = if add_client {
            alias_insert_delta(&self.clients, client, &scope)
        } else {
            (0, 0)
        };
        let (oe, ob) = if add_out {
            alias_insert_delta(&self.outbound, out, &scope)
        } else {
            (0, 0)
        };
        let total_de = ce.saturating_add(oe);
        let total_db = cb.saturating_add(ob);
        if total_de == 0 {
            return true;
        }
        if self.alias_entries.saturating_add(total_de) > max_entries
            || self.alias_bytes.saturating_add(total_db) > max_bytes
        {
            return false;
        }
        if add_client {
            self.insert_alias_unchecked(true, client, &scope);
        }
        if add_out {
            self.insert_alias_unchecked(false, out, &scope);
        }
        true
    }

    pub fn matches(&self, row: &Value) -> bool {
        if !self.active() {
            return true;
        }
        let client = client_id(row);
        let out = row.get("outbound_session_id").and_then(Value::as_str);
        let key = row.get("session_key").and_then(Value::as_str);
        [client, out, key]
            .into_iter()
            .flatten()
            .any(|id| self.direct.contains(id))
            || [(client, &self.clients), (out, &self.outbound)]
                .into_iter()
                .any(|(id, aliases)| {
                    id.and_then(|id| aliases.get(id))
                        .is_some_and(|scopes| scopes.contains(&session_scope(row)))
                })
    }
}

pub fn client_id(row: &Value) -> Option<&str> {
    row.get("session_id").and_then(Value::as_str).or_else(|| {
        let key = row.get("session_key")?.as_str()?;
        (row.get("in_flight").and_then(Value::as_bool) == Some(true)
            && Some(key) != row.get("outbound_session_id").and_then(Value::as_str))
        .then_some(key)
    })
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
    if s.len() >= 4 && s.as_bytes()[s.len() - 4..].eq_ignore_ascii_case(b"[1m]") {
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
    sessions: SessionFilter,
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
    start_time_ms: Option<i64>,
    end_time_iso: Option<String>,
    end_time_ms: Option<i64>,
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
        if let Some(ids) = owner_key_scope(owner) {
            return row["api_key_id"]
                .as_str()
                .is_some_and(|id| ids.iter().any(|k| k == id));
        }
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

    /// Returns `true` when `row` belongs to `owner_user_id` either directly (`user_id` /
    /// `vm_owner_user_id` / keyless in-flight `owner_user_id`) or via `api_key_id`.
    pub fn matches_owner(
        &self,
        row: &Value,
        in_flight: bool,
        key_owner_matches: impl FnOnce(&str) -> bool,
    ) -> bool {
        if self.spec.owner_user_id.is_none() || self.is_directly_owned(row, in_flight) {
            return true;
        }
        if self
            .spec
            .owner_user_id
            .as_deref()
            .is_some_and(|o| o.starts_with(KEY_SCOPE_PREFIX))
        {
            return false;
        }
        row.get("api_key_id")
            .filter(|v| truthy(v))
            .map(to_js_string)
            .is_some_and(|kid| key_owner_matches(&kid))
    }

    /// Whether this filter has an active dual-side session predicate.
    pub fn session_filter_active(&self) -> bool {
        self.spec.sessions.active()
    }

    /// Learn a tenant-scoped `(session_id, outbound_session_id)` alias pair from an owned row.
    pub fn learn_session(&mut self, row: &Value) {
        self.spec.sessions.learn(row);
    }

    /// Bounded variant of [`Self::learn_session`] for long-lived SSE connections.
    /// Returns `false` without mutating the alias maps if inserting a new pair would exceed
    /// `max_entries` or `max_bytes`.
    pub fn learn_session_bounded(
        &mut self,
        row: &Value,
        max_entries: usize,
        max_bytes: usize,
    ) -> bool {
        self.spec
            .sessions
            .learn_bounded(row, max_entries, max_bytes)
    }

    /// Current learned `(alias_entries, alias_approx_bytes)` for this filter.
    pub fn session_alias_stats(&self) -> (usize, usize) {
        (
            self.spec.sessions.alias_entry_count(),
            self.spec.sessions.alias_approx_bytes(),
        )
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
        if !self.matches_owner(row, in_flight, key_owner_matches) {
            return false;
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
        if !sp.sessions.matches(row) {
            return false;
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
            let Some(created_val) = row.get("created_at").filter(|v| truthy(v)) else {
                return false;
            };
            let created_ms = parse_row_timestamp_ms(created_val);
            let created_iso = to_js_string(created_val);
            if let Some(ref s) = sp.start_time_iso {
                let too_early = match (created_ms, sp.start_time_ms) {
                    (Some(cm), Some(sm)) => cm < sm,
                    _ => created_iso < *s,
                };
                if too_early {
                    return false;
                }
            }
            if let Some(ref e) = sp.end_time_iso {
                let too_late = match (created_ms, sp.end_time_ms) {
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

/// Key-scoped owner prefix (`keys:<id>,<id>`): scoped callers that see
/// exactly the rows of a fixed key set. Callers that only know user ids compare it as a plain id
/// and match nothing, so an unpatched path fails closed.
pub const KEY_SCOPE_PREFIX: &str = "keys:";

/// Parse a `keys:<id>,<id>` scoped owner string into its non-empty trimmed key ids, or `None`
/// for an ordinary user owner id.
pub fn owner_key_scope(owner_user_id: &str) -> Option<Vec<String>> {
    let id = js_trim(owner_user_id);
    let rest = id.strip_prefix(KEY_SCOPE_PREFIX)?;
    Some(
        rest.split(',')
            .map(|k| k.trim())
            .filter(|k| !k.is_empty())
            .map(str::to_owned)
            .collect(),
    )
}

/// `buildFilter(filters, defaultMuted, { splitOr, pg: true })` (summary / export use `splitOr: false`).
pub fn build_filter_with(fl: &Filters, default_muted: &[String], split_or: bool) -> Built {
    build_filter(
        fl,
        default_muted,
        split_or,
        &SessionFilter::from_filters(fl),
    )
}

pub fn build_filter(
    fl: &Filters,
    default_muted: &[String],
    split_or: bool,
    sessions: &SessionFilter,
) -> Built {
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
        if let Some(scoped) = owner_key_scope(&owner) {
            if scoped.is_empty() {
                b.where_.push("1 = 0".to_owned());
            } else {
                let p = b.bind(scoped);
                b.where_.push(format!("api_key_id = ANY({p}::text[])"));
            }
        } else {
            let p = b.bind(owner);
            b.where_.push(format!(
                "(user_id = {p} OR api_key_id IN (SELECT id FROM api_keys WHERE user_id = {p} AND deleted_at IS NULL) OR vm_owner_user_id = {p})"
            ));
        }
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
    b.spec.sessions = sessions.clone();
    if sessions.active() {
        let p = b.bind(sessions.direct.iter().cloned().collect::<Vec<_>>());
        let mut terms = vec![format!(
            "outbound_session_id = ANY({p}::text[]) OR session_id = ANY({p}::text[])"
        )];
        for (col, aliases) in [
            ("session_id", &sessions.clients),
            ("outbound_session_id", &sessions.outbound),
        ] {
            if aliases.is_empty() {
                continue;
            }
            // Keep the indexed column bare. The scope predicate only narrows those candidates.
            let ids = b.bind(aliases.keys().cloned().collect::<Vec<_>>());
            let scopes = b.bind(serde_json::json!(aliases));
            terms.push(format!("({col} = ANY({ids}::text[]) AND jsonb_exists({scopes}::jsonb -> {col}, {SESSION_SCOPE_SQL}))"));
        }
        b.where_.push(format!("({})", terms.join(" OR ")));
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
        b.spec.start_time_ms = parse_date_ms(&s);
        b.spec.start_time_iso = Some(s.clone());
        let p = b.bind(s);
        b.where_.push(format!("created_at >= {p}"));
    }
    if let Some(e) = iso_or_null(fl.get("end_time")) {
        b.spec.end_time_ms = parse_date_ms(&e);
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

    /// Resolve independently of cursor, status, time window and other display filters.
    pub async fn resolve_sessions(&self, fl: &Filters) -> Result<SessionFilter> {
        let mut sessions = SessionFilter::from_filters(fl);
        if sessions.active() {
            let table = if fl.get("tier").and_then(Value::as_str) == Some("archive") {
                "usage_logs_archive"
            } else {
                "usage_logs"
            };
            let mut scope = Filters::new();
            if let Some(owner) = f(fl, "owner_user_id") {
                scope.insert("owner_user_id".into(), owner.clone());
            }
            let b = build_filter(&scope, &[], false, &sessions);
            let sql = format!("SELECT user_id, api_key_id, vm_owner_user_id, session_id, outbound_session_id
                FROM {table} {} AND session_id IS NOT NULL AND outbound_session_id IS NOT NULL
                AND session_id <> outbound_session_id AND session_id NOT IN ('', '第三方') AND outbound_session_id NOT IN ('', '第三方')
                GROUP BY user_id, api_key_id, vm_owner_user_id, session_id, outbound_session_id
                ORDER BY MAX(created_at) DESC, session_id, outbound_session_id, user_id, api_key_id, vm_owner_user_id
                LIMIT {SCAN_CAP}", b.where_sql());
            let c = self.store.db().heavy().await?;
            match c.query(&sql, &b.param_refs()).await {
                Ok(rows) => {
                    for row in rows {
                        sessions.learn(&Value::Object(crate::repos::row_json(&row)));
                    }
                }
                Err(e)
                    if table == "usage_logs_archive"
                        && e.code() == Some(&tokio_postgres::error::SqlState::UNDEFINED_TABLE) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(sessions)
    }

    /// Bounded variant of [`Self::resolve_sessions`] for long-lived SSE connections.
    /// Limits PG result rows to `max_entries + 1` distinct `(scope, side, alias)` entries and
    /// enforces both `max_entries` and `max_bytes`. Uses the exact Unicode `White_Space` set
    /// matching Rust's `str::trim()` before `LIMIT` so dirty whitespace aliases can never
    /// consume `LIMIT` slots and truncate valid aliases. Returns `Ok(None)` on overflow so the
    /// SSE path can degrade cleanly without impacting list API semantics.
    pub async fn resolve_sessions_bounded(
        &self,
        fl: &Filters,
        max_entries: usize,
        max_bytes: usize,
    ) -> Result<Option<SessionFilter>> {
        let mut sessions = SessionFilter::from_filters(fl);
        if !sessions.active() {
            return Ok(Some(sessions));
        }
        let direct_ids: Vec<String> = sessions.direct.iter().cloned().collect();
        let ws = RUST_TRIM_WHITESPACE;
        let owner = fl
            .get("owner_user_id")
            .filter(|v| truthy(v))
            .map(|v| js_trim(&to_js_string(v)).to_string())
            .unwrap_or_default();
        let limit = max_entries.saturating_add(1).min(i64::MAX as usize) as i64;
        let scoped = owner_key_scope(&owner);
        let (owner_pred, limit_param, params): (String, &str, Vec<&(dyn ToSql + Sync)>) = if owner
            .is_empty()
        {
            (String::new(), "$3", vec![&direct_ids, &ws, &limit])
        } else if let Some(ids) = &scoped {
            (
                "api_key_id = ANY($3::text[]) AND ".into(),
                "$4",
                vec![&direct_ids, &ws, ids, &limit],
            )
        } else {
            (
                    "(user_id = $3 OR api_key_id IN (SELECT id FROM api_keys WHERE user_id = $3 AND deleted_at IS NULL) OR vm_owner_user_id = $3) AND "
                        .to_owned(),
                    "$4",
                    vec![&direct_ids, &ws, &owner, &limit],
                )
        };
        let sql = format!(
            "SELECT scope, side, alias FROM ( \
                SELECT {SESSION_SCOPE_SQL} AS scope, 'c'::text AS side, session_id AS alias \
                FROM usage_logs \
                WHERE {owner_pred}outbound_session_id = ANY($1::text[]) \
                  AND session_id IS NOT NULL AND outbound_session_id IS NOT NULL \
                  AND session_id <> outbound_session_id \
                  AND BTRIM(session_id, $2) NOT IN ('', '第三方') \
                  AND BTRIM(outbound_session_id, $2) NOT IN ('', '第三方') \
                UNION \
                SELECT {SESSION_SCOPE_SQL} AS scope, 'o'::text AS side, outbound_session_id AS alias \
                FROM usage_logs \
                WHERE {owner_pred}session_id = ANY($1::text[]) \
                  AND session_id IS NOT NULL AND outbound_session_id IS NOT NULL \
                  AND session_id <> outbound_session_id \
                  AND BTRIM(session_id, $2) NOT IN ('', '第三方') \
                  AND BTRIM(outbound_session_id, $2) NOT IN ('', '第三方') \
            ) AS s \
            LIMIT {limit_param}"
        );
        let c = self.store.db().heavy().await?;
        for row in c.query(&sql, &params).await? {
            let scope: String = row.get(0);
            let side: String = row.get(1);
            let alias: String = row.get(2);
            if matches!(alias.trim(), "" | "第三方") {
                continue;
            }
            if !sessions.insert_alias_bounded(side == "c", &alias, &scope, max_entries, max_bytes) {
                return Ok(None);
            }
        }
        Ok(Some(sessions))
    }

    pub async fn list_batch(&self, fl: &Filters) -> Result<RawPage> {
        let sessions = self.resolve_sessions(fl).await?;
        self.list_batch_with_sessions(fl, &sessions).await
    }

    pub async fn list_batch_with_sessions(
        &self,
        fl: &Filters,
        sessions: &SessionFilter,
    ) -> Result<RawPage> {
        self.list_batch_excluding(fl, sessions, &[]).await
    }

    /// Check the whole visible history independently of the page boundary and display
    /// filters. Only requests pinned by a previous page need their completed payload.
    pub async fn persisted_live_rows(
        &self,
        fl: &Filters,
        ids: Vec<String>,
        with_payload: bool,
    ) -> Result<Vec<Value>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut scope = Filters::new();
        if let Some(owner) = f(fl, "owner_user_id") {
            scope.insert("owner_user_id".into(), owner.clone());
        }
        let mut b = build_filter(&scope, &[], false, &SessionFilter::from_filters(&scope));
        let p = b.bind(ids);
        b.where_.push(format!("request_id = ANY({p}::text[])"));
        let cols = if with_payload { "*" } else { "request_id" };
        let sql = format!("SELECT {cols} FROM usage_logs {}", b.where_sql());
        let c = self.store.db().heavy().await?;
        Ok(c.query(&sql, &b.param_refs())
            .await?
            .iter()
            .map(|row| Value::Object(crate::repos::row_json(row)))
            .collect())
    }

    pub async fn list_batch_excluding(
        &self,
        fl: &Filters,
        sessions: &SessionFilter,
        pinned: &[String],
    ) -> Result<RawPage> {
        let is_archive = fl.get("tier").and_then(Value::as_str) == Some("archive");
        let table = if is_archive {
            "usage_logs_archive"
        } else {
            "usage_logs"
        };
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
            let mut b = build_filter(fl, &self.muted_error_classes, true, sessions);
            if !pinned.is_empty() {
                let p = b.bind(pinned.to_vec());
                b.where_.push(format!(
                    "(request_id IS NULL OR request_id <> ALL({p}::text[]))"
                ));
            }
            let want: i64 = list_scan_chunk_size(
                limit,
                matches.len(),
                scanned,
                b.filters_in_rust(),
                b.sql_only_summary(),
            );
            if let Some((ts, id)) = &cursor {
                let pt = b.bind(ts.clone());
                if scanned == 0 && id.starts_with(INFLIGHT_CURSOR) {
                    b.where_.push(format!("created_at <= {pt}"));
                } else {
                    let pi = b.bind(id.clone());
                    b.where_.push(format!("(created_at, id) < ({pt}, {pi})"));
                }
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
                        "SELECT * FROM (SELECT * FROM {table} {} ORDER BY created_at DESC, id DESC LIMIT {pw}) AS u1 UNION ALL \
                         SELECT * FROM (SELECT * FROM {table} {} ORDER BY created_at DESC, id DESC LIMIT {pw}) AS u2 \
                         ORDER BY created_at DESC, id DESC LIMIT {pw}",
                        where_sql(&wa),
                        where_sql(&wb)
                    )
                }
                None => {
                    let pw = b.bind(want);
                    format!(
                        "SELECT * FROM {table} {} ORDER BY created_at DESC, id DESC LIMIT {pw}",
                        where_sql(&b.where_)
                    )
                }
            };
            let refs: Vec<&(dyn ToSql + Sync)> = b
                .params
                .iter()
                .map(|p| p.as_ref() as &(dyn ToSql + Sync))
                .collect();
            let rows = match c.query(&sql, &refs).await {
                Ok(rows) => rows,
                Err(e)
                    if is_archive
                        && e.code() == Some(&tokio_postgres::error::SqlState::UNDEFINED_TABLE) =>
                {
                    exhausted = true;
                    break;
                }
                Err(e) => return Err(e.into()),
            };
            let n = rows.len();
            for r in &rows {
                scanned += 1;
                let mut raw_map = crate::repos::row_json(r);
                if is_archive {
                    raw_map.insert("archived_sample".into(), Value::Bool(true));
                }
                let raw = Value::Object(raw_map);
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
                if let Some((summary, attempts)) = Self::refusal_evidence(&c, &req).await? {
                    if Self::evidence_belongs(&c, &summary, fl).await?
                        && sessions.matches(&summary)
                        && self.evidence_matches(&summary, fl)
                    {
                        let row = ec::enrich_log_row(&summary);
                        let b = build_filter(fl, &self.muted_error_classes, true, sessions);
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
        let mut attempts = Self::page_attempts(&c, &page).await?;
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

    pub async fn page_attempts(c: &tokio_postgres::Client, page: &[Value]) -> Result<Vec<Value>> {
        let ids = uniq(
            page.iter()
                .filter_map(|r| {
                    r.get("request_id")
                        .filter(|v| !v.is_null())
                        .map(to_js_string)
                })
                .collect(),
        );
        Ok(if ids.is_empty() {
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
        })
    }

    /// `getRefusalEvidencePgAsync(requestId)` → `(summary, attempts)`, reusing the caller's PG client.
    async fn refusal_evidence(
        c: &tokio_postgres::Client,
        request_id: &str,
    ) -> Result<Option<(Value, Vec<Value>)>> {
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

    async fn evidence_belongs(c: &tokio_postgres::Client, s: &Value, fl: &Filters) -> Result<bool> {
        let owner = f(fl, "owner_user_id")
            .map(|v| js_trim(&to_js_string(v)).to_string())
            .unwrap_or_default();
        if owner.is_empty() {
            return Ok(true);
        }
        if let Some(scoped) = owner_key_scope(&owner) {
            let kid = s
                .get("api_key_id")
                .filter(|v| truthy(v))
                .map(to_js_string)
                .unwrap_or_default();
            return Ok(!kid.is_empty() && scoped.iter().any(|k| k == &kid));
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
            return Ok(c
                .query_opt(
                    "SELECT 1 AS ok FROM api_keys WHERE id = $1 AND user_id = $2 AND deleted_at IS NULL LIMIT 1",
                    &[&to_js_string(k), &owner],
                )
                .await?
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
                if !uid.is_empty() {
                    out.insert(id, uid);
                }
            }
        }
        Ok(out)
    }

    /// Batch-lookup current `api_keys` ownership AND display names in ONE SQL query for SSE
    /// replay (authoritative ownership strictly matching list SQL `deleted_at IS NULL`, display
    /// name matching `logview::load_entity_names("api_keys")`).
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
                "SELECT id, CASE WHEN deleted_at IS NULL THEN user_id END, name FROM api_keys WHERE id = ANY($1::text[])",
                &[&ids],
            )
            .await?;
        for r in rows {
            let Ok(id) = r.try_get::<_, String>(0) else {
                continue;
            };
            let active_user_id: Option<String> = r.try_get(1).ok().flatten();
            let name: Option<String> = r.try_get(2).ok().flatten();
            if let Some(uid) = active_user_id.filter(|u| !u.is_empty()) {
                out.owners.insert(id.clone(), uid);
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

/// Adaptive scan chunk size for `list_batch_excluding`.
///
/// When default `auth`-only muting is pushed down to SQL (`sql_only_summary == true`), the vast
/// majority of rows survive Rust's exact `enrich_log_row` classification check. Fetch `limit + 1`
/// plus a small 16-row cushion on the first pass instead of over-fetching `SCAN_CHUNK` (500) full
/// rows; fall back to `SCAN_CHUNK` if a second pass is ever needed.
pub(crate) fn list_scan_chunk_size(
    limit: usize,
    matched: usize,
    scanned: usize,
    filters_in_rust: bool,
    sql_only_summary: bool,
) -> i64 {
    if !filters_in_rust {
        return (limit + 1).saturating_sub(matched).max(1) as i64;
    }
    if sql_only_summary && scanned == 0 {
        return ((limit + 1) as i64 + 16).min(SCAN_CHUNK);
    }
    SCAN_CHUNK
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::Clock as _;
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn failed_only_pred_exempts_verified_and_legacy_short_circuit_finals() {
        let pred = failed_only_pred();
        assert!(pred.contains("final_state NOT IN ("));
        for s in ec::OK_FINAL_STATES {
            assert!(pred.contains(&format!("'{s}'")), "missing {s} in {pred}");
        }
    }

    #[test]
    fn r3_p2_2_numeric_ms_created_at_matches_iso_time_boundaries() {
        let start_ms: i64 = 1_700_000_000_000;
        let end_ms: i64 = 1_700_000_060_000;
        let mut fl = Filters::new();
        fl.insert("start_time".into(), Value::String(iso_from_ms(start_ms)));
        fl.insert("end_time".into(), Value::String(iso_from_ms(end_ms)));
        let built = build_filter_with(&fl, &[], false);

        for (label, ts_ms, expected) in [
            ("start - 1ms", start_ms - 1, false),
            ("exact start (inclusive)", start_ms, true),
            ("mid window", start_ms + 30_000, true),
            ("end - 1ms", end_ms - 1, true),
            ("exact end (exclusive)", end_ms, false),
            ("end + 1ms", end_ms + 1, false),
        ] {
            let row_num = serde_json::json!({
                "request_id": "req-num",
                "created_at": ts_ms,
                "status": 200,
            });
            assert_eq!(
                built.matches_row(&row_num, false, |_| true),
                expected,
                "numeric JSON created_at ({label}, {ts_ms})"
            );
            let row_str = serde_json::json!({
                "request_id": "req-num-str",
                "created_at": ts_ms.to_string(),
                "status": 200,
            });
            assert_eq!(
                built.matches_row(&row_str, false, |_| true),
                expected,
                "numeric string created_at ({label}, {ts_ms})"
            );
            let row_iso = serde_json::json!({
                "request_id": "req-iso",
                "created_at": iso_from_ms(ts_ms),
                "status": 200,
            });
            assert_eq!(
                built.matches_row(&row_iso, false, |_| true),
                expected,
                "ISO string created_at ({label}, {ts_ms})"
            );
        }
    }

    #[tokio::test]
    async fn p0_usage_logs_view_refusal_evidence_and_owner_reuse_connection_under_pool_cap_4() {
        let Some(base_url) = gateway_store::test_pg_url() else {
            eprintln!("skip: VM2API_TEST_PG_URL not set");
            return;
        };
        let schema = format!(
            "p0_ulv_conn_{}_{}",
            std::process::id(),
            crate::time::SystemClock.now_ms() % 1_000_000
        );
        let admin = gateway_store::build_pg_pool(&base_url, 2).expect("admin pool");
        admin
            .get()
            .await
            .expect("admin conn")
            .batch_execute(&format!(r#"CREATE SCHEMA "{schema}""#))
            .await
            .expect("create schema");
        let sep = if base_url.contains('?') { '&' } else { '?' };
        let schema_url = format!("{base_url}{sep}options=-csearch_path%3D{schema}");
        crate::migrations::apply_migrations(
            &gateway_store::StoreConfig {
                database_url: Some(schema_url.clone()),
                ..Default::default()
            },
            &crate::migrations::MigrateOptions {
                source: crate::migrations::MigrationSource::Embedded,
                lock_scope: crate::migrations::LockScope::Schema,
                ..Default::default()
            },
        )
        .await
        .expect("migrate");

        let opts = gateway_store::PgPoolOptions {
            max_size: 4,
            wait_timeout: Duration::from_secs(2),
            ..gateway_store::PgPoolOptions::default()
        };
        let pool = gateway_store::build_pg_pool_with_options(&schema_url, &opts).expect("pool");
        let store = Store::new(
            crate::pool::Db::from_pool(pool.clone()),
            Arc::new(crate::time::SystemClock),
            crate::config::CacheConfig {
                disabled: true,
                ..crate::config::CacheConfig::from_env()
            },
            crate::secure::SecretBox::new(None),
        );

        // Seed owner user + api_key + refusal_evidence_logs (no row in usage_logs so list_batch
        // must take the refusal_evidence fallback and check api_keys ownership).
        {
            let c = pool.get().await.expect("seed conn");
            c.execute(
                "INSERT INTO users (id, email, username, password_hash, role, status)
                 VALUES ('owner-1', 'owner1@test.local', 'owner1', 'hash', 'user', 'active')",
                &[],
            )
            .await
            .expect("seed user");
            c.execute(
                "INSERT INTO api_keys (id, name, key, key_hash, key_prefix, user_id, status, created_at)
                 VALUES ('k1', 'owner-key', 'sk-test-k1', 'kh-1', 'sk-1', 'owner-1', 'active', '2026-12-19T00:00:00.000Z')",
                &[],
            )
            .await
            .expect("seed api_key");
            let summary = serde_json::json!({
                "id": "ul-ev-1",
                "request_id": "req-ev-1",
                "created_at": "2026-12-19T00:01:00.000Z",
                "api_key_id": "k1",
                "status": 400,
                "upstream_status": 400,
                "via": "refusal-guard",
                "final_state": "refusal_guard",
            })
            .to_string();
            let attempts = serde_json::json!([
                { "request_id": "req-ev-1", "attempt_no": 1, "status": 400 }
            ])
            .to_string();
            c.execute(
                "INSERT INTO refusal_evidence_logs (request_id, summary_json, debug_json, attempts_json, created_at, updated_at)
                 VALUES ('req-ev-1', $1, '{}', $2, '2026-12-19T00:01:00.000Z', '2026-12-19T00:01:00.000Z')",
                &[&summary, &attempts],
            )
            .await
            .expect("seed refusal evidence");
        }

        let view = Arc::new(UsageLogsView::new(store, None));
        let mut fl = Filters::new();
        fl.insert("request_id".into(), Value::String("req-ev-1".into()));
        fl.insert("owner_user_id".into(), Value::String("owner-1".into()));

        for concurrency in [4usize, 16usize] {
            let mut set = tokio::task::JoinSet::new();
            for _ in 0..concurrency {
                let v = view.clone();
                let fl_i = fl.clone();
                set.spawn(async move { v.list_batch(&fl_i).await });
            }
            let mut ok_count = 0usize;
            while let Some(joined) = set.join_next().await {
                let page = joined
                    .expect("task panic")
                    .expect("list_batch must not deadlock or time out on nested pool borrow");
                assert_eq!(page.rows.len(), 1);
                assert_eq!(page.rows[0]["request_id"], "req-ev-1");
                assert_eq!(page.attempts.len(), 1);
                ok_count += 1;
            }
            assert_eq!(ok_count, concurrency);
        }

        // Wrong owner must still see 0 rows.
        let mut wrong_fl = Filters::new();
        wrong_fl.insert("request_id".into(), Value::String("req-ev-1".into()));
        wrong_fl.insert("owner_user_id".into(), Value::String("other-owner".into()));
        let wrong_page = view.list_batch(&wrong_fl).await.expect("wrong owner query");
        assert!(wrong_page.rows.is_empty());

        if let Ok(c) = admin.get().await {
            let _ = c
                .batch_execute(&format!(r#"DROP SCHEMA IF EXISTS "{schema}" CASCADE"#))
                .await;
        }
    }

    #[test]
    fn r4_p1_session_filter_learn_bounded_enforces_entries_and_bytes_without_changing_unbounded_learn()
     {
        let mut fl = Filters::new();
        fl.insert("session_id".into(), Value::String("direct-1".into()));

        // Bounded learning enforces entry cap atomically and allows idempotent re-learning.
        let mut bounded = SessionFilter::from_filters(&fl);
        assert!(bounded.learn_bounded(
            &serde_json::json!({ "user_id": "u1", "session_id": "c1", "outbound_session_id": "direct-1" }),
            2,
            1024
        ));
        assert!(bounded.learn_bounded(
            &serde_json::json!({ "user_id": "u1", "session_id": "c2", "outbound_session_id": "direct-1" }),
            2,
            1024
        ));
        assert_eq!(bounded.alias_entry_count(), 2);
        // Existing alias pair does not consume additional budget.
        assert!(bounded.learn_bounded(
            &serde_json::json!({ "user_id": "u1", "session_id": "c1", "outbound_session_id": "direct-1" }),
            2,
            1024
        ));
        // 3rd distinct alias exceeds entry cap and must NOT mutate the map.
        assert!(!bounded.learn_bounded(
            &serde_json::json!({ "user_id": "u1", "session_id": "c3", "outbound_session_id": "direct-1" }),
            2,
            1024
        ));
        assert_eq!(bounded.alias_entry_count(), 2);
        assert!(bounded.matches(&serde_json::json!({ "user_id": "u1", "session_id": "c1" })));
        assert!(!bounded.matches(&serde_json::json!({ "user_id": "u1", "session_id": "c3" })));

        // Byte cap rejects oversized alias even when entry count is far below max_entries.
        let mut byte_bounded = SessionFilter::from_filters(&fl);
        let big = "a".repeat(512);
        assert!(!byte_bounded.learn_bounded(
            &serde_json::json!({ "user_id": "u1", "session_id": big, "outbound_session_id": "direct-1" }),
            100,
            256
        ));
        assert_eq!(byte_bounded.alias_entry_count(), 0);
        assert_eq!(byte_bounded.alias_approx_bytes(), 0);

        // Unbounded `learn` (used by list API) remains unrestricted.
        let mut list_filter = SessionFilter::from_filters(&fl);
        for i in 0..20 {
            list_filter.learn(&serde_json::json!({
                "user_id": "u1",
                "session_id": format!("c-{i}"),
                "outbound_session_id": "direct-1"
            }));
        }
        assert_eq!(list_filter.alias_entry_count(), 20);
        assert!(list_filter.matches(&serde_json::json!({ "user_id": "u1", "session_id": "c-19" })));
    }

    #[test]
    fn r5_p2_rust_trim_whitespace_matches_char_is_whitespace_exhaustively() {
        for c in '\0'..=char::MAX {
            assert_eq!(
                c.is_whitespace(),
                RUST_TRIM_WHITESPACE.contains(c),
                "mismatch for U+{:04X}",
                c as u32
            );
        }
    }

    #[test]
    fn list_scan_chunk_size_adapts_first_pass_for_sql_only_default_auth_mute() {
        // Pure SQL (no Rust filtering): exact remaining count.
        assert_eq!(list_scan_chunk_size(50, 0, 0, false, true), 51);
        assert_eq!(list_scan_chunk_size(50, 20, 20, false, true), 31);
        assert_eq!(list_scan_chunk_size(50, 51, 51, false, true), 1);

        // Default auth-only mute: first pass uses small cushion, subsequent pass widens to SCAN_CHUNK.
        assert_eq!(list_scan_chunk_size(50, 0, 0, true, true), 67);
        assert_eq!(list_scan_chunk_size(100, 0, 0, true, true), 117);
        assert_eq!(list_scan_chunk_size(50, 40, 67, true, true), SCAN_CHUNK);

        // Non-SQL-exact filters (e.g. error_class or model_mismatch): full SCAN_CHUNK from pass 1.
        assert_eq!(list_scan_chunk_size(50, 0, 0, true, false), SCAN_CHUNK);
    }

    #[test]
    fn strip_1m_utf8_multibyte_does_not_panic() {
        assert_eq!(strip_1m("中文"), "中文");
        assert_eq!(strip_1m("模型[1m]"), "模型");
        assert_eq!(strip_1m("claude-opus-5-5[1M]"), "claude-opus-5-5");
    }
}
