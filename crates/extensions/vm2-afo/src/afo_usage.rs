//! `GET /api/panel/afo/usage`: 1:1 port of `queryAfoUsage` (`legacy/node/src/lib/afo/usage-query.mjs`)
//! and its route (`legacy/node/src/lib/afo/integration-ext.mjs` `handleAfoPanelRoute`).
//!
//! The aggregation is a pure function over an [`UsageSource`] (the four indexed `usage_logs`
//! statements) so it is testable without PostgreSQL; [`PgUsageSource`] runs the same SQL as Node.
//! Inputs mirror Node exactly: slot records (`listVms`), Gemini environments (`listGeminiEnvs`,
//! the AFO mock store when `gemini_mock` is on), API endpoints (`apiEndpointStore.listRaw`),
//! supplier tags (`afo_supplier_tags`, kinds `vm` / `gemini` / `endpoint`) and AFO key meta
//! (`afo_key_meta_archive` first, then `afo_key_meta`, as `getAllMap({ includeArchived: true })`).

use crate::list::{service, unavailable};
use async_trait::async_trait;
use axum::Extension;
use axum::extract::State;
use axum::response::Response;
use http::StatusCode;
use indexmap::{IndexMap, IndexSet};
use serde_json::{Map, Value, json};
use vm2_panel::handlers::RequestMeta;
use vm2_panel::handlers::slots::js::{string, trim, truthy};
use vm2_panel::handlers::slots::ops::SlotOpsRuntime;
use vm2_panel::response::json;
use vm2_panel::state::PanelState;

const MAX_HOURS: f64 = 720.0;
const DEFAULT_HOURS: f64 = 24.0;
const MAX_LOGS_LIMIT: f64 = 100.0;
const DEFAULT_LOGS_LIMIT: f64 = 20.0;
const HOUR_MS: f64 = 3_600_000.0;

pub const AFO_KEY_META_KEY: &str = "afo_key_meta";
pub const AFO_KEY_META_ARCHIVE_KEY: &str = "afo_key_meta_archive";
pub const AFO_MOCK_GEMINI_ENVS_KEY: &str = "afo_mock_gemini_envs";

// ------------------------------------------------------------------------------------------ JS

/// `Math.round(x)` (ties toward +Infinity).
fn math_round(x: f64) -> f64 {
    vm2_panel::handlers::jsval::math_round(x)
}

/// `Math.round(x * 1e6) / 1e6`.
fn round6(x: f64) -> f64 {
    math_round(x * 1e6) / 1e6
}

/// A JS number as JSON (integers without a fraction, like `JSON.stringify`).
fn num(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9.0e15 {
        json!(n as i64)
    } else {
        serde_json::Number::from_f64(n).map_or(Value::Null, Value::Number)
    }
}

/// `clampInt(raw, min, max, fallback)`.
fn clamp_int(raw: Option<&str>, min: f64, max: f64, fallback: f64) -> f64 {
    let Some(raw) = raw.filter(|s| !s.is_empty()) else {
        return fallback;
    };
    let n = vm2_panel::config::js_number(raw);
    if !n.is_finite() {
        return fallback;
    }
    n.trunc().max(min).min(max)
}

/// `normalizeOwnerId(id)` = `String(id || '').trim() || null`.
fn owner_id(v: Option<&Value>) -> Option<String> {
    if !truthy(v) {
        return None;
    }
    let s = trim(&string(v)).to_owned();
    (!s.is_empty()).then_some(s)
}

fn owner_str(v: Option<&str>) -> Option<String> {
    owner_id(v.map(|s| Value::String(s.to_owned())).as_ref())
}

/// `parseCsv(raw)`: split on `,`, trim, drop empties, dedupe keeping first occurrence.
fn parse_csv(raw: Option<&str>) -> Vec<String> {
    let Some(raw) = raw.filter(|s| !s.is_empty()) else {
        return Vec::new();
    };
    let mut out: IndexSet<String> = IndexSet::new();
    for part in raw.split(',') {
        let t = trim(part);
        if !t.is_empty() {
            out.insert(t.to_owned());
        }
    }
    out.into_iter().collect()
}

/// `Object.fromEntries(new URL(req.url).searchParams.entries())`: the last value of a repeated
/// name wins.
pub fn parse_query(search: &str) -> IndexMap<String, String> {
    let q = search.strip_prefix('?').unwrap_or(search);
    let mut out = IndexMap::new();
    for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
        out.insert(k.into_owned(), v.into_owned());
    }
    out
}

// ------------------------------------------------------------------------------------ key meta

/// key-meta.mjs `cleanStr(value, maxLen)`; `Err` = not a string or number (`undefined`).
fn clean_str(v: Option<&Value>, max: usize) -> Result<Option<String>, ()> {
    let s = match v {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(s)) => s.clone(),
        Some(n @ Value::Number(_)) => string(Some(n)),
        Some(_) => return Err(()),
    };
    let stripped: String = s
        .chars()
        .filter(|c| !matches!(*c as u32, 0..=0x1f | 0x7f))
        .collect();
    let t = trim(&stripped);
    if t.is_empty() {
        return Ok(None);
    }
    Ok(Some(
        vm2_panel::jscompat_local::js_slice_utf16(t, max).to_owned(),
    ))
}

/// `raw.a ?? raw.b`.
fn nn<'v>(o: &'v Map<String, Value>, a: &str, b: &str) -> Option<&'v Value> {
    match o.get(a) {
        None | Some(Value::Null) => o.get(b),
        v => v,
    }
}

/// The fields `queryAfoUsage` reads from `sanitizeStoredMeta(raw)`.
#[derive(Clone, Debug, PartialEq)]
pub struct KeyMeta {
    pub role: String,
    pub afo_user_id: Option<String>,
    pub exclude_from_consumption: bool,
}

/// `sanitizeStoredMeta(raw)` (only role / afo_user_id / exclude_from_consumption matter here).
pub fn sanitize_stored_meta(raw: &Value) -> Option<KeyMeta> {
    let o = raw.as_object()?;
    let role = clean_str(nn(o, "role", "afo_key_role"), 32)
        .ok()
        .flatten()?
        .to_lowercase();
    if role != "supplier_self" && role != "buyer" {
        return None;
    }
    // `cleanStr` may yield `undefined` for a non-text value; `afo_user_id ?? null` makes it null.
    let afo_user_id = clean_str(nn(o, "afo_user_id", "user_id"), 128)
        .ok()
        .flatten();
    let exclude = match o.get("exclude_from_consumption") {
        Some(Value::Bool(b)) => *b,
        _ => role == "supplier_self",
    };
    Some(KeyMeta {
        role,
        afo_user_id,
        exclude_from_consumption: exclude,
    })
}

/// `afoKeyMetaStore.getAllMap({ includeArchived: true })`: archive entries first, then active
/// ones (an active entry replaces an archived one in place, as `Map.set` does).
pub fn key_meta_map(archive: Option<&Value>, active: Option<&Value>) -> IndexMap<String, KeyMeta> {
    let mut out = IndexMap::new();
    for src in [archive, active] {
        if let Some(Value::Object(m)) = src {
            for (k, raw) in m {
                if let Some(meta) = sanitize_stored_meta(raw) {
                    out.insert(k.clone(), meta);
                }
            }
        }
    }
    out
}

// ------------------------------------------------------------------------------------- buckets

#[derive(Clone, Debug, Default)]
struct Bucket {
    requests: f64,
    success_requests: f64,
    error_requests: f64,
    input_tokens: f64,
    output_tokens: f64,
    cache_read_tokens: f64,
    cache_creation_tokens: f64,
    total_tokens: f64,
    cost_usd: f64,
    actual_cost_usd: f64,
    duration_ms_sum: f64,
    avg_duration_ms: f64,
    last_used_at: Option<String>,
}

/// One aggregated `usage_logs` group (the columns of `stmtByVm` / `stmtByKey`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AggRow {
    pub api_key_id: String,
    pub bucket_ts: Option<String>,
    pub requests: f64,
    pub error_requests: f64,
    pub input_tokens: f64,
    pub output_tokens: f64,
    pub cache_read_tokens: f64,
    pub cache_creation_tokens: f64,
    pub total_cost: f64,
    pub actual_cost: f64,
    pub duration_ms_sum: f64,
    pub last_used_at: Option<String>,
}

impl AggRow {
    fn tokens(&self) -> f64 {
        self.input_tokens + self.output_tokens + self.cache_read_tokens + self.cache_creation_tokens
    }
}

impl Bucket {
    /// `mergeRowIntoBucket(bucket, row)`.
    fn merge(&mut self, row: &AggRow) {
        let reqs = row.requests;
        let errs = row.error_requests;
        self.requests += reqs;
        self.error_requests += errs;
        self.success_requests += (reqs - errs).max(0.0);
        self.input_tokens += row.input_tokens;
        self.output_tokens += row.output_tokens;
        self.cache_read_tokens += row.cache_read_tokens;
        self.cache_creation_tokens += row.cache_creation_tokens;
        self.total_tokens = self.input_tokens
            + self.output_tokens
            + self.cache_read_tokens
            + self.cache_creation_tokens;
        self.cost_usd = round6(self.cost_usd + row.total_cost);
        self.actual_cost_usd = round6(self.actual_cost_usd + row.actual_cost);
        self.duration_ms_sum += row.duration_ms_sum;
        self.avg_duration_ms = if self.requests > 0.0 {
            math_round(self.duration_ms_sum / self.requests)
        } else {
            0.0
        };
        if let Some(lu) = row.last_used_at.as_deref().filter(|s| !s.is_empty()) {
            if self.last_used_at.as_deref().is_none_or(|cur| lu > cur) {
                self.last_used_at = Some(lu.to_owned());
            }
        }
    }

    /// `finalizeBucket(bucket)` fields, in `emptyBucket()` order, into `out`.
    fn write_into(&self, out: &mut Map<String, Value>) {
        out.insert("requests".into(), num(self.requests));
        out.insert("success_requests".into(), num(self.success_requests));
        out.insert("error_requests".into(), num(self.error_requests));
        out.insert("input_tokens".into(), num(self.input_tokens));
        out.insert("output_tokens".into(), num(self.output_tokens));
        out.insert("cache_read_tokens".into(), num(self.cache_read_tokens));
        out.insert(
            "cache_creation_tokens".into(),
            num(self.cache_creation_tokens),
        );
        out.insert("total_tokens".into(), num(self.total_tokens));
        out.insert("cost_usd".into(), num(self.cost_usd));
        out.insert("actual_cost_usd".into(), num(self.actual_cost_usd));
        out.insert("avg_duration_ms".into(), num(self.avg_duration_ms));
        out.insert(
            "last_used_at".into(),
            self.last_used_at.clone().map_or(Value::Null, Value::String),
        );
    }

    fn finalize(&self) -> Value {
        let mut m = Map::new();
        self.write_into(&mut m);
        Value::Object(m)
    }
}

#[derive(Clone, Debug, Default)]
struct Split {
    billable: Bucket,
    self_use: Bucket,
    total: Bucket,
}

impl Split {
    fn merge(&mut self, self_use: bool, row: &AggRow) {
        if self_use {
            self.self_use.merge(row);
        } else {
            self.billable.merge(row);
        }
        self.total.merge(row);
    }
}

#[derive(Clone, Debug, Default)]
struct SeriesPoint {
    billable_requests: f64,
    self_use_requests: f64,
    error_requests: f64,
    billable_error_requests: f64,
    self_use_error_requests: f64,
    billable_tokens: f64,
    self_use_tokens: f64,
    billable_cost_usd: f64,
    self_use_cost_usd: f64,
}

impl SeriesPoint {
    fn merge(&mut self, self_use: bool, row: &AggRow) {
        let (reqs, errs, toks, cost) = (
            row.requests,
            row.error_requests,
            row.tokens(),
            row.total_cost,
        );
        self.error_requests += errs;
        if self_use {
            self.self_use_requests += reqs;
            self.self_use_error_requests += errs;
            self.self_use_tokens += toks;
            self.self_use_cost_usd = round6(self.self_use_cost_usd + cost);
        } else {
            self.billable_requests += reqs;
            self.billable_error_requests += errs;
            self.billable_tokens += toks;
            self.billable_cost_usd = round6(self.billable_cost_usd + cost);
        }
    }
}

// ------------------------------------------------------------------------------------ resources

#[derive(Clone, Debug)]
struct ResourceInfo {
    resource_id: String,
    kind: &'static str,
    platform: &'static str,
    name: Value,
    owner_user_id: Option<String>,
    supplier_id: Option<String>,
    supplier_name: Option<String>,
}

fn vm_platform(vm: &Value) -> &'static str {
    let is_codex = |s: &str| {
        matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "openai" | "codex" | "codex_vm" | "openai_oauth" | "gpt" | "chatgpt"
        )
    };
    for key in ["platform", "family", "kind", "credential_kind", "node_type"] {
        if let Some(s) = vm.get(key).and_then(Value::as_str) {
            if is_codex(s) {
                return "openai";
            }
        }
    }
    if vm.get("codex_kernel") == Some(&Value::Bool(true))
        || (vm.get("codex").is_some_and(Value::is_object)
            && !vm.get("claude").is_some_and(Value::is_object))
    {
        return "openai";
    }
    "anthropic"
}

/// One raw `usage_logs` row of the recent-logs statements.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LogRow {
    pub request_id: Option<String>,
    pub created_at: Option<String>,
    pub vm_id: Option<String>,
    pub api_key_id: Option<String>,
    pub vm_owner_user_id: Option<String>,
    pub model: Option<String>,
    pub protocol: Option<String>,
    pub status: Option<f64>,
    pub duration_ms: Option<f64>,
    pub input_tokens: f64,
    pub output_tokens: f64,
    pub cache_read_tokens: f64,
    pub cache_creation_tokens: f64,
    pub total_cost: f64,
    pub actual_cost: f64,
    pub error_code: Option<String>,
}

/// The four indexed `usage_logs` statements of `queryAfoUsage`.
#[async_trait]
pub trait UsageSource: Send + Sync {
    /// `stmtByVm.all(vmId, sinceIso)`.
    async fn by_vm(&self, vm_id: &str, since: &str, prefix_len: i32)
    -> Result<Vec<AggRow>, String>;
    /// `stmtByKey.all(keyId, sinceIso)` (`api_key_id` of the rows is unused).
    async fn by_key(
        &self,
        key_id: &str,
        since: &str,
        prefix_len: i32,
    ) -> Result<Vec<AggRow>, String>;
    /// `stmtLogsVm.all(vmId, sinceIso, limit)`.
    async fn logs_by_vm(&self, vm_id: &str, since: &str, limit: i64)
    -> Result<Vec<LogRow>, String>;
    /// `stmtLogsKey.all(keyId, sinceIso, limit)`.
    async fn logs_by_key(
        &self,
        key_id: &str,
        since: &str,
        limit: i64,
    ) -> Result<Vec<LogRow>, String>;
}

/// Everything `queryAfoUsage` reads besides `usage_logs`.
pub struct UsageInputs<'a> {
    pub now_ms: f64,
    pub query: &'a IndexMap<String, String>,
    pub vms: &'a [Value],
    pub gemini_envs: &'a [Value],
    pub api_endpoints: &'a [Value],
    pub vm_tags: &'a [(String, Value)],
    pub gemini_tags: &'a [(String, Value)],
    pub endpoint_tags: &'a [(String, Value)],
    pub key_meta: &'a IndexMap<String, KeyMeta>,
}

fn tag_of<'t>(tags: &'t [(String, Value)], id: &str) -> Option<&'t Value> {
    // `Map` built from `Object.entries`: a later duplicate key cannot occur in a JSON object.
    tags.iter().find(|(k, _)| k == id).map(|(_, v)| v)
}

fn tag_str(tag: Option<&Value>, k: &str) -> Option<String> {
    tag.and_then(|t| t.get(k))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn opt_str(v: Option<String>) -> Value {
    v.map_or(Value::Null, Value::String)
}

/// `resolveSinceIso(query)` → `(sinceIso, hours)`.
fn resolve_since(query: &IndexMap<String, String>, now_ms: f64) -> (String, f64) {
    let iso = |ms: f64| vm2_jscompat::time::iso_millis(ms).unwrap_or_default();
    let raw_since = query.get("since").map(|s| trim(s)).unwrap_or("");
    if !raw_since.is_empty() {
        if let Some(parsed) =
            vm2_panel::handlers::slots::js::date_parse(raw_since).filter(|p| p.is_finite())
        {
            let min_ts = now_ms - MAX_HOURS * HOUR_MS;
            let eff = parsed.max(min_ts);
            let hours = ((now_ms - eff) / HOUR_MS).ceil().clamp(1.0, MAX_HOURS);
            return (iso(eff), hours);
        }
    }
    let hours = clamp_int(
        query.get("hours").map(String::as_str),
        1.0,
        MAX_HOURS,
        DEFAULT_HOURS,
    );
    (iso(now_ms - hours * HOUR_MS), hours)
}

/// `queryAfoUsage({ db, ..., query })`.
pub async fn query_afo_usage(
    src: Option<&dyn UsageSource>,
    inp: &UsageInputs<'_>,
) -> Result<Value, String> {
    let q = inp.query;
    let (since_iso, hours) = resolve_since(q, inp.now_ms);
    let bucket_day = q
        .get("bucket")
        .is_some_and(|b| trim(b).to_lowercase() == "day")
        || hours > 72.0;
    let bucket_kind = if bucket_day { "day" } else { "hour" };
    let prefix_len: i32 = if bucket_day { 10 } else { 13 };
    let qs = |k: &str| q.get(k).map(String::as_str);
    let filter_owner = owner_str(qs("owner_user_id"));
    let filter_supplier = owner_str(qs("supplier_id"));
    let filter_afo_user = owner_str(qs("afo_user_id"));
    // `query.vm_id || query.resource_id`
    let vm_raw = qs("vm_id").filter(|s| !s.is_empty()).or(qs("resource_id"));
    let filter_vm_ids = parse_csv(vm_raw);
    let filter_key_ids = parse_csv(qs("api_key_id"));
    let include_logs = qs("include_logs").is_some_and(|s| matches!(trim(s), "1" | "true"));
    let logs_limit = clamp_int(qs("limit"), 1.0, MAX_LOGS_LIMIT, DEFAULT_LOGS_LIMIT);

    let key_meta = inp.key_meta;
    let self_use_ids: IndexSet<&str> = key_meta
        .iter()
        .filter(|(_, m)| m.exclude_from_consumption)
        .map(|(k, _)| k.as_str())
        .collect();

    // Authoritative AFO resource map (VMs + Gemini envs + endpoints).
    let mut resource_info: IndexMap<String, ResourceInfo> = IndexMap::new();
    let add = |id: String,
               kind: &'static str,
               platform: &'static str,
               name: Option<&Value>,
               owner_raw: Option<&Value>,
               tag: Option<&Value>,
               resource_info: &mut IndexMap<String, ResourceInfo>| {
        let owner = owner_id(owner_raw);
        let supplier_id = tag_str(tag, "supplier_id").or_else(|| owner.clone());
        if tag.is_none() && owner.is_none() {
            return;
        }
        let in_filter = filter_vm_ids.contains(&id);
        if let Some(t) = tag {
            if t.get("external_source").and_then(Value::as_str) != Some("afo") && !in_filter {
                return;
            }
        }
        if tag.is_none() && !in_filter && (filter_owner.is_none() || owner != filter_owner) {
            return;
        }
        let name = match name {
            Some(v) if truthy(Some(v)) => v.clone(),
            _ => Value::String(id.clone()),
        };
        resource_info.insert(
            id.clone(),
            ResourceInfo {
                resource_id: id,
                kind,
                platform,
                name,
                owner_user_id: owner,
                supplier_id,
                supplier_name: tag_str(tag, "supplier_name"),
            },
        );
    };
    for vm in inp.vms {
        let Some(id) = vm.get("id").filter(|v| truthy(Some(v))) else {
            continue;
        };
        let id = string(Some(id));
        let tag = tag_of(inp.vm_tags, &id);
        add(
            id,
            "vm",
            vm_platform(vm),
            vm.get("name"),
            vm.get("owner_user_id"),
            tag,
            &mut resource_info,
        );
    }
    for env in inp.gemini_envs {
        // `String(env?.id ?? env?.env_id ?? '').trim()`
        let raw = match env.get("id") {
            None | Some(Value::Null) => env.get("env_id"),
            v => v,
        };
        let id = match raw {
            None | Some(Value::Null) => String::new(),
            v => trim(&string(v)).to_owned(),
        };
        if id.is_empty() {
            continue;
        }
        let tag = tag_of(inp.gemini_tags, &id);
        add(
            id,
            "gemini",
            "google",
            env.get("name"),
            env.get("owner_user_id"),
            tag,
            &mut resource_info,
        );
    }
    for ep in inp.api_endpoints {
        let Some(id) = ep.get("id").filter(|v| truthy(Some(v))) else {
            continue;
        };
        let id = string(Some(id));
        let tag = tag_of(inp.endpoint_tags, &id);
        add(
            id,
            "endpoint",
            "api",
            ep.get("name"),
            ep.get("owner_user_id"),
            tag,
            &mut resource_info,
        );
    }

    let has_resource_filter =
        !filter_vm_ids.is_empty() || filter_owner.is_some() || filter_supplier.is_some();
    let has_key_filter = !filter_key_ids.is_empty() || filter_afo_user.is_some();
    let mut target_resource_ids: Vec<String> = Vec::new();
    if !filter_vm_ids.is_empty() {
        target_resource_ids = filter_vm_ids.clone();
    } else if !has_key_filter || filter_owner.is_some() || filter_supplier.is_some() {
        for (rid, info) in &resource_info {
            if filter_owner.is_some() && info.owner_user_id != filter_owner {
                continue;
            }
            if filter_supplier.is_some() && info.supplier_id != filter_supplier {
                continue;
            }
            target_resource_ids.push(rid.clone());
        }
    }

    let mut target_key_ids: Vec<String> = Vec::new();
    if !filter_key_ids.is_empty() {
        target_key_ids = filter_key_ids.clone();
    } else if let Some(u) = &filter_afo_user {
        for (k, m) in key_meta {
            if m.afo_user_id.as_ref() == Some(u) {
                target_key_ids.push(k.clone());
            }
        }
    } else if let Some(scope) = filter_owner.as_ref().or(filter_supplier.as_ref()) {
        for (k, m) in key_meta {
            if m.afo_user_id.as_ref() == Some(scope) {
                target_key_ids.push(k.clone());
            }
        }
    } else if !filter_vm_ids.is_empty() {
        // Resource-only query: keys of the owners / suppliers behind the requested resources.
        let mut allowed: IndexSet<String> = IndexSet::new();
        for rid in &filter_vm_ids {
            if let Some(info) = resource_info.get(rid) {
                if let Some(o) = &info.owner_user_id {
                    allowed.insert(o.clone());
                }
                if let Some(s) = &info.supplier_id {
                    allowed.insert(s.clone());
                }
            }
        }
        if !allowed.is_empty() {
            for (k, m) in key_meta {
                if m.afo_user_id.as_ref().is_some_and(|u| allowed.contains(u)) {
                    target_key_ids.push(k.clone());
                }
            }
        }
    } else {
        target_key_ids = key_meta.keys().cloned().collect();
    }
    let target_key_set: IndexSet<&str> = target_key_ids.iter().map(String::as_str).collect();

    let db_vm_ids = |rid: &str| -> Vec<String> {
        let gem = resource_info.get(rid).is_some_and(|i| i.kind == "gemini");
        if gem && !rid.starts_with("gemini:") {
            vec![rid.to_owned(), format!("gemini:{rid}")]
        } else {
            vec![rid.to_owned()]
        }
    };
    let mut target_db_vm_ids: IndexSet<String> = IndexSet::new();
    for rid in &target_resource_ids {
        target_db_vm_ids.extend(db_vm_ids(rid));
    }

    let mut summary = Split::default();
    let mut by_resource: IndexMap<String, (ResourceInfo, Split)> = IndexMap::new();
    let mut by_supplier: IndexMap<String, (Option<String>, Split)> = IndexMap::new();
    let mut by_key: IndexMap<String, Bucket> = IndexMap::new();
    let mut series: IndexMap<String, SeriesPoint> = IndexMap::new();
    let mut recent_logs: Vec<Value> = Vec::new();

    let head = |summary: &Split| -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("window_hours".into(), num(hours));
        m.insert("since".into(), Value::String(since_iso.clone()));
        m.insert("bucket".into(), Value::String(bucket_kind.into()));
        m.insert(
            "summary".into(),
            json!({
                "billable": summary.billable.finalize(),
                "self_use": summary.self_use.finalize(),
                "total": summary.total.finalize(),
            }),
        );
        m
    };

    let Some(src) = src else {
        let mut m = head(&summary);
        for k in [
            "by_resource",
            "by_supplier",
            "by_key",
            "series",
            "recent_logs",
        ] {
            m.insert(k.into(), json!([]));
        }
        return Ok(Value::Object(m));
    };

    let series_key = |ts: &str| -> String {
        if bucket_day {
            format!("{ts}T00:00:00Z")
        } else {
            format!("{ts}:00:00Z")
        }
    };
    let ensure_key = |by_key: &mut IndexMap<String, Bucket>, key_id: &str| {
        by_key.entry(key_id.to_owned()).or_default();
    };

    // 1. Per-resource indexed aggregation.
    for rid in &target_resource_ids {
        if !by_resource.contains_key(rid) {
            let info = resource_info.get(rid).cloned().unwrap_or(ResourceInfo {
                resource_id: rid.clone(),
                kind: "vm",
                platform: "",
                name: Value::String(rid.clone()),
                owner_user_id: None,
                supplier_id: None,
                supplier_name: None,
            });
            by_resource.insert(rid.clone(), (info, Split::default()));
        }
        let (sup_id, sup_name) = {
            let info = &by_resource[rid].0;
            (info.supplier_id.clone(), info.supplier_name.clone())
        };
        if let Some(sid) = &sup_id {
            match by_supplier.get_mut(sid) {
                None => {
                    by_supplier.insert(sid.clone(), (sup_name.clone(), Split::default()));
                }
                Some(entry) => {
                    if entry.0.is_none() && sup_name.is_some() {
                        entry.0 = sup_name.clone();
                    }
                }
            }
        }
        for db_id in db_vm_ids(rid) {
            for row in src.by_vm(&db_id, &since_iso, prefix_len).await? {
                let key_id = row.api_key_id.as_str();
                if has_key_filter && !target_key_set.contains(key_id) {
                    continue;
                }
                let self_use = !key_id.is_empty() && self_use_ids.contains(key_id);
                summary.merge(self_use, &row);
                by_resource[rid].1.merge(self_use, &row);
                if let Some(sid) = &sup_id {
                    by_supplier[sid].1.merge(self_use, &row);
                }
                if has_resource_filter && has_key_filter && !key_id.is_empty() {
                    ensure_key(&mut by_key, key_id);
                    by_key[key_id].merge(&row);
                }
                if let Some(ts) = row.bucket_ts.as_deref().filter(|s| !s.is_empty()) {
                    series
                        .entry(series_key(ts))
                        .or_default()
                        .merge(self_use, &row);
                }
            }
        }
    }

    // 2. Per-key indexed aggregation.
    let key_series_needed =
        !has_resource_filter && target_resource_ids.is_empty() && !target_key_ids.is_empty();
    if !target_key_ids.is_empty() && !(has_resource_filter && has_key_filter) {
        for key_id in &target_key_ids {
            let self_use = key_meta
                .get(key_id)
                .is_some_and(|m| m.exclude_from_consumption);
            ensure_key(&mut by_key, key_id);
            for row in src.by_key(key_id, &since_iso, prefix_len).await? {
                by_key[key_id.as_str()].merge(&row);
                if key_series_needed {
                    summary.merge(self_use, &row);
                    if let Some(ts) = row.bucket_ts.as_deref().filter(|s| !s.is_empty()) {
                        series
                            .entry(series_key(ts))
                            .or_default()
                            .merge(self_use, &row);
                    }
                }
            }
        }
    }

    // 3. Optional recent sanitized logs.
    if include_logs {
        let limit = logs_limit as i64;
        let mut collected: IndexMap<String, LogRow> = IndexMap::new();
        let log_key = |r: &LogRow| -> String {
            match r.request_id.as_deref().filter(|s| !s.is_empty()) {
                Some(id) => id.to_owned(),
                None => format!(
                    "{}:{}:{}",
                    r.created_at.as_deref().unwrap_or("null"),
                    r.vm_id.as_deref().unwrap_or("null"),
                    r.api_key_id.as_deref().unwrap_or("null")
                ),
            }
        };
        if !target_resource_ids.is_empty() && !has_key_filter {
            for rid in &target_resource_ids {
                for db_id in db_vm_ids(rid) {
                    for r in src.logs_by_vm(&db_id, &since_iso, limit).await? {
                        collected.insert(log_key(&r), r);
                    }
                }
            }
        } else if !target_key_ids.is_empty()
            && (!has_resource_filter || !target_resource_ids.is_empty())
        {
            let fetch = if has_resource_filter {
                500.min(limit * 5)
            } else {
                limit
            };
            for key_id in &target_key_ids {
                for r in src.logs_by_key(key_id, &since_iso, fetch).await? {
                    if has_resource_filter
                        && !target_db_vm_ids.contains(r.vm_id.as_deref().unwrap_or(""))
                    {
                        continue;
                    }
                    collected.insert(log_key(&r), r);
                }
            }
        }
        let mut rows: Vec<LogRow> = collected.into_values().collect();
        // `String(b.created_at || '').localeCompare(String(a.created_at || ''))`, stable.
        rows.sort_by(|a, b| {
            let ka = a.created_at.as_deref().unwrap_or("");
            let kb = b.created_at.as_deref().unwrap_or("");
            kb.cmp(ka)
        });
        rows.truncate(logs_limit as usize);
        recent_logs = rows
            .iter()
            .map(|r| log_view(r, key_meta, &resource_info))
            .collect();
    }

    let mut m = head(&summary);
    m.insert(
        "by_resource".into(),
        Value::Array(
            by_resource
                .values()
                .map(|(info, split)| {
                    json!({
                        "resource_id": info.resource_id,
                        "kind": info.kind,
                        "platform": info.platform,
                        "name": info.name,
                        "owner_user_id": opt_str(info.owner_user_id.clone()),
                        "supplier_id": opt_str(info.supplier_id.clone()),
                        "supplier_name": opt_str(info.supplier_name.clone()),
                        "billable": split.billable.finalize(),
                        "self_use": split.self_use.finalize(),
                        "total": split.total.finalize(),
                    })
                })
                .collect(),
        ),
    );
    m.insert(
        "by_supplier".into(),
        Value::Array(
            by_supplier
                .iter()
                .map(|(sid, (name, split))| {
                    json!({
                        "supplier_id": sid,
                        "supplier_name": opt_str(name.clone()),
                        "billable": split.billable.finalize(),
                        "self_use": split.self_use.finalize(),
                        "total": split.total.finalize(),
                    })
                })
                .collect(),
        ),
    );
    m.insert(
        "by_key".into(),
        Value::Array(
            by_key
                .iter()
                .map(|(key_id, bucket)| {
                    let meta = key_meta.get(key_id);
                    let mut o = Map::new();
                    o.insert("api_key_id".into(), Value::String(key_id.clone()));
                    o.insert(
                        "afo_user_id".into(),
                        opt_str(meta.and_then(|m| m.afo_user_id.clone())),
                    );
                    o.insert("afo_key_role".into(), opt_str(meta.map(|m| m.role.clone())));
                    o.insert(
                        "exclude_from_consumption".into(),
                        Value::Bool(meta.is_some_and(|m| m.exclude_from_consumption)),
                    );
                    bucket.write_into(&mut o);
                    Value::Object(o)
                })
                .collect(),
        ),
    );
    let mut points: Vec<(&String, &SeriesPoint)> = series.iter().collect();
    // `a.ts.localeCompare(b.ts)` over ISO timestamps (digits and fixed punctuation only).
    points.sort_by(|a, b| a.0.cmp(b.0));
    m.insert(
        "series".into(),
        Value::Array(
            points
                .into_iter()
                .map(|(ts, p)| {
                    json!({
                        "ts": ts,
                        "billable_requests": num(p.billable_requests),
                        "self_use_requests": num(p.self_use_requests),
                        "error_requests": num(p.error_requests),
                        "billable_error_requests": num(p.billable_error_requests),
                        "self_use_error_requests": num(p.self_use_error_requests),
                        "billable_tokens": num(p.billable_tokens),
                        "self_use_tokens": num(p.self_use_tokens),
                        "billable_cost_usd": num(p.billable_cost_usd),
                        "self_use_cost_usd": num(p.self_use_cost_usd),
                    })
                })
                .collect(),
        ),
    );
    m.insert("recent_logs".into(), Value::Array(recent_logs));
    Ok(Value::Object(m))
}

/// One `recentLogs` entry.
fn log_view(
    r: &LogRow,
    key_meta: &IndexMap<String, KeyMeta>,
    resource_info: &IndexMap<String, ResourceInfo>,
) -> Value {
    let nz = |s: &Option<String>| s.clone().filter(|v| !v.is_empty());
    let key_id = nz(&r.api_key_id);
    let meta = key_id.as_ref().and_then(|k| key_meta.get(k));
    let raw_vm = nz(&r.vm_id);
    let norm_vm = raw_vm
        .as_ref()
        .map(|v| v.strip_prefix("gemini:").unwrap_or(v).to_owned());
    let info = raw_vm
        .as_ref()
        .and_then(|v| resource_info.get(v))
        .or_else(|| {
            norm_vm
                .as_ref()
                .filter(|v| !v.is_empty())
                .and_then(|v| resource_info.get(v))
        });
    let kind = match info {
        Some(i) => i.kind,
        None if raw_vm.as_deref().is_some_and(|v| v.starts_with("gemini:")) => "gemini",
        None => "vm",
    };
    let f = |v: f64| num(if v.is_nan() { 0.0 } else { v });
    let tokens = r.input_tokens + r.output_tokens + r.cache_read_tokens + r.cache_creation_tokens;
    json!({
        "request_id": opt_str(nz(&r.request_id)),
        "created_at": opt_str(nz(&r.created_at)),
        "vm_id": opt_str(info.map(|i| i.resource_id.clone()).or(raw_vm.clone())),
        "resource_kind": kind,
        "supplier_id": opt_str(info.and_then(|i| i.supplier_id.clone()).or_else(|| nz(&r.vm_owner_user_id))),
        "supplier_name": opt_str(info.and_then(|i| i.supplier_name.clone())),
        "api_key_id": opt_str(key_id.clone()),
        "afo_user_id": opt_str(meta.and_then(|m| m.afo_user_id.clone())),
        "afo_key_role": opt_str(meta.map(|m| m.role.clone())),
        "is_self_use": meta.is_some_and(|m| m.exclude_from_consumption),
        "model": opt_str(nz(&r.model)),
        "protocol": opt_str(nz(&r.protocol)),
        "status": f(r.status.unwrap_or(0.0)),
        "duration_ms": f(r.duration_ms.unwrap_or(0.0)),
        "input_tokens": num(r.input_tokens),
        "output_tokens": num(r.output_tokens),
        "cache_read_tokens": num(r.cache_read_tokens),
        "cache_creation_tokens": num(r.cache_creation_tokens),
        "total_tokens": num(tokens),
        "cost_usd": num(round6(r.total_cost)),
        "actual_cost_usd": num(round6(r.actual_cost)),
        "error_code": opt_str(nz(&r.error_code)),
    })
}

// ------------------------------------------------------------------------------------- PG source

/// The Node statements on PostgreSQL. Aggregates are cast to `float8` so they read as JS numbers.
pub struct PgUsageSource {
    pub store: vm2_store::Store,
}

const AGG_COLS: &str = "COUNT(*)::float8 AS requests,
        SUM(CASE WHEN status >= 400 OR status = 0 THEN 1 ELSE 0 END)::float8 AS error_requests,
        SUM(COALESCE(input_tokens, 0))::float8 AS input_tokens,
        SUM(COALESCE(output_tokens, 0))::float8 AS output_tokens,
        SUM(COALESCE(cache_read_tokens, 0))::float8 AS cache_read_tokens,
        SUM(COALESCE(cache_creation_tokens, 0))::float8 AS cache_creation_tokens,
        SUM(COALESCE(total_cost, 0))::float8 AS total_cost,
        SUM(COALESCE(actual_cost, 0))::float8 AS actual_cost,
        SUM(COALESCE(duration_ms, 0))::float8 AS duration_ms_sum,
        MAX(created_at) AS last_used_at";

const LOG_COLS: &str = "request_id, created_at, vm_id, api_key_id, vm_owner_user_id,
        model, protocol, status::float8 AS status, duration_ms::float8 AS duration_ms,
        COALESCE(input_tokens, 0)::float8 AS input_tokens,
        COALESCE(output_tokens, 0)::float8 AS output_tokens,
        COALESCE(cache_read_tokens, 0)::float8 AS cache_read_tokens,
        COALESCE(cache_creation_tokens, 0)::float8 AS cache_creation_tokens,
        COALESCE(total_cost, 0)::float8 AS total_cost,
        COALESCE(actual_cost, 0)::float8 AS actual_cost,
        error_code";

fn f8(row: &tokio_postgres::Row, k: &str) -> f64 {
    row.try_get::<_, Option<f64>>(k)
        .ok()
        .flatten()
        .unwrap_or(0.0)
}

fn s(row: &tokio_postgres::Row, k: &str) -> Option<String> {
    row.try_get::<_, Option<String>>(k).ok().flatten()
}

fn agg_row(row: &tokio_postgres::Row, with_key: bool) -> AggRow {
    AggRow {
        api_key_id: if with_key {
            s(row, "api_key_id").unwrap_or_default()
        } else {
            String::new()
        },
        bucket_ts: s(row, "bucket_ts"),
        requests: f8(row, "requests"),
        error_requests: f8(row, "error_requests"),
        input_tokens: f8(row, "input_tokens"),
        output_tokens: f8(row, "output_tokens"),
        cache_read_tokens: f8(row, "cache_read_tokens"),
        cache_creation_tokens: f8(row, "cache_creation_tokens"),
        total_cost: f8(row, "total_cost"),
        actual_cost: f8(row, "actual_cost"),
        duration_ms_sum: f8(row, "duration_ms_sum"),
        last_used_at: s(row, "last_used_at"),
    }
}

fn log_row(row: &tokio_postgres::Row) -> LogRow {
    LogRow {
        request_id: s(row, "request_id"),
        created_at: s(row, "created_at"),
        vm_id: s(row, "vm_id"),
        api_key_id: s(row, "api_key_id"),
        vm_owner_user_id: s(row, "vm_owner_user_id"),
        model: s(row, "model"),
        protocol: s(row, "protocol"),
        status: row.try_get::<_, Option<f64>>("status").ok().flatten(),
        duration_ms: row.try_get::<_, Option<f64>>("duration_ms").ok().flatten(),
        input_tokens: f8(row, "input_tokens"),
        output_tokens: f8(row, "output_tokens"),
        cache_read_tokens: f8(row, "cache_read_tokens"),
        cache_creation_tokens: f8(row, "cache_creation_tokens"),
        total_cost: f8(row, "total_cost"),
        actual_cost: f8(row, "actual_cost"),
        error_code: s(row, "error_code"),
    }
}

#[async_trait]
impl UsageSource for PgUsageSource {
    async fn by_vm(
        &self,
        vm_id: &str,
        since: &str,
        prefix_len: i32,
    ) -> Result<Vec<AggRow>, String> {
        let sql = format!(
            "SELECT COALESCE(api_key_id, '') AS api_key_id,
                SUBSTR(created_at, 1, {prefix_len}) AS bucket_ts, {AGG_COLS}
             FROM usage_logs WHERE vm_id = $1 AND created_at >= $2
             GROUP BY COALESCE(api_key_id, ''), SUBSTR(created_at, 1, {prefix_len})"
        );
        let c = self.store.db().heavy().await.map_err(|e| e.to_string())?;
        let rows = c
            .query(&sql, &[&vm_id, &since])
            .await
            .map_err(|e| e.to_string())?;
        Ok(rows.iter().map(|r| agg_row(r, true)).collect())
    }
    async fn by_key(
        &self,
        key_id: &str,
        since: &str,
        prefix_len: i32,
    ) -> Result<Vec<AggRow>, String> {
        let sql = format!(
            "SELECT SUBSTR(created_at, 1, {prefix_len}) AS bucket_ts, {AGG_COLS}
             FROM usage_logs WHERE api_key_id = $1 AND created_at >= $2
             GROUP BY SUBSTR(created_at, 1, {prefix_len})"
        );
        let c = self.store.db().heavy().await.map_err(|e| e.to_string())?;
        let rows = c
            .query(&sql, &[&key_id, &since])
            .await
            .map_err(|e| e.to_string())?;
        Ok(rows.iter().map(|r| agg_row(r, false)).collect())
    }
    async fn logs_by_vm(
        &self,
        vm_id: &str,
        since: &str,
        limit: i64,
    ) -> Result<Vec<LogRow>, String> {
        let sql = format!(
            "SELECT {LOG_COLS} FROM usage_logs WHERE vm_id = $1 AND created_at >= $2
             ORDER BY created_at DESC LIMIT $3"
        );
        let c = self.store.db().heavy().await.map_err(|e| e.to_string())?;
        let rows = c
            .query(&sql, &[&vm_id, &since, &limit])
            .await
            .map_err(|e| e.to_string())?;
        Ok(rows.iter().map(log_row).collect())
    }
    async fn logs_by_key(
        &self,
        key_id: &str,
        since: &str,
        limit: i64,
    ) -> Result<Vec<LogRow>, String> {
        let sql = format!(
            "SELECT {LOG_COLS} FROM usage_logs WHERE api_key_id = $1 AND created_at >= $2
             ORDER BY created_at DESC LIMIT $3"
        );
        let c = self.store.db().heavy().await.map_err(|e| e.to_string())?;
        let rows = c
            .query(&sql, &[&key_id, &since, &limit])
            .await
            .map_err(|e| e.to_string())?;
        Ok(rows.iter().map(log_row).collect())
    }
}

// ----------------------------------------------------------------------------------- the route

/// `listGeminiEnvs()` of the AFO panel route: the mock store when `gemini_mock` is on, else the
/// Gemini host (errors → `[]`).
async fn gemini_envs(rt: &dyn SlotOpsRuntime, store: Option<&vm2_store::Store>) -> Vec<Value> {
    if rt.afo_config().get("gemini_mock") == Some(&Value::Bool(true)) {
        let raw = match store {
            Some(st) => st
                .settings()
                .get(AFO_MOCK_GEMINI_ENVS_KEY)
                .await
                .ok()
                .flatten(),
            None => None,
        };
        let mut list: Vec<Value> = match raw {
            Some(Value::Object(m)) => m.into_iter().map(|(_, v)| v).collect(),
            _ => Vec::new(),
        };
        let created = |v: &Value| match v.get("created_at") {
            None | Some(Value::Null) => String::new(),
            x => string(x),
        };
        list.sort_by(|a, b| {
            vm2_panel::handlers::usage_logs::locale_compare(&created(a), &created(b))
        });
        return list;
    }
    rt.gemini_envs().await
}

async fn setting(store: &vm2_store::Store, key: &str) -> Option<Value> {
    store
        .settings()
        .get(key)
        .await
        .ok()
        .flatten()
        .filter(Value::is_object)
}

/// `GET /api/panel/afo/usage`.
pub async fn afo_usage(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let Some(svc) = service(&state) else {
        return unavailable();
    };
    let Some(rt) = svc.ops_runtime.clone() else {
        return json(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({ "ok": false, "error": { "code": "slot_ops_unavailable", "message": "slot ops runtime not configured" } }),
        );
    };
    let store = state.data.as_ref().map(|d| d.store.clone());
    let query = parse_query(&meta.search);
    let vms = svc.data.records().await;
    let envs = gemini_envs(rt.as_ref(), store.as_ref()).await;
    let (endpoints, archive, active) = match &store {
        Some(st) => {
            let eps = st
                .api_endpoints()
                .list_hydrated()
                .await
                .map(|rows| {
                    rows.into_iter()
                        .filter_map(|ep| serde_json::to_value(ep).ok())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            (
                eps,
                setting(st, AFO_KEY_META_ARCHIVE_KEY).await,
                setting(st, AFO_KEY_META_KEY).await,
            )
        }
        None => (Vec::new(), None, None),
    };
    let key_meta = key_meta_map(archive.as_ref(), active.as_ref());
    let inputs = UsageInputs {
        now_ms: (svc.clock)() as f64,
        query: &query,
        vms: &vms,
        gemini_envs: &envs,
        api_endpoints: &endpoints,
        vm_tags: &rt.supplier_tags("vm"),
        gemini_tags: &rt.supplier_tags("gemini"),
        endpoint_tags: &rt.supplier_tags("endpoint"),
        key_meta: &key_meta,
    };
    let pg = store.map(|store| PgUsageSource { store });
    match query_afo_usage(pg.as_ref().map(|p| p as &dyn UsageSource), &inputs).await {
        Ok(data) => json(StatusCode::OK, &json!({ "ok": true, "data": data })),
        Err(_) => vm2_panel::response::internal_error(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: f64 = 1_797_477_600_000.0; // 2026-12-17T03:20:00.000Z

    /// In-memory `usage_logs` with Node's statement semantics.
    #[derive(Default)]
    struct Mem {
        rows: Vec<LogRow>,
    }

    fn is_err(r: &LogRow) -> bool {
        let s = r.status.unwrap_or(f64::NAN);
        s >= 400.0 || s == 0.0
    }

    impl Mem {
        fn agg(&self, rows: Vec<&LogRow>, prefix: i32, with_key: bool) -> Vec<AggRow> {
            let mut groups: IndexMap<(String, String), AggRow> = IndexMap::new();
            for r in rows {
                let ts: String = r
                    .created_at
                    .clone()
                    .unwrap_or_default()
                    .chars()
                    .take(prefix as usize)
                    .collect();
                let key = if with_key {
                    r.api_key_id.clone().unwrap_or_default()
                } else {
                    String::new()
                };
                let g = groups.entry((key.clone(), ts.clone())).or_insert(AggRow {
                    api_key_id: key,
                    bucket_ts: Some(ts),
                    ..Default::default()
                });
                g.requests += 1.0;
                g.error_requests += f64::from(u8::from(is_err(r)));
                g.input_tokens += r.input_tokens;
                g.output_tokens += r.output_tokens;
                g.cache_read_tokens += r.cache_read_tokens;
                g.cache_creation_tokens += r.cache_creation_tokens;
                g.total_cost += r.total_cost;
                g.actual_cost += r.actual_cost;
                g.duration_ms_sum += r.duration_ms.unwrap_or(0.0);
                if r.created_at > g.last_used_at {
                    g.last_used_at = r.created_at.clone();
                }
            }
            groups.into_values().collect()
        }
        fn select<'a>(&'a self, f: impl Fn(&LogRow) -> bool, since: &str) -> Vec<&'a LogRow> {
            self.rows
                .iter()
                .filter(|r| f(r) && r.created_at.as_deref().unwrap_or("") >= since)
                .collect()
        }
        fn latest(&self, mut v: Vec<&LogRow>, limit: i64) -> Vec<LogRow> {
            v.sort_by(|a, b| b.created_at.cmp(&a.created_at));
            v.into_iter().take(limit as usize).cloned().collect()
        }
    }

    #[async_trait]
    impl UsageSource for Mem {
        async fn by_vm(&self, vm: &str, since: &str, p: i32) -> Result<Vec<AggRow>, String> {
            Ok(self.agg(
                self.select(|r| r.vm_id.as_deref() == Some(vm), since),
                p,
                true,
            ))
        }
        async fn by_key(&self, k: &str, since: &str, p: i32) -> Result<Vec<AggRow>, String> {
            Ok(self.agg(
                self.select(|r| r.api_key_id.as_deref() == Some(k), since),
                p,
                false,
            ))
        }
        async fn logs_by_vm(&self, vm: &str, since: &str, l: i64) -> Result<Vec<LogRow>, String> {
            Ok(self.latest(self.select(|r| r.vm_id.as_deref() == Some(vm), since), l))
        }
        async fn logs_by_key(&self, k: &str, since: &str, l: i64) -> Result<Vec<LogRow>, String> {
            Ok(self.latest(
                self.select(|r| r.api_key_id.as_deref() == Some(k), since),
                l,
            ))
        }
    }

    struct Failing;
    #[async_trait]
    impl UsageSource for Failing {
        async fn by_vm(&self, _: &str, _: &str, _: i32) -> Result<Vec<AggRow>, String> {
            Err("db down".into())
        }
        async fn by_key(&self, _: &str, _: &str, _: i32) -> Result<Vec<AggRow>, String> {
            Err("db down".into())
        }
        async fn logs_by_vm(&self, _: &str, _: &str, _: i64) -> Result<Vec<LogRow>, String> {
            Err("db down".into())
        }
        async fn logs_by_key(&self, _: &str, _: &str, _: i64) -> Result<Vec<LogRow>, String> {
            Err("db down".into())
        }
    }

    fn log(id: &str, at: &str, vm: &str, key: &str, owner: &str, status: f64, cost: f64) -> LogRow {
        LogRow {
            request_id: Some(id.into()),
            created_at: Some(at.into()),
            vm_id: Some(vm.into()),
            api_key_id: (!key.is_empty()).then(|| key.into()),
            vm_owner_user_id: Some(owner.into()),
            model: Some("claude-sonnet-4-6".into()),
            protocol: Some("anthropic".into()),
            status: Some(status),
            duration_ms: Some(1001.0),
            input_tokens: 10.0,
            output_tokens: 5.0,
            cache_read_tokens: 1.0,
            cache_creation_tokens: 0.0,
            total_cost: cost,
            actual_cost: cost / 2.0,
            error_code: (status >= 400.0).then(|| "upstream_error".into()),
        }
    }

    /// The afo-runway.test.mjs scenario: sup-a VM (gA) gets 3 self-test + 1 buyer request,
    /// sup-b VM (gB) gets 1 buyer request.
    struct Fx {
        vms: Vec<Value>,
        vm_tags: Vec<(String, Value)>,
        meta: IndexMap<String, KeyMeta>,
        mem: Mem,
    }

    fn fixture() -> Fx {
        let vms = vec![
            json!({ "id": "gA", "name": "slot A", "owner_user_id": "sup-a" }),
            json!({ "id": "gB", "name": "slot B", "owner_user_id": "sup-b" }),
            json!({ "id": "plat", "name": "platform" }),
        ];
        let tag = |sid: &str, name: &str| json!({ "supplier_id": sid, "supplier_name": name, "external_source": "afo" });
        let vm_tags = vec![
            ("gA".to_owned(), tag("sup-a", "Supplier A")),
            ("gB".to_owned(), tag("sup-b", "Supplier B")),
        ];
        let active = json!({
            "k-self": { "role": "supplier_self", "afo_user_id": "sup-a" },
            "k-buyer": { "role": "buyer", "afo_user_id": "buyer-1" },
            "k-junk": { "role": "nobody" },
        });
        let meta = key_meta_map(None, Some(&active));
        let mem = Mem {
            rows: vec![
                log(
                    "r1",
                    "2026-12-17T01:05:00.000Z",
                    "gA",
                    "k-self",
                    "sup-a",
                    200.0,
                    0.001,
                ),
                log(
                    "r2",
                    "2026-12-17T01:06:00.000Z",
                    "gA",
                    "k-self",
                    "sup-a",
                    500.0,
                    0.0,
                ),
                log(
                    "r3",
                    "2026-12-17T02:07:00.000Z",
                    "gA",
                    "k-self",
                    "sup-a",
                    200.0,
                    0.0012345,
                ),
                log(
                    "r4",
                    "2026-12-17T02:08:00.000Z",
                    "gA",
                    "k-buyer",
                    "sup-a",
                    200.0,
                    0.003,
                ),
                log(
                    "r5",
                    "2026-12-17T03:09:00.000Z",
                    "gB",
                    "k-buyer",
                    "sup-b",
                    0.0,
                    0.0001,
                ),
                // Outside the 24 h window.
                log(
                    "old",
                    "2026-12-15T00:00:00.000Z",
                    "gA",
                    "k-buyer",
                    "sup-a",
                    200.0,
                    9.0,
                ),
            ],
        };
        Fx {
            vms,
            vm_tags,
            meta,
            mem,
        }
    }

    async fn run(fx: &Fx, search: &str) -> Value {
        let q = parse_query(search);
        let inp = UsageInputs {
            now_ms: NOW,
            query: &q,
            vms: &fx.vms,
            gemini_envs: &[],
            api_endpoints: &[],
            vm_tags: &fx.vm_tags,
            gemini_tags: &[],
            endpoint_tags: &[],
            key_meta: &fx.meta,
        };
        query_afo_usage(Some(&fx.mem), &inp).await.unwrap()
    }

    fn reqs(v: &Value, kind: &str) -> i64 {
        v["summary"][kind]["requests"].as_i64().unwrap()
    }

    #[tokio::test]
    async fn splits_billable_and_self_use_like_node_runway_test() {
        let fx = fixture();
        let u = run(&fx, "?hours=24&include_logs=1").await;
        assert_eq!(reqs(&u, "billable"), 2);
        assert_eq!(reqs(&u, "self_use"), 3);
        assert_eq!(reqs(&u, "total"), 5);
        assert_eq!(u["summary"]["self_use"]["error_requests"], json!(1));
        assert_eq!(u["summary"]["billable"]["error_requests"], json!(1));
        assert_eq!(u["summary"]["self_use"]["cost_usd"], json!(0.002235));
        assert_eq!(u["summary"]["total"]["total_tokens"], json!(80));
        assert_eq!(u["summary"]["total"]["avg_duration_ms"], json!(1001));
        assert_eq!(u["recent_logs"].as_array().unwrap().len(), 5);
        assert_eq!(u["recent_logs"][0]["request_id"], json!("r5"));
        assert_eq!(u["recent_logs"][0]["supplier_name"], json!("Supplier B"));
        assert_eq!(u["window_hours"], json!(24));
        assert_eq!(u["since"], json!("2026-12-16T03:20:00.000Z"));
        assert_eq!(u["bucket"], json!("hour"));
        let ts: Vec<&str> = u["series"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["ts"].as_str().unwrap())
            .collect();
        assert_eq!(
            ts,
            vec![
                "2026-12-17T01:00:00Z",
                "2026-12-17T02:00:00Z",
                "2026-12-17T03:00:00Z"
            ]
        );
        let sup: Vec<&str> = u["by_supplier"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["supplier_id"].as_str().unwrap())
            .collect();
        assert_eq!(sup, vec!["sup-a", "sup-b"]);
        // No filters: every key-meta entry gets a by_key row from the per-key statement.
        let keys: Vec<&str> = u["by_key"]
            .as_array()
            .unwrap()
            .iter()
            .map(|k| k["api_key_id"].as_str().unwrap())
            .collect();
        assert_eq!(keys, vec!["k-self", "k-buyer"]);
        assert_eq!(u["by_key"][1]["requests"], json!(2));
        assert_eq!(
            u["by_resource"][0]
                .as_object()
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            vec![
                "resource_id",
                "kind",
                "platform",
                "name",
                "owner_user_id",
                "supplier_id",
                "supplier_name",
                "billable",
                "self_use",
                "total"
            ]
        );
        assert_eq!(u["by_resource"][0]["platform"], json!("anthropic"));
    }

    #[test]
    fn vm_platform_classifies_codex_and_claude() {
        assert_eq!(
            vm_platform(&json!({ "id": "v1", "platform": "openai" })),
            "openai"
        );
        assert_eq!(
            vm_platform(&json!({ "id": "v2", "family": "codex" })),
            "openai"
        );
        assert_eq!(
            vm_platform(&json!({ "id": "v3", "codex_kernel": true })),
            "openai"
        );
        assert_eq!(
            vm_platform(&json!({ "id": "v4", "platform": "anthropic" })),
            "anthropic"
        );
        assert_eq!(vm_platform(&json!({ "id": "v5" })), "anthropic");
    }

    #[tokio::test]
    async fn owner_afo_user_and_combined_filters_scope_strictly() {
        let fx = fixture();
        let buyer = run(&fx, "?hours=24&afo_user_id=buyer-1&include_logs=1").await;
        assert_eq!(reqs(&buyer, "billable"), 2);
        assert_eq!(reqs(&buyer, "self_use"), 0);

        let sup_a = run(&fx, "?hours=24&owner_user_id=sup-a&include_logs=1").await;
        assert_eq!(reqs(&sup_a, "billable"), 1);
        assert_eq!(reqs(&sup_a, "self_use"), 3);
        let keys: Vec<&str> = sup_a["by_key"]
            .as_array()
            .unwrap()
            .iter()
            .map(|k| k["api_key_id"].as_str().unwrap())
            .collect();
        assert_eq!(keys, vec!["k-self"]);

        let combined = run(
            &fx,
            "?hours=24&owner_user_id=sup-a&api_key_id=k-buyer&include_logs=1",
        )
        .await;
        assert_eq!(reqs(&combined, "billable"), 1);
        assert_eq!(reqs(&combined, "self_use"), 0);
        let logs = combined["recent_logs"].as_array().unwrap();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0]["vm_id"], json!("gA"));
        assert_eq!(logs[0]["api_key_id"], json!("k-buyer"));
    }

    #[tokio::test]
    async fn archived_self_test_key_stays_self_use() {
        let mut fx = fixture();
        let archive = json!({ "k-self": { "role": "supplier_self", "afo_user_id": "sup-a", "deleted_at": "x" } });
        let active = json!({ "k-buyer": { "role": "buyer", "afo_user_id": "buyer-1" } });
        fx.meta = key_meta_map(Some(&archive), Some(&active));
        let u = run(&fx, "?hours=24&owner_user_id=sup-a&include_logs=1").await;
        assert_eq!(reqs(&u, "self_use"), 3);
    }

    #[tokio::test]
    async fn empty_data_and_no_database_return_zeroed_shape() {
        let fx = Fx {
            vms: Vec::new(),
            vm_tags: Vec::new(),
            meta: IndexMap::new(),
            mem: Mem::default(),
        };
        let u = run(&fx, "").await;
        let empty_bucket = json!({
            "requests": 0, "success_requests": 0, "error_requests": 0, "input_tokens": 0,
            "output_tokens": 0, "cache_read_tokens": 0, "cache_creation_tokens": 0,
            "total_tokens": 0, "cost_usd": 0, "actual_cost_usd": 0, "avg_duration_ms": 0,
            "last_used_at": null,
        });
        assert_eq!(u["summary"]["total"], empty_bucket);
        for k in [
            "by_resource",
            "by_supplier",
            "by_key",
            "series",
            "recent_logs",
        ] {
            assert_eq!(u[k], json!([]), "{k}");
        }
        assert_eq!(u["window_hours"], json!(24));

        let q = parse_query("?hours=0");
        let inp = UsageInputs {
            now_ms: NOW,
            query: &q,
            vms: &[],
            gemini_envs: &[],
            api_endpoints: &[],
            vm_tags: &[],
            gemini_tags: &[],
            endpoint_tags: &[],
            key_meta: &IndexMap::new(),
        };
        let none = query_afo_usage(None, &inp).await.unwrap();
        assert_eq!(none["window_hours"], json!(1));
        assert_eq!(none["by_key"], json!([]));
        let q_owner = parse_query("?owner_user_id=sup-a");
        let vms = fx_vm();
        let failing = UsageInputs {
            query: &q_owner,
            vms: &vms,
            ..inp
        };
        assert!(query_afo_usage(Some(&Failing), &failing).await.is_err());
    }

    fn fx_vm() -> Vec<Value> {
        vec![json!({ "id": "gA", "owner_user_id": "sup-a" })]
    }

    #[tokio::test]
    async fn query_parsing_matches_node() {
        let fx = fixture();
        // Repeated names: last wins (`Object.fromEntries`).
        let u = run(&fx, "?hours=1&hours=200").await;
        assert_eq!(u["window_hours"], json!(200));
        assert_eq!(u["bucket"], json!("day"));
        assert_eq!(u["series"][0]["ts"], json!("2026-12-15T00:00:00Z"));
        let capped = run(&fx, "?hours=99999").await;
        assert_eq!(capped["window_hours"], json!(720));
        let junk = run(&fx, "?hours=abc&limit=0&include_logs=true").await;
        assert_eq!(junk["window_hours"], json!(24));
        assert_eq!(junk["recent_logs"].as_array().unwrap().len(), 1);
        let since = run(&fx, "?since=2026-12-17T02:00:00Z").await;
        assert_eq!(since["window_hours"], json!(2));
        assert_eq!(since["since"], json!("2026-12-17T02:00:00.000Z"));
        assert_eq!(reqs(&since, "total"), 3);
        let day = run(&fx, "?bucket=DAY").await;
        assert_eq!(day["bucket"], json!("day"));
    }

    #[test]
    fn key_meta_sanitizer_matches_node() {
        let m = sanitize_stored_meta(&json!({ "afo_key_role": " Supplier_Self ", "user_id": 7 }))
            .unwrap();
        assert_eq!(m.role, "supplier_self");
        assert_eq!(m.afo_user_id.as_deref(), Some("7"));
        assert!(m.exclude_from_consumption);
        let b =
            sanitize_stored_meta(&json!({ "role": "buyer", "exclude_from_consumption": "yes" }))
                .unwrap();
        assert!(!b.exclude_from_consumption);
        assert!(sanitize_stored_meta(&json!({ "role": "admin" })).is_none());
        assert!(sanitize_stored_meta(&json!([])).is_none());
    }

    #[test]
    fn only_admin_passes_the_panel_acl() {
        use vm2_panel::acl::PanelRole;
        let allowed = |role| {
            crate::panel::authorize("GET", "/api/panel/afo/usage", role)
                .unwrap()
                .ok
        };
        assert!(allowed(PanelRole::Admin));
        for role in [
            PanelRole::Super,
            PanelRole::User,
            crate::POOL,
            crate::GEMINI,
            PanelRole::Unknown,
        ] {
            assert!(!allowed(role), "{role:?} must be denied");
        }
    }
}
