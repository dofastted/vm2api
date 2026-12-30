//! Proxy pool routes (`/api/panel/proxies*`, `POST /api/panel/vms/:id/allocate-proxy`,
//! `GET /api/panel/outbound-profile`), `panel-routes.mjs:11139-11142,11595-12137`.
//!
//! **Exit rule.** Every change of a slot's `vm.proxy` goes through the vm2-slot exit controller
//! ([`vm2_slot::exit_control::ExitController`]): `bind`, `unbind`, `allocate-proxy`, a connection
//! edit (`PUT /proxies/:id`) and `import` with `bind_vm_id` are its explicit doors and each writes
//! an [`ExitAudit`]. Nothing here writes `vm.proxy` itself. Deleting a proxy keeps `vm.proxy` and
//! marks the slot `proxy_required` (D14); unbinding marks `exit_released` (D15); a probe-dead proxy
//! keeps its binding (D13). These are the approved differences from Node
//! (vm2-slot `DIFFERENCES.md` D1/D13–D16, vm2-panel `DIFFERENCES.md` P7-*).
//!
//! Host-side follow-ups (`ensureProxyEgress` / `stopProxyEgress` / reload) are handed to the
//! [`EgressRunner`] port; probes / geo / anthropic checks to the [`ProxyNet`] port.

use super::RequestMeta;
use super::p7util::{decoded_segment, deps_or_500, raw_segment};
use super::proxy_view::{SlotFacts, SnapshotInput, panel_snapshot, public_config, public_proxy};
use crate::auth::AuthContext;
use crate::body::read_json_body;
use crate::p7::P7Deps;
use crate::response::{json, ok};
use crate::routes::spec::Method;
use crate::state::PanelState;
use async_trait::async_trait;
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, delete, get, post, put};
use http::StatusCode;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;
use vm2_slot::exit_control::{ControlError, EgressAction, ExitAudit, ExitController, SlotRecords};
use vm2_slot::jscompat_local::json::{JsObject, JsValue, is_js_whitespace, js_trim};
use vm2_slot::json_bridge::{from_serde, obj_from_serde, obj_to_serde, to_serde};
use vm2_slot::naming::{LOCAL_EGRESS_ID, is_local_egress_proxy, network_name};
use vm2_slot::proxy_pool::{Pool, PoolError, parse_socks5_line, proxy_scheme};
use vm2_slot::socks::{ip_family, normalize_socks_host, socks_endpoint};

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![
        (
            Method::Get,
            "/api/panel/outbound-profile",
            get(outbound_profile),
        ),
        (
            Method::Get,
            "/api/panel/client-releases",
            get(client_releases),
        ),
        (
            Method::Post,
            "/api/panel/client-releases/refresh",
            post(refresh_client_releases),
        ),
        (Method::Get, "/api/panel/proxies", get(list)),
        (Method::Post, "/api/panel/proxies/local", post(ensure_local)),
        (Method::Post, "/api/panel/proxies/import", post(import)),
        (Method::Post, "/api/panel/proxies/geo", post(geo_all)),
        (Method::Post, "/api/panel/proxies/probe", post(probe_all)),
        (
            Method::Post,
            "/api/panel/proxies/refresh-helpers",
            post(refresh),
        ),
        (Method::Get, "/api/panel/proxies/config", get(get_config)),
        (Method::Put, "/api/panel/proxies/config", put(put_config)),
        (Method::Put, "/api/panel/proxies/:id", put(update)),
        (Method::Delete, "/api/panel/proxies/:id", delete(remove)),
        (Method::Post, "/api/panel/proxies/:id/reveal", post(reveal)),
        (
            Method::Post,
            "/api/panel/proxies/:id/probe",
            post(probe_one),
        ),
        (
            Method::Post,
            "/api/panel/proxies/:id/anthropic-probe",
            post(anthropic_probe),
        ),
        (Method::Post, "/api/panel/proxies/:id/geo", post(geo_one)),
        (Method::Post, "/api/panel/proxies/:id/enable", post(enable)),
        (
            Method::Post,
            "/api/panel/proxies/:id/disable",
            post(disable),
        ),
        (Method::Post, "/api/panel/proxies/:id/bind", post(bind)),
        (Method::Post, "/api/panel/proxies/:id/unbind", post(unbind)),
        (
            Method::Post,
            "/api/panel/vms/:id/allocate-proxy",
            post(allocate),
        ),
    ]
}

// ----------------------------------------------------------------------------- ports

/// Slot records the exit controller reads and writes (`vms/<id>.json`; vm2d passes the slot
/// package's file store, tests an in-memory map).
pub struct SharedSlots {
    inner: Box<dyn SlotRecords + Send + Sync>,
    now_ms: Arc<dyn Fn() -> i64 + Send + Sync>,
}

impl SharedSlots {
    pub fn new(
        inner: Box<dyn SlotRecords + Send + Sync>,
        now_ms: Arc<dyn Fn() -> i64 + Send + Sync>,
    ) -> Self {
        Self { inner, now_ms }
    }
}

impl SlotRecords for SharedSlots {
    fn get(&self, id: &str) -> Option<JsObject> {
        self.inner.get(id)
    }
    fn ids(&self) -> Vec<String> {
        self.inner.ids()
    }
    /// Every record write gets `updated_at` like Node's `patchVmRecord` (`bindVmProxy` stamps it
    /// even when the binding is unchanged).
    fn put(&mut self, id: &str, mut vm: JsObject) {
        vm.set(
            "updated_at",
            vm2_slot::jscompat_local::time::iso_from_ms((self.now_ms)()),
        );
        self.inner.put(id, vm)
    }
    fn remove(&mut self, id: &str) {
        self.inner.remove(id)
    }
}

/// Persistence of the pool (`proxies` rows + `settings.proxy_pool_config`).
#[async_trait]
pub trait ProxyPersistence: Send + Sync {
    /// Write rows that changed since the last save and delete rows that are gone (Node
    /// `_flushPgDiff`), then the config when it changed.
    async fn save(&self, rows: &[JsObject], config: &JsObject) -> Result<(), String>;

    /// The pool was replaced by stored rows: the next save is a difference from these.
    async fn reloaded(&self, _rows: &[JsObject], _config: &JsObject) {}
}

/// The host side of an exit (vm2-slot `egress::ops`: kin-egress networks / helpers, slot reloads).
#[async_trait]
pub trait EgressRunner: Send + Sync {
    /// `false` = test mode (Node `KIN_CRS_MOCK=1`): no slot reloads and no helper restarts for
    /// edits / DNS changes. Production is always live.
    fn live(&self) -> bool;
    /// `ensureProxyEgress(proxy)`; `Err(error)` on failure.
    async fn ensure(&self, proxy_id: &str) -> Result<(), String>;
    /// Rebuild the helpers that run an older program, one at a time (vm2-hostports
    /// `egress::replace`); its report.
    async fn refresh_helpers(&self) -> Value {
        json!({ "ok": true, "items": [] })
    }
    /// `stopProxyEgress(proxyId)`.
    async fn stop(&self, proxy_id: &str);
    /// For a running slot: `setScheduleHold(maintenance, { tag: hold_tag })` → `reloadSlotReady` →
    /// on success `restoreSchedulableIfReady(vmId, { by: 'proxy_rebind' })`; `{ ok, error }`.
    async fn reload_slot(&self, vm_id: &str, hold_tag: &str) -> Value;
    /// `slotEgressFollowsProxy(vmId, proxyId)` (puts a maintenance hold when the container stayed
    /// on its old network).
    async fn follows(&self, vm_id: &str, proxy_id: &str) -> Value;
    /// `slotsStillOnEgress(proxyId)`: slot ids whose container is still attached to the exit network.
    async fn slots_still_on(&self, network: &str) -> Vec<String>;
    /// Shared-egress reload after a DNS change; `None` when skipped.
    async fn reload_shared(&self, dns_primary: &Value) -> Option<Value>;
    /// `syncIpv6ProxyEgress` after `ipv6_enabled` changed.
    async fn sync_ipv6(&self) -> Vec<Value>;
}

/// Runs `Ensure` / `Stop` (Node calls these with `egressEnabled()`, which is always true).
async fn run_exit_actions(egress: &dyn EgressRunner, actions: &[EgressAction]) {
    for a in actions {
        match a {
            EgressAction::Ensure(id) => {
                let _ = egress.ensure(id).await;
            }
            EgressAction::Stop(id) => egress.stop(id).await,
            EgressAction::ReloadSlot(_) => {}
        }
    }
}

/// The maintenance-hold tag of a rebind / allocate / import-bind reload (Node
/// panel-routes.mjs:11694, :12027, :12132; a proxy edit uses `proxy_edit_worker_reload`, :11839).
const HOLD_TAG_REBIND: &str = "proxy_rebind_worker_reload";

/// `vm?.status === 'running' && KIN_CRS_MOCK !== '1'` → reload; `None` otherwise.
async fn reload_if_running(
    svc: &ProxyService,
    status: Option<String>,
    vm_id: &str,
    hold_tag: &str,
) -> Option<Value> {
    if status.as_deref() == Some("running") && svc.egress.live() {
        Some(svc.egress.reload_slot(vm_id, hold_tag).await)
    } else {
        None
    }
}

fn vm_status(ctl: &ExitController<SharedSlots>, vm_id: &str) -> Option<String> {
    ctl.slots.get(vm_id).and_then(|vm| {
        vm.get("status")
            .and_then(JsValue::as_str)
            .map(str::to_owned)
    })
}

fn edit_workers(
    ctl: &ExitController<SharedSlots>,
    out: &vm2_slot::exit_control::ExplicitOutcome,
) -> Vec<(String, Option<String>)> {
    // The controller rewrites every record naming the exit, even if the row's list drifted.
    out.egress
        .iter()
        .filter_map(|action| match action {
            EgressAction::ReloadSlot(id) => Some((id.clone(), vm_status(ctl, id))),
            _ => None,
        })
        .collect()
}

/// Network checks through a proxy (probe, geo, api.anthropic.com). The production implementation
/// lives with the probe loop; the answers are Node's result objects.
#[async_trait]
pub trait ProxyNet: Send + Sync {
    async fn probe(&self, svc: &ProxyService, id: &str) -> Value;
    async fn probe_all(&self, svc: &ProxyService) -> Value;
    async fn anthropic(&self, svc: &ProxyService, id: &str) -> Value;
    async fn geo(&self, svc: &ProxyService, id: &str, force: bool) -> Value;
    async fn geo_all(&self, svc: &ProxyService, only_enabled: bool, force: bool) -> Value;
}

/// Cluster nodes for the proxy views (`clusterManager.list()`: `{ id, label, ... }`).
pub trait NodeList: Send + Sync {
    fn nodes(&self) -> Vec<Value>;
}

/// The proxy pool + exit controller, one writer at a time (Node's single proxy-pool owner).
pub struct ProxyService {
    pub ctl: Mutex<ExitController<SharedSlots>>,
    pub persistence: Arc<dyn ProxyPersistence>,
    pub egress: Arc<dyn EgressRunner>,
    pub net: Arc<dyn ProxyNet>,
    pub nodes: Arc<dyn NodeList>,
    /// In-memory api.anthropic.com results (`_anthropicResults`), never persisted.
    pub anthropic: parking_lot::Mutex<HashMap<String, Value>>,
    /// Exit audit sink (lifecycle events); every explicit command lands here.
    pub audit: Arc<dyn Fn(&ExitAudit) + Send + Sync>,
    /// The newest rows + config a reader copied ([`ProxyService::pool_copy`]).
    last_copy: parking_lot::Mutex<Arc<PoolRowsCopy>>,
    /// Revision of the last copy taken; only advanced under `ctl`.
    copy_revision: std::sync::atomic::AtomicU64,
    list_copy_gate: Mutex<()>,
    writing: tokio::sync::watch::Sender<Option<Arc<PoolRowsCopy>>>,
}

/// Lists overlapping a slow save may read the state immediately before the write.
/// The snapshot belongs to this guard only, including on cancellation or error.
pub struct PoolWrite<'a> {
    ctl: tokio::sync::MutexGuard<'a, ExitController<SharedSlots>>,
    service: &'a ProxyService,
    before: Arc<PoolRowsCopy>,
}

impl PoolWrite<'_> {
    pub fn rows_changed(&self) -> bool {
        self.ctl.pool.rows() != self.before.rows.as_slice()
    }
}

impl std::ops::Deref for PoolWrite<'_> {
    type Target = ExitController<SharedSlots>;

    fn deref(&self) -> &Self::Target {
        &self.ctl
    }
}

impl std::ops::DerefMut for PoolWrite<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.ctl
    }
}

impl Drop for PoolWrite<'_> {
    fn drop(&mut self) {
        // Withdraw before unlocking so a prior writer cannot clear the next one's view.
        self.service.writing.send_replace(None);
    }
}

/// A point-in-time copy of the pool rows + config, taken under one short `ctl` lock. Read-only
/// views (the `/vms` pool phase, slot diagnose, the Gemini inventory) build from it off the lock.
pub struct PoolRowsCopy {
    pub rows: Vec<JsObject>,
    pub config: JsObject,
    /// Taken under `ctl`, so a higher revision is always the later pool state.
    revision: u64,
}

/// How long a read-only view waits for `ctl` before it answers from the last copy.
pub const POOL_READ_WAIT: std::time::Duration = std::time::Duration::from_millis(500);

impl ProxyService {
    pub fn new(
        pool: Pool,
        slots: SharedSlots,
        persistence: Arc<dyn ProxyPersistence>,
        egress: Arc<dyn EgressRunner>,
        net: Arc<dyn ProxyNet>,
        nodes: Arc<dyn NodeList>,
    ) -> Self {
        let first = Arc::new(PoolRowsCopy {
            rows: pool.rows().to_vec(),
            config: pool.config.clone(),
            revision: 0,
        });
        Self {
            ctl: Mutex::new(ExitController::new(pool, slots)),
            persistence,
            egress,
            net,
            nodes,
            anthropic: parking_lot::Mutex::new(HashMap::new()),
            audit: Arc::new(|_| {}),
            last_copy: parking_lot::Mutex::new(first),
            copy_revision: std::sync::atomic::AtomicU64::new(0),
            list_copy_gate: Mutex::new(()),
            writing: tokio::sync::watch::channel(None).0,
        }
    }

    /// Non-blocking snapshot of the latest published pool rows + config for synchronous hooks.
    pub fn cached_copy(&self) -> Arc<PoolRowsCopy> {
        self.last_copy.lock().clone()
    }

    /// The pool rows + config for a read-only view. `ctl` is a FIFO lock that the prober and the
    /// exit writes hold across their PostgreSQL save, so a reader waits at most `wait` and then
    /// answers from the last copy instead of queueing behind the save (2.0.233 cutover: the
    /// `/vms` pool phase took 1.1-17.8 s and a slot diagnose 5.5-6 s waiting here).
    pub async fn pool_copy(&self, wait: std::time::Duration) -> Arc<PoolRowsCopy> {
        let Ok(ctl) = tokio::time::timeout(wait, self.ctl.lock()).await else {
            return self.last_copy.lock().clone();
        };
        let copy = self.copy_locked(&ctl);
        drop(ctl);
        self.publish_copy(copy.clone());
        copy
    }

    /// Replaces the pool with stored rows, for a restore or a standby that takes over: the
    /// previous leader kept editing its own pool after this process loaded one.
    pub async fn replace_pool(&self, rows: &[JsObject], config: Option<&JsObject>, now_ms: i64) {
        let mut ctl = self.ctl.lock().await;
        ctl.pool = Pool::load(rows, config, now_ms);
        self.persistence
            .reloaded(ctl.pool.rows(), &ctl.pool.config)
            .await;
        let copy = self.copy_locked(&ctl);
        self.publish_copy(copy);
    }

    pub async fn write_pool(&self) -> PoolWrite<'_> {
        self.begin_write(self.ctl.lock().await)
    }

    pub fn try_write_pool(&self) -> Option<PoolWrite<'_>> {
        Some(self.begin_write(self.ctl.try_lock().ok()?))
    }

    fn begin_write<'a>(
        &'a self,
        ctl: tokio::sync::MutexGuard<'a, ExitController<SharedSlots>>,
    ) -> PoolWrite<'a> {
        let before = self.copy_locked(&ctl);
        // The guard is held across a PostgreSQL save; readers that do not wait for it get this.
        self.publish_copy(before.clone());
        self.writing.send_replace(Some(before.clone()));
        PoolWrite {
            ctl,
            service: self,
            before,
        }
    }

    /// Never reuse a list from before a completed ownership change. An overlapping
    /// writer supplies its own coherent pre-write view, not the timeout fallback.
    pub async fn list_copy(&self) -> Arc<PoolRowsCopy> {
        let floor = self
            .copy_revision
            .load(std::sync::atomic::Ordering::Acquire);
        let _reader = self.list_copy_gate.lock().await;
        {
            let latest = self.last_copy.lock();
            if latest.revision > floor {
                return latest.clone();
            }
        }
        let mut writing = self.writing.subscribe();
        let lock = self.ctl.lock();
        tokio::pin!(lock);
        let ctl = loop {
            if let Some(copy) = writing.borrow_and_update().clone() {
                return copy;
            }
            tokio::select! {
                ctl = &mut lock => break ctl,
                _ = writing.changed() => continue,
            }
        };
        let copy = self.copy_locked(&ctl);
        drop(ctl);
        self.publish_copy(copy.clone());
        copy
    }

    /// A copy of the pool under the caller's `ctl` guard, stamped with the next revision.
    pub fn copy_locked(&self, ctl: &ExitController<SharedSlots>) -> Arc<PoolRowsCopy> {
        use std::sync::atomic::Ordering;
        Arc::new(PoolRowsCopy {
            rows: ctl.pool.rows().to_vec(),
            config: ctl.pool.config.clone(),
            revision: self.copy_revision.fetch_add(1, Ordering::AcqRel) + 1,
        })
    }

    /// Make `copy` the fallback answer unless a later copy is already published: a reader
    /// preempted between its copy and this call must not bring back an older pool.
    pub fn publish_copy(&self, copy: Arc<PoolRowsCopy>) -> bool {
        let mut last = self.last_copy.lock();
        if copy.revision <= last.revision {
            return false;
        }
        *last = copy;
        true
    }

    async fn save(&self, ctl: &ExitController<SharedSlots>) -> Result<(), String> {
        self.persistence
            .save(ctl.pool.rows(), &ctl.pool.config)
            .await
    }

    /// vm2d activation (server.mjs:941-951 + `syncNodeLocalEgress` :1870-1881): an empty pool gets
    /// `px-local` (first install: a slot needs an exit to boot), then one local row per cluster
    /// node. Node also runs `adoptNodeLocalBindings()` here, which moves slots off another
    /// machine's local row and rewrites their `vm.proxy`; that is an automatic exit change and is
    /// **not** done (user rule: never auto-rebind; vm2-panel DIFFERENCES P7-4). Returns whether
    /// `px-local` was created (the caller then ensures its egress).
    pub async fn bootstrap(&self) -> Result<bool, String> {
        let nodes = self.nodes.nodes();
        let mut ctl = self.write_pool().await;
        let created = ctl.pool.rows().is_empty();
        if created {
            ctl.pool.pool.ensure_local_for_node(None);
        }
        sync_local_nodes(&mut ctl, &nodes);
        self.save(&ctl).await?;
        drop(ctl);
        if created {
            let _ = self.egress.ensure(LOCAL_EGRESS_ID).await;
        }
        Ok(created)
    }

    fn emit(&self, audits: &[ExitAudit]) {
        for a in audits {
            (self.audit)(a);
        }
    }
}

// ----------------------------------------------------------------------------- helpers

fn not_found(code: &str) -> Response {
    json(
        StatusCode::NOT_FOUND,
        &json!({ "ok": false, "error": { "type": "not_found_error", "code": code, "message": code } }),
    )
}

fn ipv6_disabled(code: &Value) -> Response {
    json(
        StatusCode::CONFLICT,
        &json!({ "ok": false, "error": { "code": code, "message": "IPv6 已关闭，请在设置 → SOCKS5 开启 IPv6 代理出口" } }),
    )
}

fn service(deps: &P7Deps) -> Option<Arc<ProxyService>> {
    deps.proxies.clone()
}

/// The identity as `panelIdentity(req)` sees it.
fn role_of(auth: &AuthContext) -> String {
    auth.identity().role.as_str().to_owned()
}

fn actor_of(auth: &AuthContext) -> String {
    let id = auth.identity();
    id.user
        .clone()
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| id.role.as_str().to_owned())
}

struct Ctx {
    deps: P7Deps,
    svc: Arc<ProxyService>,
}

fn ctx(state: &PanelState) -> Result<Ctx, Box<Response>> {
    let missing = || Box::new(crate::p7::missing());
    let deps = deps_or_500(state).ok_or_else(missing)?;
    let svc = service(&deps).ok_or_else(missing)?;
    Ok(Ctx { deps, svc })
}

async fn facts_vms(deps: &P7Deps) -> Vec<Value> {
    deps.slots.list().await
}

fn public_row(
    svc: &ProxyService,
    ctl: &ExitController<SharedSlots>,
    row: &JsObject,
    vms: &[Value],
    nodes: &[Value],
) -> Value {
    let anthropic = anthropic_of(svc, row);
    public_proxy(
        row,
        &ctl.pool.config,
        &SlotFacts { vms, nodes },
        anthropic.as_ref(),
    )
}

/// `_anthropicResultOf(p)`: only while the row's endpoint is the one that was checked.
fn anthropic_of(svc: &ProxyService, row: &JsObject) -> Option<Value> {
    let id = row.get("id").map(JsValue::to_js_string).unwrap_or_default();
    let hit = svc.anthropic.lock().get(&id).cloned()?;
    let key = endpoint_key(row);
    if hit.get("endpoint").and_then(Value::as_str) != Some(key.as_str()) {
        return None;
    }
    let mut view = hit.as_object().cloned().unwrap_or_default();
    view.remove("endpoint");
    Some(Value::Object(view))
}

fn endpoint_key(row: &JsObject) -> String {
    vm2_slot::socks::socks_proxy_url(Some(&JsValue::Object(row.clone())), "socks5h")
        .unwrap_or_default()
}

/// `readBody(req, max)` → the handler's Node error on failure.
async fn body_or_error(body: Body, max: usize) -> Result<Value, Box<Response>> {
    read_json_body(body, max)
        .await
        .map_err(|e| Box::new(e.into_response()))
}

/// `readBody(req, max).catch(() => ({}))`.
async fn body_or_empty(body: Body, max: usize) -> Value {
    read_json_body(body, max)
        .await
        .unwrap_or_else(|_| json!({}))
}

fn row_by_id<'a>(ctl: &'a ExitController<SharedSlots>, id: &str) -> Option<&'a JsObject> {
    ctl.pool.pool.row(id)
}

/// `syncVmTimezoneFromProxy(..)` answer when following is off (`follow_proxy_timezone === false`).
/// With following on, the zone is applied by the slot package (`SlotTimezone` in vm2-slot's
/// identity sync, S2) — the panel reports what the pool knows.
fn timezone_sync(ctl: &ExitController<SharedSlots>, vm_id: &str, proxy_id: Option<&str>) -> Value {
    let skip = |reason: &str| json!({ "ok": false, "applied": false, "timezone": Value::Null, "reason": reason });
    if vm_id.is_empty() {
        return skip("vm_id_required");
    }
    if ctl.pool.config.get("follow_proxy_timezone") == Some(&JsValue::Bool(false)) {
        return skip("follow_proxy_timezone_disabled");
    }
    let Some(vm) = ctl.slots.get(vm_id) else {
        return skip("vm_not_found");
    };
    if vm.get("timezone_source").and_then(JsValue::as_str) == Some("manual") {
        return skip("timezone_pinned");
    }
    let bound = proxy_id.map(str::to_owned).or_else(|| {
        vm.get("proxy")
            .and_then(|p| p.get("id"))
            .map(JsValue::to_js_string)
    });
    let zone = bound
        .as_deref()
        .and_then(|id| ctl.pool.pool.row(id))
        .and_then(|r| r.get("geo_timezone"))
        .map(JsValue::to_js_string)
        .map(|z| vm2_core::routing::tz::valid_timezone_str(&z))
        .unwrap_or_default();
    if zone.is_empty() {
        return skip("proxy_timezone_unknown");
    }
    if vm.get("timezone").and_then(JsValue::as_str) == Some(zone.as_str()) {
        return json!({ "ok": true, "applied": false, "timezone": zone, "reason": "already_current" });
    }
    // Writing the zone is the slot package's (identity files + running worker); the panel answer
    // reports the decision.
    json!({ "ok": true, "applied": true, "timezone": zone, "reason": Value::Null })
}

fn pool_error_response(e: &ControlError) -> Response {
    match e {
        ControlError::VmNotFound => not_found("vm_not_found"),
        other => {
            let code = other.to_string();
            json(
                StatusCode::BAD_REQUEST,
                &json!({ "ok": false, "error": { "type": "invalid_request_error", "code": code, "message": code } }),
            )
        }
    }
}

// ----------------------------------------------------------------------------- routes

/// `GET /api/panel/outbound-profile` (`admin/outbound-profile.mjs`).
async fn outbound_profile(State(state): State<PanelState>) -> Response {
    let Some(deps) = deps_or_500(&state) else {
        return crate::p7::missing();
    };
    json(
        StatusCode::OK,
        &ok(json!({ "profile": deps.routing.outbound_profile() })),
    )
}

/// `GET /api/panel/client-releases` — cached official Claude CLI & Desktop latest releases + gate config.
async fn client_releases(State(state): State<PanelState>) -> Response {
    let Some(deps) = deps_or_500(&state) else {
        return crate::p7::missing();
    };
    json(StatusCode::OK, &ok(deps.routing.client_releases().await))
}

/// `POST /api/panel/client-releases/refresh` — trigger an immediate upstream release check.
async fn refresh_client_releases(State(state): State<PanelState>) -> Response {
    let Some(deps) = deps_or_500(&state) else {
        return crate::p7::missing();
    };
    json(
        StatusCode::OK,
        &ok(deps.routing.refresh_client_releases().await),
    )
}

/// `GET /api/panel/proxies`.
async fn list(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    let c = match ctx(&state) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let role = role_of(&auth);
    let vms = facts_vms(&c.deps).await;
    let nodes = c.svc.nodes.nodes();
    let copy = c.svc.list_copy().await;
    let anthropic = |p: &JsObject| anthropic_of(&c.svc, p);
    let input = SnapshotInput {
        rows: &copy.rows,
        config: &copy.config,
        facts: SlotFacts {
            vms: &vms,
            nodes: &nodes,
        },
        probing: false,
        anthropic: &anthropic,
    };
    let owner = if role == "user" {
        auth.user_id.clone()
    } else {
        None
    };
    let mut snap = panel_snapshot(&input, &role, owner.as_deref());
    shape_proxy_list(&mut snap, &role, &meta.search);
    json(StatusCode::OK, &ok(Value::Object(snap)))
}

/// Search terms of a query, by the same rules as `normalizeProxySearchTerms` (web). A recognized
/// proxy URI, import line or IP (also as `user:pass@IP`) is reduced to its address, and only then
/// are credentials dropped; anything else stays one keyword, whatever it contains.
fn normalize_proxy_query_terms(raw: &str) -> Vec<String> {
    let q = js_trim(raw).to_ascii_lowercase();
    if q.is_empty() {
        return Vec::new();
    }
    let text = q.trim_matches(|c: char| matches!(c, '\'' | '"') || is_js_whitespace(c));
    let uri_host = text
        .split_once("://")
        .filter(|(scheme, _)| {
            scheme.starts_with(|c: char| c.is_ascii_alphabetic())
                && scheme
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
        })
        .map(|(_, rest)| {
            let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
            authority.rsplit_once('@').map_or(authority, |(_, h)| h)
        });
    // An empty term would match every row.
    if uri_host == Some("") {
        return vec![q];
    }
    let candidate = uri_host.unwrap_or(text);

    // `user:pass@IP` without a port: an IP is never the domain of an e-mail address.
    let host = candidate.rsplit_once('@').map_or(candidate, |(_, h)| h);
    if ip_family(host) == 4 {
        return vec![host.to_string()];
    }
    // Without a port, IPv6 searches by address, as typed or as stored; with one, the endpoint has
    // to match. After `@` it needs brackets, or its port would be ambiguous.
    let bare = host
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(candidate);
    if ip_family(bare) == 6 {
        let mut terms = vec![bare.to_string(), normalize_socks_host(bare)];
        terms.dedup();
        return terms;
    }
    let term = import_line_endpoint(candidate).or_else(|| uri_host.map(str::to_string));
    vec![term.unwrap_or(q)]
}

/// `host:port` of a line the importer accepts ([`parse_socks5_line`]).
fn import_line_endpoint(line: &str) -> Option<String> {
    // A partly typed IPv6 (`2001:db8:cafe:1234`) also reads as `user:pass:host:port`.
    if line
        .split(':')
        .all(|g| g.len() <= 4 && g.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return None;
    }
    let parsed = parse_socks5_line(line, "socks5")?;
    let endpoint = socks_endpoint(&parsed.host, &JsValue::from(parsed.port));
    // A proxy named `jp:01` would be missed as `jp:1`; only IPs and domains get the port rewritten.
    (parsed.host.contains([':', '.']) || line.contains(&endpoint)).then_some(endpoint)
}

fn proxy_host_endpoint(row: &Value) -> Option<String> {
    let host = row.get("host").and_then(Value::as_str)?.trim();
    if host.is_empty() {
        return None;
    }
    let formatted = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    match row.get("port") {
        Some(Value::Number(n)) => Some(format!("{formatted}:{n}")),
        Some(Value::String(s)) if !s.trim().is_empty() => Some(format!("{formatted}:{}", s.trim())),
        _ => Some(formatted),
    }
}

fn value_matches_any_term(haystack: &[Option<String>], terms: &[String]) -> bool {
    haystack.iter().flatten().any(|s| {
        let lower = s.to_ascii_lowercase();
        terms.iter().any(|term| {
            if term.starts_with('[') && term.contains("]:") {
                return lower == *term;
            }
            lower.contains(term)
        })
    })
}

fn proxy_matches_ip_filter(row: &Value, terms: &[String]) -> bool {
    if terms.is_empty() {
        return true;
    }
    let str_field = |v: Option<&Value>| v.and_then(Value::as_str).map(ToString::to_string);
    let hay = [
        str_field(row.get("host")),
        proxy_host_endpoint(row),
        str_field(row.get("geo").and_then(|g| g.get("ip"))),
        str_field(row.get("geo_v6").and_then(|g| g.get("ip"))),
    ];
    value_matches_any_term(&hay, terms)
}

fn proxy_matches_query_filter(row: &Value, terms: &[String]) -> bool {
    if terms.is_empty() {
        return true;
    }
    let str_field = |v: Option<&Value>| v.and_then(Value::as_str).map(ToString::to_string);
    let mut hay = vec![
        str_field(row.get("id")),
        str_field(row.get("host")),
        proxy_host_endpoint(row),
        str_field(row.get("label")),
        str_field(row.get("node_name")),
        str_field(row.get("node_id")),
        str_field(row.get("bound_vm_id")),
    ];
    if let Some(ids) = row.get("bound_vm_ids").and_then(Value::as_array) {
        for id in ids {
            hay.push(str_field(Some(id)));
        }
    }
    for geo_key in ["geo", "geo_v6"] {
        if let Some(geo) = row.get(geo_key) {
            for field in [
                "ip",
                "country",
                "country_code",
                "city",
                "region",
                "timezone",
                "isp",
            ] {
                hay.push(str_field(geo.get(field)));
            }
        }
    }
    value_matches_any_term(&hay, terms)
}

/// Config keys only an administrator sees.
fn hide_admin_config(cfg: &mut Map<String, Value>) {
    cfg.remove("dns_primary");
    cfg.remove("degraded_pool_ids");
}

fn config_view(config: &JsObject, role: &str) -> Map<String, Value> {
    let mut cfg = public_config(config);
    if role != "admin" {
        hide_admin_config(&mut cfg);
    }
    cfg
}

fn shape_proxy_list(snap: &mut Map<String, Value>, role: &str, search: &str) {
    if role != "admin" {
        if let Some(Value::Object(cfg)) = snap.get_mut("config") {
            hide_admin_config(cfg);
        }
    }
    let params =
        url::form_urlencoded::parse(search.trim_start_matches('?').as_bytes()).collect::<Vec<_>>();
    let get = |k: &str| {
        params
            .iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.to_string())
    };
    let ip_terms = get("ip")
        .map(|v| normalize_proxy_query_terms(&v))
        .unwrap_or_default();
    let q_terms = get("q")
        .map(|v| normalize_proxy_query_terms(&v))
        .unwrap_or_default();
    if !ip_terms.is_empty() || !q_terms.is_empty() {
        if let Some(Value::Array(rows)) = snap.get_mut("proxies") {
            rows.retain(|row| {
                proxy_matches_ip_filter(row, &ip_terms) && proxy_matches_query_filter(row, &q_terms)
            });
        }
    }
    let raw_limit = get("limit");
    let raw_offset = get("offset");
    let has_limit = raw_limit.as_deref().is_some_and(|v| !v.trim().is_empty());
    let has_offset = raw_offset.as_deref().is_some_and(|v| !v.trim().is_empty());
    if has_limit || has_offset {
        let all = match snap.remove("proxies") {
            Some(Value::Array(rows)) => rows,
            _ => Vec::new(),
        };
        let total = all.len() as f64;
        let to_num = |s: &str| vm2_store::jscompat_local::string_to_number(s);
        let parsed_offset = if has_offset {
            to_num(raw_offset.as_deref().unwrap_or(""))
        } else {
            0.0
        };
        let offset = if parsed_offset.is_finite() && parsed_offset > 0.0 {
            parsed_offset.floor()
        } else {
            0.0
        };
        let limit = if has_limit {
            let n = to_num(raw_limit.as_deref().unwrap_or(""));
            if n.is_finite() && n >= 1.0 {
                n.floor().min(1000.0)
            } else {
                1.0
            }
        } else {
            (total - offset).max(0.0)
        };
        let start = (offset as usize).min(all.len());
        let end = ((offset + limit) as usize).min(all.len());
        let page: Vec<Value> = all.into_iter().skip(start).take(end - start).collect();
        let shown = page.len() as f64;
        snap.insert("proxies".into(), Value::Array(page));
        snap.insert(
            "pagination".into(),
            json!({
                "total": total as u64,
                "limit": limit as u64,
                "offset": offset as u64,
                "has_more": offset + shown < total,
            }),
        );
    }
}

#[cfg(test)]
#[test]
fn proxy_edit_reloads_the_workers_whose_exit_was_rewritten() {
    let mut slots = vm2_slot::exit_control::MemSlots::default();
    for (vm, proxy) in [("vm-a", "px-1"), ("vm-b", "px-2")] {
        slots.put(
            vm,
            obj_from_serde(
                json!({"id":vm,"status":"running","proxy":{"id":proxy}})
                    .as_object()
                    .unwrap(),
            ),
        );
    }
    let row = JsObject::new()
        .with("id", "px-1")
        .with("host", "10.0.0.1")
        .with("port", 1080.)
        .with("enabled", true)
        .with("bound_vm_id", "vm-b");
    let mut ctl = ExitController::new(
        Pool::load(&[row], None, 0),
        SharedSlots::new(Box::new(slots), Arc::new(|| 0)),
    );
    let out = ctl
        .explicit_update_proxy("px-1", &JsObject::new().with("host", "10.0.0.2"), "admin")
        .unwrap();
    assert_eq!(
        edit_workers(&ctl, &out),
        [("vm-a".into(), Some("running".into()))]
    );
}

#[cfg(test)]
#[test]
fn proxy_totals_follow_the_same_slot_limit_as_binding() {
    let row = JsObject::new().with("id", "px-1").with("enabled", true);
    let config = JsObject::new()
        .with("bind_limit", 2.0)
        .with("bind_limit_codex", 1.0)
        .with("bind_limit_gemini", 1.0);
    let mut pool = Pool::load(&[row], Some(&config), 0);
    pool.pool.bind("px-1", "vm-a", false).unwrap();
    pool.pool.bind("px-1", "vm-b", false).unwrap();
    assert_eq!(pool.pool.open_seats(Some("px-1")), 0);
    let vms = [
        json!({"id":"vm-a"}),
        json!({"id":"vm-b","platform":"codex"}),
    ];
    let snap = panel_snapshot(
        &SnapshotInput {
            rows: pool.rows(),
            config: &config,
            facts: SlotFacts {
                vms: &vms,
                nodes: &[],
            },
            probing: false,
            anthropic: &|_| None,
        },
        "admin",
        None,
    );
    for key in ["bind_limit", "bind_limit_codex", "bind_limit_gemini"] {
        assert_eq!(snap["config"][key], 2);
        assert_eq!(snap["proxies"][0][key], 2);
        assert_eq!(snap["totals"][key], 2);
        assert_eq!(config_view(&config, "admin")[key], 2);
    }
    assert_eq!(snap["totals"]["codex_slots_cap"], 2);
    assert_eq!(snap["totals"]["codex_slots_used"], 1);
    assert_eq!(
        snap["totals"]["slots_used"],
        snap["proxies"][0]["bound_count"]
    );
    assert_eq!(snap["totals"]["open"], 0);
}

#[cfg(test)]
#[test]
fn p1_proxy_page_counts_only_visible_rows_and_hides_dns() {
    let row = |id: &str, owner: &str| {
        let value = json!({"id": id, "owner_user_id": owner, "host": "example.test", "port": 8080});
        obj_from_serde(value.as_object().unwrap())
    };
    let rows = [row("other", "b"), row("first", "a"), row("second", "a")];
    let input = SnapshotInput {
        rows: &rows,
        config: &JsObject::new(),
        facts: SlotFacts {
            vms: &[],
            nodes: &[],
        },
        probing: false,
        anthropic: &|_| None,
    };
    let mut snap = panel_snapshot(&input, "user", Some("a"));
    snap.insert(
        "config".into(),
        json!({"dns_primary": "private", "degraded_pool_ids": ["first"]}),
    );
    shape_proxy_list(&mut snap, "user", "?limit=1&offset=1");
    assert_eq!(snap["pagination"]["total"], 2);
    assert_eq!(snap["pagination"]["has_more"], false);
    assert_eq!(snap["proxies"][0]["id"], "second");
    assert_eq!(snap["config"], json!({}));
    let mut admin = panel_snapshot(&input, "admin", None);
    shape_proxy_list(&mut admin, "admin", "?limit=9999&offset=50");
    assert_eq!(admin["pagination"]["total"], 3);
    assert_eq!(admin["pagination"]["limit"], 1000);
    assert_eq!(admin["proxies"], json!([]));
}

#[cfg(test)]
#[test]
fn proxy_search_keeps_the_port_and_discards_import_credentials() {
    let row = json!({"host": "2001:db8::1", "port": 10808});
    for query in [
        "[2001:db8::1]:9999",
        "[2001:db8::1]:1080",
        "socks5://user:pass@[2001:db8::1]:9999",
    ] {
        let terms = normalize_proxy_query_terms(query);
        assert!(!proxy_matches_ip_filter(&row, &terms));
        assert!(!proxy_matches_query_filter(&row, &terms));
    }
    for (query, endpoint) in [
        ("[2001:db8::1]:10808:user:pass", "[2001:db8::1]:10808"),
        ("user:pass@[2001:db8::1]:10808", "[2001:db8::1]:10808"),
        ("user:pass@198.51.100.22:1080", "198.51.100.22:1080"),
        ("user:pass:198.51.100.22:1080", "198.51.100.22:1080"),
    ] {
        assert_eq!(normalize_proxy_query_terms(query), [endpoint]);
    }
}

#[cfg(test)]
#[test]
fn proxy_query_terms_follow_the_importer() {
    // Same cases as the `reads %s as %j` table in `proxy-sort.test.ts` (web).
    let cases: &[(&str, &[&str])] = &[
        // An IPv6 address without a port searches by host, also in the stored spelling.
        ("[2001:db8::1]", &["2001:db8::1"]),
        ("socks5://alice:secret@[2001:db8::1]", &["2001:db8::1"]),
        ("2001:0db8::1", &["2001:0db8::1", "2001:db8::1"]),
        ("[2001:0db8::1]", &["2001:0db8::1", "2001:db8::1"]),
        (
            "socks5://alice:secret@[2001:0db8::1]",
            &["2001:0db8::1", "2001:db8::1"],
        ),
        // `user:pass@IP` without a port: an IP is never the domain of an e-mail address.
        ("alice:secret@198.51.100.11", &["198.51.100.11"]),
        (
            "alice:secret@[2001:0db8::1]",
            &["2001:0db8::1", "2001:db8::1"],
        ),
        ("\"198.51.100.11\"", &["198.51.100.11"]),
        // With a port only the endpoint matches.
        ("[2001:db8::1]:10808", &["[2001:db8::1]:10808"]),
        ("[2001:0db8::1]:10808", &["[2001:db8::1]:10808"]),
        (
            "socks5://alice:secret@[2001:db8::1]:9999",
            &["[2001:db8::1]:9999"],
        ),
        (
            "socks5://alice:secret@[2001:0db8::1]:10808",
            &["[2001:db8::1]:10808"],
        ),
        // Import lines.
        ("[2001:db8::1]:10808:alice:secret", &["[2001:db8::1]:10808"]),
        (
            "[2001:0DB8:0::1]:10808:alice:secret",
            &["[2001:db8::1]:10808"],
        ),
        ("alice:secret@[2001:db8::1]:10808", &["[2001:db8::1]:10808"]),
        (
            "alice:secret@[2001:0db8::1]:10808",
            &["[2001:db8::1]:10808"],
        ),
        ("alice:secret@198.51.100.11:1080", &["198.51.100.11:1080"]),
        ("alice:se@cr:et@proxy.example:1080", &["proxy.example:1080"]),
        ("alice:secret:198.51.100.11:1080", &["198.51.100.11:1080"]),
        ("alice:se:cret:198.51.100.11:1080", &["198.51.100.11:1080"]),
        ("198.51.100.11:1080:alice:secret", &["198.51.100.11:1080"]),
        ("198.51.100.11:01080:alice:secret", &["198.51.100.11:1080"]),
        ("'198.51.100.11:1080:alice:secret'", &["198.51.100.11:1080"]),
        (
            "\"alice:secret@198.51.100.11:1080\"",
            &["198.51.100.11:1080"],
        ),
        (
            "\"[2001:0db8::1]:10808:alice:secret\"",
            &["[2001:db8::1]:10808"],
        ),
        // `host:port:user:pass` wins when both ends fit, as in the importer.
        ("198.51.100.11:1080:relay:9999", &["198.51.100.11:1080"]),
        ("alice:1234:198.51.100.11:1080", &["alice:1234"]),
        // Not importable: stays a keyword.
        (
            "[2001:db8::1]:0:alice:secret",
            &["[2001:db8::1]:0:alice:secret"],
        ),
        (
            "alice:secret@198.51.100.11:65536",
            &["alice:secret@198.51.100.11:65536"],
        ),
        (
            "alice:secret:198.51.100.11:0",
            &["alice:secret:198.51.100.11:0"],
        ),
        ("alice:secret@2001:db8::1", &["alice:secret@2001:db8::1"]),
        (
            "alice:secret@198.51.100.256",
            &["alice:secret@198.51.100.256"],
        ),
        (
            "alice:secret:[2001:db8::1]:10808",
            &["alice:secret:[2001:db8::1]:10808"],
        ),
        (
            "2001:db8:1:2:3:4:5:cafe:1080",
            &["2001:db8:1:2:3:4:5:cafe:1080"],
        ),
        ("2001:db8:cafe:1234", &["2001:db8:cafe:1234"]),
        ("jp:01", &["jp:01"]),
        ("jp:01:a:b", &["jp:01:a:b"]),
        ("[jp] tokyo", &["[jp] tokyo"]),
        ("ops@tokyo", &["ops@tokyo"]),
        ("tom@example.com", &["tom@example.com"]),
        // No address left: the input itself, never an empty term that matches every row.
        ("alice:secret@", &["alice:secret@"]),
        ("socks5://", &["socks5://"]),
        ("socks5://alice:secret@", &["socks5://alice:secret@"]),
        ("ftp:///a@proxy.example:80", &["ftp:///a@proxy.example:80"]),
        ("\"\"", &["\"\""]),
        ("  ", &[]),
    ];
    for (query, terms) in cases {
        assert_eq!(normalize_proxy_query_terms(query), *terms, "{query}");
    }
}

#[cfg(test)]
#[test]
fn proxy_list_search_finds_the_pasted_proxy() {
    let mut snap = Map::new();
    snap.insert(
        "proxies".into(),
        json!([
            { "id": "px-1", "host": "198.51.100.11", "port": 1080, "label": "tom@example.com" },
            { "id": "px-2", "host": "2001:db8::1", "port": 10808, "label": "Osaka" },
            { "id": "px-3", "host": "203.0.113.33", "port": 3128, "label": "bob@example.com" }
        ]),
    );
    let ids = |key: &str, query: &str| {
        let search = url::form_urlencoded::Serializer::new(String::new())
            .append_pair(key, query)
            .finish();
        let mut out = snap.clone();
        shape_proxy_list(&mut out, "admin", &format!("?{search}"));
        let rows = out["proxies"].as_array().unwrap();
        rows.iter()
            .map(|row| row["id"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    // Same cases as the `search %s finds %s` table in `proxy-sort.test.ts` (web).
    let cases: &[(&str, Option<&str>)] = &[
        ("2001:0db8::1", Some("px-2")),
        ("[2001:db8::1]", Some("px-2")),
        ("[2001:0db8::1]", Some("px-2")),
        ("[2001:db8::1]:10808", Some("px-2")),
        ("[2001:db8::1]:1080", None),
        ("[2001:db8::1]:9999", None),
        ("[2001:0db8::1]:1080", None),
        ("socks5://alice:secret@[2001:0db8::1]:10808", Some("px-2")),
        ("socks5://alice:secret@[2001:0db8::1]:9999", None),
        ("[2001:0db8::1]:10808:alice:secret", Some("px-2")),
        ("[2001:0db8::1]:1080:alice:secret", None),
        ("alice:secret@[2001:0db8::1]:10808", Some("px-2")),
        ("alice:secret@[2001:0db8::1]:9999", None),
        ("alice:secret@198.51.100.11:1080", Some("px-1")),
        ("alice:secret@198.51.100.11:9999", None),
        ("alice:secret:198.51.100.11:1080", Some("px-1")),
        ("alice:secret:198.51.100.11:9999", None),
        ("'198.51.100.11:1080:alice:secret'", Some("px-1")),
        ("\"alice:secret@198.51.100.11:1080\"", Some("px-1")),
        ("alice:secret@", None),
        ("socks5://", None),
        ("ftp:///a@proxy.example:80", None),
        ("tom@example.com", Some("px-1")),
        ("bob@example.com", Some("px-3")),
    ];
    for (query, id) in cases {
        let found: Vec<&str> = id.iter().copied().collect();
        assert_eq!(ids("q", query), found, "q={query}");
        // `ip` does not search names.
        if !query.ends_with("@example.com") {
            assert_eq!(ids("ip", query), found, "ip={query}");
        }
    }
}

#[cfg(test)]
#[test]
fn p1_proxy_list_filters_by_ip_and_q_before_pagination() {
    let mut snap = Map::new();
    snap.insert(
        "proxies".into(),
        json!([
            {
                "id": "px-1",
                "host": "198.51.100.11",
                "port": 1080,
                "label": "Tokyo-A",
                "status": "dead",
                "enabled": false,
                "geo": { "ip": "203.0.113.11", "country": "Japan" },
                "geo_v6": { "ip": "2001:db8:1::11" }
            },
            {
                "id": "px-2",
                "host": "2001:db8::22",
                "port": 10808,
                "label": "Osaka-B",
                "status": "ok",
                "enabled": true,
                "geo": { "ip": "203.0.113.22", "country": "Japan" }
            }
        ]),
    );

    let mut by_host = snap.clone();
    shape_proxy_list(&mut by_host, "admin", "?ip=198.51.100.11");
    assert_eq!(by_host["proxies"].as_array().unwrap().len(), 1);
    assert_eq!(by_host["proxies"][0]["id"], "px-1");

    let mut by_exit_v4 = snap.clone();
    shape_proxy_list(&mut by_exit_v4, "admin", "?ip=203.0.113.22");
    assert_eq!(by_exit_v4["proxies"].as_array().unwrap().len(), 1);
    assert_eq!(by_exit_v4["proxies"][0]["id"], "px-2");

    let mut by_exit_v6 = snap.clone();
    shape_proxy_list(&mut by_exit_v6, "admin", "?ip=2001%3Adb8%3A1%3A%3A11");
    assert_eq!(by_exit_v6["proxies"].as_array().unwrap().len(), 1);
    assert_eq!(by_exit_v6["proxies"][0]["id"], "px-1");

    let mut by_uri = snap.clone();
    shape_proxy_list(
        &mut by_uri,
        "admin",
        "?ip=socks5%3A%2F%2Fu%3Ap%40198.51.100.11%3A1080",
    );
    assert_eq!(by_uri["proxies"].as_array().unwrap().len(), 1);
    assert_eq!(by_uri["proxies"][0]["id"], "px-1");

    let mut by_q_paged = snap.clone();
    shape_proxy_list(&mut by_q_paged, "admin", "?q=japan&limit=1&offset=1");
    assert_eq!(by_q_paged["pagination"]["total"], 2);
    assert_eq!(by_q_paged["pagination"]["has_more"], false);
    assert_eq!(by_q_paged["proxies"][0]["id"], "px-2");
}

/// `POST /api/panel/proxies/local`: `ensureLocal()` + `syncLocalNodes(nodes)`.
async fn ensure_local(State(state): State<PanelState>) -> Response {
    let c = match ctx(&state) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let vms = facts_vms(&c.deps).await;
    let nodes = c.svc.nodes.nodes();
    let mut ctl = c.svc.write_pool().await;
    let created = ctl.pool.pool.row(LOCAL_EGRESS_ID).is_none();
    ctl.pool.pool.ensure_local_for_node(None);
    let row = ctl
        .pool
        .pool
        .row(LOCAL_EGRESS_ID)
        .cloned()
        .unwrap_or_default();
    let proxy = public_row(&c.svc, &ctl, &row, &vms, &nodes);
    sync_local_nodes(&mut ctl, &nodes);
    if c.svc.save(&ctl).await.is_err() {
        return crate::response::internal_error();
    }
    drop(ctl);
    if created {
        let _ = c.svc.egress.ensure(LOCAL_EGRESS_ID).await;
    }
    json(
        StatusCode::OK,
        &ok(json!({ "ok": true, "created": created, "proxy": proxy })),
    )
}

/// `syncLocalNodes(nodeIds)`: a local row per node once `px-local` exists; rows of removed nodes
/// that hold no slot are dropped.
fn sync_local_nodes(ctl: &mut ExitController<SharedSlots>, nodes: &[Value]) {
    if ctl.pool.pool.row(LOCAL_EGRESS_ID).is_none() {
        return;
    }
    let wanted: Vec<String> = nodes
        .iter()
        .filter_map(|n| n.get("id").and_then(Value::as_str))
        .map(vm2_slot::naming::local_egress_id_for_node)
        .filter(|id| id != LOCAL_EGRESS_ID)
        .collect();
    for id in &wanted {
        if ctl.pool.pool.row(id).is_none() {
            let node = vm2_slot::naming::local_egress_node_id(id);
            ctl.pool.pool.ensure_local_for_node(node.as_deref());
        }
    }
    ctl.pool.pool.rows.retain(|p| {
        let id = p.get("id").map(JsValue::to_js_string).unwrap_or_default();
        vm2_slot::naming::local_egress_node_id(&id).is_none()
            || wanted.contains(&id)
            || !vm2_slot::exit::bound_vm_ids_of(p).is_empty()
    });
}

/// Only a panel administrator edits the list; an integration token's `proxies:write` does not.
fn wants_degraded_pool(auth: &AuthContext, body: &Value) -> bool {
    role_of(auth) == "admin"
        && auth.kind != crate::auth::AuthKind::Integration
        && body.get("degraded_pool") == Some(&Value::Bool(true))
}

fn public_skip_details(skipped: &[JsObject]) -> Vec<Value> {
    skipped
        .iter()
        .map(|o| {
            let mut o = obj_to_serde(o);
            // The line of an unparsable record is the raw input, credentials included.
            if o.get("reason") == Some(&json!("parse_failed")) {
                o.remove("line");
            }
            Value::Object(o)
        })
        .collect()
}

#[cfg(test)]
#[test]
fn degraded_pool_stays_with_administrators_and_raw_lines_stay_out() {
    let body = json!({ "degraded_pool": true });
    let tenant = AuthContext {
        kind: crate::auth::AuthKind::Session,
        role: Some("user".to_owned()),
        ..AuthContext::master()
    };
    assert!(wants_degraded_pool(&AuthContext::master(), &body));
    assert!(!wants_degraded_pool(&AuthContext::integration(), &body));
    assert!(!wants_degraded_pool(&tenant, &body));
    assert!(!wants_degraded_pool(&AuthContext::master(), &json!({})));

    let config = JsObject::new()
        .with("dns_primary", "private")
        .with("degraded_pool_ids", vec![JsValue::from("px-a")]);
    let admin = config_view(&config, "admin");
    assert_eq!(admin["degraded_pool_ids"], json!(["px-a"]));
    let user = config_view(&config, &role_of(&tenant));
    assert!(!user.contains_key("degraded_pool_ids"));
    assert!(!user.contains_key("dns_primary"));
    assert!(user.contains_key("bind_limit"));

    let skipped = [
        JsObject::new()
            .with("line", "bad-line-with-secret")
            .with("reason", "parse_failed"),
        JsObject::new()
            .with("line", "192.0.2.1:1080")
            .with("reason", "duplicate"),
    ];
    assert_eq!(
        public_skip_details(&skipped),
        [
            json!({ "reason": "parse_failed" }),
            json!({ "line": "192.0.2.1:1080", "reason": "duplicate" }),
        ]
    );
}

/// `POST /api/panel/proxies/import`.
async fn import(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let c = match ctx(&state) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let body = match body_or_error(body, 2 * 1024 * 1024).await {
        Ok(b) => b,
        Err(r) => return *r,
    };
    let role = role_of(&auth);
    // `body.text || body.lines || (Array.isArray(body) ? body.join('\n') : '')`
    let text = {
        let pick = |k: &str| body.get(k).filter(|v| vm2_store::jscompat_local::truthy(v));
        match pick("text").or_else(|| pick("lines")) {
            Some(v) => vm2_store::jscompat_local::to_js_string(v),
            None => match body.as_array() {
                Some(a) => a
                    .iter()
                    .map(|v| match v {
                        Value::Null => String::new(),
                        other => vm2_store::jscompat_local::to_js_string(other),
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                None => String::new(),
            },
        }
    };
    if role == "user"
        && auth
            .user_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_none()
    {
        return json(
            StatusCode::FORBIDDEN,
            &json!({ "ok": false, "error": { "code": "proxy_owner_required", "message": "Proxy owner is required" } }),
        );
    }
    let field = |k: &str| body.get(k);
    let bind_vm_id = {
        let v = field("bind_vm_id")
            .filter(|v| vm2_store::jscompat_local::truthy(v))
            .or_else(|| field("vm_id").filter(|v| vm2_store::jscompat_local::truthy(v)));
        v.map(vm2_store::jscompat_local::to_js_string)
            .unwrap_or_default()
            .trim()
            .to_owned()
    };
    let default_scheme = match field("default_scheme") {
        None | Some(Value::Null) => Some("socks5"),
        Some(Value::String(s)) if s.is_empty() => Some("socks5"),
        Some(v) => proxy_scheme(Some(&from_serde(v))),
    };
    let Some(default_scheme) = default_scheme else {
        return json(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": { "type": "invalid_request_error", "code": "invalid_scheme", "message": "default_scheme must be socks5 or http" } }),
        );
    };
    let mut extra = JsObject::new();
    extra.set("defaultScheme", default_scheme);
    let fields = ["proxies", "entries"]
        .iter()
        .find_map(|k| field(k).filter(|v| vm2_store::jscompat_local::truthy(v)))
        .cloned()
        .unwrap_or(Value::Null);
    extra.set("fields", from_serde(&fields));
    for (dst, srcs) in [
        ("host", &["host"][..]),
        ("port", &["port"][..]),
        ("username", &["username", "user"][..]),
        ("password", &["password", "pass"][..]),
    ] {
        // `body.username ?? body.user`
        let v = srcs
            .iter()
            .find_map(|k| field(k).filter(|v| !v.is_null()))
            .cloned();
        if let Some(v) = v {
            extra.set(dst, from_serde(&v));
        }
    }
    let owner = if role == "user" {
        auth.user_id
            .clone()
            .map(Value::String)
            .unwrap_or(Value::Null)
    } else {
        let s = field("owner_user_id")
            .filter(|v| !v.is_null())
            .map(vm2_store::jscompat_local::to_js_string)
            .unwrap_or_default();
        let t = s.trim().to_owned();
        if t.is_empty() {
            Value::Null
        } else {
            Value::String(t)
        }
    };
    extra.set("ownerUserId", from_serde(&owner));
    let degraded_pool = wants_degraded_pool(&auth, &body);
    extra.set("degradedPool", degraded_pool);
    let vms = facts_vms(&c.deps).await;
    let pools = c
        .deps
        .store
        .scheduler_pools()
        .list()
        .await
        .unwrap_or_default();
    let nodes = c.svc.nodes.nodes();
    let actor = actor_of(&auth);
    let mut ctl = c.svc.write_pool().await;
    let bind_target = (!bind_vm_id.is_empty()).then_some(bind_vm_id.as_str());
    let (result, mut bound) = match ctl.import(&text, &extra, None, &actor) {
        Ok(v) => v,
        Err(e) => return pool_error_response(&e),
    };
    let mut risk_warnings: Vec<Value> = Vec::new();
    if let Some(target_vm) = bind_target {
        if let Some(first_row) = result.added.first().cloned() {
            let pid = first_row
                .get("id")
                .map(JsValue::to_js_string)
                .unwrap_or_default();
            let target_vm_row = ctl.slots.get(target_vm);
            if let Err(resp) =
                check_proxy_owner_match(&pid, &first_row, target_vm, target_vm_row.as_ref())
            {
                for added_row in &result.added {
                    if let Some(added_id) = added_row.get("id").map(JsValue::to_js_string) {
                        let _ = ctl.pool.remove(&added_id);
                    }
                }
                return *resp;
            }
            let (_, peer_entries, forbid_dc) = proxy_risk_context_for_vm(&pools, &ctl, target_vm);
            match enforce_or_warn_proxy_risk(
                &pid,
                &first_row,
                target_vm,
                &peer_entries,
                forbid_dc,
                proxy_risk_enforce_enabled(),
            ) {
                Ok(warnings) => risk_warnings.extend(warnings),
                Err(resp) => {
                    // Roll back all newly imported rows so no dirty proxy is kept or persisted.
                    for added_row in &result.added {
                        if let Some(added_id) = added_row.get("id").map(JsValue::to_js_string) {
                            let _ = ctl.pool.remove(&added_id);
                        }
                    }
                    return *resp;
                }
            }
            if let Ok(out) = ctl.explicit_bind(&pid, target_vm, &actor) {
                bound = Some(out);
            }
        }
    }
    let items: Vec<Value> = result
        .added
        .iter()
        .map(|r| public_row(&c.svc, &ctl, r, &vms, &nodes))
        .collect();
    let mut data = json!({
        "added": result.added.len(),
        "skipped": result.skipped.len(),
        "items": items,
        "skip_details": public_skip_details(result.skip_details()),
        "degraded_pool_added": result.degraded_pool_added,
        "bound": Value::Null,
        "worker": Value::Null,
        "timezone": Value::Null,
        "risk_warnings": risk_warnings,
    });
    if degraded_pool {
        data["matched_ids"] = json!(result.matched_ids);
    }
    let mut reload_vm: Option<Option<String>> = None;
    if let Some(out) = bound.as_ref() {
        if let Some(row) = out.row.as_ref() {
            data["bound"] = public_row(&c.svc, &ctl, row, &vms, &nodes);
        }
        let first = result
            .added
            .first()
            .and_then(|r| r.get("id"))
            .map(JsValue::to_js_string);
        data["timezone"] = timezone_sync(&ctl, &bind_vm_id, first.as_deref());
        c.svc.emit(&out.audits);
        reload_vm = Some(vm_status(&ctl, &bind_vm_id));
    }
    if c.svc.save(&ctl).await.is_err() {
        return crate::response::internal_error();
    }
    drop(ctl);
    // Node does not ensure the exit on import-bind; a running slot is reloaded onto it.
    if let Some(status) = reload_vm {
        if let Some(w) = reload_if_running(&c.svc, status, &bind_vm_id, HOLD_TAG_REBIND).await {
            data["worker"] = w;
        }
    }
    state.pool_stream.notify_proxy_change();
    json(StatusCode::OK, &ok(data))
}

/// `POST /api/panel/proxies/geo`.
async fn geo_all(State(state): State<PanelState>, body: Body) -> Response {
    let c = match ctx(&state) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let body = body_or_empty(body, 8192).await;
    let only_enabled = body.get("only_enabled") != Some(&Value::Bool(false));
    let force = body.get("force") == Some(&Value::Bool(true));
    let r = c.svc.net.geo_all(&c.svc, only_enabled, force).await;
    state.pool_stream.notify_proxy_change();
    json(StatusCode::OK, &ok(r))
}

/// `POST /api/panel/proxies/probe`.
async fn probe_all(State(state): State<PanelState>) -> Response {
    let c = match ctx(&state) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let r = c.svc.net.probe_all(&c.svc).await;
    state.pool_stream.notify_proxy_change();
    json(StatusCode::OK, &ok(r))
}

/// `POST /api/panel/proxies/refresh-helpers`: rebuild the exit helpers that run an older program
/// (`fleet-services` calls it after an upgrade).
async fn refresh(State(state): State<PanelState>) -> Response {
    let c = match ctx(&state) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let egress = Arc::clone(&c.svc.egress);
    // Its own task: a caller that goes away must not cancel a half-done rebuild.
    let report = tokio::spawn(async move { egress.refresh_helpers().await })
        .await
        .unwrap_or_else(|e| json!({ "ok": false, "error": e.to_string(), "items": [] }));
    state.pool_stream.notify_proxy_change();
    json(StatusCode::OK, &ok(report))
}

/// `GET /api/panel/proxies/config`.
async fn get_config(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    let c = match ctx(&state) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let ctl = c.svc.ctl.lock().await;
    let cfg = config_view(&ctl.pool.config, &role_of(&auth));
    drop(ctl);
    json(StatusCode::OK, &ok(Value::Object(cfg)))
}

/// `PUT /api/panel/proxies/config`.
async fn put_config(State(state): State<PanelState>, body: Body) -> Response {
    let c = match ctx(&state) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let body = match body_or_error(body, 64 * 1024).await {
        Ok(b) => b,
        Err(r) => return *r,
    };
    let patch = match body.as_object() {
        Some(o) => obj_from_serde(o),
        None => JsObject::new(),
    };
    let mut ctl = c.svc.write_pool().await;
    let previous_dns = ctl.pool.config.get("dns_primary").cloned();
    let flipped = match ctl.pool.update_config(&patch) {
        Ok(f) => f,
        Err(e) => {
            let (code, detail) = match &e {
                PoolError::Invalid { code, detail } => (code.clone(), detail.clone()),
            };
            let mut details = Map::new();
            details.insert("ok".into(), json!(false));
            details.insert("error".into(), json!(code));
            if let Some(d) = detail {
                for (k, v) in obj_to_serde(&d) {
                    details.insert(k, v);
                }
            }
            // vm2-slot reports the code only for these two; Node adds the allowed values.
            match code.as_str() {
                "invalid_interval" => {
                    details.insert("allowed".into(), json!([5, 10, 30, 60]));
                }
                "invalid_dns_primary" => {
                    details.insert(
                        "message".into(),
                        json!("dns_primary must be auto, a built-in DNS upstream, or a valid https:// URL with a valid host and port, without userinfo, fragment, whitespace, backslash, or raw comma"),
                    );
                    let mut allowed = vec![json!(vm2_slot::egress::config::DNS_PRIMARY_AUTO)];
                    allowed.extend(
                        vm2_slot::egress::config::DNS_UPSTREAMS
                            .iter()
                            .map(|u| json!(u)),
                    );
                    details.insert("allowed".into(), Value::Array(allowed));
                }
                _ => {}
            }
            return json(
                StatusCode::BAD_REQUEST,
                &json!({ "ok": false, "error": { "type": "invalid_request_error", "code": code, "message": code, "details": Value::Object(details) } }),
            );
        }
    };
    if c.svc.save(&ctl).await.is_err() {
        return crate::response::internal_error();
    }
    let mut cfg = obj_to_serde(&ctl.pool.config);
    // DNS changes reach the running egress helpers (slots stay intact). Node skips this whole
    // block under `KIN_CRS_MOCK`; the actions are handed to the egress port.
    let upstream_changed = patch.get("dns_primary").is_some_and(|v| !v.is_null())
        && patch.get("dns_primary") != previous_dns.as_ref();
    let mut actions = Vec::new();
    let live = c.svc.egress.live();
    if (upstream_changed || !flipped.is_empty()) && live {
        for row in ctl.pool.rows() {
            let id = row.get("id").map(JsValue::to_js_string).unwrap_or_default();
            if is_local_egress_proxy(Some(&JsValue::Object(row.clone())))
                || vm2_slot::exit::bound_vm_ids_of(row).is_empty()
            {
                continue;
            }
            if !upstream_changed && !flipped.contains(&id) {
                continue;
            }
            actions.push(EgressAction::Ensure(id));
        }
    }
    let dns_primary = to_serde(ctl.pool.config.get("dns_primary").unwrap_or(&JsValue::Null));
    drop(ctl);
    let mut egress_out = Vec::new();
    for a in &actions {
        if let EgressAction::Ensure(id) = a {
            let r = c.svc.egress.ensure(id).await;
            egress_out.push(json!({ "proxy_id": id, "ok": r.is_ok(), "error": r.err() }));
        }
    }
    if (upstream_changed || !flipped.is_empty()) && live {
        if let Some(shared) = c.svc.egress.reload_shared(&dns_primary).await {
            egress_out.push(shared);
        }
    }
    if patch.get("ipv6_enabled").is_some_and(|v| !v.is_null()) && live {
        egress_out.extend(c.svc.egress.sync_ipv6().await);
    }
    state.pool_stream.notify_proxy_change();
    cfg.insert("egress".into(), Value::Array(egress_out));
    json(StatusCode::OK, &ok(Value::Object(cfg)))
}

/// `PUT /api/panel/proxies/:id` (the `(?!config$)` lookahead is the route table's job here).
async fn update(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let c = match ctx(&state) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let id = raw_segment(&meta.path, 4);
    let body = match body_or_error(body, 64 * 1024).await {
        Ok(b) => b,
        Err(r) => return *r,
    };
    let mut patch = JsObject::new();
    if let Some(o) = body.as_object() {
        for key in [
            "scheme",
            "host",
            "port",
            "username",
            "password",
            "label",
            "domain_forward",
            "dns_disable_svcb_https",
        ] {
            if let Some(v) = o.get(key) {
                patch.set(key, from_serde(v));
            }
        }
    }
    let vms = facts_vms(&c.deps).await;
    let touches_endpoint =
        patch.contains_key("host") || patch.contains_key("port") || patch.contains_key("username");
    let pools = if touches_endpoint {
        c.deps
            .store
            .scheduler_pools()
            .list()
            .await
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let nodes = c.svc.nodes.nodes();
    let actor = actor_of(&auth);
    let mut ctl = c.svc.write_pool().await;
    let mut risk_warnings: Vec<Value> = Vec::new();
    if let Some(existing) = row_by_id(&ctl, &id).cloned() {
        if let Err(resp) = check_proxy_update_owner(&auth, &id, &existing, &ctl) {
            return *resp;
        }
        if touches_endpoint {
            match check_proxy_update_against_risk(
                &pools,
                &ctl,
                &id,
                &existing,
                &patch,
                proxy_risk_enforce_enabled(),
            ) {
                Ok(warnings) => risk_warnings = warnings,
                Err(resp) => return *resp,
            }
        }
    }
    let out = match ctl.explicit_update_proxy(&id, &patch, &actor) {
        Ok(o) => o,
        Err(e) => {
            let code = e.to_string();
            let (status, kind) = if code == "proxy_not_found" {
                (StatusCode::NOT_FOUND, "not_found_error")
            } else {
                (StatusCode::BAD_REQUEST, "invalid_request_error")
            };
            return json(
                status,
                &json!({ "ok": false, "error": { "type": kind, "code": code, "message": code } }),
            );
        }
    };
    c.svc.emit(&out.audits);
    let row = out.row.clone().unwrap_or_default();
    let proxy = public_row(&c.svc, &ctl, &row, &vms, &nodes);
    let statuses = edit_workers(&ctl, &out);
    if c.svc.save(&ctl).await.is_err() {
        return crate::response::internal_error();
    }
    drop(ctl);
    let live = c.svc.egress.live();
    let mut egress = Value::Null;
    if live {
        if let Some(EgressAction::Ensure(pid)) = out
            .egress
            .iter()
            .find(|a| matches!(a, EgressAction::Ensure(_)))
        {
            let r = c.svc.egress.ensure(pid).await;
            egress = json!({ "ok": r.is_ok(), "error": r.err().map(|e| if e.is_empty() { "egress_restart_failed".to_owned() } else { e }) });
        }
    }
    let mut workers = Vec::new();
    for (vm_id, status) in statuses {
        match reload_if_running(&c.svc, status, &vm_id, "proxy_edit_worker_reload").await {
            Some(r) => {
                let ok_flag = r.get("ok") == Some(&Value::Bool(true));
                workers.push(json!({ "vm_id": vm_id, "ok": ok_flag, "error": if ok_flag { Value::Null } else { r.get("error").cloned().unwrap_or(Value::Null) } }));
            }
            None => workers.push(json!({ "vm_id": vm_id, "ok": true, "error": Value::Null })),
        }
    }
    state.pool_stream.notify_proxy_change();
    json(
        StatusCode::OK,
        &ok(
            json!({ "proxy": proxy, "workers": workers, "egress": egress, "risk_warnings": risk_warnings }),
        ),
    )
}

/// `POST /api/panel/proxies/:id/reveal` — the one endpoint that returns credentials (URI only).
async fn reveal(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let c = match ctx(&state) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let id = raw_segment(&meta.path, 4);
    let ctl = c.svc.ctl.lock().await;
    let Some(row) = row_by_id(&ctl, &id).cloned() else {
        return json(
            StatusCode::NOT_FOUND,
            &json!({ "ok": false, "error": { "type": "not_found_error", "code": "proxy_not_found", "message": "proxy not found" } }),
        );
    };
    drop(ctl);
    let full = vm2_slot::exit_control::with_auth(&row);
    json(
        StatusCode::OK,
        &json!({ "ok": true, "id": to_serde(full.get("id").unwrap_or(&JsValue::Null)), "uri": to_serde(full.get("url").unwrap_or(&JsValue::Null)) }),
    )
}

/// `POST /api/panel/proxies/:id/probe`.
async fn probe_one(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let c = match ctx(&state) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let id = raw_segment(&meta.path, 4);
    let r = c.svc.net.probe(&c.svc, &id).await;
    if r.pointer("/probe/scope").and_then(Value::as_str) == Some("policy") {
        return ipv6_disabled(r.pointer("/probe/error").unwrap_or(&Value::Null));
    }
    if r.get("ok") != Some(&Value::Bool(true)) {
        return not_found(r.get("error").and_then(Value::as_str).unwrap_or(""));
    }
    state.pool_stream.notify_proxy_change();
    json(StatusCode::OK, &ok(r))
}

/// `POST /api/panel/proxies/:id/anthropic-probe` (informational; a failed check is a 200).
async fn anthropic_probe(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let c = match ctx(&state) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let id = raw_segment(&meta.path, 4);
    let r = c.svc.net.anthropic(&c.svc, &id).await;
    if r.get("ok") != Some(&Value::Bool(true)) {
        return not_found(r.get("error").and_then(Value::as_str).unwrap_or(""));
    }
    if r.pointer("/anthropic/scope").and_then(Value::as_str) == Some("policy") {
        return ipv6_disabled(r.pointer("/anthropic/error").unwrap_or(&Value::Null));
    }
    json(
        StatusCode::OK,
        &ok(
            json!({ "proxy": r.get("proxy").cloned().unwrap_or(Value::Null), "anthropic": r.get("anthropic").cloned().unwrap_or(Value::Null) }),
        ),
    )
}

/// `POST /api/panel/proxies/:id/geo`.
async fn geo_one(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let c = match ctx(&state) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let id = raw_segment(&meta.path, 4);
    let body = body_or_empty(body, 8192).await;
    let force = body.get("force") != Some(&Value::Bool(false));
    let r = c.svc.net.geo(&c.svc, &id, force).await;
    let error = r.get("error").and_then(Value::as_str).unwrap_or("");
    if error == "ipv6_disabled" {
        return ipv6_disabled(&json!(error));
    }
    let ok_flag = r.get("ok") == Some(&Value::Bool(true));
    if !ok_flag && error == "proxy_not_found" {
        return not_found(error);
    }
    if !ok_flag {
        let msg = match r.get("error") {
            Some(v) if vm2_store::jscompat_local::truthy(v) => {
                vm2_store::jscompat_local::to_js_string(v)
            }
            _ => "geo lookup failed".to_owned(),
        };
        let msg = crate::jscompat_local::js_slice_utf16(&msg, 200).to_owned();
        return json(
            StatusCode::BAD_GATEWAY,
            &json!({ "ok": false, "error": { "type": "upstream_error", "code": "geo_lookup_failed", "message": msg, "details": { "proxy": r.get("proxy").cloned().filter(vm2_store::jscompat_local::truthy).unwrap_or(Value::Null) } } }),
        );
    }
    // A slot already bound to this proxy adopts the freshly learned zone (no new lookup).
    let ctl = c.svc.ctl.lock().await;
    let mut timezones = Vec::new();
    for vm in r
        .pointer("/proxy/bound_vm_ids")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
    {
        let vm_id = vm2_store::jscompat_local::to_js_string(&vm);
        let t = timezone_sync(&ctl, &vm_id, Some(&id));
        timezones.push(json!({ "vm_id": vm_id, "applied": t["applied"], "timezone": t["timezone"], "reason": t["reason"] }));
    }
    drop(ctl);
    state.pool_stream.notify_proxy_change();
    let mut data = r.as_object().cloned().unwrap_or_default();
    data.insert("timezones".into(), Value::Array(timezones));
    json(StatusCode::OK, &ok(Value::Object(data)))
}

/// `POST /api/panel/proxies/:id/enable` (lifts only the hold this proxy put on its slots).
async fn enable(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    set_enabled(state, meta, true).await
}

/// `POST /api/panel/proxies/:id/disable` (bindings stay; slots get a `proxy_cooldown` hold).
async fn disable(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    set_enabled(state, meta, false).await
}

async fn set_enabled(state: PanelState, meta: RequestMeta, on: bool) -> Response {
    let c = match ctx(&state) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let id = raw_segment(&meta.path, 4);
    let vms = facts_vms(&c.deps).await;
    let nodes = c.svc.nodes.nodes();
    let mut ctl = c.svc.write_pool().await;
    let row = match ctl.set_enabled(&id, on) {
        Ok(r) => r,
        Err(e) => return not_found(&e.to_string()),
    };
    let proxy = public_row(&c.svc, &ctl, &row, &vms, &nodes);
    if c.svc.save(&ctl).await.is_err() {
        return crate::response::internal_error();
    }
    drop(ctl);
    state.pool_stream.notify_proxy_change();
    json(StatusCode::OK, &ok(proxy))
}

/// `(pool_id, pool_name, peer_vm_id, peer_proxy_id, peer_subnet)`
type PeerEntry = (String, String, String, Option<String>, String);

/// Collect same-pool `/24` peer subnets and zero-inject status for `vm_id` without holding any
/// async lock across DB I/O (`pools` must be loaded before locking `ctl`).
fn proxy_risk_context_for_vm(
    pools: &[vm2_store::repos::scheduler_pools::SchedulerPool],
    ctl: &ExitController<SharedSlots>,
    vm_id: &str,
) -> (std::collections::HashSet<String>, Vec<PeerEntry>, bool) {
    let mut forbidden = std::collections::HashSet::new();
    let mut peer_entries = Vec::new();
    let mut forbid_dc = ctl.slots.get(vm_id).is_some_and(|vm| {
        vm.get("persona_preset")
            .and_then(JsValue::as_str)
            .is_some_and(|s| s.trim().eq_ignore_ascii_case("zero"))
    });
    let mut vm_proxy_map: HashMap<String, (Option<String>, String)> = HashMap::new();
    for row in &ctl.pool.pool.rows {
        let pid = row.get("id").map(JsValue::to_js_string);
        let rv = obj_to_serde(row);
        let Some(subnet) = vm2_slot::proxy_risk::proxy_slash24(&Value::Object(rv)) else {
            continue;
        };
        for bound_vm in vm2_slot::exit::bound_vm_ids_of(row) {
            vm_proxy_map.insert(bound_vm, (pid.clone(), subnet.clone()));
        }
    }
    for pool in pools {
        if !pool.enabled {
            continue;
        }
        let has_vm = pool
            .members
            .iter()
            .any(|m| m.enabled && m.node_type == "claude_vm" && m.node_id == vm_id);
        if !has_vm {
            continue;
        }
        if pool.system_prompt_mode.eq_ignore_ascii_case("zero_inject") {
            forbid_dc = true;
        }
        for m in &pool.members {
            if !m.enabled || m.node_type != "claude_vm" || m.node_id == vm_id {
                continue;
            }
            if let Some((peer_pid, peer_sub)) = vm_proxy_map.get(&m.node_id) {
                forbidden.insert(peer_sub.clone());
                peer_entries.push((
                    pool.id.clone(),
                    pool.name.clone(),
                    m.node_id.clone(),
                    peer_pid.clone(),
                    peer_sub.clone(),
                ));
            }
        }
    }
    (forbidden, peer_entries, forbid_dc)
}

fn parse_proxy_risk_enforce(raw: Option<&str>) -> bool {
    raw.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Whether same-`/24` subnet collision and datacenter ISP proxy risk checks reject requests
/// with HTTP 409 (`KIN_PROXY_RISK_ENFORCE=true|1|yes|on`). Defaults to `false` (warn-only:
/// allow the operation and return structured `risk_warnings` for downstream UI highlighting).
pub(crate) fn proxy_risk_enforce_enabled() -> bool {
    parse_proxy_risk_enforce(std::env::var("KIN_PROXY_RISK_ENFORCE").ok().as_deref())
}

/// Assess `/24` same-pool collision and high-risk datacenter ISP risks for binding/updating
/// `row` on `vm_id`. Returns structured danger warnings (`code`, `severity`, `message`, `details`).
fn assess_proxy_row_risk(
    proxy_id: &str,
    row: &JsObject,
    vm_id: &str,
    peer_entries: &[(String, String, String, Option<String>, String)],
    forbid_dc: bool,
) -> Vec<Value> {
    let mut warnings = Vec::new();
    let rv = Value::Object(obj_to_serde(row));
    if forbid_dc {
        let (tier, matched) = vm2_slot::proxy_risk::classify_proxy_value(&rv);
        if tier == vm2_slot::proxy_risk::ProxyIspTier::DatacenterHighRisk {
            let isp = matched.unwrap_or("datacenter");
            warnings.push(json!({
                "code": "proxy_datacenter_isp_risk",
                "severity": "danger",
                "message": format!("零注入池/zero 人设账号绑定高危机房代理（识别为 {isp}），建议更换原生家宽 ISP 代理。"),
                "details": {
                    "proxy_id": proxy_id,
                    "vm_id": vm_id,
                    "matched_isp": isp,
                }
            }));
        }
    }
    if let Some(target_subnet) = vm2_slot::proxy_risk::proxy_slash24(&rv) {
        for (pool_id, pool_name, peer_vm_id, peer_proxy_id, _) in peer_entries
            .iter()
            .filter(|(_, _, _, _, sub)| sub == &target_subnet)
        {
            warnings.push(json!({
                "code": "proxy_subnet_conflict",
                "severity": "danger",
                "message": format!("同池 /24 子网风控告警：号池「{pool_name}」内已有活跃账号 {peer_vm_id} 占用 {target_subnet}，存在连坐封号风险。"),
                "details": {
                    "pool_id": pool_id,
                    "pool_name": pool_name,
                    "subnet": target_subnet,
                    "vm_id": vm_id,
                    "peer_vm_id": peer_vm_id,
                    "proxy_id": proxy_id,
                    "peer_proxy_id": peer_proxy_id,
                }
            }));
        }
    }
    warnings
}

/// Evaluate proxy `/24` and datacenter ISP risk:
/// - When `enforce == false` (default): logs `[proxy-risk-warn]` structured warnings and returns `Ok(warnings)`.
/// - When `enforce == true`: rejects with HTTP 409 CONFLICT for the first detected risk.
fn enforce_or_warn_proxy_risk(
    proxy_id: &str,
    row: &JsObject,
    vm_id: &str,
    peer_entries: &[(String, String, String, Option<String>, String)],
    forbid_dc: bool,
    enforce: bool,
) -> Result<Vec<Value>, Box<Response>> {
    let warnings = assess_proxy_row_risk(proxy_id, row, vm_id, peer_entries, forbid_dc);
    if warnings.is_empty() {
        return Ok(warnings);
    }
    if !enforce {
        for w in &warnings {
            let code = w.get("code").and_then(Value::as_str).unwrap_or("unknown");
            let severity = w
                .get("severity")
                .and_then(Value::as_str)
                .unwrap_or("danger");
            let message = w.get("message").and_then(Value::as_str).unwrap_or("");
            let details = w.get("details").cloned().unwrap_or(Value::Null);
            tracing::warn!(
                target: "proxy_risk_warn",
                code,
                severity,
                proxy_id,
                vm_id,
                message,
                details = %details,
                "[proxy-risk-warn] allowing proxy operation with structured risk warning"
            );
        }
        return Ok(warnings);
    }
    let first = &warnings[0];
    let code = first.get("code").and_then(Value::as_str).unwrap_or("");
    if code == "proxy_datacenter_isp_risk" {
        let isp = first
            .pointer("/details/matched_isp")
            .and_then(Value::as_str)
            .unwrap_or("datacenter");
        return Err(Box::new(json(
            StatusCode::CONFLICT,
            &json!({
                "ok": false,
                "error": {
                    "type": "invalid_request_error",
                    "code": "proxy_datacenter_isp_forbidden",
                    "message": format!("零注入池/zero 人设账号禁止绑定高危机房代理（识别为 {isp}），请优先选择原生家宽 ISP 代理。"),
                    "details": first.get("details").cloned().unwrap_or(Value::Null)
                }
            }),
        )));
    }
    let pool_name = first
        .pointer("/details/pool_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let peer_vm_id = first
        .pointer("/details/peer_vm_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let subnet = first
        .pointer("/details/subnet")
        .and_then(Value::as_str)
        .unwrap_or("");
    Err(Box::new(json(
        StatusCode::CONFLICT,
        &json!({
            "ok": false,
            "error": {
                "type": "invalid_request_error",
                "code": "proxy_subnet_conflict",
                "message": format!("同池 /24 子网互斥：号池「{pool_name}」内已有活跃账号 {peer_vm_id} 占用 {subnet}，禁止重复绑定以免连坐封号。"),
                "details": first.get("details").cloned().unwrap_or(Value::Null)
            }
        }),
    )))
}

fn non_empty_owner(obj: &JsObject) -> Option<String> {
    let s = vm2_slot::kind::trimmed(obj.get("owner_user_id"));
    (!s.is_empty()).then_some(s)
}

/// Reject cross-tenant proxy binding when both proxy and VM carry non-empty, differing `owner_user_id`.
fn check_proxy_owner_match(
    proxy_id: &str,
    row: &JsObject,
    vm_id: &str,
    vm: Option<&JsObject>,
) -> Result<(), Box<Response>> {
    let Some(proxy_owner) = non_empty_owner(row) else {
        return Ok(());
    };
    let Some(vm_owner) = vm.and_then(non_empty_owner) else {
        return Ok(());
    };
    if proxy_owner != vm_owner {
        return Err(Box::new(json(
            StatusCode::FORBIDDEN,
            &json!({
                "ok": false,
                "error": {
                    "type": "permission_error",
                    "code": "proxy_owner_mismatch",
                    "message": "代理所属租户与目标槽位所属租户不一致，禁止跨租户混绑。",
                    "details": {
                        "proxy_id": proxy_id,
                        "vm_id": vm_id,
                        "proxy_owner_user_id": proxy_owner,
                        "vm_owner_user_id": vm_owner,
                    }
                }
            }),
        )));
    }
    Ok(())
}

/// Enforce tenant isolation on `PUT /proxies/:id`:
/// 1. A non-admin tenant user may only update proxies owned by themselves.
/// 2. Every VM currently bound to the proxy must match the proxy's tenant owner.
fn check_proxy_update_owner(
    auth: &AuthContext,
    proxy_id: &str,
    existing: &JsObject,
    ctl: &ExitController<SharedSlots>,
) -> Result<(), Box<Response>> {
    if auth.identity().role.as_str() == "user" {
        let caller = auth
            .user_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let proxy_owner = non_empty_owner(existing);
        if caller.is_none() || proxy_owner.as_deref() != caller {
            return Err(Box::new(json(
                StatusCode::FORBIDDEN,
                &json!({
                    "ok": false,
                    "error": {
                        "type": "permission_error",
                        "code": "proxy_owner_mismatch",
                        "message": "无权修改不属于当前租户的代理。",
                        "details": {
                            "proxy_id": proxy_id,
                            "proxy_owner_user_id": proxy_owner,
                        }
                    }
                }),
            )));
        }
    }
    let mut bound_vms = vm2_slot::exit::bound_vm_ids_of(existing);
    for vm_id in ctl.slots.ids() {
        if let Some(vm) = ctl.slots.get(&vm_id) {
            if vm2_slot::exit::bound_proxy_id(&JsValue::Object(vm)).as_deref() == Some(proxy_id)
                && !bound_vms.contains(&vm_id)
            {
                bound_vms.push(vm_id);
            }
        }
    }
    for vm_id in &bound_vms {
        let vm_row = ctl.slots.get(vm_id);
        check_proxy_owner_match(proxy_id, existing, vm_id, vm_row.as_ref())?;
    }
    Ok(())
}

/// Build the prospective proxy row after applying a `PUT /proxies/:id` patch and evaluate
/// `/24` collision + datacenter ISP risk for every currently bound VM.
fn check_proxy_update_against_risk(
    pools: &[vm2_store::repos::scheduler_pools::SchedulerPool],
    ctl: &ExitController<SharedSlots>,
    proxy_id: &str,
    existing: &JsObject,
    patch: &JsObject,
    enforce: bool,
) -> Result<Vec<Value>, Box<Response>> {
    let mut bound_vms = vm2_slot::exit::bound_vm_ids_of(existing);
    for vm_id in ctl.slots.ids() {
        if let Some(vm) = ctl.slots.get(&vm_id) {
            if vm2_slot::exit::bound_proxy_id(&JsValue::Object(vm)).as_deref() == Some(proxy_id)
                && !bound_vms.contains(&vm_id)
            {
                bound_vms.push(vm_id);
            }
        }
    }
    if bound_vms.is_empty() {
        return Ok(Vec::new());
    }
    let mut candidate = existing.clone();
    let old_host =
        vm2_slot::socks::normalize_socks_host(&vm2_slot::kind::str_or_empty(existing.get("host")));
    let new_host_raw = patch
        .get("host")
        .map(|v| vm2_slot::socks::normalize_socks_host(&vm2_slot::kind::str_or_empty(Some(v))));
    let host_changed = new_host_raw
        .as_deref()
        .is_some_and(|h| !h.is_empty() && h != old_host);
    if let Some(h) = new_host_raw.filter(|h| !h.is_empty()) {
        candidate.set("host", h);
    }
    if let Some(p) = patch.get("port") {
        candidate.set("port", p.clone());
    }
    if let Some(l) = patch.get("label") {
        candidate.set("label", l.clone());
    }
    if host_changed {
        // Old geo metadata belongs to the previous exit host; evaluate the new host cleanly.
        candidate.set("geo_ip", JsValue::Null);
        candidate.set("geo_isp", JsValue::Null);
        candidate.set("geo_asn", JsValue::Null);
        candidate.set("asn", JsValue::Null);
    }
    let mut warnings = Vec::new();
    for vm_id in &bound_vms {
        let (_, peer_entries, forbid_dc) = proxy_risk_context_for_vm(pools, ctl, vm_id);
        warnings.extend(enforce_or_warn_proxy_risk(
            proxy_id,
            &candidate,
            vm_id,
            &peer_entries,
            forbid_dc,
            enforce,
        )?);
    }
    Ok(warnings)
}

/// `POST /api/panel/proxies/:id/bind { vm_id }` — explicit operator rebind (audited).
async fn bind(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let c = match ctx(&state) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let id = raw_segment(&meta.path, 4);
    let body = match body_or_error(body, 64 * 1024).await {
        Ok(b) => b,
        Err(r) => return *r,
    };
    let vm_id = match body.get("vm_id") {
        Some(v) if vm2_store::jscompat_local::truthy(v) => {
            vm2_store::jscompat_local::to_js_string(v)
        }
        _ => {
            return json(
                StatusCode::BAD_REQUEST,
                &json!({ "ok": false, "error": { "type": "invalid_request_error", "code": "missing_field", "message": "vm_id required", "param": "vm_id" } }),
            );
        }
    };
    let vms = facts_vms(&c.deps).await;
    let pools = c
        .deps
        .store
        .scheduler_pools()
        .list()
        .await
        .unwrap_or_default();
    let nodes = c.svc.nodes.nodes();
    let actor = actor_of(&auth);
    let mut ctl = c.svc.write_pool().await;
    let target_vm_row = ctl.slots.get(&vm_id);
    let mut risk_warnings: Vec<Value> = Vec::new();
    if let Some(target_row) = row_by_id(&ctl, &id).cloned() {
        if let Err(resp) = check_proxy_owner_match(&id, &target_row, &vm_id, target_vm_row.as_ref())
        {
            return *resp;
        }
        let (_, peer_entries, forbid_dc) = proxy_risk_context_for_vm(&pools, &ctl, &vm_id);
        match enforce_or_warn_proxy_risk(
            &id,
            &target_row,
            &vm_id,
            &peer_entries,
            forbid_dc,
            proxy_risk_enforce_enabled(),
        ) {
            Ok(warnings) => risk_warnings = warnings,
            Err(resp) => return *resp,
        }
    }
    let out = match ctl.explicit_bind(&id, &vm_id, &actor) {
        Ok(o) => o,
        Err(e) => return bind_error(&ctl, &id, &vm_id, e),
    };
    c.svc.emit(&out.audits);
    let row = out.row.clone().unwrap_or_default();
    let proxy = public_row(&c.svc, &ctl, &row, &vms, &nodes);
    let bound_id = row.get("id").map(JsValue::to_js_string).unwrap_or_default();
    let timezone = timezone_sync(&ctl, &vm_id, Some(&id));
    let status = vm_status(&ctl, &vm_id);
    if c.svc.save(&ctl).await.is_err() {
        return crate::response::internal_error();
    }
    drop(ctl);
    run_exit_actions(c.svc.egress.as_ref(), &out.egress).await;
    let worker = reload_if_running(&c.svc, status, &vm_id, HOLD_TAG_REBIND)
        .await
        .unwrap_or(Value::Null);
    let egress = c.svc.egress.follows(&vm_id, &bound_id).await;
    state.pool_stream.notify_proxy_change();
    json(
        StatusCode::OK,
        &ok(
            json!({ "proxy": proxy, "worker": worker, "timezone": timezone, "egress": egress, "risk_warnings": risk_warnings }),
        ),
    )
}

/// Node's 400 for a refused bind (`{ ok:false, error, ...details }`).
fn bind_error(
    ctl: &ExitController<SharedSlots>,
    proxy_id: &str,
    vm_id: &str,
    e: ControlError,
) -> Response {
    use vm2_slot::exit::BindPlatform;
    let limit = ctl.pool.pool.bind_limit() as u32;
    let mut details = Map::new();
    details.insert("ok".into(), json!(false));
    let (code, message) = match &e {
        ControlError::VmNotFound => {
            // Node binds rows to unknown slot ids as well (bindVmProxy is then a no-op); the
            // Rust controller refuses: there is no record to write.
            ("vm_not_found".to_owned(), "vm_not_found".to_owned())
        }
        ControlError::Pool(code) => {
            let msg = match code.as_str() {
                "proxy_bind_limit" => format!("SOCKS5 最多绑定 {limit} 台虚拟机"),
                "local_proxy_node_mismatch" => "本地代理只能绑定到它所在 VPS 上的槽位".to_owned(),
                other => other.to_owned(),
            };
            (code.clone(), msg)
        }
        other => (other.to_string(), other.to_string()),
    };
    details.insert("error".into(), json!(code));
    match code.as_str() {
        "proxy_bind_limit" => {
            let bound = ctl
                .pool
                .pool
                .row(proxy_id)
                .map(vm2_slot::exit::bound_vm_ids_of)
                .unwrap_or_default();
            let kind_label = match ctl
                .slots
                .get(vm_id)
                .as_ref()
                .map(vm2_slot::exit_control::slot_bind_platform)
            {
                Some(BindPlatform::Codex) => "codex",
                Some(BindPlatform::Gemini) => "gemini",
                _ => "claude",
            };
            details.insert("max".into(), json!(limit));
            details.insert("kind".into(), json!(kind_label));
            details.insert("bound_vm_ids".into(), json!(bound));
        }
        "local_proxy_node_mismatch" => {
            let node = ctl.slots.get(vm_id).and_then(|vm| {
                vm.get("node_id")
                    .filter(|v| v.truthy())
                    .map(JsValue::to_js_string)
            });
            details.insert(
                "expected".into(),
                json!(vm2_slot::naming::local_egress_id_for_node(
                    node.as_deref().unwrap_or("")
                )),
            );
        }
        _ => {}
    }
    json(
        StatusCode::BAD_REQUEST,
        &json!({ "ok": false, "error": { "type": "invalid_request_error", "code": code, "message": message, "details": Value::Object(details) } }),
    )
}

/// `POST /api/panel/proxies/:id/unbind { vm_id? }` — explicit release (slots become
/// `proxy_required` with `exit_released:<id>`; boot will not pick another exit).
async fn unbind(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let c = match ctx(&state) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let id = raw_segment(&meta.path, 4);
    let body = match body_or_error(body, 64 * 1024).await {
        Ok(b) => b,
        Err(r) => return *r,
    };
    let vm_id = match body.get("vm_id") {
        Some(v) if vm2_store::jscompat_local::truthy(v) => {
            vm2_store::jscompat_local::to_js_string(v).trim().to_owned()
        }
        _ => String::new(),
    };
    let vms = facts_vms(&c.deps).await;
    let nodes = c.svc.nodes.nodes();
    let actor = actor_of(&auth);
    let mut ctl = c.svc.write_pool().await;
    let target = (!vm_id.is_empty()).then_some(vm_id.as_str());
    let out = match ctl.explicit_unbind(&id, target, &actor) {
        Ok(o) => o,
        Err(e) => return not_found(&e.to_string()),
    };
    c.svc.emit(&out.audits);
    let row = out.row.clone().unwrap_or_default();
    let proxy = public_row(&c.svc, &ctl, &row, &vms, &nodes);
    if c.svc.save(&ctl).await.is_err() {
        return crate::response::internal_error();
    }
    drop(ctl);
    run_exit_actions(c.svc.egress.as_ref(), &out.egress).await;
    state.pool_stream.notify_proxy_change();
    json(StatusCode::OK, &ok(proxy))
}

/// `DELETE /api/panel/proxies/:id`: refused while a running slot is still attached to the exit;
/// bound slots keep `vm.proxy` and become `proxy_required` (D14).
async fn remove(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    let c = match ctx(&state) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let id = meta.path.rsplit('/').next().unwrap_or("").to_owned();
    let attached = c.svc.egress.slots_still_on(&network_name(&id)).await;
    if !attached.is_empty() {
        return json(
            StatusCode::CONFLICT,
            &json!({ "ok": false, "error": {
                "type": "invalid_request_error",
                "code": "proxy_still_in_use",
                "message": format!("仍有运行中的槽位在使用这个出口：{}。请先在这些槽位上点「恢复服务」让它们换到新出口，再删除。", attached.join("、")),
                "details": { "vm_ids": attached },
            } }),
        );
    }
    let vms = facts_vms(&c.deps).await;
    let nodes = c.svc.nodes.nodes();
    let actor = actor_of(&auth);
    let mut ctl = c.svc.write_pool().await;
    let out = match ctl.delete_proxy(&id, &[], &actor) {
        Ok(o) => o,
        Err(e) => return not_found(&e.to_string()),
    };
    c.svc.emit(&out.audits);
    c.svc.anthropic.lock().remove(&id);
    let row = out.row.clone().unwrap_or_default();
    let removed = public_row(&c.svc, &ctl, &row, &vms, &nodes);
    if c.svc.save(&ctl).await.is_err() {
        return crate::response::internal_error();
    }
    drop(ctl);
    run_exit_actions(c.svc.egress.as_ref(), &out.egress).await;
    state.pool_stream.notify_proxy_change();
    json(StatusCode::OK, &ok(removed))
}

/// `POST /api/panel/vms/:id/allocate-proxy` — explicit allocate (audited).
async fn allocate(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    let c = match ctx(&state) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let Some(vm_id) = decoded_segment(&meta.path, 4).or_else(|| Some(raw_segment(&meta.path, 4)))
    else {
        return crate::response::internal_error();
    };
    let vm_id = raw_segment(&meta.path, 4)
        .is_empty()
        .then(String::new)
        .unwrap_or(vm_id);
    let vms = facts_vms(&c.deps).await;
    let pools = c
        .deps
        .store
        .scheduler_pools()
        .list()
        .await
        .unwrap_or_default();
    let nodes = c.svc.nodes.nodes();
    let actor = actor_of(&auth);
    let mut ctl = c.svc.write_pool().await;
    let (forbidden_subnets, _, forbid_dc) = proxy_risk_context_for_vm(&pools, &ctl, &vm_id);
    let out = match ctl.explicit_allocate_with_filter(&vm_id, &actor, &forbidden_subnets, forbid_dc)
    {
        Ok(o) => o,
        Err(ControlError::VmNotFound) | Err(ControlError::Pool(_)) => {
            return json(
                StatusCode::CONFLICT,
                &json!({ "ok": false, "error": { "type": "api_error", "code": "no_free_proxy", "message": "No free SOCKS5 in pool" } }),
            );
        }
        Err(e) => return pool_error_response(&e),
    };
    c.svc.emit(&out.audits);
    let row = out.row.clone().unwrap_or_default();
    let proxy = public_row(&c.svc, &ctl, &row, &vms, &nodes);
    let allocated = row.get("id").map(JsValue::to_js_string);
    let timezone = timezone_sync(&ctl, &vm_id, allocated.as_deref());
    let status = vm_status(&ctl, &vm_id);
    if c.svc.save(&ctl).await.is_err() {
        return crate::response::internal_error();
    }
    drop(ctl);
    run_exit_actions(c.svc.egress.as_ref(), &out.egress).await;
    let worker = reload_if_running(&c.svc, status, &vm_id, HOLD_TAG_REBIND)
        .await
        .unwrap_or(Value::Null);
    state.pool_stream.notify_proxy_change();
    json(
        StatusCode::OK,
        &ok(json!({ "proxy": proxy, "worker": worker, "timezone": timezone })),
    )
}

// ----------------------------------------------------------------------------- PG persistence

/// [`ProxyPersistence`] on vm2-store (`ProxyPool._flushPgDiff`, proxy-pool.mjs:787-835): config
/// first when its JSON changed, then deletes of rows that are gone, then upserts of rows whose
/// column values changed (`encodeProxyRow` → `proxyColumnValues`).
/// Persisted config JSON + column fingerprints by row id.
type Baseline = (String, Vec<(String, Vec<Option<String>>)>);

pub struct PgProxyPersistence {
    store: vm2_store::Store,
    /// Last persisted state: config JSON + column fingerprints by id.
    baseline: Mutex<Baseline>,
}

/// `encodeProxyRow(p)`: `{ ...p, bound_vm_id: encodeBoundVmIds(boundVmIdsOf(p)) }` as a serde row.
fn encode_row(p: &JsObject) -> Map<String, Value> {
    let mut m = obj_to_serde(p);
    let ids = vm2_slot::exit::bound_vm_ids_of(p);
    m.insert(
        "bound_vm_id".into(),
        vm2_slot::exit::encode_bound_vm_ids(&ids).map_or(Value::Null, Value::String),
    );
    m
}

fn config_key(config: &JsObject) -> String {
    vm2_slot::jscompat_local::json::stringify(&JsValue::Object(config.clone()))
}

/// What PostgreSQL holds once `rows` and `config` were just read from it.
fn persisted_baseline(rows: &[JsObject], config: &JsObject) -> Baseline {
    let fps = rows
        .iter()
        .filter_map(|p| {
            let id = p.get("id").filter(|v| v.truthy())?.to_js_string();
            let fp = vm2_store::repos::proxies::proxy_column_fingerprint(&encode_row(p)).ok()?;
            Some((id, fp))
        })
        .collect();
    (config_key(config), fps)
}

impl PgProxyPersistence {
    /// `_resetPersistedBaseline()` after `loadAsync()`.
    pub fn new(store: vm2_store::Store, rows: &[JsObject], config: &JsObject) -> Self {
        Self {
            store,
            baseline: Mutex::new(persisted_baseline(rows, config)),
        }
    }

    /// `loadAsync()`: `{ ...DEFAULT_CONFIG, ...stored }` and the rows (`hydrateProxy` is applied
    /// by `Pool::load`).
    pub async fn load(
        store: &vm2_store::Store,
    ) -> Result<(Vec<JsObject>, Option<JsObject>), String> {
        let repo = store.proxies();
        let rows = repo.load_all().await.map_err(|e| e.to_string())?;
        let cfg = repo
            .get_config(json!({}))
            .await
            .map_err(|e| e.to_string())?;
        Ok((
            rows.iter().map(obj_from_serde).collect(),
            cfg.as_object().map(obj_from_serde),
        ))
    }
}

#[async_trait]
impl ProxyPersistence for PgProxyPersistence {
    async fn reloaded(&self, rows: &[JsObject], config: &JsObject) {
        *self.baseline.lock().await = persisted_baseline(rows, config);
    }

    async fn save(&self, rows: &[JsObject], config: &JsObject) -> Result<(), String> {
        let mut base = self.baseline.lock().await;
        let key = config_key(config);
        let repo = self.store.proxies();
        if key != base.0 {
            repo.set_config(&Value::Object(obj_to_serde(config)))
                .await
                .map_err(|e| e.to_string())?;
            base.0 = key;
        }
        let mut live: Vec<String> = Vec::new();
        let mut upserts: Vec<Map<String, Value>> = Vec::new();
        let mut fps: Vec<(String, Vec<Option<String>>)> = Vec::new();
        for p in rows {
            let Some(id) = p
                .get("id")
                .filter(|v| v.truthy())
                .map(JsValue::to_js_string)
            else {
                continue;
            };
            live.push(id.clone());
            let enc = encode_row(p);
            let fp = vm2_store::repos::proxies::proxy_column_fingerprint(&enc)
                .map_err(|e| e.to_string())?;
            if base.1.iter().find(|(k, _)| *k == id).map(|(_, v)| v) != Some(&fp) {
                upserts.push(enc);
                fps.push((id, fp));
            }
        }
        let deletes: Vec<Value> = base
            .1
            .iter()
            .filter(|(k, _)| !live.contains(k))
            .map(|(k, _)| Value::String(k.clone()))
            .collect();
        let cache = self.store.cache().clone();
        if !deletes.is_empty() {
            repo.delete_by_ids(&deletes)
                .await
                .map_err(|e| e.to_string())?
                .publish(cache.as_ref());
            base.1.retain(|(k, _)| live.contains(k));
        }
        if !upserts.is_empty() {
            repo.upsert_many(&upserts)
                .await
                .map_err(|e| e.to_string())?
                .publish(cache.as_ref());
            for (id, fp) in fps {
                match base.1.iter_mut().find(|(k, _)| *k == id) {
                    Some(slot) => slot.1 = fp,
                    None => base.1.push((id, fp)),
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod proxy_risk_guard_tests {
    use super::*;
    use vm2_slot::exit_control::MemSlots;
    use vm2_store::repos::scheduler_pools::{PoolMember, SchedulerPool};

    fn js_obj(v: Value) -> JsObject {
        obj_from_serde(v.as_object().unwrap())
    }

    fn make_pool(id: &str, name: &str, prompt_mode: &str, vms: &[&str]) -> SchedulerPool {
        SchedulerPool {
            id: id.into(),
            slug: id.into(),
            name: name.into(),
            description: String::new(),
            enabled: true,
            exclusive_members: false,
            provider_scope: "anthropic".into(),
            plan_tags: Vec::new(),
            plan_tags_json: "[]".into(),
            pool_role: "standard".into(),
            sort_order: 0,
            fallback_pool_id: None,
            allow_cross_prompt_fallback: false,
            intra_tier_strategy: "inherit".into(),
            session_queue_max: 0,
            session_queue_timeout_ms: 0,
            queue_wait_ms: 0,
            queue_max: 0,
            machine_sticky_enabled: true,
            machine_ttl_seconds: 0,
            session_sticky_enabled: true,
            session_ttl_seconds: 0,
            session_busy_wait_ms: 5_000,
            session_overflow_policy: "wait_then_spill".into(),
            unbound_idle_first_window_seconds: None,
            system_prompt_mode: prompt_mode.into(),
            system_prompt_preset: "official_full".into(),
            system_prompt_text: String::new(),
            client_system_policy: "prepend_pool".into(),
            jev_profile: "inherit_global".into(),
            required_runtime_capabilities: Vec::new(),
            required_runtime_capabilities_json: "[]".into(),
            allowed_models: Vec::new(),
            allowed_models_json: "[]".into(),
            prompt_mask_mode: "inherit".into(),
            thinking_signature_replace_mode: "inherit".into(),
            claude_client_policy: None,
            reject_foreign_session: None,
            config_version: 1,
            created_at: String::new(),
            updated_at: String::new(),
            members: vms
                .iter()
                .enumerate()
                .map(|(i, vm)| PoolMember {
                    pool_id: id.into(),
                    node_type: "claude_vm".into(),
                    node_id: (*vm).into(),
                    enabled: true,
                    member_role: "primary".into(),
                    weight_tier_override: None,
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: i as i64,
                    created_at: String::new(),
                    updated_at: String::new(),
                })
                .collect(),
        }
    }

    #[test]
    fn proxy_risk_enforce_flag_defaults_to_false_and_accepts_truthy_values() {
        assert!(!parse_proxy_risk_enforce(None));
        assert!(!parse_proxy_risk_enforce(Some("")));
        assert!(!parse_proxy_risk_enforce(Some("false")));
        assert!(!parse_proxy_risk_enforce(Some("0")));
        assert!(!parse_proxy_risk_enforce(Some("off")));
        assert!(parse_proxy_risk_enforce(Some("1")));
        assert!(parse_proxy_risk_enforce(Some("true")));
        assert!(parse_proxy_risk_enforce(Some("TRUE")));
        assert!(parse_proxy_risk_enforce(Some("yes")));
        assert!(parse_proxy_risk_enforce(Some("on")));
    }

    #[test]
    fn cross_tenant_bind_is_rejected_while_matching_or_platform_owner_passes() {
        let px_u1 = js_obj(json!({ "id": "px-1", "owner_user_id": "user-a" }));
        let vm_u2 = js_obj(json!({ "id": "vm-1", "owner_user_id": "user-b" }));
        let vm_u1 = js_obj(json!({ "id": "vm-2", "owner_user_id": "user-a" }));
        let vm_plat = js_obj(json!({ "id": "vm-3", "owner_user_id": null }));
        let px_plat = js_obj(json!({ "id": "px-2" }));

        let err = check_proxy_owner_match("px-1", &px_u1, "vm-1", Some(&vm_u2))
            .expect_err("cross-tenant bind must be refused");
        assert_eq!(err.status(), StatusCode::FORBIDDEN);

        assert!(check_proxy_owner_match("px-1", &px_u1, "vm-2", Some(&vm_u1)).is_ok());
        assert!(check_proxy_owner_match("px-1", &px_u1, "vm-3", Some(&vm_plat)).is_ok());
        assert!(check_proxy_owner_match("px-2", &px_plat, "vm-1", Some(&vm_u2)).is_ok());
    }

    #[test]
    fn update_proxy_endpoint_blocks_slash24_collision_and_datacenter_for_zero_inject() {
        let rows = vec![
            js_obj(json!({
                "id": "px-1",
                "host": "198.18.0.10",
                "port": 1080,
                "enabled": true,
                "status": "ok",
                "geo_ip": "198.18.0.10",
                "geo_isp": "AT&T Enterprises, LLC",
                "bound_vm_ids": ["vm-1"]
            })),
            js_obj(json!({
                "id": "px-2",
                "host": "203.0.113.20",
                "port": 1080,
                "enabled": true,
                "status": "ok",
                "geo_ip": "203.0.113.20",
                "geo_isp": "Comcast Cable",
                "bound_vm_ids": ["vm-2"]
            })),
        ];
        let mut slots = MemSlots::default();
        slots.0.insert(
            "vm-1".into(),
            js_obj(json!({ "id": "vm-1", "proxy": { "id": "px-1" } })),
        );
        slots.0.insert(
            "vm-2".into(),
            js_obj(json!({ "id": "vm-2", "proxy": { "id": "px-2" } })),
        );
        let ctl = ExitController::new(
            Pool::load(&rows, None, 0),
            SharedSlots::new(Box::new(slots), Arc::new(|| 0)),
        );
        let pools = vec![make_pool(
            "p-zero",
            "零注入池",
            "zero_inject",
            &["vm-1", "vm-2"],
        )];
        let existing = ctl.pool.pool.row("px-1").unwrap().clone();

        // Default mode (enforce=false): /24 collision & datacenter ISP warn instead of blocking.
        let patch_conflict = js_obj(json!({ "host": "203.0.113.99" }));
        let warn_conflict = check_proxy_update_against_risk(
            &pools,
            &ctl,
            "px-1",
            &existing,
            &patch_conflict,
            false,
        )
        .expect("default warn-only mode must allow /24 conflict with structured warning");
        assert_eq!(warn_conflict.len(), 1);
        assert_eq!(warn_conflict[0]["code"], json!("proxy_subnet_conflict"));
        assert_eq!(warn_conflict[0]["severity"], json!("danger"));

        let patch_dc = js_obj(json!({ "host": "dc.oxylabs.io", "port": 8000 }));
        let warn_dc =
            check_proxy_update_against_risk(&pools, &ctl, "px-1", &existing, &patch_dc, false)
                .expect("default warn-only mode must allow DC host with structured warning");
        assert_eq!(warn_dc.len(), 1);
        assert_eq!(warn_dc[0]["code"], json!("proxy_datacenter_isp_risk"));
        assert_eq!(warn_dc[0]["severity"], json!("danger"));

        // Explicit enforce=true blocks with 409 CONFLICT.
        let err =
            check_proxy_update_against_risk(&pools, &ctl, "px-1", &existing, &patch_conflict, true)
                .expect_err("enforce=true must block same-pool /24 conflict on update");
        assert_eq!(err.status(), StatusCode::CONFLICT);

        let err_dc =
            check_proxy_update_against_risk(&pools, &ctl, "px-1", &existing, &patch_dc, true)
                .expect_err("enforce=true must block datacenter host for zero_inject slot");
        assert_eq!(err_dc.status(), StatusCode::CONFLICT);

        // Bind/import row risk assessment also returns warnings by default and 409 only on enforce.
        let dc_row = js_obj(json!({
            "id": "px-dc",
            "host": "203.0.113.55",
            "port": 1080,
            "geo_ip": "203.0.113.55",
            "geo_isp": "Cogent Communications"
        }));
        let (_, peer_entries, forbid_dc) = proxy_risk_context_for_vm(&pools, &ctl, "vm-1");
        let combined_warnings =
            enforce_or_warn_proxy_risk("px-dc", &dc_row, "vm-1", &peer_entries, forbid_dc, false)
                .expect("default warn-only mode allows bind/import and emits both warnings");
        assert_eq!(combined_warnings.len(), 2);
        assert_eq!(
            combined_warnings[0]["code"],
            json!("proxy_datacenter_isp_risk")
        );
        assert_eq!(combined_warnings[1]["code"], json!("proxy_subnet_conflict"));
        let enforced_err =
            enforce_or_warn_proxy_risk("px-dc", &dc_row, "vm-1", &peer_entries, forbid_dc, true)
                .expect_err("enforce=true rejects risky bind/import with 409");
        assert_eq!(enforced_err.status(), StatusCode::CONFLICT);

        // Changing px-1 host to an unrelated clean IPv4 produces zero warnings in either mode.
        let patch_ok = js_obj(json!({ "host": "198.51.100.42" }));
        assert!(
            check_proxy_update_against_risk(&pools, &ctl, "px-1", &existing, &patch_ok, false)
                .unwrap()
                .is_empty()
        );
        assert!(
            check_proxy_update_against_risk(&pools, &ctl, "px-1", &existing, &patch_ok, true)
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn bind_error_reports_shared_limit_for_every_platform() {
        let rows = vec![js_obj(json!({
            "id": "px-1",
            "host": "198.18.0.10",
            "port": 1080,
            "enabled": true,
            "status": "ok"
        }))];
        let config = js_obj(json!({"bind_limit":5, "bind_limit_codex":1, "bind_limit_gemini":1}));
        for (platform, kind) in [
            ("openai", "codex"),
            ("google", "gemini"),
            ("anthropic", "claude"),
        ] {
            let mut slots = MemSlots::default();
            for i in 1..=6 {
                let id = format!("vm-{i}");
                slots.0.insert(
                    id.clone(),
                    js_obj(json!({ "id": id, "platform": platform, "family": kind })),
                );
            }
            let mut ctl = ExitController::new(
                Pool::load(&rows, Some(&config), 0),
                SharedSlots::new(Box::new(slots), Arc::new(|| 0)),
            );
            for i in 1..=5 {
                ctl.explicit_bind("px-1", &format!("vm-{i}"), "admin")
                    .unwrap();
            }
            let err = ctl.explicit_bind("px-1", "vm-6", "admin").unwrap_err();
            let response = bind_error(&ctl, "px-1", "vm-6", err);
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let bytes = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["error"]["code"], "proxy_bind_limit");
            assert_eq!(body["error"]["message"], "SOCKS5 最多绑定 5 台虚拟机");
            assert_eq!(body["error"]["details"]["max"], 5);
            assert_eq!(body["error"]["details"]["kind"], kind);
        }
    }
}
