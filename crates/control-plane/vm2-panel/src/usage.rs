//! Shared dependencies and request helpers of the P4 routes (logs / usage / billing / statistics /
//! version / database). The heavy reads run on the store's `heavy` pool (statement_timeout 60 s,
//! its own connections), so a slow statistics query never holds a connection the hot path needs
//! and never blocks the runtime (all I/O is async; CPU-bound shaping is per-page and bounded).

use crate::acl::PanelRole;
use crate::auth::AuthContext;
use crate::handlers::RequestMeta;
use crate::response::json;
use axum::response::Response;
use http::StatusCode;
use serde_json::{Map, Value, json};
use std::sync::Arc;
use vm2_store::Store;

/// `MISSING_TENANT_SENTINEL` (panel-routes.mjs:536).
pub const MISSING_TENANT_SENTINEL: &str = "__missing_tenant_id__";

/// Receiver of an accepted request-log mode ([`UsageDeps::mode_sink`]).
pub type ModeSink = Arc<dyn Fn(&str) + Send + Sync>;

pub struct LogLimits {
    pub retain_days: f64,
    pub debug_retain_days: f64,
    pub attempts_retain_days: f64,
    pub audit_retain_days: f64,
    pub max_mb: f64,
    pub debug_body_chars: usize,
    pub archive_enabled: bool,
    pub archive_retain_days: f64,
    pub archive_rows_per_scope: i64,
    pub archive_scope: String,
}

/// What the P4 handlers need from the rest of vm2d.
pub struct UsageDeps {
    pub store: Store,
    /// `requestLog.mutedErrorClasses` (routing `logging.muted_error_classes`, default `['auth']`).
    pub muted_error_classes: parking_lot::RwLock<Vec<String>>,
    /// SWR / snapshot cache of the dashboard-style reads (`getCacheRuntime().dashboard`).
    pub cache: Arc<crate::swr::PanelCache>,
    /// In-flight and just-finished requests (`getCacheRuntime().liveLogs`).
    pub live: Arc<crate::live_logs::LiveLogs>,
    /// Real-time SSE hub for `GET /api/panel/usage-logs/stream`.
    pub log_stream: Arc<crate::usage_log_stream::UsageLogStreamHub>,
    /// Aggregator idle state (`localUsageDirty` / `lastReconcileAt`).
    pub agg: Arc<crate::aggregator::AggState>,
    /// `requestLog.mode` (`off` / `normal` / `debug`).
    mode: parking_lot::RwLock<String>,
    /// FIX1: where an accepted mode also goes (vm2d: the data plane's request logger). Node has one
    /// `requestLog` object, so a panel `logging.mode` change also switches what gets written.
    pub mode_sink: std::sync::OnceLock<ModeSink>,
    pub log_limits: std::sync::OnceLock<Box<dyn Fn() -> LogLimits + Send + Sync>>,
    /// `_totalRowsCache` (pg_class estimate, 30 s).
    total_rows: parking_lot::Mutex<(Option<i64>, i64)>,
    /// Prices for `pricing/reprice` (vm2d wires the dataplane price catalog; `None` → 503).
    pub price_engine: Option<Arc<dyn PriceEngine>>,
    /// Single-flight guard of `pricing/reprice`.
    pub reprice_running: std::sync::atomic::AtomicBool,
    /// `getUsageCache().stats()` of the official-usage probe cache (owned by the quota monitor;
    /// `database/metrics` reports `usage_cache: null` until vm2d wires it).
    pub usage_cache_stats: parking_lot::RwLock<Option<Arc<dyn Fn() -> Value + Send + Sync>>>,
    /// Optional Codex kernel supervisor metrics hook (`{ codex_runtime, codex_kernel_supervisor, codex_kernel_shared }`).
    pub codex_metrics: parking_lot::RwLock<Option<Arc<dyn Fn() -> Value + Send + Sync>>>,
    /// Optional live PG request-log writer stats hook (`pg_log_writer` in `request-logs` snapshot).
    pub pg_log_writer_stats: parking_lot::RwLock<Option<Arc<dyn Fn() -> Value + Send + Sync>>>,
}

/// Persisted cost columns of one row (`costColumnsFromUsage(...)` result, pricing.mjs:553-593).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CostColumns {
    pub input_cost: Option<f64>,
    pub output_cost: Option<f64>,
    pub cache_read_cost: Option<f64>,
    pub cache_creation_cost: Option<f64>,
    pub web_search_cost: Option<f64>,
    pub image_cost: Option<f64>,
    pub advisor_cost: Option<f64>,
    pub total_cost: Option<f64>,
    pub pricing_model: String,
    pub price_source: Option<String>,
    pub price_version: Option<String>,
    pub long_context: Option<u8>,
}

/// `costColumnsFromUsage(_usageForPrice(row), model, _imageForPrice(row), Date.parse(row.created_at),
/// { via })` for one `usage_logs` row (the repricing SELECT's columns). Implemented by the dataplane
/// price catalog (gateway-upstream `PriceCatalog::cost_columns_from_usage`; see tests/p4common).
pub trait PriceEngine: Send + Sync {
    fn cost_columns(&self, row: &Value, model: &str, at_ms: i64) -> CostColumns;
}

impl UsageDeps {
    pub fn new(store: Store) -> Self {
        Self::with_stream_config(
            store,
            crate::usage_log_stream::UsageLogStreamConfig::default(),
        )
    }

    pub fn with_stream_config(
        store: Store,
        stream_cfg: crate::usage_log_stream::UsageLogStreamConfig,
    ) -> Self {
        let clock_store = store.clone();
        let live = Arc::new(crate::live_logs::LiveLogs::new());
        let log_stream = crate::usage_log_stream::UsageLogStreamHub::new(
            store.clone(),
            Arc::clone(&live),
            stream_cfg,
        );
        Self {
            muted_error_classes: parking_lot::RwLock::new(
                vm2_core::errors::class::DEFAULT_MUTED_ERROR_CLASSES
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
            ),
            cache: Arc::new(crate::swr::PanelCache::new(Arc::new(move || {
                clock_store.now_ms()
            }))),
            live,
            log_stream,
            agg: Arc::new(crate::aggregator::AggState::new()),
            mode: parking_lot::RwLock::new("normal".into()),
            mode_sink: std::sync::OnceLock::new(),
            log_limits: std::sync::OnceLock::new(),
            total_rows: parking_lot::Mutex::new((None, 0)),
            price_engine: None,
            reprice_running: std::sync::atomic::AtomicBool::new(false),
            usage_cache_stats: parking_lot::RwLock::new(None),
            codex_metrics: parking_lot::RwLock::new(None),
            pg_log_writer_stats: parking_lot::RwLock::new(None),
            store,
        }
    }

    pub fn muted(&self) -> Vec<String> {
        self.muted_error_classes.read().clone()
    }

    pub fn set_muted(&self, v: Vec<String>) {
        *self.muted_error_classes.write() = v;
    }

    pub fn with_price_engine(mut self, e: Arc<dyn PriceEngine>) -> Self {
        self.price_engine = Some(e);
        self
    }

    /// `requestLog.mode`.
    pub fn mode(&self) -> String {
        self.mode.read().clone()
    }

    pub fn set_mode(&self, m: &str) {
        let m = m.trim().to_lowercase();
        if ["off", "normal", "debug"].contains(&m.as_str()) {
            if let Some(sink) = self.mode_sink.get() {
                sink(&m);
            }
            *self.mode.write() = m;
        }
    }

    /// `_snapshotTotalRows()` (PG): the planner's row estimate, refreshed at most every 30 s;
    /// falls back to `COUNT(*)` only when no estimate exists yet. Never blocks on a long count:
    /// the estimate is one catalog lookup.
    pub async fn total_rows(&self) -> Value {
        let now = self.store.now_ms();
        {
            let g = self.total_rows.lock();
            if let (Some(v), at) = *g {
                if now - at < 30_000 {
                    return Value::from(v);
                }
            }
        }
        let fresh = async {
            let c = self.store.db().heavy().await.ok()?;
            let est: i64 = c
                .query_opt(
                    "SELECT COALESCE(reltuples, -1)::bigint AS est FROM pg_class WHERE relname = 'usage_logs' AND relnamespace = to_regnamespace(current_schema()) LIMIT 1",
                    &[],
                )
                .await
                .ok()
                .flatten()
                .and_then(|r| r.try_get(0).ok())
                .unwrap_or(-1);
            if est >= 0 {
                return Some(est);
            }
            c.query_one("SELECT COUNT(*)::bigint AS c FROM usage_logs", &[])
                .await
                .ok()
                .and_then(|r| r.try_get::<_, i64>(0).ok())
        }
        .await;
        let mut g = self.total_rows.lock();
        if let Some(v) = fresh {
            *g = (Some(v.max(0)), now);
        }
        g.0.map(Value::from).unwrap_or(Value::Null)
    }

    /// `invalidateAllCaches()`: snapshot/SWR entries and the local live maps.
    pub fn clear_caches(&self) {
        self.cache.clear();
        self.live.clear();
    }
}

/// Answer when vm2d was started without a store (tests / misconfiguration).
pub fn unavailable() -> Response {
    json(
        StatusCode::SERVICE_UNAVAILABLE,
        &json!({ "ok": false, "error": { "code": "usage_unavailable", "message": "usage store unavailable" } }),
    )
}

/// `url.searchParams` (first value per key, form-urlencoded decoding).
pub struct Query(Vec<(String, String)>);

impl Query {
    pub fn parse(search: &str) -> Self {
        let s = search.strip_prefix('?').unwrap_or(search);
        Self(
            url::form_urlencoded::parse(s.as_bytes())
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect(),
        )
    }

    pub fn from_meta(meta: &RequestMeta) -> Self {
        Self::parse(&meta.search)
    }

    /// `searchParams.get(k)`.
    pub fn get(&self, k: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(key, _)| key == k)
            .map(|(_, v)| v.as_str())
    }

    /// `get(k)` with `''` → `null`.
    pub fn non_empty(&self, k: &str) -> Option<&str> {
        self.get(k).filter(|v| !v.is_empty())
    }

    /// `get(k) || null` as a JSON value.
    pub fn val(&self, k: &str) -> Value {
        self.non_empty(k).map(|v| json!(v)).unwrap_or(Value::Null)
    }

    pub fn flag(&self, k: &str) -> bool {
        self.get(k) == Some("1")
    }
}

/// `panelIdentity(req).role === 'user'`.
pub fn is_tenant(auth: &AuthContext) -> bool {
    auth.identity().role == PanelRole::User
}

/// `tenantOwnerIdOrSentinel(req)`.
pub fn tenant_owner_or_sentinel(auth: &AuthContext) -> String {
    let uid = auth
        .user_id
        .as_deref()
        .map(vm2_store::jscompat_local::js_trim)
        .unwrap_or("");
    if uid.is_empty() {
        MISSING_TENANT_SENTINEL.to_owned()
    } else {
        uid.to_owned()
    }
}

/// `logsOwner(req, u)`.
pub fn logs_owner(auth: &AuthContext, q: &Query) -> Option<String> {
    tenant_id(auth).or_else(|| q.non_empty("user_id").map(str::to_owned))
}

/// Only the extension may supply a key scope. A tenant id must never be
/// interpreted as the reserved key-list syntax.
pub fn tenant_id(auth: &AuthContext) -> Option<String> {
    use vm2_store::usage_logs_view::KEY_SCOPE_PREFIX;
    if is_tenant(auth) {
        let owner = tenant_owner_or_sentinel(auth);
        if owner.starts_with(KEY_SCOPE_PREFIX) {
            return Some(KEY_SCOPE_PREFIX.to_owned());
        }
        return Some(owner);
    }
    if let Some(keys) = auth.scope.as_ref().and_then(|s| s.log_keys.as_ref()) {
        let ids = keys
            .iter()
            .filter(|key| !key.contains(',') && key.trim() == key.as_str())
            .cloned()
            .collect::<Vec<_>>();
        return Some(format!("{KEY_SCOPE_PREFIX}{}", ids.join(",")));
    }
    None
}

/// `usageLogFilters(req, u)` (panel-routes.mjs:603-638).
pub fn usage_log_filters(auth: &AuthContext, q: &Query) -> Map<String, Value> {
    let tenant = is_tenant(auth);
    let mut m = Map::new();
    let mut put = |k: &str, v: Value| {
        m.insert(k.to_owned(), v);
    };
    put("limit", q.val("limit"));
    put("cursor_created_at", q.val("cursor_created_at"));
    put("cursor_id", q.val("cursor_id"));
    put(
        "user_id",
        if tenant {
            Value::Null
        } else {
            q.val("user_id")
        },
    );
    for k in [
        "key_id",
        "vm_id",
        "account_id",
        "session_id",
        "model",
        "endpoint",
        "protocol",
        "via",
        "final_state",
        "status_code",
    ] {
        put(k, q.val(k));
    }
    put(
        "upstream_400",
        json!(q.non_empty("upstream_400") == Some("1")),
    );
    put(
        "upstream_risk_errors",
        json!(q.non_empty("upstream_risk_errors") == Some("1")),
    );
    put("request_id", q.val("request_id"));
    put(
        "exclude_status_200",
        json!(q.non_empty("exclude_status_200") == Some("1")),
    );
    put(
        "failed_only",
        json!(q.non_empty("failed_only") == Some("1")),
    );
    put(
        "model_mismatch",
        json!(q.non_empty("model_mismatch") == Some("1")),
    );
    put("min_attempt_count", q.val("min_attempt_count"));
    put("error_class", q.val("error_class"));
    put("exclude_error_class", q.val("exclude_error_class"));
    put(
        "include_muted",
        json!(q.non_empty("include_muted") == Some("1")),
    );
    put(
        "debug_only",
        json!(q.non_empty("log_mode") == Some("debug")),
    );
    put("start_time", q.val("start_time"));
    put("end_time", q.val("end_time"));
    put("q", q.val("q"));
    if let Some(tier) = q.non_empty("tier") {
        let normalized = tier.trim().to_ascii_lowercase();
        if normalized == "archive" || normalized == "hot" {
            put("tier", json!(normalized));
        }
    }
    put("owner_user_id", json!(tenant_id(auth)));
    m
}
