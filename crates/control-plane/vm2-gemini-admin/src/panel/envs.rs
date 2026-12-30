//! Environment reads: `toEnvView` (routes.mjs:3838-3876), the inventory `GET /api/panel/gemini`
//! with its short stale-while-revalidate cache and per-row reprojection (:4238-4438), and
//! `GET /api/panel/gemini/environments/:id` (:5103-5132).

use super::{GeminiPanel, PANEL_PATH};
use crate::answer::{PRIVATE_NO_CACHE, PanelAnswer};
use crate::collab::{ProxyPoolView, SlotReadBatch};
use crate::envview::{
    EnvViewInput, environment_view, inventory_proxy_url, proxy_record_for, proxy_risk_flags_for,
    sha256_hex, shared_slash24_env_ids,
};
use crate::error::PanelError;
use crate::etag::{compute_etag, derive_etag, matches_etag};
use crate::inventory::{inventory_key_of, normalize_owner_id};
use crate::jsv::{empty, trim, truthy};
use crate::prefs::PrefsSnapshot;
use crate::request::PanelRequest;
use crate::view::{gemini_usage_view, index_billing};
use futures_util::FutureExt;
use futures_util::future::{BoxFuture, Shared};
use parking_lot::Mutex;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

/// A rendered environment view is reused across loads only while younger than this: views also
/// depend on the clock (auto-stop countdown, quota resets, lifecycle active time).
const VIEW_REUSE_MAX_AGE_MS: i64 = 10_000;
/// A whole inventory load slower than this is logged at `warn`.
const INVENTORY_SLOW_MS: u128 = 300;
/// Floor of the stale-while-revalidate window: the panel polls every 5 s, so a 4 s window made
/// every poll a synchronous miss.
const INVENTORY_STALE_FLOOR_MS: i64 = 15_000;
/// How long one inventory load waits for the proxy pool lock before it renders from the previous
/// pool copy instead (a probe or panel write can hold the lock across its PostgreSQL save).
const POOL_SNAPSHOT_WAIT: std::time::Duration = std::time::Duration::from_millis(1_500);
/// Upper bound of one whole inventory build (host list, billing, slots, overlay, projection): a
/// wedged collaborator fails this load (the stale copy keeps answering) instead of piling up.
const INVENTORY_LOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

const PAYLOAD_STATES: &[&str] = &[
    "installed",
    "install_on_create",
    "awaiting_redemption",
    "not_configured",
    "invalid",
];
const PAYLOAD_ISSUES: &[&str] = &[
    "gemini_public_key_missing",
    "gemini_payload_source_missing",
    "gemini_payload_incomplete",
    "gemini_payload_invalid",
    "gemini_payload_not_installed",
    "gemini_release_not_configured",
    "gemini_release_invalid",
    "gemini_release_payload_mismatch",
];
const OAUTH_ISSUES: &[&str] = &[
    "gemini_oauth_tools_missing",
    "gemini_egress_unavailable",
    "gemini_ipv4_forwarding_unavailable",
    "gemini_sandbox_apparmor_restricted",
    "gemini_sandbox_unavailable",
    "gemini_crag_host_dir_permission_denied",
    "gemini_crag_host_dir_missing",
];

/// Billing rows of one inventory load (`billingByEnvId` + `.lifetimeByAccountId`).
#[derive(Debug, Default)]
pub struct BillingIndex {
    pub by_env: Vec<(String, Value)>,
    pub lifetime: Vec<(String, Value)>,
    by_env_at: HashMap<String, usize>,
    lifetime_at: HashMap<String, usize>,
}

impl BillingIndex {
    pub fn new(by_env: Vec<(String, Value)>, lifetime: Vec<(String, Value)>) -> Self {
        let at = |rows: &[(String, Value)]| {
            let mut m = HashMap::with_capacity(rows.len());
            for (i, (k, _)) in rows.iter().enumerate() {
                m.entry(k.clone()).or_insert(i);
            }
            m
        };
        Self {
            by_env_at: at(&by_env),
            lifetime_at: at(&lifetime),
            by_env,
            lifetime,
        }
    }

    pub fn get(&self, env_id: &str) -> Option<&Value> {
        self.by_env_at.get(env_id).map(|&i| &self.by_env[i].1)
    }

    fn lifetime_of(&self, key: &str) -> Option<&Value> {
        self.lifetime_at.get(key).map(|&i| &self.lifetime[i].1)
    }
}

/// One request's view of the proxy pool (`createInventoryProxyLookup`): each owner's list and
/// each proxy's credentials are read once instead of per environment (and twice per row: once
/// for the overlay digest, once for the view).
type ProxyRowsByOwner = HashMap<Option<String>, Arc<HashMap<String, Value>>>;

pub(crate) struct ProxySnapshot {
    inner: Arc<dyn ProxyPoolView>,
    rows: Mutex<ProxyRowsByOwner>,
    auth: Mutex<HashMap<String, Option<Value>>>,
}

impl ProxySnapshot {
    fn new(inner: Arc<dyn ProxyPoolView>) -> Self {
        Self {
            inner,
            rows: Mutex::new(HashMap::new()),
            auth: Mutex::new(HashMap::new()),
        }
    }
}

impl ProxyPoolView for ProxySnapshot {
    fn proxies(&self, owner: Option<&str>) -> Vec<Value> {
        self.inner.proxies(owner)
    }

    fn proxy_row(&self, owner: Option<&str>, id: &str) -> Option<Value> {
        let key = owner.map(str::to_owned);
        let cached = self.rows.lock().get(&key).cloned();
        let rows = match cached {
            Some(r) => r,
            None => {
                let mut m = HashMap::new();
                for p in self.inner.proxies(owner) {
                    if let Some(pid) = p.get("id").and_then(Value::as_str).map(str::to_owned) {
                        m.entry(pid).or_insert(p);
                    }
                }
                let m = Arc::new(m);
                self.rows.lock().insert(key, m.clone());
                m
            }
        };
        rows.get(id).cloned()
    }

    fn with_auth(&self, id: &str) -> Option<Value> {
        if let Some(v) = self.auth.lock().get(id) {
            return v.clone();
        }
        let v = self.inner.with_auth(id);
        self.auth.lock().insert(id.to_owned(), v.clone());
        v
    }

    fn bind_limit_gemini(&self) -> Option<f64> {
        self.inner.bind_limit_gemini()
    }

    fn degraded_pool_ids(&self) -> Option<Vec<String>> {
        self.inner.degraded_pool_ids()
    }

    fn label_of(&self, id: &str) -> Option<Option<String>> {
        self.inner.label_of(id)
    }
}

/// Everything one inventory request reads from its collaborators, read once for all
/// environments (`prefsSnap`, `supplierById`, `proxyLookup`, `liveNodesByKey` and the
/// prefetched slot identities / lifecycles).
pub(crate) struct InvCtx {
    now: i64,
    prefs: PrefsSnapshot,
    /// `None` = no supplier store.
    suppliers: Option<HashMap<String, Value>>,
    runtime: HashMap<String, Value>,
    reset_priority: bool,
    inflight: HashMap<String, Value>,
    /// One copy of the proxy pool per load, shared by the overlay digest, every row's view and the
    /// cache hits of that load (never one pool lock per environment).
    proxies: Option<Arc<ProxySnapshot>>,
    /// Active environment IDs whose bound proxy shares an IPv4 `/24` subnet with another active env.
    shared_slash24_envs: std::collections::HashSet<String>,
    slots: Option<Arc<SlotReadBatch>>,
}

fn env_ids_of(raw_envs: &Value) -> Vec<String> {
    raw_envs
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .filter_map(|e| e.get("id").filter(|v| truthy(v)))
        .map(crate::jsv::to_js_string)
        .collect()
}

/// The overlay stamp of a live node without its countdowns: `cooldown_left_ms` moves every
/// millisecond while a node cools down (the absolute `cooldown_until_ms` stays put), so stamping
/// it re-rendered the inventory and changed its ETag on every poll. Views never render it; when a
/// cooldown ends `in_cooldown` / the restriction change and the row re-renders.
fn stamp_live_node(mut live: Value) -> Value {
    if let Value::Object(m) = &mut live {
        m.remove("cooldown_left_ms");
        if let Some(Value::Array(list)) = m.get_mut("model_cooldowns") {
            for e in list.iter_mut() {
                if let Value::Object(e) = e {
                    e.remove("cooldown_left_ms");
                }
            }
        }
    }
    live
}

/// Options of `toEnvView(value, opts)`; unset = `toEnvView`'s own default.
#[derive(Default)]
pub struct ToEnvOpts<'a> {
    pub id: Option<&'a str>,
    pub proxy_id: Option<&'a str>,
    pub with_proxy_ready: bool,
    pub usage: Value,
    pub lifetime: Option<&'a [(String, Value)]>,
    pub owner_user_id: Option<Option<String>>,
    pub supplier_tag: Option<Option<Value>>,
    pub credential_lifecycle: Option<Value>,
    pub credential_aggregate: Option<Value>,
    pub credential_history: Option<Value>,
    pub shared_slash24: bool,
    /// The inventory request's snapshot (`None` = read each collaborator for this view).
    pub ctx: Option<&'a InvCtx>,
}

/// One cached inventory projection (`inventoryCache` entry).
pub struct InvEntry {
    at: i64,
    raw_view: Arc<Value>,
    subscription: Option<Value>,
    billing: Arc<BillingIndex>,
    slots: Option<Arc<SlotReadBatch>>,
    proxies: Option<Arc<ProxySnapshot>>,
    overlay_stamp: String,
    overlay_global: String,
    overlay_rows: HashMap<String, String>,
    views_by_id: HashMap<String, Value>,
    /// Per environment: fingerprint of the view's non-overlay inputs (raw row, billing, slot
    /// identity, lifecycle, archive) and when the view was rendered.
    row_keys: HashMap<String, (String, i64)>,
    pub body: Value,
    pub etag: String,
}

type SharedLoad = Shared<BoxFuture<'static, Result<Arc<InvEntry>, PanelError>>>;

/// The one registered inventory build (cold miss, stale refresh and `refresh=1` alike).
struct InvLoad {
    seq: u64,
    /// A `refresh=1` build: it skips reusing rendered rows, so later forced callers may join it.
    forced: bool,
    fut: SharedLoad,
}

#[derive(Default)]
pub(crate) struct InvState {
    cache: Option<Arc<InvEntry>>,
    /// A validated scheduler /list can supply the next panel build once. A write or a
    /// panel read started after that /list always takes precedence.
    host_sample: Option<(Instant, Vec<u8>)>,
    require_after: Option<Instant>,
    refresh_failed: bool,
    /// The one shared build in flight. Its task always clears this on exit (normal, error,
    /// timeout, cancellation and unwind) through [`InflightGuard`].
    inflight: Option<InvLoad>,
    next_load: u64,
    /// Sequence of the newest build that published: an older build that finishes later never
    /// replaces a newer one's answer.
    published_seq: u64,
    pub(crate) epoch: u64,
    /// `lastProjectedEntry`: views a fresh load may reuse row by row.
    last: Option<Arc<InvEntry>>,
    /// Only a source of fingerprint-matched rows, never an answer or a last-good candidate.
    previous: Option<Arc<InvEntry>>,
}

impl InvState {
    fn has_fresh_sample(&self, swr_ms: i64) -> bool {
        self.host_sample
            .as_ref()
            .is_some_and(|(at, _)| at.elapsed().as_millis() < swr_ms as u128)
    }

    pub(crate) fn invalidate(&mut self, reuse_rows: bool) {
        self.epoch += 1;
        self.require_after = Some(Instant::now());
        self.host_sample = None;
        self.cache = None;
        self.refresh_failed = false;
        self.inflight = None;
        if reuse_rows {
            self.previous = self.last.take().or_else(|| self.previous.take());
        } else {
            self.previous = None;
            self.last = None;
        }
    }

    /// Register a new build at the current epoch: `(epoch, seq)` are fixed here, so a write
    /// between registration and the build's start still keeps its answer out.
    fn next_ticket(&mut self) -> (u64, u64) {
        self.next_load += 1;
        (self.epoch, self.next_load)
    }

    /// Publish a finished build only when no write happened since it was registered and no
    /// newer build already published.
    fn publish(&mut self, epoch: u64, seq: u64, entry: &Arc<InvEntry>, cache: bool) -> bool {
        if epoch != self.epoch || seq <= self.published_seq {
            return false;
        }
        self.published_seq = seq;
        self.previous = None;
        self.refresh_failed = false;
        self.last = Some(entry.clone());
        if cache {
            self.cache = Some(entry.clone());
        }
        true
    }
}

/// Clears the build's own `inflight` registration when its task ends, however it ends.
struct InflightGuard {
    panel: Arc<GeminiPanel>,
    seq: u64,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        let mut st = self.panel.inv.lock();
        if st.inflight.as_ref().is_some_and(|l| l.seq == self.seq) {
            // Only the current registration can mark the retained snapshot as degraded.
            // A successful load publishes before dropping its guard, including on bypass.
            st.refresh_failed = self.seq > st.published_seq;
            st.inflight = None;
        }
    }
}

struct Overlay {
    stamp: String,
    global: String,
    rows: HashMap<String, String>,
}

/// `sendCachedJson(req, res, status, payload, { etag, cacheStatus })`.
pub fn send_cached_json(
    req: &PanelRequest,
    body: Value,
    etag: Option<String>,
    cache_status: Option<&str>,
) -> PanelAnswer {
    let tag = etag.unwrap_or_else(|| compute_etag(&body));
    let mut answer = PanelAnswer::json(200, body);
    answer.set_header("ETag", tag.clone());
    answer.set_header("Cache-Control", PRIVATE_NO_CACHE.to_owned());
    if let Some(c) = cache_status {
        answer.set_header("X-Snapshot-Cache", c.to_owned());
    }
    if let Some(inm) = req.header("if-none-match")
        && matches_etag(inm, &tag)
    {
        answer.status = 304;
        answer.body = None;
    }
    answer
}

/// True when a previously rendered view row must be re-projected at `ctx.now` even if its
/// non-overlay inputs and overlay stamp match (aged past [`VIEW_REUSE_MAX_AGE_MS`], pending
/// `auto_stop` countdown ticked, or `quota_status` passed `reset_at` / 1h freshness).
fn row_needs_reproject(kept: &Value, id: &str, rendered: i64, ctx: &InvCtx) -> bool {
    if ctx.now - rendered > VIEW_REUSE_MAX_AGE_MS {
        return true;
    }
    if kept
        .get("auto_stop")
        .and_then(|a| a.get("state"))
        .and_then(Value::as_str)
        == Some("pending")
    {
        let fresh =
            crate::prefs::summarize_auto_stop(ctx.prefs.resolved(id).get("auto_stop"), ctx.now);
        if kept.get("auto_stop") != Some(&fresh) {
            return true;
        }
    }
    if let Some(q) = kept.get("quota_status") {
        if q.get("reset_at")
            .and_then(Value::as_str)
            .and_then(crate::jsv::date_parse)
            .is_some_and(|ms| ms <= ctx.now as f64)
        {
            return true;
        }
        if q.get("snapshot_state").and_then(Value::as_str) == Some("fresh")
            && q.get("state").and_then(Value::as_str) != Some("unprobeable")
            && q.get("checked_at")
                .and_then(Value::as_str)
                .and_then(crate::jsv::date_parse)
                .is_some_and(|ms| ctx.now as f64 - ms > 3_600_000.0)
        {
            return true;
        }
    }
    false
}

impl GeminiPanel {
    /// Only the topology reader for this panel's control socket supplies samples. Use the
    /// start of its read, since a reply arriving after a mutation can still predate it.
    pub fn observe_host_list(&self, started: Instant, body: Vec<u8>) {
        let mut st = self.inv.lock();
        if st.require_after.is_some_and(|at| started <= at) || st.inflight.is_some() {
            return;
        }
        st.require_after = Some(started);
        st.host_sample = Some((started, body));
    }

    /// `envOwnerOf(envId)`.
    pub fn env_owner_of(&self, env_id: &str) -> Option<String> {
        self.deps.owners.as_ref().and_then(|o| o.get_owner(env_id))
    }

    fn supplier_of(&self, env_id: &str) -> Option<Value> {
        self.deps
            .supplier_tags
            .as_ref()
            .map(|s| s.get(env_id).unwrap_or(Value::Null))
    }

    /// One snapshot of every per-environment collaborator for an inventory request.
    pub(crate) fn inventory_ctx(
        &self,
        raw_envs: &Value,
        env_ids: &[String],
        slots: Option<Arc<SlotReadBatch>>,
        proxies: Option<Arc<ProxySnapshot>>,
    ) -> InvCtx {
        let shared_slash24_envs = match (raw_envs.as_array(), proxies.as_deref()) {
            (Some(rows), Some(pool)) => {
                shared_slash24_env_ids(rows, pool, |id| self.env_owner_of(id))
            }
            _ => std::collections::HashSet::new(),
        };
        InvCtx {
            now: self.now(),
            prefs: self.deps.prefs.snapshot(),
            suppliers: self.deps.supplier_tags.as_ref().map(|s| s.map()),
            runtime: self.deps.scheduler.environment_restrictions(env_ids),
            reset_priority: self.deps.scheduler.reset_priority(),
            inflight: env_ids
                .iter()
                .filter_map(|id| self.deps.scheduler.inflight_of(id).map(|v| (id.clone(), v)))
                .collect(),
            proxies,
            shared_slash24_envs,
            slots,
        }
    }

    /// One copy of the proxy pool for an inventory load: the pool's own point-in-time snapshot
    /// (one lock, bounded wait) when it offers one, else a per-request memo over the live pool.
    pub(crate) async fn proxy_snapshot(&self) -> Option<Arc<ProxySnapshot>> {
        let pool = self.deps.proxy_pool.clone()?;
        let inner = match pool.snapshot(POOL_SNAPSHOT_WAIT).await {
            Some(copy) => copy,
            None => pool,
        };
        Some(Arc::new(ProxySnapshot::new(inner)))
    }

    /// `toEnvView(value, opts)`.
    pub(crate) fn to_env_view(
        &self,
        value: &Value,
        opts: ToEnvOpts<'_>,
    ) -> Result<Value, PanelError> {
        let id = value.get("id").and_then(Value::as_str).unwrap_or("");
        let ctx = opts.ctx;
        let runtime = match ctx.and_then(|c| c.runtime.get(id)) {
            Some(r) => r.clone(),
            None => self.deps.scheduler.environment_restriction(id),
        };
        let rf = |k: &str| runtime.get(k).cloned().unwrap_or(Value::Null);
        let truthy_or_null = |v: Value| if truthy(&v) { v } else { Value::Null };
        let supplier_tag = match (opts.supplier_tag, ctx.and_then(|c| c.suppliers.as_ref())) {
            (Some(t), _) => self
                .deps
                .supplier_tags
                .as_ref()
                .map(|_| t.unwrap_or(Value::Null)),
            (None, Some(map)) => Some(map.get(trim(id)).cloned().unwrap_or(Value::Null)),
            (None, None) => self.supplier_of(id),
        };
        let now = ctx.map_or_else(|| self.now(), |c| c.now);
        let batch = ctx.and_then(|c| c.slots.as_deref());
        let slot_identity = match batch {
            Some(b) => b.identities.get(id).cloned(),
            None => self.deps.slot_sync.slot_identity(id),
        };
        let credential_lifecycle = match opts.credential_lifecycle {
            Some(v) => Some(v),
            None if self.deps.slot_sync.has_lifecycle() => Some(
                match batch {
                    Some(b) => b.lifecycle_summary(id, now),
                    None => self.deps.slot_sync.lifecycle_summary(id),
                }
                .unwrap_or(Value::Null),
            ),
            None => None,
        };
        let billing_restarted = match batch {
            Some(b) => b.billing_restarted.contains(id),
            None => self.deps.slot_sync.billing_restarted(id),
        };
        let (stored, mut pref, global) = match ctx {
            Some(c) => (
                c.prefs.get(id),
                c.prefs.resolved(id),
                c.prefs.get_config().clone(),
            ),
            None => {
                let prefs = &self.deps.prefs;
                (prefs.get(id), prefs.resolved(id), prefs.get_config())
            }
        };
        if let Value::Object(m) = &mut pref {
            m.insert(
                "subscription_expires_account".into(),
                stored["subscription_expires_account"].clone(),
            );
        }
        let owner = match opts.owner_user_id {
            Some(o) => o,
            None => self.env_owner_of(id),
        };
        let pool: Option<&dyn ProxyPoolView> = match ctx.and_then(|c| c.proxies.as_deref()) {
            Some(p) => Some(p),
            None => self.deps.proxy_pool.as_deref(),
        };
        let input = EnvViewInput {
            id: opts.id,
            proxy_id: opts.proxy_id,
            proxy_pool: pool,
            with_proxy_ready: opts.with_proxy_ready,
            billing_ready: self.deps.billing.is_some(),
            owner_user_id: owner,
            usage: opts.usage,
            inflight: match ctx {
                Some(c) => c.inflight.get(id).cloned(),
                None => self.deps.scheduler.inflight_of(id),
            },
            reset_priority: ctx.map(|c| c.reset_priority),
            scheduler: Some(self.deps.scheduler.as_ref()),
            now_ms: now,
            slot_pref: Some(pref),
            global_config: Some(global),
            restriction: rf("restriction"),
            circuit: rf("circuit"),
            live_unschedulable: truthy_or_null(rf("liveUnschedulable")),
            live_node: truthy_or_null(rf("liveNode")),
            supplier_tag,
            slot_identity,
            credential_lifecycle,
            billing_restarted,
            credential_aggregate: opts.credential_aggregate,
            credential_history: opts.credential_history,
            lifetime_accounts: opts.lifetime,
            shared_slash24: opts.shared_slash24
                || ctx.is_some_and(|c| c.shared_slash24_envs.contains(id)),
            catalog: self.deps.catalog.as_ref(),
            profiles: self.deps.profiles.as_ref(),
        };
        environment_view(value, &input)
    }

    /// `indexGeminiBillingAccountsAsync(requestLog, { bypass, envIds })`.
    pub(crate) async fn billing_index(&self, bypass: bool, env_ids: &[String]) -> BillingIndex {
        let Some(b) = self.deps.billing.as_ref() else {
            return BillingIndex::default();
        };
        let stats = b.billing_stats(bypass).await;
        let (by_env, lifetime) = index_billing(stats.as_ref(), env_ids);
        BillingIndex::new(by_env, lifetime)
    }

    fn compute_overlay(&self, raw_envs: &Value, ctx: &InvCtx) -> Overlay {
        let global = Value::Array(vec![
            Value::Bool(
                ctx.prefs.get_config()["telemetry_enabled"]
                    .as_bool()
                    .unwrap_or(false),
            ),
            Value::Bool(ctx.reset_priority),
        ]);
        let mut items = vec![global.clone()];
        let mut rows = HashMap::new();
        let pool: Option<&dyn ProxyPoolView> = ctx.proxies.as_deref().map(|p| p as _);
        for raw in raw_envs.as_array().map(Vec::as_slice).unwrap_or_default() {
            let Some(id) = raw.get("id").filter(|v| truthy(v)) else {
                continue;
            };
            let id = crate::jsv::to_js_string(id);
            let owner = normalize_owner_id(self.env_owner_of(&id).as_deref());
            let supplier = ctx
                .suppliers
                .as_ref()
                .and_then(|s| s.get(trim(&id)).cloned())
                .unwrap_or(Value::Null);
            let runtime = ctx.runtime.get(&id);
            let rf = |k: &str| {
                runtime
                    .and_then(|r| r.get(k))
                    .cloned()
                    .unwrap_or(Value::Null)
            };
            let proxy_id = raw.get("proxy_id").and_then(Value::as_str).unwrap_or("");
            let proxy_digest =
                pool.and_then(|pool| inventory_proxy_url(Some(pool), proxy_id, owner.as_deref()));
            let proxy_row = pool.and_then(|pool| {
                proxy_record_for(pool, proxy_id, owner.as_deref())
                    .or_else(|| pool.with_auth(proxy_id))
            });
            let risk_flags =
                proxy_risk_flags_for(proxy_row.as_ref(), ctx.shared_slash24_envs.contains(&id));
            let row = Value::Array(vec![
                Value::from(id.clone()),
                owner.map_or(Value::Null, Value::from),
                supplier,
                proxy_digest.map_or(Value::Null, |u| Value::from(sha256_hex(&u))),
                Value::Array(risk_flags.into_iter().map(Value::from).collect()),
                ctx.inflight.get(&id).cloned().unwrap_or(Value::Null),
                ctx.prefs.resolved(&id),
                ctx.prefs.get(&id)["subscription_expires_account"].clone(),
                rf("restriction"),
                rf("circuit"),
                rf("liveUnschedulable"),
                stamp_live_node(rf("liveNode")),
            ]);
            rows.insert(id, row.to_string());
            items.push(row);
        }
        Overlay {
            stamp: Value::Array(items).to_string(),
            global: global.to_string(),
            rows,
        }
    }

    /// The non-overlay inputs of one environment's view (`rawRowKeys` + `billingRowKeys`).
    fn row_key(&self, value: &Value, id: &str, billing: &BillingIndex, ctx: &InvCtx) -> String {
        let batch = ctx.slots.as_deref();
        let lifecycle = batch.and_then(|b| b.lifecycles.get(id));
        let archive_key = lifecycle
            .and_then(|l| l.get("credential_key"))
            .filter(|v| truthy(v))
            .map(crate::jsv::to_js_string);
        let archive: Vec<Value> = [
            Some(id.to_owned()),
            archive_key,
            Some(format!("gemini:slot:{id}")),
        ]
        .into_iter()
        .flatten()
        .map(|k| billing.lifetime_of(&k).cloned().unwrap_or(Value::Null))
        .collect();
        Value::Array(vec![
            value.clone(),
            billing.get(id).cloned().unwrap_or(Value::Null),
            batch
                .and_then(|b| b.identities.get(id).cloned())
                .unwrap_or(Value::Null),
            lifecycle.cloned().unwrap_or(Value::Null),
            Value::Bool(batch.is_some_and(|b| b.billing_restarted.contains(id))),
            Value::Array(archive),
        ])
        .to_string()
    }

    #[allow(clippy::too_many_arguments)]
    fn project_entry(
        &self,
        at: i64,
        raw_view: Arc<Value>,
        subscription: Option<Value>,
        billing: Arc<BillingIndex>,
        overlay: Overlay,
        ctx: &InvCtx,
        previous: Option<&InvEntry>,
    ) -> Result<InvEntry, PanelError> {
        let envs = raw_view
            .get("environments")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        // Views are reused row by row across reprojections and fresh `list` responses alike:
        // adding one account renders that account only instead of all 50+.
        let reuse = previous.filter(|p| p.overlay_global == overlay.global);
        let mut views_by_id = HashMap::new();
        let mut row_keys = HashMap::new();
        let mut env_views = Vec::with_capacity(envs.len());
        for value in envs {
            let id = value
                .get("id")
                .filter(|v| truthy(v))
                .map(crate::jsv::to_js_string);
            let key = id
                .as_deref()
                .map(|id| self.row_key(value, id, &billing, ctx));
            if let (Some(r), Some(id), Some(key)) = (reuse, id.as_deref(), key.as_deref())
                && let Some(kept) = r.views_by_id.get(id)
                && r.overlay_rows.get(id) == overlay.rows.get(id)
                && let Some((prev_key, rendered)) = r.row_keys.get(id)
                && prev_key == key
                && !row_needs_reproject(kept, id, *rendered, ctx)
            {
                views_by_id.insert(id.to_owned(), kept.clone());
                row_keys.insert(id.to_owned(), (prev_key.clone(), *rendered));
                env_views.push(kept.clone());
                continue;
            }
            let env_id = id.clone().unwrap_or_default();
            let view = self.to_env_view(
                value,
                ToEnvOpts {
                    with_proxy_ready: true,
                    usage: gemini_usage_view(billing.get(&env_id)),
                    lifetime: Some(&billing.lifetime),
                    ctx: Some(ctx),
                    ..ToEnvOpts::default()
                },
            )?;
            if let (Some(id), Some(key)) = (id, key) {
                views_by_id.insert(id.clone(), view.clone());
                row_keys.insert(id, (key, ctx.now));
            }
            env_views.push(view);
        }
        let mut inv = Map::new();
        inv.insert("available".into(), Value::Bool(true));
        let pick = |k: &str, set: &[&str]| {
            raw_view
                .get(k)
                .and_then(Value::as_str)
                .filter(|s| set.contains(s))
                .map(Value::from)
        };
        inv.insert(
            "payload_state".into(),
            pick("payload_state", PAYLOAD_STATES).unwrap_or_else(|| Value::from("unknown")),
        );
        if raw_view.get("payload_mode").and_then(Value::as_str) == Some("crag_subscription") {
            inv.insert("payload_mode".into(), Value::from("crag_subscription"));
        }
        inv.insert(
            "payload_issue".into(),
            pick("payload_issue", PAYLOAD_ISSUES).unwrap_or(Value::Null),
        );
        inv.insert(
            "release_activated".into(),
            match raw_view.get("release_activated") {
                Some(Value::Bool(b)) => Value::Bool(*b),
                _ => Value::Null,
            },
        );
        inv.insert(
            "oauth_runtime_issue".into(),
            pick("oauth_runtime_issue", OAUTH_ISSUES).unwrap_or(Value::Null),
        );
        if let Some(s) = subscription.as_ref().filter(|s| truthy(s)) {
            inv.insert("crag_subscription".into(), s.clone());
        }
        inv.insert("environments".into(), Value::Array(env_views));
        let mut body = Map::new();
        body.insert("ok".into(), Value::Bool(true));
        body.insert("data".into(), Value::Object(inv));
        let body = Value::Object(body);
        let etag = compute_etag(&body);
        Ok(InvEntry {
            at,
            raw_view,
            subscription,
            billing,
            slots: ctx.slots.clone(),
            proxies: ctx.proxies.clone(),
            overlay_stamp: overlay.stamp,
            overlay_global: overlay.global,
            overlay_rows: overlay.rows,
            views_by_id,
            row_keys,
            body,
            etag,
        })
    }

    fn swr_ms(&self) -> i64 {
        self.deps.inventory_swr_ms.map_or(2_000, |v| v.max(0))
    }

    // A single poll can spend seconds in catalog projection, cloning and ETag computation.
    // Keep the permit in the blocking task even if the HTTP caller times out.
    async fn inventory_work<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl FnOnce(&Self) -> Result<T, PanelError> + Send + 'static,
    ) -> Result<T, PanelError> {
        let permit = tokio::time::timeout(
            INVENTORY_LOAD_TIMEOUT,
            self.inventory_cpu.clone().acquire_owned(),
        )
        .await
        .map_err(|_| PanelError::host("gemini_host_timeout", 504))?
        .map_err(|_| PanelError::host("gemini_host_unavailable", 503))?;
        let panel = self.clone();
        vm2_panel::swr::spawn_blocking_load(move || {
            let _permit = permit;
            work(&panel)
        })
        .await
        .map_err(|_| PanelError::host("gemini_host_unavailable", 503))?
    }

    fn stale_ms(&self) -> i64 {
        let swr = self.swr_ms();
        if swr > 0 {
            (swr * 2).max(INVENTORY_STALE_FLOOR_MS)
        } else {
            0
        }
    }

    /// `loadBaseInventory(forceRefresh)` as one unregistered build (tests and direct callers).
    #[cfg(test)]
    async fn load_base_inventory(
        self: Arc<Self>,
        force_refresh: bool,
    ) -> Result<Arc<InvEntry>, PanelError> {
        let (epoch, seq) = self.inv.lock().next_ticket();
        self.load_inventory(force_refresh, epoch, seq).await
    }

    /// One inventory build registered as `(load_epoch, seq)`.
    async fn load_inventory(
        self: Arc<Self>,
        force_refresh: bool,
        load_epoch: u64,
        seq: u64,
    ) -> Result<Arc<InvEntry>, PanelError> {
        let started = Instant::now();
        let crag = self.deps.crag.clone();
        let sample = {
            let mut st = self.inv.lock();
            if load_epoch == st.epoch {
                st.require_after = Some(Instant::now());
                let use_sample = !force_refresh && st.has_fresh_sample(self.swr_ms());
                st.host_sample.take().filter(|_| use_sample)
            } else {
                None
            }
        };
        let mut sample_age = 0;
        let mut view = if let Some(sub) = crag.as_ref().filter(|s| s.has_sync_pending()) {
            let _ = sub.recover().await;
            self.deps.host.call("list", empty()).await?
        } else if let Some((at, body)) = sample {
            sample_age = at.elapsed().as_millis() as i64;
            serde_json::from_slice(&body).map_err(|_| PanelError::protocol())?
        } else {
            self.deps.host.call("list", empty()).await?
        };
        if !matches!(view.get("environments"), Some(Value::Array(_))) {
            return Err(PanelError::protocol());
        }
        if let Some(sub) = crag.as_ref() {
            if view.get("payload_mode").and_then(Value::as_str) == Some("crag_subscription") {
                let envs = view["environments"].as_array().cloned().unwrap_or_default();
                let bound = sub
                    .reconcile_environment_seats(&envs, Some("crag_subscription"))
                    .await;
                if !bound.is_empty() {
                    view = self.deps.host.call("list", empty()).await?;
                    if !matches!(view.get("environments"), Some(Value::Array(_))) {
                        return Err(PanelError::protocol());
                    }
                }
            }
        }
        let host_list_ms = started.elapsed().as_millis();
        let env_ids: Vec<String> = view["environments"]
            .as_array()
            .map(|l| {
                l.iter()
                    .map(|e| {
                        e.get("id")
                            .map(crate::jsv::to_js_string)
                            .unwrap_or_default()
                    })
                    .collect()
            })
            .unwrap_or_default();
        let live_ids = env_ids_of(&view["environments"]);
        let billing_started = Instant::now();
        let (subscription, billing, slots, proxies) = futures_util::future::join4(
            async {
                match crag.as_ref() {
                    Some(sub) => sub.status(false).await.ok(),
                    None => None,
                }
            },
            self.billing_index(force_refresh, &env_ids),
            self.deps.slot_sync.read_batch(&live_ids),
            self.proxy_snapshot(),
        )
        .await;
        let billing_ms = billing_started.elapsed().as_millis();
        let pg_queries = slots.as_ref().map_or(0, |b| b.queries);
        let envs = live_ids.len();
        // An overlay-only refresh has no new host metadata to persist.
        if let Some(rows) = view["environments"].as_array() {
            self.deps.slot_sync.sync_for_read(rows, true);
        }
        let (entry, overlay_ms, project_ms) = self
            .inventory_work(move |panel| {
                let overlay_started = Instant::now();
                let ctx = panel.inventory_ctx(
                    &view["environments"],
                    &live_ids,
                    slots.map(Arc::new),
                    proxies,
                );
                let overlay = panel.compute_overlay(&view["environments"], &ctx);
                let overlay_ms = overlay_started.elapsed().as_millis();
                let previous = if force_refresh {
                    None
                } else {
                    let st = panel.inv.lock();
                    st.last.clone().or_else(|| st.previous.clone())
                };
                let project_started = Instant::now();
                let entry = Arc::new(panel.project_entry(
                    ctx.now - sample_age,
                    Arc::new(view),
                    subscription,
                    Arc::new(billing),
                    overlay,
                    &ctx,
                    previous.as_deref(),
                )?);
                Ok((entry, overlay_ms, project_started.elapsed().as_millis()))
            })
            .await?;
        let total_ms = started.elapsed().as_millis();
        if total_ms >= INVENTORY_SLOW_MS {
            tracing::warn!(
                envs,
                total_ms,
                host_list_ms,
                billing_ms,
                overlay_ms,
                project_ms,
                pg_queries,
                "[gemini] slow inventory load"
            );
        } else {
            tracing::debug!(
                envs,
                total_ms,
                host_list_ms,
                billing_ms,
                overlay_ms,
                project_ms,
                pg_queries,
                "[gemini] inventory load"
            );
        }
        let cache = self.swr_ms() > 0;
        self.inv.lock().publish(load_epoch, seq, &entry, cache);
        Ok(entry)
    }

    /// [`Self::load_inventory`] bounded by [`INVENTORY_LOAD_TIMEOUT`].
    async fn bounded_load(
        self: Arc<Self>,
        force_refresh: bool,
        epoch: u64,
        seq: u64,
    ) -> Result<Arc<InvEntry>, PanelError> {
        match tokio::time::timeout(
            INVENTORY_LOAD_TIMEOUT,
            self.load_inventory(force_refresh, epoch, seq),
        )
        .await
        {
            Ok(out) => out,
            Err(_) => {
                tracing::warn!(
                    timeout_ms = INVENTORY_LOAD_TIMEOUT.as_millis() as u64,
                    "[gemini] inventory load timed out"
                );
                Err(PanelError::host("gemini_host_timeout", 504))
            }
        }
    }

    /// Register and start the one shared build (caller holds the `inv` lock). It runs as its own
    /// task, so a caller that disconnects neither cancels it for the other waiters nor leaves
    /// `inflight` pointing at a dead future: the task's [`InflightGuard`] clears its own
    /// registration on every exit, including a panic, so the next caller starts a fresh build.
    fn register_load(self: &Arc<Self>, st: &mut InvState, forced: bool) -> SharedLoad {
        let (epoch, seq) = st.next_ticket();
        let me = self.clone();
        let task = vm2_panel::swr::spawn_load(async move {
            let _guard = InflightGuard {
                panel: me.clone(),
                seq,
            };
            me.bounded_load(forced, epoch, seq).await
        });
        let fut = async move {
            match task.await {
                Ok(out) => out,
                Err(_) => Err(PanelError::host("gemini_host_unavailable", 503)),
            }
        }
        .boxed()
        .shared();
        st.inflight = Some(InvLoad {
            seq,
            forced,
            fut: fut.clone(),
        });
        fut
    }

    /// The build a caller shares: a forced (`refresh=1`) caller joins only a forced build of the
    /// current epoch, so it never answers with rows rendered before its request; any other caller
    /// joins whatever build is in flight.
    fn join_or_register(self: &Arc<Self>, forced: bool) -> SharedLoad {
        let mut st = self.inv.lock();
        if let Some(l) = st.inflight.as_ref()
            && (l.forced || !forced)
        {
            return l.fut.clone();
        }
        if forced {
            st.epoch += 1;
        }
        self.register_load(&mut st, forced)
    }

    fn refresh_overlay(&self, base: Arc<InvEntry>) -> Result<Arc<InvEntry>, PanelError> {
        let ids = env_ids_of(&base.raw_view["environments"]);
        // The load's own pool copy: a cache hit costs no pool lock at all.
        let ctx = self.inventory_ctx(
            &base.raw_view["environments"],
            &ids,
            base.slots.clone(),
            base.proxies.clone(),
        );
        let current = self.compute_overlay(&base.raw_view["environments"], &ctx);
        let any_row_expired = base.row_keys.iter().any(|(id, (_, rendered))| {
            base.views_by_id
                .get(id)
                .is_some_and(|kept| row_needs_reproject(kept, id, *rendered, &ctx))
        });
        if current.stamp != base.overlay_stamp || any_row_expired {
            let re = Arc::new(self.project_entry(
                base.at,
                base.raw_view.clone(),
                base.subscription.clone(),
                base.billing.clone(),
                current,
                &ctx,
                Some(&base),
            )?);
            let mut st = self.inv.lock();
            if st.cache.as_ref().is_some_and(|c| Arc::ptr_eq(c, &base)) {
                st.cache = Some(re.clone());
                st.last = Some(re.clone());
            }
            drop(st);
            return Ok(re);
        }
        Ok(base)
    }

    /// `GET /api/panel/gemini`.
    pub(super) async fn inventory(
        self: &Arc<Self>,
        req: &PanelRequest,
    ) -> Result<PanelAnswer, PanelError> {
        let bypass = req.query("refresh").as_deref() == Some("1");
        let filter_owner = match req.query("owner_user_id") {
            Some(raw) if !raw.is_empty() => normalize_owner_id(Some(&raw)),
            _ => None,
        };
        let filter_supplier = match req.query("supplier_id") {
            Some(raw) if !raw.is_empty() => Some(crate::jsv::trim(&raw).to_owned()),
            _ => None,
        };
        let swr = self.swr_ms();
        let (base, cache_status): (Arc<InvEntry>, &str) = if swr > 0 && !bypass {
            enum Plan {
                Use(Arc<InvEntry>, &'static str),
                Await(SharedLoad, &'static str),
            }
            // Register under the same lock so concurrent panel and integration reads share a build.
            let plan = {
                let mut st = self.inv.lock();
                let now = self.now();
                let age = st.cache.as_ref().map(|c| (now - c.at).max(0));
                let degraded = req.integration && st.refresh_failed;
                match (st.cache.clone(), age) {
                    (Some(c), Some(a)) if a <= swr => {
                        Plan::Use(c, if degraded { "stale-error" } else { "hit" })
                    }
                    (Some(c), Some(a)) if a <= self.stale_ms() && !st.has_fresh_sample(swr) => {
                        // Stale-while-revalidate: the refresh is the same single registration a
                        // miss would share, and nobody waits on it here.
                        if st.inflight.is_none() {
                            drop(self.register_load(&mut st, false));
                        }
                        Plan::Use(c, if degraded { "stale-error" } else { "stale" })
                    }
                    _ => match &st.inflight {
                        Some(l) => Plan::Await(l.fut.clone(), "hit"),
                        None => Plan::Await(self.register_load(&mut st, false), "miss"),
                    },
                }
            };
            match plan {
                Plan::Use(entry, status) => (
                    self.inventory_work(move |p| p.refresh_overlay(entry))
                        .await?,
                    status,
                ),
                Plan::Await(f, status) => (f.await?, status),
            }
        } else if bypass {
            // `refresh=1`: concurrent forced refreshes share one forced build.
            let entry = self.join_or_register(true).await?;
            (entry, "bypass")
        } else {
            // No SWR window configured: every request builds (nothing is cached to share).
            let (epoch, seq) = self.inv.lock().next_ticket();
            let entry = self.clone().bounded_load(false, epoch, seq).await?;
            (entry, "miss")
        };
        let full = base.body["data"].clone();
        let (inventory, body, etag) = if filter_owner.is_some() || filter_supplier.is_some() {
            let suppliers = filter_supplier
                .as_ref()
                .and(self.deps.supplier_tags.as_ref())
                .map(|t| t.map());
            let envs = full["environments"].as_array().cloned().unwrap_or_default();
            let visible: Vec<Value> = envs
                .into_iter()
                .filter(|env| {
                    let id = env.get("id").and_then(Value::as_str).unwrap_or("");
                    filter_owner
                        .as_ref()
                        .is_none_or(|o| self.env_owner_of(id).as_ref() == Some(o))
                        && filter_supplier.as_ref().is_none_or(|s| {
                            suppliers
                                .as_ref()
                                .and_then(|t| t.get(trim(id)))
                                .and_then(|t| t.get("supplier_id").and_then(Value::as_str))
                                == Some(s.as_str())
                        })
                })
                .collect();
            let mut inv = full.as_object().cloned().unwrap_or_default();
            inv.insert("environments".into(), Value::Array(visible));
            let inv = Value::Object(inv);
            let mut body = Map::new();
            body.insert("ok".into(), Value::Bool(true));
            body.insert("data".into(), inv.clone());
            let etag = derive_etag(
                &base.etag,
                "f",
                &[
                    filter_owner.as_deref().unwrap_or(""),
                    filter_supplier.as_deref().unwrap_or(""),
                ],
            );
            (inv, Value::Object(body), etag)
        } else {
            (full, base.body.clone(), Some(base.etag.clone()))
        };
        let key = inventory_key_of(&req.raw_url);
        let now = self.now();
        {
            // `last` identifies the exact accepted projection, including overlay changes and
            // loads with SWR disabled. A superseded response belongs only to its own caller.
            let st = self.inv.lock();
            if st
                .last
                .as_ref()
                .is_some_and(|entry| Arc::ptr_eq(entry, &base))
            {
                self.last_good.remember(key, now, inventory);
            }
        }
        Ok(send_cached_json(req, body, etag, Some(cache_status)))
    }

    /// `GET /api/panel/gemini/environments/:id`.
    pub(super) async fn environment_detail(
        &self,
        req: &PanelRequest,
        id: &str,
    ) -> Result<PanelAnswer, PanelError> {
        let bypass = req.query("refresh").as_deref() == Some("1");
        let host_env = self
            .deps
            .host
            .call("get", crate::answer::obj([("id", Value::from(id))]))
            .await?;
        let billing = self.billing_index(bypass, &[id.to_owned()]).await;
        self.deps
            .slot_sync
            .sync_for_read(std::slice::from_ref(&host_env), false);
        let lc_detail = self.deps.slot_sync.lifecycle_detail(id);
        let view = self.to_env_view(
            &host_env,
            ToEnvOpts {
                id: Some(id),
                with_proxy_ready: true,
                usage: gemini_usage_view(billing.get(id)),
                lifetime: Some(&billing.lifetime),
                credential_lifecycle: lc_detail
                    .as_ref()
                    .and_then(|d| d.get("credential_lifecycle").cloned()),
                credential_aggregate: lc_detail
                    .as_ref()
                    .and_then(|d| d.get("credential_aggregate").cloned()),
                credential_history: lc_detail
                    .as_ref()
                    .and_then(|d| d.get("credential_history").cloned()),
                ..ToEnvOpts::default()
            },
        )?;
        let mut body = Map::new();
        body.insert("ok".into(), Value::Bool(true));
        body.insert("data".into(), view);
        Ok(send_cached_json(req, Value::Object(body), None, None))
    }
}

pub(super) fn is_inventory(req: &PanelRequest) -> bool {
    req.method == "GET" && req.path == PANEL_PATH
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collab::{SchedulerView, SlotSync};
    use crate::panel::GeminiPanelDeps;
    use async_trait::async_trait;
    use serde_json::json;
    use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

    const ENVS: usize = 60;
    const PROXIES: usize = 100;

    fn env_id(i: usize) -> String {
        format!("gemini-{i:024x}")
    }

    struct Host;

    #[async_trait]
    impl crate::host_api::HostApi for Host {
        async fn call(&self, op: &str, _payload: Value) -> Result<Value, PanelError> {
            assert_eq!(op, "list");
            let envs: Vec<Value> = (0..ENVS)
                .map(|i| {
                    json!({
                        "id": env_id(i),
                        "name": format!("g-{i:02}"),
                        "proxy_id": format!("px-{}", i % PROXIES),
                        "auth_state": "authorized",
                        "auth_method": "oauth",
                        "models_discovered": true,
                        "account": { "email": format!("g{i}@example.com") },
                    })
                })
                .collect();
            Ok(json!({ "environments": envs, "payload_state": "installed" }))
        }
    }

    struct NoMaint;

    #[test]
    fn missing_test_model_rotates_through_visible_candidates_then_wraps() {
        struct Groups;
        #[async_trait]
        impl SchedulerView for Groups {
            fn quota_group(&self, model: &str) -> Option<String> {
                Some(
                    if model.starts_with("gemini-") {
                        "gemini"
                    } else {
                        "3p"
                    }
                    .to_owned(),
                )
            }
        }
        let mut deps = GeminiPanelDeps::new(Arc::new(Host), Arc::new(NoMaint));
        deps.scheduler = Arc::new(Groups);
        let panel = GeminiPanel::new(deps);
        let env =
            json!({"models":["gemini-hydrogen", "gemini-4-neon", "gemini-helium", "gemini-image"]});
        let next = |last: &str| panel.next_probe_model(&env, Some(last), &[], 10);
        assert_eq!(next("gemini-4-neon").as_deref(), Some("gemini-helium"));
        assert_eq!(next("gemini-helium").as_deref(), Some("gemini-hydrogen"));
        assert_eq!(next("gemini-hydrogen").as_deref(), Some("gemini-4-neon"));
        let groups = [json!({"scope":{"id":"gemini"},"recovery":{"next_probe_at_ms":304385802}})];
        let mut inventory = json!({"models":["gemini-helium", "gemini-4-hydrogen", "gemini-3.1-flash-image", "gemini-nano-banana-3"]});
        assert!(
            panel
                .next_probe_model(&inventory, None, &groups, 220002)
                .is_none()
        );
        inventory["models"]
            .as_array_mut()
            .unwrap()
            .push(json!("claude-sonnet"));
        assert_eq!(
            panel
                .next_probe_model(&inventory, None, &groups, 220002)
                .as_deref(),
            Some("claude-sonnet")
        );
    }

    #[async_trait]
    impl crate::panel::MaintenanceApi for NoMaint {
        async fn call(
            &self,
            _op: crate::gemini_host::maintenance::MaintenanceOp,
            _body: Value,
        ) -> Result<Value, crate::gemini_host::error::GeminiError> {
            Ok(json!({}))
        }
    }

    #[derive(Default)]
    struct Pool {
        lists: AtomicUsize,
        auths: AtomicUsize,
    }

    impl ProxyPoolView for Pool {
        fn proxies(&self, owner: Option<&str>) -> Vec<Value> {
            self.lists.fetch_add(1, Ordering::Relaxed);
            if owner.is_some() {
                return Vec::new();
            }
            (0..PROXIES)
                .map(|i| json!({ "id": format!("px-{i}"), "enabled": true, "status": "ok" }))
                .collect()
        }
        fn with_auth(&self, id: &str) -> Option<Value> {
            self.auths.fetch_add(1, Ordering::Relaxed);
            Some(json!({ "url": format!("socks5h://198.51.100.7:{}", 1000 + id.len()) }))
        }
    }

    /// One cooling node whose `cooldown_left_ms` follows the clock (as `live_snapshot` does).
    struct Sched {
        clock: Arc<AtomicI64>,
        snapshots: AtomicUsize,
        single: AtomicUsize,
    }

    impl Sched {
        fn restriction(&self, id: &str) -> Value {
            let now = self.clock.load(Ordering::Relaxed);
            let until = 1_800_000_000_000_i64;
            if id != env_id(0) || now >= until {
                return json!({ "restriction": null, "circuit": null, "liveNode": null });
            }
            json!({
                "restriction": { "reason": "cooldown", "text": "冷却中", "until": until },
                "circuit": null,
                "liveUnschedulable": null,
                "liveNode": {
                    "source": "rust-live",
                    "in_cooldown": true,
                    "cooldown_until_ms": until,
                    "cooldown_left_ms": until - now,
                    "model_cooldowns": [{
                        "model_scope": "gemini-3-pro",
                        "reason": "rate_limited",
                        "cooldown_until_ms": until,
                        "cooldown_left_ms": until - now,
                    }],
                },
            })
        }
    }

    #[async_trait]
    impl SchedulerView for Sched {
        fn environment_restriction(&self, env_id: &str) -> Value {
            self.single.fetch_add(1, Ordering::Relaxed);
            self.restriction(env_id)
        }
        fn environment_restrictions(&self, env_ids: &[String]) -> HashMap<String, Value> {
            self.snapshots.fetch_add(1, Ordering::Relaxed);
            env_ids
                .iter()
                .map(|id| (id.clone(), self.restriction(id)))
                .collect()
        }
    }

    #[derive(Default)]
    struct Slots {
        batches: AtomicUsize,
        single: AtomicUsize,
    }

    impl SlotSync for Slots {
        fn read_batch<'a>(
            &'a self,
            env_ids: &'a [String],
        ) -> futures_util::future::BoxFuture<'a, Option<SlotReadBatch>> {
            self.batches.fetch_add(1, Ordering::Relaxed);
            let identities = env_ids
                .iter()
                .enumerate()
                .map(|(i, id)| {
                    (
                        id.clone(),
                        json!({ "slot_code": format!("g-{i:02}"), "slot_seq": i + 1 }),
                    )
                })
                .collect();
            Box::pin(async move {
                Some(SlotReadBatch {
                    billing_restarted: Default::default(),
                    identities,
                    lifecycles: HashMap::new(),
                    format_lifecycle: |_, _| None,
                    queries: 2,
                })
            })
        }
        fn slot_identity(&self, _env_id: &str) -> Option<Value> {
            self.single.fetch_add(1, Ordering::Relaxed);
            None
        }
        fn has_lifecycle(&self) -> bool {
            true
        }
        fn lifecycle_summary(&self, _env_id: &str) -> Option<Value> {
            self.single.fetch_add(1, Ordering::Relaxed);
            None
        }
    }

    struct Fixture {
        panel: Arc<GeminiPanel>,
        clock: Arc<AtomicI64>,
        sched: Arc<Sched>,
        slots: Arc<Slots>,
        pool: Arc<Pool>,
    }

    fn fixture() -> Fixture {
        let clock = Arc::new(AtomicI64::new(1_790_000_000_000));
        let sched = Arc::new(Sched {
            clock: clock.clone(),
            snapshots: AtomicUsize::new(0),
            single: AtomicUsize::new(0),
        });
        let slots = Arc::new(Slots::default());
        let pool = Arc::new(Pool::default());
        let mut deps = GeminiPanelDeps::new(Arc::new(Host), Arc::new(NoMaint));
        let c = clock.clone();
        deps.clock = Arc::new(move || c.load(Ordering::Relaxed));
        deps.scheduler = sched.clone();
        deps.slot_sync = slots.clone();
        deps.proxy_pool = Some(pool.clone());
        Fixture {
            panel: Arc::new(GeminiPanel::new(deps)),
            clock,
            sched,
            slots,
            pool,
        }
    }

    async fn get(p: &Arc<GeminiPanel>) -> PanelAnswer {
        let ans = p
            .inventory(&PanelRequest::new("GET", PANEL_PATH))
            .await
            .expect("inventory");
        assert_eq!(ans.status, 200, "{:?}", ans.body);
        ans
    }

    #[tokio::test]
    async fn inventory_keeps_disabled_environments_without_a_proxy() {
        let f = fixture();
        let list = json!({"environments": [
            {"id":env_id(0), "auth_state":"authorized", "proxy_id":"px-0"},
            {"id":env_id(1), "auth_state":"disabled", "proxy_id":null},
            {"id":env_id(2), "auth_state":"disabled"}
        ]});
        f.panel
            .observe_host_list(Instant::now(), serde_json::to_vec(&list).unwrap());

        let answer = get(&f.panel).await;
        let data = &answer.body.as_ref().unwrap()["data"];
        assert_eq!(data["available"], true);
        let rows = data["environments"].as_array().unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["auth_state"], "authorized");
        assert_eq!(rows[0]["proxy_id"], "px-0");
        assert_eq!(rows[0]["proxy_ready"], true);
        for row in &rows[1..] {
            assert_eq!(row["auth_state"], "disabled");
            assert_eq!(row["status"], "disabled");
            assert_eq!(row["schedulable"], false);
            assert_eq!(row.get("proxy_id"), Some(&Value::Null));
            assert_eq!(row["proxy_ready"], false);
        }
    }

    #[tokio::test]
    async fn inventory_observer_sees_the_new_generation_after_invalidation() {
        let f = fixture();
        get(&f.panel).await;
        let epoch = f.panel.inv.lock().epoch;
        let panel = Arc::downgrade(&f.panel);
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        f.panel.on_inventory_invalidated(Arc::new(move || {
            let panel = panel.upgrade().unwrap();
            let state = panel.inv.try_lock().unwrap();
            assert_eq!(state.epoch, epoch + 1);
            assert!(state.cache.is_none());
            counter.fetch_add(1, Ordering::Relaxed);
        }));
        f.panel.invalidate_inventory_cache(Some("env-1"));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn inventory_reads_each_collaborator_once_per_request_not_per_environment() {
        let f = fixture();
        let ans = get(&f.panel).await;
        let envs = ans.body.as_ref().unwrap()["data"]["environments"]
            .as_array()
            .unwrap()
            .len();
        assert_eq!(envs, ENVS);
        // One live snapshot, one slot batch, and no per-row fallbacks.
        assert_eq!(f.sched.snapshots.load(Ordering::Relaxed), 1);
        assert_eq!(f.sched.single.load(Ordering::Relaxed), 0);
        assert_eq!(f.slots.batches.load(Ordering::Relaxed), 1);
        assert_eq!(f.slots.single.load(Ordering::Relaxed), 0);
        // The proxy list is read once per owner and each proxy's credentials once, although the
        // overlay digest and the view both resolve every environment's proxy.
        assert_eq!(f.pool.lists.load(Ordering::Relaxed), 1);
        assert_eq!(f.pool.auths.load(Ordering::Relaxed), ENVS.min(PROXIES));
        let first = &ans.body.as_ref().unwrap()["data"]["environments"][1];
        assert_eq!(first["slot_code"], json!("g-01"), "{first}");
        assert_eq!(first["proxy_ready"], json!(true), "{first}");
    }

    #[tokio::test]
    async fn a_cooldown_countdown_alone_keeps_the_cached_inventory_and_its_etag() {
        let f = fixture();
        let a = get(&f.panel).await;
        assert_eq!(a.header("X-Snapshot-Cache"), Some("miss"));
        let cached = f.panel.inv.lock().cache.clone().unwrap();
        // 1.5 s later only `cooldown_left_ms` moved: the cached projection is served as is (no
        // re-render of the cooling rows), with the same ETag.
        f.clock.fetch_add(1_500, Ordering::Relaxed);
        let b = get(&f.panel).await;
        assert_eq!(b.header("X-Snapshot-Cache"), Some("hit"));
        assert_eq!(a.header("ETag"), b.header("ETag"));
        let still = f.panel.inv.lock().cache.clone().unwrap();
        assert!(
            Arc::ptr_eq(&cached, &still),
            "countdown alone re-projected the inventory"
        );
        // The cooldown ending (restriction gone) still re-renders the row.
        f.clock.store(1_800_000_000_001, Ordering::Relaxed);
        let c = get(&f.panel).await;
        assert_ne!(a.header("ETag"), c.header("ETag"));
    }

    #[tokio::test]
    async fn the_panel_poll_interval_is_served_from_the_stale_window() {
        let f = fixture();
        get(&f.panel).await;
        // The panel polls every 5 s: past the 2 s fresh window the cached inventory is served
        // stale (refreshed in the background) instead of a synchronous reload.
        f.clock.fetch_add(5_000, Ordering::Relaxed);
        let b = get(&f.panel).await;
        assert_eq!(b.header("X-Snapshot-Cache"), Some("stale"));
    }

    #[tokio::test]
    async fn a_fresh_load_reuses_unchanged_rows_and_rerenders_once_they_age_out() {
        let f = fixture();
        let a = get(&f.panel).await;
        let first = f.panel.inv.lock().last.clone().unwrap();
        // A write fences the old response but keeps fingerprint-matched rows for the new list.
        f.clock.fetch_add(1_000, Ordering::Relaxed);
        f.panel.invalidate_inventory_cache(Some(&env_id(0)));
        assert!(f.panel.inv.lock().last.is_none());
        let b = f.panel.clone().load_base_inventory(false).await.unwrap();
        let reused = b
            .row_keys
            .values()
            .filter(|(_, at)| *at == first.at)
            .count();
        assert_eq!(reused, ENVS, "unchanged rows keep their render time");
        assert_eq!(a.header("ETag").unwrap(), b.etag);
        f.clock.fetch_add(VIEW_REUSE_MAX_AGE_MS, Ordering::Relaxed);
        let c = f.panel.clone().load_base_inventory(false).await.unwrap();
        assert!(c.row_keys.values().all(|(_, at)| *at > first.at));
    }

    #[tokio::test]
    async fn refresh_bypass_skips_old_row_reuse() {
        let f = fixture();
        let _ = get(&f.panel).await;
        let first_at = f.panel.inv.lock().last.clone().unwrap().at;
        // 1s later a forced refresh (`refresh=1`) must NOT reuse rows rendered at `first_at`.
        f.clock.fetch_add(1_000, Ordering::Relaxed);
        let req = PanelRequest::new("GET", &format!("{PANEL_PATH}?refresh=1"));
        let ans = f.panel.inventory(&req).await.expect("refresh");
        assert_eq!(ans.header("X-Snapshot-Cache"), Some("bypass"));
        let entry = f.panel.inv.lock().last.clone().unwrap();
        assert!(
            entry.row_keys.values().all(|(_, at)| *at > first_at),
            "bypass must re-render every row rather than reusing prior rows"
        );
    }

    #[tokio::test]
    async fn hit_reprojects_pending_auto_stop_and_aged_rows_even_when_stamp_matches() {
        let f = fixture();
        // Set a pending auto_stop on env-1 whose due_at is 30s in the future.
        let start = f.clock.load(Ordering::Relaxed);
        let due_iso = crate::jsv::iso((start + 30_000) as f64).unwrap();
        let mut patch = Map::new();
        patch.insert(
            "auto_stop".into(),
            json!({
                "state": "pending",
                "reason": "quota_exhausted",
                "detected_at": crate::jsv::iso(start as f64).unwrap(),
                "due_at": due_iso,
            }),
        );
        f.panel
            .deps
            .prefs
            .patch(&env_id(1), &patch)
            .expect("patch auto_stop");
        let a = get(&f.panel).await;
        let rem_a =
            a.body.as_ref().unwrap()["data"]["environments"][1]["auto_stop"]["remaining_sec"]
                .as_i64()
                .unwrap();
        assert_eq!(rem_a, 30);

        // 1.5s later: still within SWR fresh window (2s) and overlay stamp is identical,
        // yet remaining_sec ticked down from 30 -> 29, so the hit must re-project that row.
        f.clock.fetch_add(1_500, Ordering::Relaxed);
        let b = get(&f.panel).await;
        assert_eq!(b.header("X-Snapshot-Cache"), Some("hit"));
        let rem_b =
            b.body.as_ref().unwrap()["data"]["environments"][1]["auto_stop"]["remaining_sec"]
                .as_i64()
                .unwrap();
        assert_eq!(
            rem_b, 29,
            "pending auto_stop remaining_sec must not freeze on hit"
        );

        // Carry-over reuse age test: at t + 8s do a background load that reuses env-2 (rendered at start),
        // then at t + 11s hit the cache (3s after base.at, so stale window): env-2 is >10s old and
        // must re-project even though overlay_stamp is unchanged.
        f.clock.store(start + 8_000, Ordering::Relaxed);
        let mid = f.panel.clone().load_base_inventory(false).await.unwrap();
        assert_eq!(mid.row_keys.get(&env_id(2)).unwrap().1, start);
        f.clock
            .store(start + VIEW_REUSE_MAX_AGE_MS + 1_000, Ordering::Relaxed);
        let _ = get(&f.panel).await;
        let after = f.panel.inv.lock().cache.clone().unwrap();
        assert!(
            after.row_keys.get(&env_id(2)).unwrap().1 > start,
            "aged row (> VIEW_REUSE_MAX_AGE_MS) must re-project on cache hit/stale"
        );
    }

    /// A host whose `list` returns `n` environments after `delay`, counting calls.
    struct SlowHost {
        n: usize,
        delay: std::time::Duration,
        lists: AtomicUsize,
    }

    #[async_trait]
    impl crate::host_api::HostApi for SlowHost {
        async fn call(&self, op: &str, _payload: Value) -> Result<Value, PanelError> {
            assert_eq!(op, "list");
            self.lists.fetch_add(1, Ordering::Relaxed);
            tokio::time::sleep(self.delay).await;
            let envs: Vec<Value> = (0..self.n)
                .map(|i| {
                    json!({
                        "id": env_id(i),
                        "name": format!("g-{i:03}"),
                        "proxy_id": format!("px-{}", i % PROXIES),
                        "auth_state": "authorized",
                        "auth_method": "oauth",
                        "models_discovered": true,
                        "account": { "email": format!("g{i}@example.com") },
                    })
                })
                .collect();
            Ok(json!({ "environments": envs, "payload_state": "installed" }))
        }
    }

    /// The live proxy pool as production sees it: every direct read has to take the pool lock,
    /// which a prober or panel write holds across its PostgreSQL save (`per_call`), while
    /// `snapshot()` hands one point-in-time copy to the whole load.
    struct BusyPool {
        live: Pool,
        per_call: std::time::Duration,
        snapshots: AtomicUsize,
        offers_snapshot: bool,
    }

    impl ProxyPoolView for BusyPool {
        fn proxies(&self, owner: Option<&str>) -> Vec<Value> {
            std::thread::sleep(self.per_call);
            self.live.proxies(owner)
        }
        fn with_auth(&self, id: &str) -> Option<Value> {
            std::thread::sleep(self.per_call);
            self.live.with_auth(id)
        }
        fn snapshot(
            &self,
            _wait: std::time::Duration,
        ) -> futures_util::future::BoxFuture<'_, Option<Arc<dyn ProxyPoolView>>> {
            Box::pin(async move {
                if !self.offers_snapshot {
                    return None;
                }
                self.snapshots.fetch_add(1, Ordering::Relaxed);
                Some(Arc::new(Pool::default()) as Arc<dyn ProxyPoolView>)
            })
        }
    }

    fn busy_panel(
        n: usize,
        list_delay: std::time::Duration,
        offers_snapshot: bool,
    ) -> (Arc<GeminiPanel>, Arc<SlowHost>, Arc<BusyPool>) {
        let host = Arc::new(SlowHost {
            n,
            delay: list_delay,
            lists: AtomicUsize::new(0),
        });
        let pool = Arc::new(BusyPool {
            live: Pool::default(),
            per_call: std::time::Duration::from_millis(5),
            snapshots: AtomicUsize::new(0),
            offers_snapshot,
        });
        let mut deps = GeminiPanelDeps::new(host.clone(), Arc::new(NoMaint));
        deps.slot_sync = Arc::new(Slots::default());
        deps.proxy_pool = Some(pool.clone());
        (Arc::new(GeminiPanel::new(deps)), host, pool)
    }

    /// Blocker 1 (2.0.233 cutover): 126 environments took 71.7 s → 478.6 s of `overlay_ms`
    /// because every environment's proxy lookup (overlay digest and view) took the busy pool
    /// lock again, and every cache hit rebuilt that lookup from the live pool. One load must now
    /// take exactly one pool copy, render from memory, and a hit must not touch the pool at all.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_126_env_inventory_takes_one_pool_copy_and_its_hits_take_none() {
        const N: usize = 126;
        let (panel, host, pool) = busy_panel(N, std::time::Duration::ZERO, true);
        let started = Instant::now();
        let a = get(&panel).await;
        let miss_ms = started.elapsed().as_millis();
        assert_eq!(a.header("X-Snapshot-Cache"), Some("miss"));
        let rows = a.body.as_ref().unwrap()["data"]["environments"]
            .as_array()
            .unwrap();
        assert_eq!(rows.len(), N);
        assert_eq!(rows[7]["proxy_ready"], json!(true), "{}", rows[7]);
        assert_eq!(pool.snapshots.load(Ordering::Relaxed), 1);
        assert_eq!(pool.live.lists.load(Ordering::Relaxed), 0, "live pool read");
        assert_eq!(pool.live.auths.load(Ordering::Relaxed), 0, "live pool read");

        let started = Instant::now();
        for _ in 0..20 {
            let b = get(&panel).await;
            assert_eq!(b.header("X-Snapshot-Cache"), Some("hit"));
        }
        let hit_ms = started.elapsed().as_millis() / 20;
        assert_eq!(
            pool.snapshots.load(Ordering::Relaxed),
            1,
            "a hit took a pool copy"
        );
        assert_eq!(pool.live.lists.load(Ordering::Relaxed), 0);
        assert_eq!(pool.live.auths.load(Ordering::Relaxed), 0);
        assert_eq!(host.lists.load(Ordering::Relaxed), 1);

        // Before: the same 126-env load over the live pool (no snapshot) pays one pool lock per
        // distinct proxy lookup (the pre-fix hit path paid it again on every hit, since it built
        // a fresh lookup per request).
        let (old, _, old_pool) = busy_panel(N, std::time::Duration::ZERO, false);
        let started = Instant::now();
        get(&old).await;
        let old_miss_ms = started.elapsed().as_millis();
        let old_reads = old_pool.live.lists.load(Ordering::Relaxed)
            + old_pool.live.auths.load(Ordering::Relaxed);
        eprintln!(
            "BENCH gemini inventory envs={N} pool_lock=5ms: before load={old_miss_ms}ms \
             live_pool_locks={old_reads} (per load and per hit); after miss={miss_ms}ms \
             hit={hit_ms}ms live_pool_locks=0 pool_copies=1"
        );
        assert!(
            old_reads > PROXIES,
            "baseline did not exercise the live pool"
        );
        assert!(miss_ms < 1_000, "126-env miss took {miss_ms} ms");
        assert!(hit_ms < 100, "126-env hit took {hit_ms} ms");
    }

    /// N concurrent callers on a cold cache share ONE host `list` (int-read-cache-v2 parity), and
    /// callers that disconnect mid-build neither cancel it for the others nor leak `inflight`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_cold_callers_share_one_build_and_disconnects_do_not_cancel_it() {
        let (panel, host, pool) = busy_panel(126, std::time::Duration::from_millis(200), true);
        let mut keep = Vec::new();
        let mut gone = Vec::new();
        for i in 0..64 {
            let p = panel.clone();
            let h = tokio::spawn(async move { get(&p).await.header("ETag").map(str::to_owned) });
            if i % 8 == 0 {
                gone.push(h);
            } else {
                keep.push(h);
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        for h in &gone {
            h.abort();
        }
        let mut etags = std::collections::HashSet::new();
        for h in keep {
            etags.insert(h.await.unwrap());
        }
        assert_eq!(etags.len(), 1, "callers saw different builds");
        assert_eq!(
            host.lists.load(Ordering::Relaxed),
            1,
            "one build per cold miss"
        );
        assert_eq!(pool.snapshots.load(Ordering::Relaxed), 1);
        assert!(panel.inv.lock().inflight.is_none(), "inflight leaked");
        assert!(panel.inv.lock().cache.is_some());
    }

    /// A wedged host fails the load at its timeout instead of parking callers forever.
    #[tokio::test(start_paused = true)]
    async fn a_wedged_host_list_fails_the_load_at_its_timeout() {
        let (panel, _host, _pool) = busy_panel(4, std::time::Duration::from_secs(3_600), true);
        let err = panel
            .inventory(&PanelRequest::new("GET", PANEL_PATH))
            .await
            .map(|_| ())
            .expect_err("timed out");
        assert_eq!(err.status(), Some(504), "{err:?}");
        assert_eq!(err.code(), "gemini_host_timeout");
        assert!(panel.inv.lock().inflight.is_none());
    }

    /// A host whose `list` replies are scripted per call: `Panic` unwinds the build task,
    /// `Version(n, delay)` answers after `delay` with every env named `v<n>`.
    enum Step {
        Panic,
        Version(u32, std::time::Duration),
    }

    struct ScriptedHost {
        steps: Mutex<std::collections::VecDeque<Step>>,
        lists: AtomicUsize,
    }

    #[async_trait]
    impl crate::host_api::HostApi for ScriptedHost {
        async fn call(&self, op: &str, _payload: Value) -> Result<Value, PanelError> {
            assert_eq!(op, "list");
            self.lists.fetch_add(1, Ordering::SeqCst);
            let step = self
                .steps
                .lock()
                .pop_front()
                .unwrap_or(Step::Version(99, std::time::Duration::ZERO));
            let (v, delay) = match step {
                Step::Panic => panic!("scripted host panic"),
                Step::Version(v, d) => (v, d),
            };
            tokio::time::sleep(delay).await;
            let envs: Vec<Value> = (0..2)
                .map(|i| {
                    json!({
                        "id": env_id(i),
                        "name": format!("v{v}"),
                        "proxy_id": format!("px-{i}"),
                        "auth_state": "authorized",
                    })
                })
                .collect();
            Ok(json!({ "environments": envs, "payload_state": "installed" }))
        }
    }

    fn scripted_panel(
        steps: Vec<Step>,
        clock: Arc<AtomicI64>,
    ) -> (Arc<GeminiPanel>, Arc<ScriptedHost>) {
        let host = Arc::new(ScriptedHost {
            steps: Mutex::new(steps.into()),
            lists: AtomicUsize::new(0),
        });
        let mut deps = GeminiPanelDeps::new(host.clone(), Arc::new(NoMaint));
        deps.slot_sync = Arc::new(Slots::default());
        let c = clock.clone();
        deps.clock = Arc::new(move || c.load(Ordering::Relaxed));
        (Arc::new(GeminiPanel::new(deps)), host)
    }

    fn version_of(ans: &PanelAnswer) -> String {
        ans.body.as_ref().unwrap()["data"]["environments"][0]["name"]
            .as_str()
            .unwrap_or("")
            .to_owned()
    }

    #[tokio::test]
    async fn scheduler_list_is_reused_only_when_fresh_and_started_after_the_write() {
        let clock = Arc::new(AtomicI64::new(1_790_000_000_000));
        let (panel, host) = scripted_panel(vec![], clock.clone());
        let raw = |name| {
            serde_json::to_vec(&json!({
                "environments": [{"id":env_id(0),"name":name,"auth_state":"authorized","proxy_id":"px-0"}],
                "payload_state":"installed"
            }))
            .unwrap()
        };
        panel.observe_host_list(Instant::now(), raw("first"));
        assert_eq!(version_of(&get(&panel).await), "first");
        clock.fetch_add(5_000, Ordering::Relaxed);
        panel.observe_host_list(Instant::now(), raw("second"));
        assert_eq!(version_of(&get(&panel).await), "second");
        assert_eq!(host.lists.load(Ordering::SeqCst), 0);
        let before = Instant::now();
        panel.observe_host_list(before, raw("old"));
        panel.invalidate_inventory_cache(Some(&env_id(0)));
        panel.observe_host_list(before, raw("late"));
        assert_eq!(version_of(&get(&panel).await), "v99");
        assert_eq!(host.lists.load(Ordering::SeqCst), 1);
    }

    /// Round 25 P1-1: a build that panics must not leave its failed shared future registered.
    /// Before, every later caller re-awaited that dead future (permanent 503, never a host call).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn r25_p1_1_a_panicking_build_unregisters_and_the_retry_rebuilds() {
        let clock = Arc::new(AtomicI64::new(1_790_000_000_000));
        let (panel, host) = scripted_panel(
            vec![Step::Panic, Step::Version(1, std::time::Duration::ZERO)],
            clock,
        );
        let err = panel
            .inventory(&PanelRequest::new("GET", PANEL_PATH))
            .await
            .map(|_| ())
            .expect_err("the panicking build fails");
        assert_eq!(err.status(), Some(503), "{err:?}");
        assert!(
            panel.inv.lock().inflight.is_none(),
            "a panicking build must clear its own registration"
        );
        let ans = get(&panel).await;
        assert_eq!(ans.header("X-Snapshot-Cache"), Some("miss"));
        assert_eq!(version_of(&ans), "v1");
        assert_eq!(
            host.lists.load(Ordering::SeqCst),
            2,
            "the retry built again"
        );
        assert!(panel.inv.lock().inflight.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn r26_p2_2_late_cold_read_cannot_roll_back_timeout_fallback() {
        let clock = Arc::new(AtomicI64::new(1_790_000_000_000));
        let (panel, host) = scripted_panel(
            vec![
                Step::Version(1, std::time::Duration::from_secs(5)),
                Step::Version(2, std::time::Duration::ZERO),
            ],
            clock,
        );
        let first = panel.clone();
        let cold = tokio::spawn(async move { get(&first).await });
        tokio::task::yield_now().await;
        assert_eq!(host.lists.load(Ordering::SeqCst), 1);
        let forced = panel
            .inventory(&PanelRequest::new(
                "GET",
                &format!("{PANEL_PATH}?refresh=1"),
            ))
            .await
            .unwrap();
        assert_eq!(version_of(&forced), "v2");
        assert_eq!(version_of(&cold.await.unwrap()), "v1");
        let stale = panel.last_good.failure_answer(
            "",
            &PanelError::host("gemini_host_timeout", 504),
            panel.now(),
        );
        assert_eq!(version_of(&stale), "v2");
        assert_eq!(version_of(&get(&panel).await), "v2");
    }

    /// Round 25 P1-1: a slow background (stale) refresh v2 that finishes after a newer forced
    /// foreground build v3 must not replace v3 in the cache.
    #[tokio::test(start_paused = true)]
    async fn r25_p1_1_a_late_background_build_never_overwrites_a_newer_one() {
        let clock = Arc::new(AtomicI64::new(1_790_000_000_000));
        let (panel, host) = scripted_panel(
            vec![
                Step::Version(1, std::time::Duration::ZERO),
                Step::Version(2, std::time::Duration::from_secs(5)),
                Step::Version(3, std::time::Duration::ZERO),
            ],
            clock.clone(),
        );
        assert_eq!(version_of(&get(&panel).await), "v1");
        // Age v1 into the stale window: the next read serves v1 and starts background v2.
        clock.fetch_add(3_000, Ordering::Relaxed);
        let stale = get(&panel).await;
        assert_eq!(stale.header("X-Snapshot-Cache"), Some("stale"));
        assert_eq!(version_of(&stale), "v1");
        tokio::task::yield_now().await;
        // A forced refresh does not join the (pre-refresh) background build: it builds v3.
        let forced = panel
            .inventory(&PanelRequest::new(
                "GET",
                &format!("{PANEL_PATH}?refresh=1"),
            ))
            .await
            .expect("forced");
        assert_eq!(forced.header("X-Snapshot-Cache"), Some("bypass"));
        assert_eq!(version_of(&forced), "v3");
        // Let background v2 finish: it must not publish over v3.
        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
        assert_eq!(host.lists.load(Ordering::SeqCst), 3);
        let after = get(&panel).await;
        assert_eq!(after.header("X-Snapshot-Cache"), Some("hit"));
        assert_eq!(
            version_of(&after),
            "v3",
            "an older build replaced a newer one"
        );
        assert!(panel.inv.lock().inflight.is_none());
    }

    /// Round 25 P1-1 (the reported interleaving): a stale read starts background v2; once the
    /// cache expires, a foreground read must join that same build instead of starting a second
    /// one (before: a second foreground build v3 published, then the late v2 replaced it).
    #[tokio::test(start_paused = true)]
    async fn r25_p1_1_an_expired_read_joins_the_background_build_instead_of_racing_it() {
        let clock = Arc::new(AtomicI64::new(1_790_000_000_000));
        let (panel, host) = scripted_panel(
            vec![
                Step::Version(1, std::time::Duration::ZERO),
                Step::Version(2, std::time::Duration::from_secs(5)),
                Step::Version(3, std::time::Duration::ZERO),
            ],
            clock.clone(),
        );
        assert_eq!(version_of(&get(&panel).await), "v1");
        clock.fetch_add(3_000, Ordering::Relaxed);
        assert_eq!(get(&panel).await.header("X-Snapshot-Cache"), Some("stale"));
        tokio::task::yield_now().await;
        // Past the stale window: no cache to serve, the background build is still running.
        clock.fetch_add(INVENTORY_STALE_FLOOR_MS + 1_000, Ordering::Relaxed);
        let fg = get(&panel).await;
        assert_eq!(
            version_of(&fg),
            "v2",
            "the foreground read joined the background build"
        );
        assert_eq!(
            host.lists.load(Ordering::SeqCst),
            2,
            "no second concurrent build"
        );
        let after = get(&panel).await;
        assert_eq!(after.header("X-Snapshot-Cache"), Some("hit"));
        assert_eq!(version_of(&after), "v2");
        assert!(panel.inv.lock().inflight.is_none());
    }

    /// Round 25 P1-1: publication is monotonic in the registration sequence and fenced by the
    /// epoch captured at registration.
    #[test]
    fn r25_p1_1_publish_requires_current_epoch_and_a_newer_sequence() {
        let entry = |v: &str| {
            Arc::new(InvEntry {
                at: 0,
                raw_view: Arc::new(Value::Null),
                subscription: None,
                billing: Arc::new(BillingIndex::default()),
                slots: None,
                proxies: None,
                overlay_stamp: String::new(),
                overlay_global: String::new(),
                overlay_rows: HashMap::new(),
                views_by_id: HashMap::new(),
                row_keys: HashMap::new(),
                body: Value::Null,
                etag: v.to_owned(),
            })
        };
        let mut st = InvState::default();
        let (e_old, s_old) = st.next_ticket();
        let (e_new, s_new) = st.next_ticket();
        assert!(st.publish(e_new, s_new, &entry("new"), true));
        assert!(!st.publish(e_old, s_old, &entry("old"), true), "older seq");
        assert_eq!(st.cache.as_ref().unwrap().etag, "new");
        let (e3, s3) = st.next_ticket();
        st.invalidate(false);
        assert!(
            !st.publish(e3, s3, &entry("pre-write"), true),
            "write since registration"
        );
        assert!(st.cache.is_none());
    }

    /// Round 25 P1-1: concurrent `refresh=1` callers share one forced build.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn r25_p1_1_concurrent_forced_refreshes_coalesce_into_one_build() {
        let clock = Arc::new(AtomicI64::new(1_790_000_000_000));
        let (panel, host) = scripted_panel(
            vec![Step::Version(7, std::time::Duration::from_millis(200))],
            clock,
        );
        let mut joins = Vec::new();
        for _ in 0..16 {
            let p = panel.clone();
            joins.push(tokio::spawn(async move {
                let ans = p
                    .inventory(&PanelRequest::new(
                        "GET",
                        &format!("{PANEL_PATH}?refresh=1"),
                    ))
                    .await
                    .expect("forced");
                version_of(&ans)
            }));
        }
        for j in joins {
            assert_eq!(j.await.unwrap(), "v7");
        }
        assert_eq!(
            host.lists.load(Ordering::SeqCst),
            1,
            "16 forced refreshes => 1 build"
        );
        assert!(panel.inv.lock().inflight.is_none());
    }

    #[test]
    fn stamp_live_node_drops_only_the_countdowns() {
        let live = json!({
            "in_cooldown": true,
            "cooldown_until_ms": 9,
            "cooldown_left_ms": 3,
            "model_cooldowns": [{ "model_scope": "m", "cooldown_until_ms": 9, "cooldown_left_ms": 3 }],
        });
        assert_eq!(
            stamp_live_node(live),
            json!({
                "in_cooldown": true,
                "cooldown_until_ms": 9,
                "model_cooldowns": [{ "model_scope": "m", "cooldown_until_ms": 9 }],
            })
        );
        assert_eq!(stamp_live_node(Value::Null), Value::Null);
    }

    #[tokio::test]
    async fn environment_detail_and_stats_project_full_lifecycle_detail() {
        struct SingleHost;
        #[async_trait]
        impl crate::host_api::HostApi for SingleHost {
            async fn call(&self, op: &str, payload: Value) -> Result<Value, PanelError> {
                assert_eq!(op, "get");
                let id = payload["id"].as_str().unwrap_or("gemini-lc-1");
                Ok(json!({
                    "id": id,
                    "proxy_id": "px-0",
                    "auth_state": "authorized",
                    "status": "ready"
                }))
            }
        }
        struct FakeBilling;
        #[async_trait]
        impl crate::collab::BillingStats for FakeBilling {
            async fn billing_stats(&self, _bypass: bool) -> Option<Value> {
                Some(json!({ "accounts": [] }))
            }
            async fn cost_by_model(&self, _vm_id: &str) -> Option<Value> {
                Some(json!([]))
            }
            async fn vm_usage_stats(&self, _vm_id: &str, _days: i64) -> Option<Value> {
                Some(json!({ "days": [] }))
            }
        }
        struct DetailSlotSync;
        impl SlotSync for DetailSlotSync {
            fn has_lifecycle(&self) -> bool {
                true
            }
            fn lifecycle_detail(&self, env_id: &str) -> Option<Value> {
                Some(json!({
                    "credential_lifecycle": {
                        "lifecycle_id": "lc-cur",
                        "credential_key": "gemini:email:a@example.com",
                        "provider": "gemini",
                        "slot_id": format!("gemini:{env_id}"),
                        "status": "active",
                        "loaded_at": "2026-12-01T00:00:00.000Z",
                        "requests": 42,
                        "billed_requests": 40,
                        "actual_cost": 3.5,
                    },
                    "credential_aggregate": {
                        "credential_key": "gemini:email:a@example.com",
                        "lifecycles": 2,
                        "slot_count": 2,
                        "requests": 100,
                        "billed_requests": 96,
                        "actual_cost": 8.25,
                    },
                    "credential_history": [
                        {
                            "lifecycle_id": "lc-cur",
                            "credential_key": "gemini:email:a@example.com",
                            "provider": "gemini",
                            "slot_id": format!("gemini:{env_id}"),
                            "status": "active",
                            "loaded_at": "2026-12-01T00:00:00.000Z",
                            "requests": 42,
                            "billed_requests": 40,
                        },
                        {
                            "lifecycle_id": "lc-old",
                            "credential_key": "gemini:email:old@example.com",
                            "provider": "gemini",
                            "slot_id": format!("gemini:{env_id}"),
                            "status": "swapped",
                            "loaded_at": "2026-11-01T00:00:00.000Z",
                            "ended_at": "2026-12-01T00:00:00.000Z",
                            "requests": 18,
                            "billed_requests": 17,
                        }
                    ],
                }))
            }
        }

        let mut deps = GeminiPanelDeps::new(Arc::new(SingleHost), Arc::new(NoMaint));
        deps.billing = Some(Arc::new(FakeBilling));
        deps.slot_sync = Arc::new(DetailSlotSync);
        let panel = Arc::new(GeminiPanel::new(deps));

        let detail = panel
            .environment_detail(
                &PanelRequest::new("GET", "/api/panel/gemini/environments/gemini-lc-1"),
                "gemini-lc-1",
            )
            .await
            .expect("detail");
        assert_eq!(detail.status, 200);
        let d = &detail.body.as_ref().unwrap()["data"];
        assert_eq!(d["credential_lifecycle"]["billed_requests"], 40);
        assert_eq!(d["credential_aggregate"]["billed_requests"], 96);
        assert_eq!(d["credential_history"].as_array().unwrap().len(), 2);
        assert_eq!(d["credential_history"][1]["billed_requests"], 17);

        let stats = panel
            .handle(&PanelRequest::new(
                "GET",
                "/api/panel/gemini/environments/gemini-lc-1/stats",
            ))
            .await
            .expect("stats");
        assert_eq!(stats.status, 200);
        let s = &stats.body.as_ref().unwrap()["data"];
        assert_eq!(s["credential_lifecycle"]["billed_requests"], 40);
        assert_eq!(s["credential_aggregate"]["billed_requests"], 96);
        assert_eq!(s["credential_history"].as_array().unwrap().len(), 2);
    }
}
