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

// Visibility (including VM owners) and the principal of a request are different.
// Never join two users through a shared VM, even on an administrator's page.
const SESSION_SCOPE_SQL: &str = "COALESCE('u:' || NULLIF(user_id, ''), 'k:' || NULLIF(api_key_id, ''), 'v:' || NULLIF(vm_owner_user_id, ''), 'platform')";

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

#[derive(Default)]
pub struct SessionFilter {
    direct: HashSet<String>,
    clients: ScopedIds,
    outbound: ScopedIds,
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
        if self.direct.contains(out) {
            self.clients
                .entry(client.into())
                .or_default()
                .insert(session_scope(row));
        }
        if self.direct.contains(client) {
            self.outbound
                .entry(out.into())
                .or_default()
                .insert(session_scope(row));
        }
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
    let reject_codes = [
        "policy_blocked",
        "distill_blocked",
        "refusal_guard",
        "policy_judge_busy",
        "policy_review_incomplete",
        "sensitive_capture_blocked",
        "sensitive_population_blocked",
    ];
    let reject_vias = ["hard-regex", "jev", "distill-detect", "refusal-guard"];
    let reject_states = [
        "policy_blocked",
        "policy_review_incomplete",
        "distill_blocked",
        "refusal_guard",
        "refusal_similar",
        "refusal_device",
    ];
    let gate = format!(
        "(\n  {} = 'block'\n  OR COALESCE(error_code, '') IN ({})\n  OR COALESCE(via, '') IN ({})\n  OR COALESCE(final_state, '') IN ({})\n)",
        stored("kind"),
        list(&reject_codes),
        list(&reject_vias),
        list(&reject_states)
    );
    let legacy = "(COALESCE(error_code, '') = 'upstream_invalid_request'\n  AND strpos(COALESCE(error_message, ''), 'appears to violate our Usage Policy') > 0)";
    format!("({gate} OR COALESCE(error_code, '') = 'content_filter_refusal' OR {legacy})")
}

/// `ERROR_PRED` (usage-log-preds.mjs).
pub fn error_pred() -> String {
    format!(
        "(status >= 400 OR (error_code IS NOT NULL AND error_code != '' AND error_code NOT IN ({})))",
        ec::ignored_error_sql_list()
    )
}

pub fn failed_only_pred() -> String {
    format!(
        "((status IS NULL OR status < 200 OR status >= 300) OR (final_state IS NOT NULL AND final_state != '' AND final_state NOT IN ({})) OR {})",
        ec::ok_final_state_sql_list(),
        error_pred()
    )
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

/// `buildFilter(...)` result (PostgreSQL dialect): WHERE fragments + bound parameters, the optional
/// UNION split of the list query, and the per-row predicate for classes SQL cannot decide.
pub struct Built {
    pub where_: Vec<String>,
    pub params: Vec<Box<dyn ToSql + Sync + Send>>,
    or_split: Option<(&'static str, &'static str, String)>,
    error_class: Option<String>,
    blocked: Vec<String>,
    model_mismatch: bool,
}

impl Built {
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
    };
    let owner = fl
        .get("owner_user_id")
        .filter(|v| truthy(v))
        .map(|v| js_trim(&to_js_string(v)).to_string())
        .unwrap_or_default();
    if !owner.is_empty() {
        let p = b.bind(owner);
        b.where_.push(format!(
            "(user_id = {p} OR api_key_id IN (SELECT id FROM api_keys WHERE user_id = {p} AND deleted_at IS NULL) OR vm_owner_user_id = {p})"
        ));
    }
    if f(fl, "risk_events").is_some() {
        b.where_.push(risk_events_sql());
    }
    let eq = |b: &mut Built, col: &str, key: &str| {
        if let Some(v) = fl
            .get(key)
            .filter(|v| !v.is_null() && v.as_str() != Some(""))
        {
            let p = b.bind(to_js_string(v));
            b.where_.push(format!("{col} = {p}"));
        }
    };
    eq(&mut b, "user_id", "user_id");
    eq(&mut b, "api_key_id", "key_id");
    eq(&mut b, "vm_id", "vm_id");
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
    eq(&mut b, "path", "endpoint");
    eq(&mut b, "protocol", "protocol");
    eq(&mut b, "via", "via");
    eq(&mut b, "final_state", "final_state");
    if f(fl, "upstream_risk_errors").is_some() {
        b.where_
            .push("upstream_status IN (400, 401, 403, 422)".into());
    } else if f(fl, "upstream_400").is_some() {
        b.where_.push("upstream_status = 400".into());
    }
    eq(&mut b, "request_id", "request_id");
    if let Some(v) = f(fl, "account_id") {
        if split_or {
            b.or_split = Some(("account_id", "final_account_id", to_js_string(v)));
        } else {
            let p = b.bind(to_js_string(v));
            b.where_
                .push(format!("(account_id = {p} OR final_account_id = {p})"));
        }
    }
    if let Some(v) = f(fl, "model") {
        if split_or && b.or_split.is_none() {
            b.or_split = Some(("model", "requested_model", to_js_string(v)));
        } else {
            let p = b.bind(to_js_string(v));
            b.where_
                .push(format!("(model = {p} OR requested_model = {p})"));
        }
    }
    match clamp_int(fl.get("status_code"), 0, 999) {
        Some(code) => {
            let p = b.bind(code as i32);
            b.where_.push(format!("status = {p}"));
        }
        None => {
            if f(fl, "exclude_status_200").is_some() {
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
        let p = b.bind(n as i32);
        b.where_.push(format!("COALESCE(attempt_count, 0) >= {p}"));
    }
    if f(fl, "debug_only").is_some() {
        b.where_.push("log_mode = 'debug'".into());
    }
    if f(fl, "errors_only").is_some() {
        b.where_.push(error_pred());
    }
    if f(fl, "failed_only").is_some() {
        b.where_.push(failed_only_pred());
    }
    if let Some(s) = iso_or_null(fl.get("start_time")) {
        let p = b.bind(s);
        b.where_.push(format!("created_at >= {p}"));
    }
    if let Some(e) = iso_or_null(fl.get("end_time")) {
        let p = b.bind(e);
        b.where_.push(format!("created_at < {p}"));
    }
    if let Some(q) = f(fl, "q") {
        let like = format!("%{}%", utf16_prefix(&to_js_string(q), 100).to_lowercase());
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
            let mut scope = Filters::new();
            if let Some(owner) = f(fl, "owner_user_id") {
                scope.insert("owner_user_id".into(), owner.clone());
            }
            let b = build_filter(&scope, &[], false, &sessions);
            let sql = format!("SELECT user_id, api_key_id, vm_owner_user_id, session_id, outbound_session_id
                FROM usage_logs {} AND session_id IS NOT NULL AND outbound_session_id IS NOT NULL
                AND session_id <> outbound_session_id AND session_id NOT IN ('', '第三方') AND outbound_session_id NOT IN ('', '第三方')
                GROUP BY user_id, api_key_id, vm_owner_user_id, session_id, outbound_session_id
                ORDER BY MAX(created_at) DESC, session_id, outbound_session_id, user_id, api_key_id, vm_owner_user_id
                LIMIT {SCAN_CAP}", b.where_sql());
            let c = self.store.db().heavy().await?;
            for row in c.query(&sql, &b.param_refs()).await? {
                sessions.learn(&Value::Object(crate::repos::row_json(&row)));
            }
        }
        Ok(sessions)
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
            let want: i64 = if b.filters_in_rust() {
                SCAN_CHUNK
            } else {
                (limit + 1 - matches.len()) as i64
            };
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

    #[tokio::test]
    async fn p0_usage_logs_view_refusal_evidence_and_owner_reuse_connection_under_pool_cap_4() {
        let Some(base_url) = ["VM2API_TEST_PG_URL", "TEST_PG_URL"].iter().find_map(|k| {
            std::env::var(k)
                .ok()
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        }) else {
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
}
