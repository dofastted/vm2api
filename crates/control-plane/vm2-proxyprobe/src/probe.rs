//! The probe orchestration of `ProxyPool` (vm/proxy-pool.mjs) over the S5 pool:
//!
//! | Node | here |
//! |---|---|
//! | `probeOne` :2043, `_egressState` :2137 | [`ProbeLoop::probe_one`], [`ProbeLoop::egress_state`] |
//! | `_measureLatency` :2159 (serialised), `_measureLatencyMin` :2172 | [`ProbeLoop::measure_latency`] |
//! | `_probeSocks` :2193 | [`ProbeLoop::probe_socks`] |
//! | `_probeRow` :2421, `_probeAndApply` :2518, `probeById` :2537 | [`ProbeLoop::probe_row`], [`ProbeLoop::probe_by_id`] |
//! | `_probeSplit` :975, `_probeNodeSite` :999, `_probeNodeSites` :1055, `_applyNodeOnlyVerdict` :1071, `_probeControlAdvisory` :1147 | node-site methods |
//! | `probeAll` :2681, `probeAnthropicStale` :2660, `startScheduler` tick :2967 | [`ProbeLoop::probe_all`], [`ProbeLoop::probe_anthropic_stale`], [`ProbeLoop::tick`] |
//! | `probeAnthropicById` :2556, `_runAnthropicProbe` :2609 | [`ProbeLoop::probe_anthropic_by_id`] |
//! | `detectGeo` :2729, `detectGeoAll` :2784, `_applyGeoResult` :2820, `exitGeo` :2861 | geo methods |
//! | `probeLocalNode` :1382 | [`ProbeLoop::probe_local_node`] |
//!
//! Locking: the pool lives in the panel's `ProxyService` (one async mutex). Network I/O never
//! holds it; each verdict re-takes it, checks the row is still the same object (Node's
//! `stillCurrent`, [`vm2_slot::proxy_pool::Pool::row_identity`]) and applies through
//! `ExitController::probe_result` (row health + `proxy_cooldown` holds). **Nothing here moves a
//! binding or rewrites `vm.proxy`.**

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Map, Value, json};
use vm2_panel::handlers::proxies::ProxyService;
use vm2_slot::exit::bound_vm_ids_of;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::jscompat_local::time::iso_from_ms;
use vm2_slot::kind::str_or_empty;
use vm2_slot::naming::{is_local_egress_proxy, local_egress_id_for_node, local_egress_node_id};
use vm2_slot::proxy_pool::{
    ApplyOpts, ProbeResult, is_local_forwarder_host, is_remote_socks_probe_row, js_number,
    normalize_latency_value, sanitize_latency_error,
};
use vm2_slot::socks::{normalize_socks_host, proxy_blocked_reason, socks_proxy_url};

use crate::anthropic::{self, Exit, Target};
use crate::geo::GeoLookup;
use crate::handshake::{self, Creds, DnsId, Handshake, forwarder_targets};
use crate::latency::{LATENCY_TARGET_DEFAULT, LatencyProbe, Measured};
use crate::nodeio::{Clock, Dialer};
use crate::tls::Trust;

pub const LATENCY_SAMPLES: usize = 3;
pub const LATENCY_PROBE_CONCURRENCY: usize = 16;
pub const PROBE_REMOTE_STAGGER_MS: u64 = 400;
/// Maximum age of cached informational Anthropic TLS probe results (6 hours; auto-tick gated by env).
pub const ANTHROPIC_AUTO_MAX_AGE_MS: i64 = 6 * 3_600_000;

const ANTHROPIC_AUTO_PROBE_ENV: &str = "VM2_PROXY_ANTHROPIC_AUTO_PROBE";

/// Off unless the flag is `1`, `true` or `yes` (surrounding whitespace and case ignored).
fn parse_anthropic_auto_probe_flag(value: Option<&str>) -> bool {
    value.map(str::trim).is_some_and(|v| {
        v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes")
    })
}

fn anthropic_auto_probe_enabled() -> bool {
    parse_anthropic_auto_probe_flag(std::env::var(ANTHROPIC_AUTO_PROBE_ENV).ok().as_deref())
}

/// Maximum age of cached exit geo metadata before automatic background refresh (6 hours).
pub const GEO_AUTO_REFRESH_MAX_AGE_MS: i64 = 6 * 3_600_000;
/// Cap how many stale proxies are geo-refreshed per `ProbeLoop::tick()` to avoid hammering geo APIs.
pub const GEO_AUTO_REFRESH_MAX_PER_TICK: usize = 20;
/// Total wall-clock / clock-source budget per background `refresh_stale_geo` sweep (90 seconds).
pub const GEO_AUTO_REFRESH_BUDGET_MS: i64 = 90_000;
pub const GEO_SAVE_BATCH_SIZE: usize = 50;
/// Upper bound on in-memory `ip_drifts` entries to prevent unbounded growth across proxy churn.
const MAX_IP_DRIFT_RECORDS: usize = 512;
const LATENCY_KIND_HTTPS: &str = "https_ttfb";
const LATENCY_KIND_DIRECT: &str = "direct";

// ---------------------------------------------------------------------------------------- ports

/// `egressCheck(proxy)` result (`proxyEgressReadyAsync`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EgressCheck {
    pub ok: bool,
    pub pending: bool,
    pub reason: Option<String>,
}

impl EgressCheck {
    pub fn ok() -> Self {
        Self {
            ok: true,
            pending: false,
            reason: None,
        }
    }
    pub fn down(reason: &str) -> Self {
        Self {
            ok: false,
            pending: false,
            reason: Some(reason.into()),
        }
    }
    pub fn pending(reason: &str) -> Self {
        Self {
            ok: false,
            pending: true,
            reason: Some(reason.into()),
        }
    }
}

/// The control plane's egress helper of a row (`egressCheck` / `repairEgress`, server.mjs:926).
#[async_trait]
pub trait EgressHelper: Send + Sync {
    /// `proxyEgressReadyAsync(proxy, projectRoot)`.
    async fn check(&self, proxy: &JsObject) -> EgressCheck;
    /// `ensureProxyEgress(projectRoot, proxy, { shouldStart })`: (re)start the helper of this
    /// row. `should_start` is re-evaluated right before starting (Node passes a closure).
    async fn repair(&self, proxy: &JsObject, should_start: &(dyn Fn() -> bool + Send + Sync));
}

/// No helper port (Node without `egressCheck`): `{ ok: true, checked: false }`.
pub struct NoEgress;

#[async_trait]
impl EgressHelper for NoEgress {
    async fn check(&self, _proxy: &JsObject) -> EgressCheck {
        EgressCheck::ok()
    }
    async fn repair(&self, _proxy: &JsObject, _s: &(dyn Fn() -> bool + Send + Sync)) {}
}

/// Node-side facts (server.mjs:887-919): link state, node latency, the node's exit URL.
#[async_trait]
pub trait NodePort: Send + Sync {
    /// `clusterNodeIds()`.
    fn cluster_node_ids(&self) -> Vec<String>;
    /// `localExitHealth(nodeId)` → `{ ok, latency_ms }` / `{ pending, error }` / `{ ok: false, error }`.
    async fn local_exit_health(&self, node_id: &str) -> Value;
    /// `nodeLatencyProbe({ nodeId, proxy, target, timeoutMs })` (`None` = not configured: every
    /// slot then counts as control plane).
    async fn latency(
        &self,
        node_id: &str,
        proxy: &JsObject,
        target: &str,
        timeout_ms: Option<u64>,
    ) -> Option<Value>;
    fn has_latency_probe(&self) -> bool;
    /// `localExitUrl(nodeId)` → `nodeEgressProxyUrl(nodeId)`; `Err(code)` when unavailable.
    fn local_exit_url(&self, node_id: &str) -> Result<String, String>;
}

/// No cluster: every slot is a control-plane slot, node rows have no health source.
pub struct NoNodes;

#[async_trait]
impl NodePort for NoNodes {
    fn cluster_node_ids(&self) -> Vec<String> {
        Vec::new()
    }
    async fn local_exit_health(&self, _n: &str) -> Value {
        json!({ "ok": true, "latency_ms": Value::Null })
    }
    async fn latency(&self, _n: &str, _p: &JsObject, _t: &str, _ms: Option<u64>) -> Option<Value> {
        None
    }
    fn has_latency_probe(&self) -> bool {
        false
    }
    fn local_exit_url(&self, _n: &str) -> Result<String, String> {
        Err("node_egress_unavailable".into())
    }
}

/// Slots of a row grouped by node, in first-seen order.
pub type NodeGroups = Vec<(String, Vec<String>)>;

/// `usesHostEgress(vmId, proxyId)`.
pub type UsesHostEgressFn = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;

/// `vmNodeOf(vmId)`: `None` = no such slot, `Some(None)` = control plane, `Some(Some(n))` = node.
pub type VmSite = Arc<dyn Fn(&str) -> Option<Option<String>> + Send + Sync>;

// ---------------------------------------------------------------------------------------- state

/// One node's record for one row (`_nodeLatency` entry).
#[derive(Clone, Debug, PartialEq)]
pub struct NodeRec {
    pub status: String,
    pub latency_ms: Value,
    pub error: Value,
    pub at: String,
    pub consecutive_failures: i64,
    pub held: bool,
    pub synced: bool,
}

/// `_controlAdvisory` entry.
#[derive(Clone, Debug, PartialEq)]
pub struct Advisory {
    pub status: String,
    pub latency_ms: Value,
    pub error: Value,
    pub at: String,
    pub consecutive_failures: i64,
}

/// Recorded exit IP drift event observed during periodic or explicit geo detection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IpDriftRecord {
    pub proxy_id: String,
    pub prev_geo_ip: String,
    pub current_geo_ip: String,
    pub drifted_at: String,
    pub bound_vm_ids: Vec<String>,
}

/// Runtime state the Node pool keeps in memory (never saved).
#[derive(Default)]
pub struct ProbeState {
    pub node_latency: HashMap<String, Vec<(String, NodeRec)>>,
    pub control_advisory: HashMap<String, Advisory>,
    /// `_exitGeo` (`node:<id>` → geo).
    pub exit_geo: HashMap<String, Value>,
    /// Latest detected exit IP drift per proxy row.
    pub ip_drifts: HashMap<String, IpDriftRecord>,
    pub probing: bool,
    pub anthropic_sweeping: bool,
    pub geo_sweeping: bool,
}

/// Everything the loop needs.
pub struct ProbeDeps {
    pub dialer: Arc<dyn Dialer>,
    pub trust: Trust,
    pub latency: Arc<dyn LatencyProbe>,
    pub geo: Arc<dyn GeoLookup>,
    pub egress: Arc<dyn EgressHelper>,
    pub nodes: Arc<dyn NodePort>,
    pub vm_site: VmSite,
    /// `usesHostEgress(vmId, proxyId)` (control-plane slot, running/paused, bound to this row).
    pub uses_host_egress: UsesHostEgressFn,
    pub anthropic_target: Target,
    pub dns_id: DnsId,
    pub now: Clock,
    /// Sleep between remote rows (`PROBE_REMOTE_STAGGER_MS`; tests pass 0).
    pub stagger: Duration,
    /// Pool change notifications (Node `emit('change')`), e.g. the panel live stream.
    pub on_change: Arc<dyn Fn() + Send + Sync>,
    /// `console.warn` sink.
    pub warn: Arc<dyn Fn(&str) + Send + Sync>,
    /// Every schedule-hold side effect applied (`onDisableVm` / `onEnableVm`), for logs and tests.
    pub on_cascade: Arc<dyn Fn(&vm2_slot::proxy_pool::Cascade) + Send + Sync>,
}

/// The probe loop over the one `ProxyService`.
pub struct ProbeLoop {
    pub svc: Arc<ProxyService>,
    pub deps: ProbeDeps,
    pub state: parking_lot::Mutex<ProbeState>,
    /// Bounded concurrency lane for latency measurements across the proxy pool.
    latency_lane: tokio::sync::Semaphore,
    /// `_activeProbes`: one probe per row object at a time (keyed by row identity).
    active: tokio::sync::Mutex<HashMap<u64, Arc<tokio::sync::Mutex<Option<Value>>>>>,
    anthropic_active: tokio::sync::Mutex<HashMap<u64, Arc<tokio::sync::Mutex<Option<Value>>>>>,
}

fn jnull() -> Value {
    Value::Null
}

fn st_result(ok: bool, scope: &str, error: Option<&str>) -> Value {
    json!({ "ok": ok, "scope": scope, "error": error, "latency_ms": Value::Null })
}

/// `{ ok: false, scope: 'pending', error: 'probe_superseded', latency_ms: null }`.
fn superseded() -> Value {
    st_result(false, "pending", Some("probe_superseded"))
}

fn full_null(ok: bool, scope: &str, error: &str) -> Value {
    json!({
        "ok": ok, "scope": scope, "error": error,
        "latency_ms": Value::Null, "latency_kind": Value::Null, "latency_target": Value::Null,
        "latency_error": Value::Null, "endpoint_latency_ms": Value::Null,
    })
}

/// A row snapshot taken under the lock.
#[derive(Clone)]
pub struct RowSnap {
    pub row: JsObject,
    pub identity: u64,
    pub ipv6: bool,
    pub config: JsObject,
}

impl RowSnap {
    fn id(&self) -> String {
        str_or_empty(self.row.get("id"))
    }
    fn enabled(&self) -> bool {
        self.row.get("enabled").is_some_and(JsValue::truthy)
    }
    fn status(&self) -> String {
        str_or_empty(self.row.get("status"))
    }
    fn last_error_truthy(&self) -> bool {
        self.row.get("last_error").is_some_and(JsValue::truthy)
    }
    fn blocked(&self) -> Option<&'static str> {
        proxy_blocked_reason(Some(&JsValue::Object(self.row.clone())), self.ipv6)
    }
    fn local(&self) -> bool {
        is_local_egress_proxy(Some(&JsValue::Object(self.row.clone())))
    }
    /// `probe_timeout_ms || 8000`.
    fn timeout(&self) -> u64 {
        match self.config.get("probe_timeout_ms").filter(|v| v.truthy()) {
            Some(v) => js_number(Some(v)).max(0.0) as u64,
            None => 8000,
        }
    }
    /// `Number.isFinite(configured) && configured > 0 ? Math.max(1000, configured) : undefined`.
    fn latency_timeout(&self) -> Option<u64> {
        let n = js_number(self.config.get("probe_timeout_ms"));
        (n.is_finite() && n > 0.0).then(|| n.max(1000.0) as u64)
    }
    fn max_failures(&self) -> f64 {
        match self.config.get("max_failures").filter(|v| v.truthy()) {
            Some(v) => js_number(Some(v)),
            None => 2.0,
        }
    }
}

impl ProbeLoop {
    pub fn new(svc: Arc<ProxyService>, deps: ProbeDeps) -> Arc<Self> {
        Arc::new(Self {
            svc,
            deps,
            state: parking_lot::Mutex::new(ProbeState::default()),
            latency_lane: tokio::sync::Semaphore::new(LATENCY_PROBE_CONCURRENCY),
            active: tokio::sync::Mutex::new(HashMap::new()),
            anthropic_active: tokio::sync::Mutex::new(HashMap::new()),
        })
    }

    fn now(&self) -> i64 {
        (self.deps.now)()
    }

    fn iso_now(&self) -> String {
        iso_from_ms(self.now())
    }

    fn changed(&self) {
        (self.deps.on_change)();
    }

    // ------------------------------------------------------------------ pool access

    async fn snap(&self, id: &str) -> Option<RowSnap> {
        let mut ctl = self.svc.ctl.lock().await;
        let identity = ctl.pool.row_identity(id)?;
        let row = ctl.pool.pool.row(id)?.clone();
        let ipv6 = ctl.pool.config.get("ipv6_enabled") == Some(&JsValue::Bool(true));
        Some(RowSnap {
            row,
            identity,
            ipv6,
            config: ctl.pool.config.clone(),
        })
    }

    /// `stillCurrent()`: `this.state.proxies.includes(proxy)`.
    async fn still_current(&self, s: &RowSnap) -> bool {
        let mut ctl = self.svc.ctl.lock().await;
        ctl.pool.row_identity(&s.id()) == Some(s.identity)
    }

    async fn host_egress_vm_ids(&self, row: &JsObject) -> Vec<String> {
        let id = str_or_empty(row.get("id"));
        bound_vm_ids_of(row)
            .into_iter()
            .filter(|vm| (self.deps.uses_host_egress)(vm, &id))
            .collect()
    }

    /// Current host-egress slots of the row (re-read: Node reads the live row object).
    async fn host_egress_now(&self, id: &str) -> Vec<String> {
        let row = {
            let ctl = self.svc.ctl.lock().await;
            ctl.pool.pool.row(id).cloned()
        };
        match row {
            Some(r) => self.host_egress_vm_ids(&r).await,
            None => Vec::new(),
        }
    }

    /// `_applyProbeResult(p, result, opts)` under the lock, only while the row is the same object.
    /// Returns false when the row changed (Node would have returned `superseded` before applying).
    async fn apply(&self, s: &RowSnap, result: &Value, vm_ids: Option<Vec<String>>) -> bool {
        let Some(pr) = ProbeResult::from_js(&vm2_slot::json_bridge::from_serde(result)) else {
            return true;
        };
        let mut ctl = self.svc.ctl.lock().await;
        if ctl.pool.row_identity(&s.id()) != Some(s.identity) {
            return false;
        }
        let opts = ApplyOpts {
            no_cascade: false,
            vm_ids,
        };
        let cs = ctl.probe_result(&s.id(), &pr, &opts);
        drop(ctl);
        for c in &cs {
            (self.deps.on_cascade)(c);
        }
        self.changed();
        true
    }

    /// `this.save()`.
    async fn save(&self) {
        let ctl = self.svc.write_pool().await;
        if let Err(e) = self
            .svc
            .persistence
            .save(ctl.pool.rows(), &ctl.pool.config)
            .await
        {
            (self.deps.warn)(&format!("[proxy-pool] async PG save failed: {e}"));
        }
    }

    fn site_of(&self, vm_id: &str) -> Option<Option<String>> {
        if !self.deps.nodes.has_latency_probe() {
            return Some(None);
        }
        (self.deps.vm_site)(vm_id)
    }

    /// `_probeSplit(p)`.
    fn probe_split(&self, row: &JsObject) -> (Vec<String>, NodeGroups, usize) {
        let mut control = Vec::new();
        let mut nodes: Vec<(String, Vec<String>)> = Vec::new();
        let mut in_use = 0;
        for vm in bound_vm_ids_of(row) {
            let Some(site) = self.site_of(&vm) else {
                continue;
            };
            in_use += 1;
            match site {
                None => control.push(vm),
                Some(n) => match nodes.iter_mut().find(|(k, _)| *k == n) {
                    Some((_, l)) => l.push(vm),
                    None => nodes.push((n, vec![vm])),
                },
            }
        }
        (control, nodes, in_use)
    }

    /// `_measuringNodes(nodes)`: cluster nodes, then nodes hosting a slot (Set order).
    fn measuring_nodes(&self, nodes: &[(String, Vec<String>)]) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for n in self.deps.nodes.cluster_node_ids() {
            if !n.is_empty() && !out.contains(&n) {
                out.push(n);
            }
        }
        for (n, _) in nodes {
            if !out.contains(n) {
                out.push(n.clone());
            }
        }
        out
    }

    // ------------------------------------------------------------------ probeOne

    /// `_probeSocks(proxy)`.
    async fn probe_socks(&self, s: &RowSnap) -> Value {
        if let Some(b) = s.blocked() {
            return st_result(false, "policy", Some(b));
        }
        let host = normalize_socks_host(&str_or_empty(s.row.get("host")));
        if host.is_empty() {
            return json!({ "ok": false, "error": "invalid_proxy_host", "latency_ms": Value::Null });
        }
        let timeout = s.timeout();
        let port = js_number(s.row.get("port"));
        let port = if port.is_finite() && (0.0..=65535.0).contains(&port) {
            port as u16
        } else {
            0
        };
        let creds = Creds {
            username: str_or_empty(s.row.get("username")),
            password: str_or_empty(s.row.get("password")),
        };
        let h: Handshake = if s.row.get("scheme") == Some(&JsValue::from("http")) {
            handshake::http_probe(
                &*self.deps.dialer,
                &host,
                port,
                &creds,
                timeout,
                &self.deps.now,
            )
            .await
        } else if is_local_forwarder_host(&host) {
            let targets = forwarder_targets();
            let per = (timeout / targets.len() as u64).max(1);
            let mut last = None;
            for t in &targets {
                let r = handshake::socks_probe(
                    &*self.deps.dialer,
                    &host,
                    port,
                    &creds,
                    per,
                    Some(t),
                    &self.deps.dns_id,
                    &self.deps.now,
                )
                .await;
                let (ok, retry) = (r.ok, r.retryable);
                last = Some(r);
                if ok || !retry {
                    break;
                }
            }
            last.expect("two targets")
        } else {
            handshake::socks_probe(
                &*self.deps.dialer,
                &host,
                port,
                &creds,
                timeout,
                None,
                &self.deps.dns_id,
                &self.deps.now,
            )
            .await
        };
        // `finish` re-checks the policy (an IPv6 flip mid-probe answers policy).
        if let Some(cur) = self.snap(&s.id()).await {
            if let Some(b) = cur.blocked() {
                return st_result(false, "policy", Some(b));
            }
        }
        if h.ok {
            json!({ "ok": true, "latency_ms": h.latency_ms, "error": Value::Null })
        } else {
            let mut o = json!({ "ok": false, "scope": "socks", "error": h.error, "latency_ms": Value::Null });
            if h.retryable {
                o["retryable"] = json!(true);
            }
            if let Some(r) = h.reply {
                o["reply"] = json!(r);
            }
            o
        }
    }

    /// `_egressState(proxy, stillCurrent)`.
    async fn egress_state(&self, s: &RowSnap) -> Value {
        let mut eg = self.deps.egress.check(&s.row).await;
        if !eg.ok && !eg.pending {
            let svc = self.svc.clone();
            let id = s.id();
            let identity = s.identity;
            let uses = self.deps.uses_host_egress.clone();
            // shouldStart: stillCurrent() && this._hostEgressVmIds(proxy).length > 0
            let should_start = move || -> bool {
                let Ok(mut ctl) = svc.ctl.try_lock() else {
                    return false;
                };
                if ctl.pool.row_identity(&id) != Some(identity) {
                    return false;
                }
                ctl.pool
                    .pool
                    .row(&id)
                    .map(|r| bound_vm_ids_of(r).iter().any(|vm| uses(vm, &id)))
                    .unwrap_or(false)
            };
            self.deps.egress.repair(&s.row, &should_start).await;
            if !self.still_current(s).await {
                return json!({ "ok": false, "superseded": true, "reason": "probe_superseded" });
            }
            if self.host_egress_now(&s.id()).await.is_empty() {
                return json!({ "ok": true, "checked": false, "reason": Value::Null });
            }
            eg = self.deps.egress.check(&s.row).await;
        }
        if eg.pending {
            return json!({ "ok": false, "pending": true, "checked": true, "reason": eg.reason.unwrap_or_else(|| "egress_pending".into()) });
        }
        if eg.ok {
            return json!({ "ok": true, "checked": true, "reason": Value::Null });
        }
        json!({ "ok": false, "checked": true, "reason": eg.reason.unwrap_or_else(|| "egress_down".into()) })
    }

    /// `_measureLatency(proxy)`: bounded-concurrency across the pool, min of up to 3 samples.
    pub async fn measure_latency(&self, s: &RowSnap) -> Value {
        let _turn = self
            .latency_lane
            .acquire()
            .await
            .expect("latency semaphore closed");
        let url =
            socks_proxy_url(Some(&JsValue::Object(s.row.clone())), "socks5h").unwrap_or_default();
        let timeout = s.latency_timeout();
        let mut values: Vec<i64> = Vec::new();
        let mut last_error: Option<String> = None;
        for _ in 0..LATENCY_SAMPLES {
            match self
                .deps
                .latency
                .measure(&url, LATENCY_TARGET_DEFAULT, timeout)
                .await
            {
                Measured::Ok { latency_ms, .. } => {
                    match normalize_latency_value(Some(&JsValue::from(latency_ms as f64))) {
                        JsValue::Number(n) => values.push(n as i64),
                        _ => last_error = Some("unknown_error".into()),
                    }
                }
                Measured::Err(e) => {
                    last_error = Some(
                        sanitize_latency_error(Some(&JsValue::from(e.as_str())))
                            .as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| "unknown_error".into()),
                    );
                }
            }
            if values.is_empty() && last_error.is_some() {
                break;
            }
        }
        match values.iter().min() {
            None => {
                json!({ "ok": false, "error": last_error.unwrap_or_else(|| "unknown_error".into()) })
            }
            Some(m) => json!({ "ok": true, "latency_ms": m }),
        }
    }

    /// `probeOne(proxy, stillCurrent)`.
    pub async fn probe_one(&self, s: &RowSnap) -> Value {
        if let Some(b) = s.blocked() {
            return full_null(false, "policy", b);
        }
        if s.local() {
            let node = local_egress_node_id(&s.id());
            let Some(node) = node else {
                return json!({
                    "ok": true, "scope": "local", "mode": "direct", "latency_ms": 0,
                    "latency_kind": LATENCY_KIND_DIRECT, "latency_target": Value::Null,
                    "latency_error": Value::Null, "endpoint_latency_ms": 0,
                });
            };
            let h = self.deps.nodes.local_exit_health(&node).await;
            if h.get("pending").is_some_and(truthy) {
                let e = h
                    .get("error")
                    .filter(|v| truthy(v))
                    .cloned()
                    .unwrap_or(json!("node_link_pending"));
                return json!({ "ok": false, "scope": "pending", "error": e, "latency_ms": Value::Null });
            }
            if h.get("ok").is_some_and(truthy) {
                return json!({ "ok": true, "scope": "node", "mode": "direct", "latency_ms": h.get("latency_ms").cloned().unwrap_or(Value::Null) });
            }
            let e = h
                .get("error")
                .filter(|v| truthy(v))
                .cloned()
                .unwrap_or(json!("node_unreachable"));
            return json!({ "ok": false, "scope": "node", "error": e, "latency_ms": Value::Null });
        }
        let socks = self.probe_socks(s).await;
        if socks.get("scope").and_then(Value::as_str) == Some("policy") {
            return socks;
        }
        if socks.get("ok") != Some(&Value::Bool(true)) {
            let e = socks
                .get("error")
                .filter(|v| truthy(v))
                .and_then(Value::as_str)
                .unwrap_or("probe_failed")
                .to_string();
            return full_null(false, "socks", &e);
        }
        if !self.still_current(s).await {
            return superseded();
        }
        let manually_disabled = !s.enabled() && s.status() == "dead" && !s.last_error_truthy();
        let egress = if !manually_disabled && !self.host_egress_now(&s.id()).await.is_empty() {
            self.egress_state(s).await
        } else {
            json!({ "ok": true, "checked": false, "reason": Value::Null })
        };
        if egress.get("superseded").is_some_and(truthy) {
            return superseded();
        }
        if egress.get("pending").is_some_and(truthy) {
            return json!({ "ok": false, "scope": "pending", "error": egress["reason"], "latency_ms": Value::Null });
        }
        let endpoint = normalize_latency_value(Some(&vm2_slot::json_bridge::from_serde(
            socks.get("latency_ms").unwrap_or(&Value::Null),
        )));
        let endpoint = vm2_slot::json_bridge::to_serde(&endpoint);
        if egress.get("ok") != Some(&Value::Bool(true)) {
            return json!({
                "ok": false, "scope": "egress", "socks_ok": true, "latency_ms": Value::Null,
                "latency_kind": Value::Null, "latency_target": Value::Null, "latency_error": Value::Null,
                "endpoint_latency_ms": endpoint, "error": egress["reason"],
            });
        }
        let measured = self.measure_latency(s).await;
        let ok = measured.get("ok") == Some(&Value::Bool(true));
        json!({
            "ok": true, "scope": "socks", "socks_ok": true,
            "latency_ms": if ok { measured["latency_ms"].clone() } else { Value::Null },
            "latency_kind": LATENCY_KIND_HTTPS, "latency_target": LATENCY_TARGET_DEFAULT,
            "latency_error": if ok { Value::Null } else { measured["error"].clone() },
            "endpoint_latency_ms": endpoint,
        })
    }

    // ------------------------------------------------------------------ node sites

    /// `_probeNodeSite(p, nodeId, vmIds, prev)`.
    async fn probe_node_site(
        &self,
        s: &RowSnap,
        node_id: &str,
        vm_ids: &[String],
        prev: Option<&NodeRec>,
    ) -> NodeRec {
        let in_use = !vm_ids.is_empty();
        let with_auth = vm2_slot::exit_control::with_auth(&s.row);
        let result = self
            .deps
            .nodes
            .latency(
                node_id,
                &with_auth,
                LATENCY_TARGET_DEFAULT,
                s.latency_timeout(),
            )
            .await
            .unwrap_or_else(|| json!({ "ok": false, "error": "proxy_connect_failed" }));
        let at = self.iso_now();
        let failures = prev.map_or(0, |p| p.consecutive_failures);
        let held = prev.is_some_and(|p| p.held);
        let synced = prev.is_some_and(|p| p.synced);
        if result.get("pending").is_some_and(truthy) {
            let error = result
                .get("error")
                .filter(|v| truthy(v))
                .map(js_string)
                .unwrap_or_else(|| "node_link_pending".into());
            return NodeRec {
                status: "pending".into(),
                latency_ms: jnull(),
                error: json!(error),
                at,
                consecutive_failures: failures,
                held,
                synced,
            };
        }
        let latency = if result.get("ok").is_some_and(truthy) {
            normalize_latency_value(Some(&vm2_slot::json_bridge::from_serde(
                result.get("latency_ms").unwrap_or(&Value::Null),
            )))
        } else {
            JsValue::Null
        };
        if latency.is_null() {
            let raw =
                vm2_slot::json_bridge::from_serde(result.get("error").unwrap_or(&Value::Null));
            let error = sanitize_latency_error(Some(&raw))
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| "unknown_error".into());
            let count = failures + 1;
            let mut stopped = held;
            if in_use && !stopped && (count as f64) >= s.max_failures() {
                stopped = true;
                self.cascade(s, &format!("proxy_probe_failed:node:{error}"), vm_ids, true)
                    .await;
            }
            return NodeRec {
                status: "fail".into(),
                latency_ms: jnull(),
                error: json!(error),
                at,
                consecutive_failures: count,
                held: in_use && stopped,
                synced,
            };
        }
        let lat = vm2_slot::json_bridge::to_serde(&latency);
        if !in_use {
            return NodeRec {
                status: "ok".into(),
                latency_ms: lat,
                error: jnull(),
                at,
                consecutive_failures: 0,
                held: false,
                synced,
            };
        }
        if held || !synced {
            self.cascade(s, "proxy_recovered", vm_ids, false).await;
        }
        NodeRec {
            status: "ok".into(),
            latency_ms: lat,
            error: jnull(),
            at,
            consecutive_failures: 0,
            held: false,
            synced: true,
        }
    }

    /// `_cascadeDisableVm` / `_cascadeEnableVm` for a node site: holds only.
    async fn cascade(&self, s: &RowSnap, reason: &str, vm_ids: &[String], disable: bool) {
        use vm2_slot::proxy_pool::Cascade;
        let id = s.id();
        let cs: Vec<Cascade> = vm_ids
            .iter()
            .map(|vm| {
                if disable {
                    Cascade::Disable {
                        vm_id: vm.clone(),
                        reason: reason.into(),
                        proxy_id: id.clone(),
                    }
                } else {
                    Cascade::Enable {
                        vm_id: vm.clone(),
                        reason: reason.into(),
                        proxy_id: id.clone(),
                    }
                }
            })
            .collect();
        let mut ctl = self.svc.ctl.lock().await;
        ctl.apply_cascades(&cs);
        drop(ctl);
        for c in &cs {
            (self.deps.on_cascade)(c);
        }
    }

    /// `_probeNodeSites(p, nodes)`.
    async fn probe_node_sites(
        &self,
        s: &RowSnap,
        nodes: &[(String, Vec<String>)],
    ) -> Vec<(String, NodeRec)> {
        let prev = self
            .state
            .lock()
            .node_latency
            .get(&s.id())
            .cloned()
            .unwrap_or_default();
        let mut next = Vec::new();
        for node in self.measuring_nodes(nodes) {
            let vms = nodes
                .iter()
                .find(|(k, _)| *k == node)
                .map(|(_, l)| l.clone())
                .unwrap_or_default();
            let p = prev.iter().find(|(k, _)| *k == node).map(|(_, r)| r);
            let rec = self.probe_node_site(s, &node, &vms, p).await;
            next.push((node, rec));
        }
        self.state.lock().node_latency.insert(s.id(), next.clone());
        self.changed();
        next
    }

    /// `_applyNodeOnlyVerdict(p, byNode)` (only nodes whose slots use the row).
    async fn apply_node_only(&self, s: &RowSnap, by_node: &[(String, NodeRec)]) -> Value {
        let judged: Vec<&(String, NodeRec)> = by_node
            .iter()
            .filter(|(_, r)| r.status != "pending")
            .collect();
        if judged.is_empty() {
            let e = by_node
                .first()
                .map(|(_, r)| r.error.clone())
                .unwrap_or(Value::Null);
            return json!({ "ok": false, "scope": "pending", "error": e, "latency_ms": Value::Null });
        }
        let held = judged.iter().find(|(_, r)| r.held);
        let healthy: Vec<&&(String, NodeRec)> =
            judged.iter().filter(|(_, r)| r.status == "ok").collect();
        let failed = judged.iter().find(|(_, r)| r.status == "fail");
        let now = self.iso_now();
        let latency = healthy
            .iter()
            .filter_map(|(_, r)| r.latency_ms.as_f64())
            .fold(None::<f64>, |m, x| Some(m.map_or(x, |m| m.max(x))));
        let lat_js = latency.map_or(JsValue::Null, JsValue::from);
        let failed_err = failed.map(|(_, r)| r.error.clone()).unwrap_or(Value::Null);
        let mut ctl = self.svc.ctl.lock().await;
        if ctl.pool.row_identity(&s.id()) != Some(s.identity) {
            return superseded();
        }
        let Some(idx) = ctl
            .pool
            .pool
            .rows
            .iter()
            .position(|r| str_or_empty(r.get("id")) == s.id())
        else {
            return superseded();
        };
        let p = &mut ctl.pool.pool.rows[idx];
        p.set("last_probe_at", now);
        p.set("latency_kind", LATENCY_KIND_HTTPS);
        p.set("latency_target", LATENCY_TARGET_DEFAULT);
        p.set("endpoint_latency_ms", JsValue::Null);
        p.set(
            "latency_ms",
            if healthy.is_empty() {
                JsValue::Null
            } else {
                lat_js.clone()
            },
        );
        p.set(
            "latency_error",
            if healthy.is_empty() {
                sanitize_latency_error(Some(&vm2_slot::json_bridge::from_serde(&failed_err)))
            } else {
                JsValue::Null
            },
        );
        if let Some((node, r)) = held {
            p.set("status", "fail");
            p.set(
                "last_error",
                format!("node_probe_failed:{node}:{}", js_string(&r.error)),
            );
        } else if !healthy.is_empty() {
            p.set("status", "ok");
            p.set("consecutive_failures", 0.0);
            p.set("last_error", JsValue::Null);
            p.set("enabled", true);
        }
        let row_lat =
            vm2_slot::json_bridge::to_serde(p.get("latency_ms").unwrap_or(&JsValue::Null));
        drop(ctl);
        self.changed();
        let error = if healthy.is_empty() {
            failed_err
        } else {
            Value::Null
        };
        json!({ "ok": !healthy.is_empty(), "scope": "node", "error": error, "latency_ms": row_lat })
    }

    /// `_probeControlAdvisory(p)`.
    async fn probe_control_advisory(&self, s: &RowSnap) {
        let prev = self.state.lock().control_advisory.get(&s.id()).cloned();
        let measured = self.measure_latency(s).await;
        let at = self.iso_now();
        let rec = if measured.get("ok") == Some(&Value::Bool(true)) {
            Advisory {
                status: "ok".into(),
                latency_ms: measured["latency_ms"].clone(),
                error: jnull(),
                at,
                consecutive_failures: 0,
            }
        } else {
            Advisory {
                status: "fail".into(),
                latency_ms: jnull(),
                error: measured["error"].clone(),
                at,
                consecutive_failures: prev.map_or(0, |p| p.consecutive_failures) + 1,
            }
        };
        self.state.lock().control_advisory.insert(s.id(), rec);
    }

    // ------------------------------------------------------------------ _probeRow

    /// `_probeRow(p, stillCurrent)`.
    pub async fn probe_row(&self, s: &RowSnap) -> Value {
        if s.local() || s.blocked().is_some() {
            {
                let mut st = self.state.lock();
                st.node_latency.remove(&s.id());
                st.control_advisory.remove(&s.id());
            }
            let result = self.probe_one(s).await;
            if !self.apply(s, &result, None).await {
                return superseded();
            }
            return result;
        }
        let (control, nodes, in_use) = self.probe_split(&s.row);
        let auto_dead = !s.enabled() && s.status() == "dead" && s.last_error_truthy();
        let mut result: Option<Value> = None;
        if !control.is_empty() || in_use == 0 {
            self.state.lock().control_advisory.remove(&s.id());
            let r = self.probe_one(s).await;
            if !self.apply(s, &r, Some(control.clone())).await {
                return superseded();
            }
            result = Some(r);
        }
        // `p.enabled` read after the control step (the verdict may have disabled the row).
        let enabled_now = match self.snap(&s.id()).await {
            Some(cur) if cur.identity == s.identity => cur.enabled(),
            _ => false,
        };
        if !enabled_now && !(auto_dead && result.is_none()) {
            return result.unwrap_or_else(|| st_result(false, "skipped", Some("proxy_disabled")));
        }
        if result.is_none() {
            self.probe_control_advisory(s).await;
        }
        if self.measuring_nodes(&nodes).is_empty() {
            if self.state.lock().node_latency.remove(&s.id()).is_some() {
                self.changed();
            }
            return result.unwrap_or(Value::Null);
        }
        let by_node = self.probe_node_sites(s, &nodes).await;
        if let Some(r) = result {
            return r;
        }
        let used: Vec<(String, NodeRec)> = by_node
            .into_iter()
            .filter(|(n, _)| nodes.iter().any(|(k, _)| k == n))
            .collect();
        self.apply_node_only(s, &used).await
    }

    /// `_probeAndApply(proxy)`: one probe per row object at a time; an internal failure is
    /// `pending` (`proxy_probe_internal_error`), never evidence that the exit is down.
    pub async fn probe_and_apply(&self, s: &RowSnap) -> Value {
        let slot = {
            let mut a = self.active.lock().await;
            a.entry(s.identity)
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(None)))
                .clone()
        };
        let mut guard = slot.lock().await;
        if let Some(v) = guard.clone() {
            return v;
        }
        let fut = std::panic::AssertUnwindSafe(self.probe_row(s));
        let result = match futures_catch(fut).await {
            Ok(v) => v,
            Err(()) => {
                let r = st_result(false, "pending", Some("proxy_probe_internal_error"));
                (self.deps.warn)(&format!(
                    "[proxy-probe] {}: proxy_probe_internal_error",
                    s.id()
                ));
                r
            }
        };
        *guard = Some(result.clone());
        drop(guard);
        let mut a = self.active.lock().await;
        if a.get(&s.identity).is_some_and(|x| Arc::ptr_eq(x, &slot)) {
            a.remove(&s.identity);
        }
        result
    }

    /// `probeById(proxyId)` → `{ ok, proxy, probe }` (the panel builds `proxy`) or `proxy_not_found`.
    pub async fn probe_by_id(&self, id: &str) -> Value {
        let Some(s) = self.snap(id).await else {
            return json!({ "ok": false, "error": "proxy_not_found" });
        };
        let result = self.probe_and_apply(&s).await;
        self.save().await;
        json!({ "ok": true, "probe": result })
    }

    /// `probeLocalNode(nodeId)` (link state changed).
    pub async fn probe_local_node(&self, node_id: &str) -> Option<Value> {
        let id = local_egress_id_for_node(node_id);
        let s = self.snap(&id).await?;
        if local_egress_node_id(&id).is_none() || !s.enabled() {
            return None;
        }
        let r = self.probe_and_apply(&s).await;
        self.save().await;
        Some(r)
    }

    /// `probeAll({ onlyEnabled })`.
    pub async fn probe_all(&self, only_enabled: bool) -> Value {
        {
            let mut st = self.state.lock();
            if st.probing {
                return json!({ "ok": false, "error": "probe_in_progress" });
            }
            st.probing = true;
        }
        struct Reset<'a>(&'a ProbeLoop);
        impl Drop for Reset<'_> {
            fn drop(&mut self) {
                self.0.state.lock().probing = false;
            }
        }
        let _reset = Reset(self);
        let (local, remote) = {
            let ctl = self.svc.ctl.lock().await;
            let ids = ctl.pool.probe_candidates(only_enabled);
            let mut local = Vec::new();
            let mut remote = Vec::new();
            for (i, id) in ids.iter().enumerate() {
                let is_remote = ctl.pool.pool.row(id).is_some_and(is_remote_socks_probe_row);
                if is_remote {
                    remote.push((i, id.clone()));
                } else {
                    local.push((i, id.clone()));
                }
            }
            (local, remote)
        };
        let total = local.len() + remote.len();
        let mut results: BTreeMap<usize, Value> = BTreeMap::new();
        for (i, id) in local.iter() {
            self.probe_into(*i, id, &mut results).await;
        }
        for (n, (i, id)) in remote.iter().enumerate() {
            if n > 0 && !self.deps.stagger.is_zero() {
                tokio::time::sleep(self.deps.stagger).await;
            }
            self.probe_into(*i, id, &mut results).await;
        }
        self.save().await;
        let list: Vec<Value> = (0..total)
            .map(|i| results.remove(&i).unwrap_or(Value::Null))
            .collect();
        json!({ "ok": true, "total": list.len(), "results": list })
    }

    async fn probe_into(&self, index: usize, id: &str, out: &mut BTreeMap<usize, Value>) {
        let Some(s) = self.snap(id).await else {
            return;
        };
        let result = self.probe_and_apply(&s).await;
        let (status, enabled) = {
            let mut ctl = self.svc.ctl.lock().await;
            // Node reads `p.status` / `p.enabled` of the row object it probed (still in hand even
            // when replaced). A replaced object was not touched after the replacement (the verdict
            // is dropped as superseded), so it equals the snapshot; otherwise it is the live row.
            let same = ctl.pool.row_identity(id) == Some(s.identity);
            let row = if same {
                ctl.pool.pool.row(id).cloned()
            } else {
                None
            };
            let row = row.unwrap_or_else(|| s.row.clone());
            (
                vm2_slot::json_bridge::to_serde(row.get("status").unwrap_or(&JsValue::Null)),
                vm2_slot::json_bridge::to_serde(row.get("enabled").unwrap_or(&JsValue::Null)),
            )
        };
        let mut o = Map::new();
        o.insert("id".into(), json!(id));
        if let Value::Object(m) = result {
            for (k, v) in m {
                o.insert(k, v);
            }
        }
        o.insert("status".into(), status);
        o.insert("enabled".into(), enabled);
        out.insert(index, Value::Object(o));
    }

    // ------------------------------------------------------------------ api.anthropic.com

    /// `_anthropicEndpointKey(p)`.
    pub fn anthropic_endpoint_key(row: &JsObject) -> String {
        let host = str_or_empty(row.get("host"));
        let nh = normalize_socks_host(&host);
        let port = match row.get("port") {
            None | Some(JsValue::Null) => String::new(),
            Some(v) => v.to_js_string(),
        };
        [
            row.get("scheme")
                .filter(|v| v.truthy())
                .map(JsValue::to_js_string)
                .unwrap_or_else(|| "socks5".into()),
            if nh.is_empty() { host } else { nh },
            port,
            str_or_empty(row.get("username")),
            str_or_empty(row.get("password")),
        ]
        .join("|")
    }

    /// `_anthropicResultOf(p)`.
    pub fn anthropic_result_of(&self, row: &JsObject) -> Option<Value> {
        let id = str_or_empty(row.get("id"));
        let hit = self.svc.anthropic.lock().get(&id).cloned()?;
        if hit.get("endpoint").and_then(Value::as_str)
            != Some(Self::anthropic_endpoint_key(row).as_str())
        {
            return None;
        }
        let mut v = hit.as_object().cloned().unwrap_or_default();
        v.remove("endpoint");
        Some(Value::Object(v))
    }

    /// `_runAnthropicProbe(p)`.
    async fn run_anthropic(&self, s: &RowSnap) -> Value {
        if let Some(b) = s.blocked() {
            return st_result(false, "policy", Some(b));
        }
        let timeout = s.timeout();
        let endpoint = Self::anthropic_endpoint_key(&s.row);
        let target = &self.deps.anthropic_target;
        let result = if s.local() {
            match local_egress_node_id(&s.id()) {
                None => {
                    anthropic::direct(
                        &*self.deps.dialer,
                        &self.deps.trust,
                        target,
                        timeout,
                        &self.deps.now,
                    )
                    .await
                }
                Some(node) => match self.node_exit_proxy(&node) {
                    Ok(exit) => {
                        anthropic::through_proxy(
                            &*self.deps.dialer,
                            &self.deps.trust,
                            &exit,
                            target,
                            timeout,
                            &self.deps.now,
                        )
                        .await
                    }
                    Err(e) => json!({
                        "ok": false, "latency_ms": Value::Null, "code": "node_egress_unavailable",
                        "error": e, "mode": "proxy",
                    }),
                },
            }
        } else {
            let exit = Exit {
                http: s.row.get("scheme") == Some(&JsValue::from("http")),
                host: normalize_socks_host(&str_or_empty(s.row.get("host"))),
                port: port_of(&s.row),
                username: str_or_empty(s.row.get("username")),
                password: str_or_empty(s.row.get("password")),
            };
            anthropic::through_proxy(
                &*self.deps.dialer,
                &self.deps.trust,
                &exit,
                target,
                timeout,
                &self.deps.now,
            )
            .await
        };
        let cur = self.snap(&s.id()).await;
        if let Some(b) = cur.as_ref().and_then(|c| c.blocked()) {
            return st_result(false, "policy", Some(b));
        }
        let mut answer = result;
        answer["checked_at"] = json!(self.iso_now());
        let still = cur.is_some_and(|c| {
            c.identity == s.identity && Self::anthropic_endpoint_key(&c.row) == endpoint
        });
        if !still {
            return answer;
        }
        let mut stored = answer.clone();
        stored["endpoint"] = json!(endpoint);
        self.svc.anthropic.lock().insert(s.id(), stored);
        self.changed();
        answer
    }

    /// `_nodeExitProxy(nodeId)`: the node's SOCKS front, or a short code (never the URL).
    fn node_exit_proxy(&self, node_id: &str) -> Result<Exit, Value> {
        let url = match self.deps.nodes.local_exit_url(node_id) {
            Ok(u) => u,
            Err(code) if !code.is_empty() => return Err(json!(code)),
            Err(_) => return Err(json!("node_egress_unavailable")),
        };
        let Some(p) = vm2_slot::proxy_pool::parse_socks5_line(&url, "socks5") else {
            return Err(json!("node_egress_unavailable"));
        };
        Ok(Exit {
            http: p.scheme == "http",
            host: normalize_socks_host(&p.host),
            port: p.port as u16,
            username: p.username.clone().unwrap_or_default(),
            password: p.password.clone().unwrap_or_default(),
        })
    }

    /// `_probeAnthropicOnce(p)`.
    async fn anthropic_once(&self, s: &RowSnap) -> Value {
        let slot = {
            let mut a = self.anthropic_active.lock().await;
            a.entry(s.identity)
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(None)))
                .clone()
        };
        let mut g = slot.lock().await;
        if let Some(v) = g.clone() {
            return v;
        }
        let r = self.run_anthropic(s).await;
        *g = Some(r.clone());
        drop(g);
        let mut a = self.anthropic_active.lock().await;
        if a.get(&s.identity).is_some_and(|x| Arc::ptr_eq(x, &slot)) {
            a.remove(&s.identity);
        }
        r
    }

    /// `probeAnthropicById(proxyId)` → `{ ok, anthropic }` (the panel builds `proxy`).
    pub async fn probe_anthropic_by_id(&self, id: &str) -> Value {
        let Some(s) = self.snap(id).await else {
            return json!({ "ok": false, "error": "proxy_not_found" });
        };
        let a = self.anthropic_once(&s).await;
        json!({ "ok": true, "anthropic": a })
    }

    /// `probeAnthropicStale({ maxAgeMs })`.
    pub async fn probe_anthropic_stale(&self, max_age_ms: i64) -> Value {
        {
            let mut st = self.state.lock();
            if st.anthropic_sweeping {
                return json!({ "ok": false, "error": "probe_in_progress" });
            }
            st.anthropic_sweeping = true;
        }
        struct Reset<'a>(&'a ProbeLoop);
        impl Drop for Reset<'_> {
            fn drop(&mut self) {
                self.0.state.lock().anthropic_sweeping = false;
            }
        }
        let _reset = Reset(self);
        let ids: Vec<String> = {
            let ctl = self.svc.ctl.lock().await;
            ctl.pool
                .rows()
                .iter()
                .map(|r| str_or_empty(r.get("id")))
                .collect()
        };
        let mut probed = 0;
        for id in ids {
            let Some(s) = self.snap(&id).await else {
                continue;
            };
            if !s.enabled() || s.blocked().is_some() {
                continue;
            }
            let prior = self.anthropic_result_of(&s.row);
            let at = prior
                .as_ref()
                .and_then(|p| p.get("checked_at"))
                .and_then(Value::as_str)
                .and_then(parse_iso_ms);
            if at.is_some_and(|t| self.now() - t < max_age_ms) {
                continue;
            }
            if probed > 0 && !self.deps.stagger.is_zero() {
                tokio::time::sleep(self.deps.stagger).await;
            }
            let _ = self.anthropic_once(&s).await;
            probed += 1;
        }
        json!({ "ok": true, "probed": probed })
    }

    /// `startScheduler` tick: health first, optional informational Anthropic refresh (opt-in via
    /// `VM2_PROXY_ANTHROPIC_AUTO_PROBE=1` to avoid periodic bare-TLS sweeps against Anthropic across
    /// idle/Codex/Gemini proxies), then spawn a non-blocking background stale geo refresh (guarded
    /// against re-entrancy and bounded by a per-sweep time budget) so slow geo APIs never stall
    /// `ProbeLoop::tick()`.
    pub async fn tick(self: &Arc<Self>) {
        let _ = self.probe_all(true).await;
        if anthropic_auto_probe_enabled() {
            let _ = self.probe_anthropic_stale(ANTHROPIC_AUTO_MAX_AGE_MS).await;
        }
        self.spawn_refresh_stale_geo(GEO_AUTO_REFRESH_MAX_AGE_MS, GEO_AUTO_REFRESH_MAX_PER_TICK);
    }

    /// Spawn a non-blocking background `refresh_stale_geo` task if no sweep is already running.
    /// Returns `true` if a new background sweep was spawned, `false` if skipped due to re-entrancy
    /// or `max_per_tick == 0`.
    pub fn spawn_refresh_stale_geo(self: &Arc<Self>, max_age_ms: i64, max_per_tick: usize) -> bool {
        if max_per_tick == 0 {
            return false;
        }
        {
            let st = self.state.lock();
            if st.geo_sweeping {
                return false;
            }
        }
        let lp = Arc::clone(self);
        tokio::spawn(async move {
            let _ = lp
                .refresh_stale_geo_with_budget(max_age_ms, max_per_tick, GEO_AUTO_REFRESH_BUDGET_MS)
                .await;
        });
        true
    }

    /// Low-frequency background geo refresh for enabled, healthy (`status == "ok"`) proxies whose
    /// `geo_checked_at` is missing or older than `max_age_ms`. Bounded by `max_per_tick` and
    /// [`GEO_AUTO_REFRESH_BUDGET_MS`].
    pub async fn refresh_stale_geo(&self, max_age_ms: i64, max_per_tick: usize) -> Value {
        self.refresh_stale_geo_with_budget(max_age_ms, max_per_tick, GEO_AUTO_REFRESH_BUDGET_MS)
            .await
    }

    /// Like [`Self::refresh_stale_geo`] with an explicit total time budget (`budget_ms`).
    pub async fn refresh_stale_geo_with_budget(
        &self,
        max_age_ms: i64,
        max_per_tick: usize,
        budget_ms: i64,
    ) -> Value {
        if max_per_tick == 0 {
            return json!({ "ok": true, "refreshed": 0, "drifted": 0, "budget_exceeded": false });
        }
        {
            let mut st = self.state.lock();
            if st.geo_sweeping {
                return json!({ "ok": false, "error": "geo_refresh_in_progress" });
            }
            st.geo_sweeping = true;
        }
        struct Reset<'a>(&'a ProbeLoop);
        impl Drop for Reset<'_> {
            fn drop(&mut self) {
                self.0.state.lock().geo_sweeping = false;
            }
        }
        let _reset = Reset(self);

        let started_ms = self.now();
        let now = started_ms;
        let (live_ids, mut candidates): (std::collections::HashSet<String>, Vec<(i64, String)>) = {
            let ctl = self.svc.ctl.lock().await;
            let v6 = ctl.pool.config.get("ipv6_enabled") == Some(&JsValue::Bool(true));
            let mut ids = std::collections::HashSet::with_capacity(ctl.pool.rows().len());
            let mut cand = Vec::new();
            for row in ctl.pool.rows() {
                let id = str_or_empty(row.get("id"));
                if !id.is_empty() {
                    ids.insert(id.clone());
                }
                if !row.get("enabled").is_some_and(JsValue::truthy) {
                    continue;
                }
                if str_or_empty(row.get("status")) != "ok" {
                    continue;
                }
                if proxy_blocked_reason(Some(&JsValue::Object(row.clone())), v6).is_some() {
                    continue;
                }
                let checked_ms = row
                    .get("geo_checked_at")
                    .and_then(JsValue::as_str)
                    .and_then(parse_iso_ms);
                let stale = match checked_ms {
                    None => true,
                    Some(ts) => now.saturating_sub(ts) >= max_age_ms,
                };
                if stale && !id.is_empty() {
                    cand.push((checked_ms.unwrap_or(i64::MIN), id));
                }
            }
            (ids, cand)
        };
        // Prune drift records for proxies that have been deleted from the pool.
        {
            let mut st = self.state.lock();
            st.ip_drifts.retain(|k, _| live_ids.contains(k));
        }
        // Prioritize never-checked / oldest proxies first.
        candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        candidates.truncate(max_per_tick);

        let mut refreshed = 0usize;
        let mut drifted = 0usize;
        let mut dirty = 0usize;
        let mut budget_exceeded = false;
        for (idx, (_, id)) in candidates.into_iter().enumerate() {
            if budget_ms > 0 && self.now().saturating_sub(started_ms) >= budget_ms {
                budget_exceeded = true;
                break;
            }
            if idx > 0 && !self.deps.stagger.is_zero() {
                tokio::time::sleep(self.deps.stagger).await;
                if budget_ms > 0 && self.now().saturating_sub(started_ms) >= budget_ms {
                    budget_exceeded = true;
                    break;
                }
            }
            let (r, mutated) = self.detect_geo(&id, true, false).await;
            refreshed += 1;
            if r.get("ip_drifted") == Some(&Value::Bool(true)) {
                drifted += 1;
            }
            if mutated {
                dirty += 1;
                if dirty >= GEO_SAVE_BATCH_SIZE {
                    dirty = 0;
                    self.save().await;
                }
            }
        }
        if dirty > 0 {
            self.save().await;
        }
        json!({
            "ok": true,
            "refreshed": refreshed,
            "drifted": drifted,
            "budget_exceeded": budget_exceeded
        })
    }

    // ------------------------------------------------------------------ geo

    /// `followProxyTimezoneEnabled()`.
    pub async fn follow_proxy_timezone(&self) -> bool {
        let ctl = self.svc.ctl.lock().await;
        ctl.pool.config.get("follow_proxy_timezone") != Some(&JsValue::Bool(false))
    }

    /// `detectGeo(proxyId, { force, save })` → Node's object without `proxy` (the panel adds it).
    pub async fn detect_geo(&self, id: &str, force: bool, save: bool) -> (Value, bool) {
        let Some(s) = self.snap(id).await else {
            return (json!({ "ok": false, "error": "proxy_not_found" }), false);
        };
        if let Some(b) = s.blocked() {
            return (
                json!({ "ok": false, "error": b, "with_proxy": true }),
                false,
            );
        }
        let now_ms = self.now();
        let is_fresh = |key: &str| {
            s.row
                .get(key)
                .and_then(JsValue::as_str)
                .and_then(parse_iso_ms)
                .is_some_and(|t| now_ms.saturating_sub(t) < GEO_AUTO_REFRESH_MAX_AGE_MS)
        };
        let v4_cached = !force
            && is_fresh("geo_checked_at")
            && s.row.get("geo_ip").is_some_and(JsValue::truthy);
        // When IPv6 is disabled (`ipv6_enabled == false`), treat IPv6 geo as satisfied/cached
        // so IPv4-only proxies never repeatedly probe IPv6 or bypass the v4 cache hit.
        let v6_cached = !s.ipv6 || (!force && is_fresh("geo_v6_checked_at"));
        if v4_cached && v6_cached {
            return (
                json!({ "ok": true, "cached": true, "with_proxy": true,
                        "geo": geo_view(&s.row, "geo_"), "geo_v6": geo_view(&s.row, "geo_v6_") }),
                false,
            );
        }
        let mut url = vm2_slot::exit_control::with_auth(&s.row)
            .get("url")
            .map(JsValue::to_js_string)
            .unwrap_or_default();
        let node = if s.local() {
            local_egress_node_id(id)
        } else {
            None
        };
        if s.local() {
            url = String::new();
        }
        if let Some(n) = &node {
            match self.deps.nodes.local_exit_url(n) {
                Ok(u) => url = u,
                Err(code) => {
                    let code = if code.is_empty() {
                        "node_egress_unavailable".to_string()
                    } else {
                        code
                    };
                    return (
                        json!({ "ok": false, "error": code, "with_proxy": true }),
                        false,
                    );
                }
            }
        }
        let timeout = {
            let v = js_number(s.config.get("geo_timeout_ms"));
            (!v.is_nan()).then_some(v)
        };
        let v4 = if v4_cached {
            json!({ "ok": true })
        } else {
            self.deps.geo.v4(&url, timeout).await
        };
        let now = self.iso_now();
        let v6 = if v6_cached {
            json!({ "ok": true })
        } else {
            self.deps.geo.v6(&url, timeout).await
        };
        let now6 = self.iso_now();
        let old_ip = s
            .row
            .get("geo_ip")
            .and_then(JsValue::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned);
        let mut drift_event: Option<IpDriftRecord> = None;
        let mut collision_peers: Vec<(String, Vec<String>)> = Vec::new();
        let mut new_ip_observed: Option<String> = None;
        let mut bound_vms_observed: Vec<String> = Vec::new();
        let row_after = {
            let mut ctl = self.svc.ctl.lock().await;
            let idx = ctl
                .pool
                .pool
                .rows
                .iter()
                .position(|r| str_or_empty(r.get("id")) == id);
            match idx {
                Some(i) if ctl.pool.row_identity(id) == Some(s.identity) => {
                    let row_snapshot = {
                        let p = &mut ctl.pool.pool.rows[i];
                        if !v4_cached {
                            apply_geo(p, &v4, "geo_", "geo_lookup_failed", &now);
                            if v4.get("ok") == Some(&Value::Bool(true)) {
                                let new_ip = p
                                    .get("geo_ip")
                                    .and_then(JsValue::as_str)
                                    .map(str::trim)
                                    .filter(|v| !v.is_empty())
                                    .map(str::to_owned);
                                let bound_vms = bound_vm_ids_of(p);
                                bound_vms_observed = bound_vms.clone();
                                if let (Some(old), Some(cur)) = (&old_ip, &new_ip) {
                                    if old != cur {
                                        p.set("prev_geo_ip", old.as_str());
                                        p.set("geo_ip_drifted_at", now.as_str());
                                        drift_event = Some(IpDriftRecord {
                                            proxy_id: id.to_owned(),
                                            prev_geo_ip: old.clone(),
                                            current_geo_ip: cur.clone(),
                                            drifted_at: now.clone(),
                                            bound_vm_ids: bound_vms,
                                        });
                                    }
                                }
                                new_ip_observed = new_ip;
                            }
                        }
                        if !v6_cached {
                            apply_geo(p, &v6, "geo_v6_", "geo_ipv6_lookup_failed", &now6);
                        }
                        p.clone()
                    };
                    if let Some(ref cur_ip) = new_ip_observed {
                        for other in &ctl.pool.pool.rows {
                            let other_id = str_or_empty(other.get("id"));
                            if other_id == id || !other.get("enabled").is_some_and(JsValue::truthy)
                            {
                                continue;
                            }
                            let other_vms = bound_vm_ids_of(other);
                            if other_vms.is_empty() {
                                continue;
                            }
                            let other_ip =
                                other.get("geo_ip").and_then(JsValue::as_str).map(str::trim);
                            if other_ip == Some(cur_ip.as_str()) {
                                collision_peers.push((other_id, other_vms));
                            }
                        }
                    }
                    row_snapshot
                }
                _ => {
                    // The row object was replaced mid-lookup: Node writes into the old object,
                    // which nothing reads any more. The live row is left alone.
                    let mut p = s.row.clone();
                    if !v4_cached {
                        apply_geo(&mut p, &v4, "geo_", "geo_lookup_failed", &now);
                    }
                    if !v6_cached {
                        apply_geo(&mut p, &v6, "geo_v6_", "geo_ipv6_lookup_failed", &now6);
                    }
                    p
                }
            }
        };
        let ip_drifted = drift_event.is_some();
        if let Some(drift) = drift_event {
            (self.deps.warn)(&format!(
                "[proxy-geo-drift] proxy_id={} old_ip={} new_ip={} drifted_at={} bound_vm_ids={:?}",
                drift.proxy_id,
                drift.prev_geo_ip,
                drift.current_geo_ip,
                drift.drifted_at,
                drift.bound_vm_ids
            ));
            let mut st = self.state.lock();
            if !st.ip_drifts.contains_key(id) && st.ip_drifts.len() >= MAX_IP_DRIFT_RECORDS {
                if let Some(oldest_key) = st
                    .ip_drifts
                    .iter()
                    .min_by(|(_, a), (_, b)| a.drifted_at.cmp(&b.drifted_at))
                    .map(|(k, _)| k.clone())
                {
                    st.ip_drifts.remove(&oldest_key);
                }
            }
            st.ip_drifts.insert(id.to_owned(), drift);
        }
        if !collision_peers.is_empty() {
            if let Some(ref cur_ip) = new_ip_observed {
                (self.deps.warn)(&format!(
                    "[proxy-geo-collision] HIGH_RISK proxy_id={} exit_ip={} bound_vm_ids={:?} colliding_active_proxies={:?}",
                    id, cur_ip, bound_vms_observed, collision_peers
                ));
            }
        }
        if save {
            self.save().await;
        }
        let geo = geo_view(&row_after, "geo_");
        let geo6 = geo_view(&row_after, "geo_v6_");
        if v4.get("ok") != Some(&Value::Bool(true)) {
            let e = v4
                .get("error")
                .filter(|v| truthy(v))
                .cloned()
                .unwrap_or(json!("geo_lookup_failed"));
            return (
                json!({ "ok": false, "error": e, "with_proxy": true, "geo": geo, "geo_v6": geo6 }),
                true,
            );
        }
        let mut resp = json!({
            "ok": true,
            "cached": v4_cached && v6_cached,
            "with_proxy": true,
            "geo": geo,
            "geo_v6": geo6
        });
        if ip_drifted {
            resp["ip_drifted"] = json!(true);
        }
        (resp, true)
    }

    /// `detectGeoAll({ onlyEnabled, force })`.
    pub async fn detect_geo_all(&self, only_enabled: bool, force: bool) -> Value {
        let ids: Vec<String> = {
            let ctl = self.svc.ctl.lock().await;
            ctl.pool
                .rows()
                .iter()
                .filter(|p| !only_enabled || p.get("enabled").is_some_and(JsValue::truthy))
                .map(|p| str_or_empty(p.get("id")))
                .collect()
        };
        let mut results = Vec::new();
        let mut dirty = 0usize;
        for id in ids {
            let (r, mutated) = self.detect_geo(&id, force, false).await;
            if mutated {
                dirty += 1;
                if dirty >= GEO_SAVE_BATCH_SIZE {
                    dirty = 0;
                    self.save().await;
                }
            }
            let ok = r.get("ok") == Some(&Value::Bool(true));
            results.push(json!({
                "id": id,
                "ok": ok,
                "cached": r.get("cached").is_some_and(truthy),
                "error": if ok { Value::Null } else { r.get("error").filter(|v| truthy(v)).cloned().unwrap_or(Value::Null) },
                "geo": r.get("geo").cloned().unwrap_or(Value::Null),
                "geo_v6": r.get("geo_v6").cloned().unwrap_or(Value::Null),
            }));
        }
        if dirty > 0 {
            self.save().await;
        }
        json!({ "ok": true, "total": results.len(), "results": results })
    }

    /// `exitGeo(key, url, { detect })`: a node exit that is not a pool row.
    pub async fn exit_geo(&self, key: &str, url: &str, detect: bool, force: bool) -> Value {
        if let Some(hit) = self.state.lock().exit_geo.get(key).cloned() {
            if !force {
                return json!({ "ok": true, "cached": true, "geo": hit });
            }
        }
        if !detect {
            return json!({ "ok": false, "error": "exit_geo_unknown" });
        }
        let timeout = {
            let ctl = self.svc.ctl.lock().await;
            let v = js_number(ctl.pool.config.get("geo_timeout_ms"));
            (!v.is_nan()).then_some(v)
        };
        let r = self.deps.geo.v4(url, timeout).await;
        if r.get("ok") != Some(&Value::Bool(true)) {
            let e = r
                .get("error")
                .filter(|v| truthy(v))
                .cloned()
                .unwrap_or(json!("geo_lookup_failed"));
            return json!({ "ok": false, "error": e });
        }
        let geo = r.get("geo").cloned().unwrap_or_else(|| json!({}));
        self.state
            .lock()
            .exit_geo
            .insert(key.to_string(), geo.clone());
        json!({ "ok": true, "cached": false, "geo": geo })
    }

    /// `nodeLatencyOf(proxyId)` for the panel.
    pub fn node_latency_of(&self, id: &str) -> Value {
        let st = self.state.lock();
        match st.node_latency.get(id) {
            Some(v) if !v.is_empty() => {
                let mut m = Map::new();
                for (n, r) in v {
                    m.insert(
                        n.clone(),
                        json!({ "latency_ms": r.latency_ms, "error": r.error, "at": r.at }),
                    );
                }
                Value::Object(m)
            }
            _ => Value::Null,
        }
    }
}

fn port_of(row: &JsObject) -> u16 {
    let n = js_number(row.get("port"));
    if n.is_finite() && (0.0..=65535.0).contains(&n) {
        n as u16
    } else {
        0
    }
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

fn js_string(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::String(s) => s.clone(),
        other => vm2_slot::json_bridge::from_serde(other).to_js_string(),
    }
}

/// `Date.parse(iso)` for `YYYY-MM-DDTHH:MM:SS(.sss)Z` (what `toISOString` writes); else `None`
/// (`NaN`: `Number.isFinite` fails and the row counts as stale, like Node).
pub fn parse_iso_ms(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 20
        || b[4] != b'-'
        || b[7] != b'-'
        || b[10] != b'T'
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let n = |a: usize, z: usize| -> Option<i64> { s.get(a..z)?.parse().ok() };
    let (y, mo, d, h, mi, se) = (
        n(0, 4)?,
        n(5, 7)?,
        n(8, 10)?,
        n(11, 13)?,
        n(14, 16)?,
        n(17, 19)?,
    );
    let rest = &s[19..];
    let (ms, z) = match rest.strip_prefix('.') {
        Some(r) => {
            let digits: String = r.chars().take_while(char::is_ascii_digit).collect();
            let frac: i64 = format!("{:0<3}", &digits[..digits.len().min(3)])
                .parse()
                .ok()?;
            (frac, &r[digits.len()..])
        }
        None => (0, rest),
    };
    if z != "Z" || !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return None;
    }
    // days from civil (Howard Hinnant)
    let y2 = if mo <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(((days * 24 + h) * 60 + mi) * 60_000 + se * 1000 + ms)
}

/// `_applyGeoResult(p, result)` / `_applyGeoV6Result`.
fn apply_geo(p: &mut JsObject, r: &Value, prefix: &str, fallback: &str, now: &str) {
    let k = |s: &str| format!("{prefix}{s}");
    p.set(k("checked_at"), now);
    if r.get("ok") != Some(&Value::Bool(true)) {
        let e = r
            .get("error")
            .filter(|v| truthy(v))
            .map(js_string)
            .unwrap_or_else(|| fallback.into());
        p.set(k("error"), crate::anthropic::utf16_slice(&e, 200));
        return;
    }
    let g = r.get("geo").cloned().unwrap_or_else(|| json!({}));
    let f = |name: &str| -> JsValue {
        match g.get(name) {
            Some(v) if truthy(v) => vm2_slot::json_bridge::from_serde(v),
            _ => JsValue::Null,
        }
    };
    p.set(k("error"), JsValue::Null);
    p.set(k("ip"), f("ip"));
    p.set(k("country"), f("country"));
    p.set(k("country_code"), f("country_code"));
    p.set(k("region"), f("region"));
    p.set(k("city"), f("city"));
    p.set(k("isp"), f("isp"));
    let tz = vm2_core::routing::tz::valid_timezone(g.get("timezone"));
    p.set(
        k("timezone"),
        if tz.is_empty() {
            JsValue::Null
        } else {
            JsValue::from(tz)
        },
    );
}

/// `proxyGeoOf(p)` / `proxyGeoV6Of(p)`.
pub fn geo_view(p: &JsObject, prefix: &str) -> Value {
    let k = |s: &str| format!("{prefix}{s}");
    let t = |s: &str| p.get(&k(s)).is_some_and(JsValue::truthy);
    if !t("checked_at") && !t("ip") && !t("error") {
        return Value::Null;
    }
    let f = |s: &str| -> Value {
        match p.get(&k(s)) {
            Some(v) if v.truthy() => vm2_slot::json_bridge::to_serde(v),
            _ => Value::Null,
        }
    };
    json!({
        "ip": f("ip"), "country": f("country"), "country_code": f("country_code"),
        "region": f("region"), "city": f("city"), "isp": f("isp"), "timezone": f("timezone"),
        "checked_at": f("checked_at"), "error": f("error"),
    })
}

/// Await a future, turning a panic into `Err(())` (Node's `catch` around `_probeRow`).
async fn futures_catch<F: std::future::Future<Output = Value>>(
    f: std::panic::AssertUnwindSafe<F>,
) -> Result<Value, ()> {
    use std::panic::catch_unwind;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    struct CatchUnwind<F>(std::panic::AssertUnwindSafe<F>);
    impl<F: std::future::Future> std::future::Future for CatchUnwind<F> {
        type Output = Result<F::Output, ()>;
        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            // SAFETY: structural pinning of the only field; it is never moved out.
            let inner = unsafe { self.map_unchecked_mut(|s| &mut s.0.0) };
            match catch_unwind(std::panic::AssertUnwindSafe(|| inner.poll(cx))) {
                Ok(Poll::Pending) => Poll::Pending,
                Ok(Poll::Ready(v)) => Poll::Ready(Ok(v)),
                Err(_) => Poll::Ready(Err(())),
            }
        }
    }
    CatchUnwind(f).await
}

#[cfg(test)]
mod geo_drift_tests {
    use super::*;
    use crate::nodeio::NodeError;
    use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
    use vm2_panel::handlers::proxies::{
        EgressRunner, NodeList, ProxyNet, ProxyPersistence, SharedSlots,
    };
    use vm2_slot::exit_control::MemSlots;
    use vm2_slot::json_bridge::obj_from_serde;
    use vm2_slot::proxy_pool::Pool;

    struct NoopPersist;
    #[async_trait]
    impl ProxyPersistence for NoopPersist {
        async fn save(&self, _rows: &[JsObject], _config: &JsObject) -> Result<(), String> {
            Ok(())
        }
    }

    struct NoopEgress;
    #[async_trait]
    impl EgressRunner for NoopEgress {
        fn live(&self) -> bool {
            false
        }
        async fn ensure(&self, _proxy_id: &str) -> Result<(), String> {
            Ok(())
        }
        async fn stop(&self, _proxy_id: &str) {}
        async fn reload_slot(&self, _vm_id: &str, _hold_tag: &str) -> Value {
            json!({ "ok": true })
        }
        async fn follows(&self, _vm_id: &str, _proxy_id: &str) -> Value {
            json!({ "ok": true })
        }
        async fn slots_still_on(&self, _network: &str) -> Vec<String> {
            Vec::new()
        }
        async fn reload_shared(&self, _dns_primary: &Value) -> Option<Value> {
            None
        }
        async fn sync_ipv6(&self) -> Vec<Value> {
            Vec::new()
        }
    }

    struct NoopNet;
    #[async_trait]
    impl ProxyNet for NoopNet {
        async fn probe(&self, _svc: &ProxyService, _id: &str) -> Value {
            json!({ "ok": true })
        }
        async fn probe_all(&self, _svc: &ProxyService) -> Value {
            json!({ "ok": true })
        }
        async fn anthropic(&self, _svc: &ProxyService, _id: &str) -> Value {
            json!({ "ok": true })
        }
        async fn geo(&self, _svc: &ProxyService, _id: &str, _force: bool) -> Value {
            json!({ "ok": true })
        }
        async fn geo_all(&self, _svc: &ProxyService, _only_enabled: bool, _force: bool) -> Value {
            json!({ "ok": true })
        }
    }

    struct NoopNodes;
    impl NodeList for NoopNodes {
        fn nodes(&self) -> Vec<Value> {
            Vec::new()
        }
    }

    struct FailDialer;
    #[async_trait]
    impl Dialer for FailDialer {
        async fn connect(
            &self,
            _host: &str,
            _port: u16,
        ) -> Result<(tokio::net::TcpStream, std::net::SocketAddr), NodeError> {
            Err(NodeError::new("ECONNREFUSED", "unused in geo drift test"))
        }
    }

    struct DummyLatency;
    #[async_trait]
    impl LatencyProbe for DummyLatency {
        async fn measure(&self, _url: &str, _target: &str, _timeout: Option<u64>) -> Measured {
            Measured::err("unused")
        }
    }

    struct ScriptedGeo {
        by_host: HashMap<String, String>,
        calls: AtomicUsize,
        v6_calls: AtomicUsize,
    }
    #[async_trait]
    impl GeoLookup for ScriptedGeo {
        async fn v4(&self, proxy_url: &str, _timeout_ms: Option<f64>) -> Value {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let ip = self
                .by_host
                .iter()
                .find(|(needle, _)| proxy_url.contains(needle.as_str()))
                .map(|(_, ip)| ip.clone())
                .unwrap_or_else(|| "198.51.100.1".to_owned());
            json!({
                "ok": true,
                "geo": {
                    "ip": ip,
                    "country": "United States",
                    "country_code": "US",
                    "region": "CA",
                    "city": "San Jose",
                    "isp": "AT&T Enterprises, LLC",
                    "timezone": "America/Los_Angeles"
                }
            })
        }
        async fn v6(&self, _proxy_url: &str, _timeout_ms: Option<f64>) -> Value {
            self.v6_calls.fetch_add(1, Ordering::SeqCst);
            json!({ "ok": false, "error": "no_v6" })
        }
    }

    fn js_obj(v: Value) -> JsObject {
        obj_from_serde(v.as_object().unwrap())
    }

    #[tokio::test]
    async fn refresh_stale_geo_caps_per_tick_records_drift_and_warns_on_collision() {
        let now_ms = Arc::new(AtomicI64::new(1_800_000_000_000_i64));
        let stale_iso =
            iso_from_ms(now_ms.load(Ordering::SeqCst) - GEO_AUTO_REFRESH_MAX_AGE_MS - 60_000);
        let fresh_iso = iso_from_ms(now_ms.load(Ordering::SeqCst) - 60_000);

        let rows = vec![
            // Stale, enabled, ok -> will drift from 198.18.0.10 -> 203.0.113.50 (which collides with px-active!).
            js_obj(json!({
                "id": "px-drift",
                "host": "10.0.0.1",
                "port": 1080,
                "enabled": true,
                "status": "ok",
                "geo_ip": "198.18.0.10",
                "geo_checked_at": stale_iso,
                "bound_vm_ids": ["vm-1"]
            })),
            // Fresh active bound proxy already on 203.0.113.50 (should NOT be refreshed, should trigger collision).
            js_obj(json!({
                "id": "px-active",
                "host": "10.0.0.2",
                "port": 1080,
                "enabled": true,
                "status": "ok",
                "geo_ip": "203.0.113.50",
                "geo_checked_at": fresh_iso,
                "bound_vm_ids": ["vm-2"]
            })),
            // Stale but unhealthy (status=fail) -> must be skipped.
            js_obj(json!({
                "id": "px-fail",
                "host": "10.0.0.3",
                "port": 1080,
                "enabled": true,
                "status": "fail",
                "geo_ip": "198.18.0.30",
                "geo_checked_at": stale_iso
            })),
            // Second stale healthy proxy -> deferred when max_per_tick = 1.
            js_obj(json!({
                "id": "px-stale-2",
                "host": "10.0.0.4",
                "port": 1080,
                "enabled": true,
                "status": "ok",
                "geo_ip": "198.18.0.40",
                "geo_checked_at": stale_iso
            })),
        ];

        let svc = Arc::new(ProxyService::new(
            Pool::load(&rows, None, 0),
            SharedSlots::new(Box::new(MemSlots::default()), Arc::new(|| 0)),
            Arc::new(NoopPersist),
            Arc::new(NoopEgress),
            Arc::new(NoopNet),
            Arc::new(NoopNodes),
        ));

        let mut by_host = HashMap::new();
        by_host.insert("10.0.0.1".to_owned(), "203.0.113.50".to_owned());
        by_host.insert("10.0.0.4".to_owned(), "198.18.0.40".to_owned());
        let geo = Arc::new(ScriptedGeo {
            by_host,
            calls: AtomicUsize::new(0),
            v6_calls: AtomicUsize::new(0),
        });
        let warnings: Arc<parking_lot::Mutex<Vec<String>>> =
            Arc::new(parking_lot::Mutex::new(Vec::new()));
        let warnings_sink = Arc::clone(&warnings);
        let clock_ref = Arc::clone(&now_ms);

        let lp = ProbeLoop::new(
            Arc::clone(&svc),
            ProbeDeps {
                dialer: Arc::new(FailDialer),
                trust: Trust::system(),
                latency: Arc::new(DummyLatency),
                geo: geo.clone(),
                egress: Arc::new(NoEgress),
                nodes: Arc::new(NoNodes),
                vm_site: Arc::new(|_| Some(None)),
                uses_host_egress: Arc::new(|_, _| false),
                anthropic_target: Target::default(),
                dns_id: Arc::new(|| 1),
                now: Arc::new(move || clock_ref.load(Ordering::SeqCst)),
                stagger: Duration::ZERO,
                on_change: Arc::new(|| {}),
                warn: Arc::new(move |msg| warnings_sink.lock().push(msg.to_owned())),
                on_cascade: Arc::new(|_| {}),
            },
        );

        // Fresh IPv4-only proxy hits cache on non-forced detect_geo without calling v4 or v6.
        let (cached_res, mutated) = lp.detect_geo("px-active", false, false).await;
        assert_eq!(cached_res["ok"], json!(true));
        assert_eq!(cached_res["cached"], json!(true));
        assert!(!mutated);
        assert_eq!(geo.calls.load(Ordering::SeqCst), 0);
        assert_eq!(geo.v6_calls.load(Ordering::SeqCst), 0);

        // Refresh with cap=1 processes only the first stale healthy proxy (`px-drift`).
        let sweep = lp.refresh_stale_geo(GEO_AUTO_REFRESH_MAX_AGE_MS, 1).await;
        assert_eq!(sweep["refreshed"], json!(1));
        assert_eq!(sweep["drifted"], json!(1));
        assert_eq!(geo.calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            geo.v6_calls.load(Ordering::SeqCst),
            0,
            "ipv6_enabled=false must skip v6 geo probes"
        );

        // Verify drift metadata persisted on row + state and both drift & collision warnings fired.
        {
            let ctl = svc.ctl.lock().await;
            let row = ctl.pool.pool.row("px-drift").unwrap();
            assert_eq!(row.get("geo_ip"), Some(&JsValue::from("203.0.113.50")));
            assert_eq!(row.get("prev_geo_ip"), Some(&JsValue::from("198.18.0.10")));
            assert!(row.get("geo_ip_drifted_at").is_some_and(JsValue::truthy));
        }
        let drift_rec = lp.state.lock().ip_drifts.get("px-drift").cloned().unwrap();
        assert_eq!(drift_rec.prev_geo_ip, "198.18.0.10");
        assert_eq!(drift_rec.current_geo_ip, "203.0.113.50");
        assert_eq!(drift_rec.bound_vm_ids, vec!["vm-1".to_owned()]);

        let logs = warnings.lock().clone();
        assert!(
            logs.iter().any(|m| m.contains("[proxy-geo-drift]")
                && m.contains("198.18.0.10")
                && m.contains("203.0.113.50")),
            "expected drift warning, got: {logs:?}"
        );
        assert!(
            logs.iter().any(|m| m.contains("[proxy-geo-collision]")
                && m.contains("px-active")
                && m.contains("203.0.113.50")),
            "expected collision warning, got: {logs:?}"
        );
    }

    #[tokio::test]
    async fn refresh_stale_geo_respects_budget_and_spawn_reentrancy_guard() {
        let now_ms = Arc::new(AtomicI64::new(1_800_000_000_000_i64));
        let stale_iso =
            iso_from_ms(now_ms.load(Ordering::SeqCst) - GEO_AUTO_REFRESH_MAX_AGE_MS - 60_000);
        let rows = vec![
            js_obj(json!({
                "id": "px-1",
                "host": "10.0.1.1",
                "port": 1080,
                "enabled": true,
                "status": "ok",
                "geo_ip": "198.18.1.1",
                "geo_checked_at": stale_iso
            })),
            js_obj(json!({
                "id": "px-2",
                "host": "10.0.1.2",
                "port": 1080,
                "enabled": true,
                "status": "ok",
                "geo_ip": "198.18.1.2",
                "geo_checked_at": stale_iso
            })),
        ];

        struct AdvancingClockGeo {
            clock: Arc<AtomicI64>,
            step_ms: i64,
            calls: AtomicUsize,
        }
        #[async_trait]
        impl GeoLookup for AdvancingClockGeo {
            async fn v4(&self, _proxy_url: &str, _timeout_ms: Option<f64>) -> Value {
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.clock.fetch_add(self.step_ms, Ordering::SeqCst);
                json!({ "ok": true, "geo": { "ip": "198.51.100.9" } })
            }
            async fn v6(&self, _proxy_url: &str, _timeout_ms: Option<f64>) -> Value {
                json!({ "ok": false, "error": "no_v6" })
            }
        }

        let svc = Arc::new(ProxyService::new(
            Pool::load(&rows, None, 0),
            SharedSlots::new(Box::new(MemSlots::default()), Arc::new(|| 0)),
            Arc::new(NoopPersist),
            Arc::new(NoopEgress),
            Arc::new(NoopNet),
            Arc::new(NoopNodes),
        ));
        let geo = Arc::new(AdvancingClockGeo {
            clock: Arc::clone(&now_ms),
            step_ms: 5_000,
            calls: AtomicUsize::new(0),
        });
        let clock_ref = Arc::clone(&now_ms);
        let lp = ProbeLoop::new(
            svc,
            ProbeDeps {
                dialer: Arc::new(FailDialer),
                trust: Trust::system(),
                latency: Arc::new(DummyLatency),
                geo: geo.clone(),
                egress: Arc::new(NoEgress),
                nodes: Arc::new(NoNodes),
                vm_site: Arc::new(|_| Some(None)),
                uses_host_egress: Arc::new(|_, _| false),
                anthropic_target: Target::default(),
                dns_id: Arc::new(|| 1),
                now: Arc::new(move || clock_ref.load(Ordering::SeqCst)),
                stagger: Duration::ZERO,
                on_change: Arc::new(|| {}),
                warn: Arc::new(|_| {}),
                on_cascade: Arc::new(|_| {}),
            },
        );

        // Budget of 4_000 ms: first proxy advances clock by 5_000 ms, so second proxy is skipped.
        let res = lp
            .refresh_stale_geo_with_budget(GEO_AUTO_REFRESH_MAX_AGE_MS, 10, 4_000)
            .await;
        assert_eq!(res["ok"], json!(true));
        assert_eq!(res["refreshed"], json!(1));
        assert_eq!(res["budget_exceeded"], json!(true));
        assert_eq!(geo.calls.load(Ordering::SeqCst), 1);

        // Re-entrancy guard prevents spawning while a sweep is active.
        lp.state.lock().geo_sweeping = true;
        assert!(!lp.spawn_refresh_stale_geo(GEO_AUTO_REFRESH_MAX_AGE_MS, 5));
        lp.state.lock().geo_sweeping = false;
        assert!(lp.spawn_refresh_stale_geo(GEO_AUTO_REFRESH_MAX_AGE_MS, 5));
    }

    #[test]
    fn anthropic_auto_probe_is_off_unless_explicitly_enabled() {
        for off in [
            None,
            Some(""),
            Some("  "),
            Some("0"),
            Some("false"),
            Some("no"),
            Some("on"),
            Some("11"),
        ] {
            assert!(!parse_anthropic_auto_probe_flag(off), "{off:?}");
        }
        for on in ["1", "true", "TRUE", "True", "yes", "YES", " 1 ", "\ttrue\n"] {
            assert!(parse_anthropic_auto_probe_flag(Some(on)), "{on:?}");
        }
    }

    #[test]
    fn anthropic_auto_probe_max_age_is_six_hours() {
        assert_eq!(ANTHROPIC_AUTO_MAX_AGE_MS, 6 * 3_600_000);
    }
}
