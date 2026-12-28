//! `GET /api/panel/vms` (panel-routes.mjs:5390-5448 + panel-api.mjs:1126-1227 `buildVmList`).
//!
//! The handler reads one [`ListInputs`] snapshot from the [`SlotDataSource`] port (vm.json records +
//! the live stores), projects every visible slot with [`super::view::enrich_vm`], stamps the cost
//! columns, and caches the whole response per (role, owner) with SWR + ETag, exactly like Node's
//! `getOrSetSWRWithMeta('panel', { ep:'vms', scope, project, role, ownerUserId })`. The admin
//! `owner_user_id` / `supplier_id` filters are applied to the cached list with a derived ETag.

use super::cache::{Built, ListCache, derive_etag, matches_etag};
use super::js::{num, number, string, trim, truthy};
use super::summary::normalize_owner;
use super::view::{ListInputs, enrich_vm};
use crate::acl::PanelRole;
use crate::auth::{AuthContext, AuthKind};
use crate::handlers::RequestMeta;
use crate::response::{JsonBody, json};
use crate::state::PanelState;
use async_trait::async_trait;
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::response::Response;
use http::{HeaderValue, StatusCode, header};
use serde_json::{Map, Value, json};
use std::sync::Arc;

/// Live data behind the slot views (implemented by vm2d over vm2-slot / vm2-store / the scheduler).
#[async_trait]
pub trait SlotDataSource: Send + Sync {
    /// Raw vm.json records in listing order (`listVms` reads `readdirSync(vms/)`), `id == file name`.
    async fn records(&self) -> Vec<Value>;
    /// Best-effort panel rows plus whether the source could enumerate every slot.
    async fn records_snapshot(&self) -> (Vec<Value>, bool) {
        (self.records().await, true)
    }
    /// The live inputs of one list/detail build. `bypass` = `?refresh=1` (fresh reads).
    async fn inputs(&self, records: &[Value], bypass: bool) -> ListInputs;
    /// The inputs of the detail drawer (`buildVmDetail`). rev69 PANEL-7: Node probes the slot's
    /// live credential fresh there (panel-api.mjs:1270 `collectLivePanelCredentials(..., {
    /// cacheMs: 0 })`) while the list / dashboard read the 3 s cache; a source with a live
    /// credential cache overrides this, the default is the list's inputs.
    async fn detail_inputs(&self, records: &[Value], bypass: bool) -> ListInputs {
        self.inputs(records, bypass).await
    }
    /// `getVm(projectRoot, id)` (raw record; `None` when the file is missing).
    async fn record(&self, id: &str) -> Option<Value> {
        self.records()
            .await
            .into_iter()
            .find(|r| r.get("id").and_then(Value::as_str) == Some(id))
    }
    /// Live facts of the detail drawer (`buildVmDetail`).
    async fn detail_facts(
        &self,
        id: &str,
        record: &Value,
        bypass: bool,
    ) -> super::detail::DetailFacts {
        let _ = (id, record, bypass);
        super::detail::DetailFacts::default()
    }
    /// PANELSLOT: `buildAccountBilling`'s `requestLog` reads (panel-api.mjs:3833-3846 + :3768) for
    /// the slot's [`super::detail::BillingScope`]: `costByModel({ vmId, accountId })`,
    /// `vmUsageStats({ vmId, days: 30 })` and `costBetween` per closed window, written into
    /// `facts` (`cost_by_model` / `usage_stats` / `prev_window_costs`). Default: no request log.
    async fn detail_usage(
        &self,
        scope: &super::detail::BillingScope,
        facts: &mut super::detail::DetailFacts,
    ) {
        let _ = (scope, facts);
    }
    /// `{ accounts }` of `records`, slots in `inputs.billing_restarted`, counted since their change
    /// of tenant (`None` = unknown, the tenant is shown nothing).
    async fn billing_since_change(
        &self,
        records: &[Value],
        inputs: &ListInputs,
        bypass: bool,
    ) -> Option<Value> {
        let _ = (records, inputs, bypass);
        None
    }
    /// The proxy pool row bound to a slot's exit (`proxyPool.ensureBoundToVm` result view: `status`,
    /// `enabled`, ...); read-only — the exit itself is the record's and never changes here.
    async fn exit_row(&self, vm_id: &str, proxy_id: &str) -> Option<Value> {
        let _ = (vm_id, proxy_id);
        None
    }
    /// `supplierTagStore.get('vm', id)`.
    async fn supplier_tag(&self, id: &str) -> Option<Value> {
        let _ = id;
        None
    }
    /// A lifecycle tracker is wired (`lifecycleTracker` truthy).
    fn has_lifecycle_tracker(&self) -> bool {
        false
    }
    /// `cacheScopeOf(db)` (part of the SWR key).
    fn cache_scope(&self) -> String {
        "pg".into()
    }
    /// `cfg.paths.project` (part of the SWR key).
    fn project(&self) -> Option<String> {
        None
    }
    /// Current routing document for `summarize_vm_with_routing` (default: none).
    fn routing(&self) -> Option<Value> {
        None
    }
}

/// No data source wired: the list routes answer 503 `slot_data_unavailable`.
pub struct NoSlotData;

/// The P6 service handles (data source + caches), stored in the panel state's extension slot.
pub struct SlotsService {
    pub data: Arc<dyn SlotDataSource>,
    pub list_cache: Arc<ListCache>,
    pub clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    /// The S6 lifecycle orchestrator (`None`: lifecycle routes answer 503).
    pub lifecycle: Option<Arc<vm2_slot::lifecycle::SlotLifecycle>>,
    /// Runtime effects of `PATCH /vms/:id` beyond record writes.
    pub patch_runtime: Option<Arc<dyn super::patch::SlotPatchRuntime>>,
    /// Execution layer of engine policy switches (`applySlotPolicyWithRuntime`).
    pub switch_runtime: Option<Arc<dyn vm2_slot::lifecycle::kernel_switch::KernelSwitchRuntime>>,
    /// Scheduler / account side effects of the schedule routes.
    pub sched_runtime: Option<Arc<dyn super::sched::SlotSchedRuntime>>,
    /// Execution / store seams of the package and fleet routes.
    pub fleet_runtime: Option<Arc<dyn super::fleet::SlotFleetRuntime>>,
    /// Live services of the remaining slot routes (ops.rs).
    pub ops_runtime: Option<Arc<dyn super::ops::SlotOpsRuntime>>,
    /// S9c: the test-schedule store and the health monitor (preferred over `ops_runtime` for those
    /// routes, so they work without the rest of the ops services).
    pub monitor_runtime: Option<Arc<dyn super::ops::MonitorRuntime>>,
    /// vm2d side of `POST /vms/create` (record factory, quotas, supplier tags).
    pub create_runtime: Option<Arc<dyn super::create::SlotCreateRuntime>>,
    /// Execution side of the credential-writing and seed routes (P6b, credw/).
    pub cred_runtime: Option<Arc<dyn super::credw::port::SlotCredRuntime>>,
    /// vm2-oauth's credential single writer (imports and refreshes go only through it).
    pub oauth: Option<Arc<vm2_oauth::refresh::RefreshCoordinator>>,
    /// Pause between credential import attempts of the import commit (Node: 100 ms).
    pub import_retry_ms: u64,
    /// `/specs` hand-filled specs and user computer databases (`None`: those routes answer 503
    /// and `create-options` lists none). Same directory the create path pins from.
    pub computer_specs: Option<Arc<vm2_slot::identity::custom_spec::ComputerSpecStore>>,
}

impl SlotsService {
    pub fn new(data: Arc<dyn SlotDataSource>, clock: Arc<dyn Fn() -> i64 + Send + Sync>) -> Self {
        Self {
            data,
            list_cache: Arc::new(ListCache::new(clock.clone())),
            clock,
            lifecycle: None,
            patch_runtime: None,
            switch_runtime: None,
            sched_runtime: None,
            fleet_runtime: None,
            ops_runtime: None,
            monitor_runtime: None,
            create_runtime: None,
            cred_runtime: None,
            oauth: None,
            import_retry_ms: 100,
            computer_specs: None,
        }
    }

    /// P6b: the credential / seed routes' runtime and vm2-oauth's single writer.
    pub fn with_cred_runtime(
        mut self,
        rt: Arc<dyn super::credw::port::SlotCredRuntime>,
        oauth: Arc<vm2_oauth::refresh::RefreshCoordinator>,
    ) -> Self {
        self.cred_runtime = Some(rt);
        self.oauth = Some(oauth);
        self
    }

    pub fn with_ops_runtime(mut self, rt: Arc<dyn super::ops::SlotOpsRuntime>) -> Self {
        self.ops_runtime = Some(rt);
        self
    }

    #[cfg(test)]
    pub fn with_patch_runtime(mut self, rt: Arc<dyn super::patch::SlotPatchRuntime>) -> Self {
        self.patch_runtime = Some(rt);
        self
    }

    /// The kernel-switch context of a request (`bindSubscription` = same-origin admin session).
    pub fn switch_ctx(
        &self,
        meta: &RequestMeta,
        auth: &AuthContext,
        state: &PanelState,
    ) -> Option<vm2_slot::lifecycle::kernel_switch::SwitchCtx> {
        let runtime = self.switch_runtime.clone()?;
        let routing = self
            .patch_runtime
            .as_ref()
            .map(|r| vm2_slot::json_bridge::from_serde(&r.routing()))
            .unwrap_or(vm2_slot::jscompat_local::json::JsValue::Null);
        let ident = auth.identity();
        let bind = !auth.has_api_key_kind()
            && ident.role == PanelRole::Admin
            && ident.user.as_deref().is_some_and(|u| !u.is_empty())
            && meta.same_origin_post(state.config.base_url.as_deref());
        Some(vm2_slot::lifecycle::kernel_switch::SwitchCtx {
            runtime,
            previous_routing: routing.clone(),
            routing,
            bind_subscription: bind,
            release_binding: None,
            // A per-slot switch takes its own maintenance hold and projects the license itself.
            maintenance: false,
            crag_license_projected: false,
        })
    }

    pub fn with_lifecycle(mut self, lc: Arc<vm2_slot::lifecycle::SlotLifecycle>) -> Self {
        self.lifecycle = Some(lc);
        self
    }
}

/// `summarizeProxyPool(proxyPool)`.
pub fn summarize_proxy_pool(snap: Option<&Value>) -> Value {
    let Some(s) = snap else {
        return json!({
            "total": 0, "free": 0, "bound": 0, "ok": 0, "dead": 0, "probing": false, "disconnect_on_error": false
        });
    };
    let t = s.get("totals");
    let n = |k: &str| {
        let v = t.and_then(|t| t.get(k));
        if truthy(v) {
            v.cloned().unwrap_or(json!(0))
        } else {
            json!(0)
        }
    };
    json!({
        "total": n("total"),
        "free": n("free"),
        "bound": n("bound"),
        "ok": n("ok"),
        "dead": n("dead"),
        "probing": truthy(t.and_then(|t| t.get("probing"))),
        "disconnect_on_error": truthy(s.get("config").and_then(|c| c.get("disconnect_on_error"))),
    })
}

/// `filterVmsForPanel(vms, { role, userId })` on raw records.
pub fn filter_for_role<'a>(
    records: &'a [Value],
    role: PanelRole,
    user_id: Option<&str>,
) -> Vec<&'a Value> {
    if matches!(role, PanelRole::Admin | PanelRole::Super) {
        return records.iter().collect();
    }
    let owner = normalize_owner(user_id.map(|s| Value::String(s.to_owned())).as_ref());
    let Some(owner) = owner else {
        return Vec::new();
    };
    records
        .iter()
        .filter(|v| normalize_owner(v.get("owner_user_id")).as_deref() == Some(owner.as_str()))
        .collect()
}

/// A tenant does not see what a previous tenant of their slots spent.
async fn narrow_to_tenant(
    data: &dyn SlotDataSource,
    role: PanelRole,
    records: &[&Value],
    inputs: &mut ListInputs,
    bypass: bool,
) {
    if matches!(role, PanelRole::Admin | PanelRole::Super) {
        return;
    }
    let id = |r: &Value| string(r.get("id"));
    if inputs.lifecycles.is_none() && data.has_lifecycle_tracker() {
        // The changes could not be read: any slot may have had one.
        inputs.billing_restarted = records.iter().map(|r| (id(r), None)).collect();
    }
    let changed: Vec<Value> = records
        .iter()
        .filter(|r| inputs.billing_restarted.contains_key(&id(r)))
        .map(|r| (*r).clone())
        .collect();
    if changed.is_empty() {
        return;
    }
    let since = data.billing_since_change(&changed, inputs, bypass).await;
    inputs.billing_since_change = Some(since.unwrap_or(Value::Null));
}

/// `buildVmList(...)` → the `panel.ok({...})` payload.
pub fn build_vm_list(
    records: &[Value],
    inputs: &ListInputs,
    role: PanelRole,
    user_id: Option<&str>,
    now: f64,
) -> Value {
    let listed = filter_for_role(records, role, user_id);
    let role_s = role.as_str();
    let project = |raw: &&Value| {
        let summary = super::summary::summarize_vm_with_routing(raw, now, Some(&inputs.routing));
        enrich_vm(&summary, inputs, role_s, now)
    };
    // Pre-build shared lookup indices once before fan-out so scoped workers probe O(1) maps
    // instead of racing on OnceLock initialization or scanning proxies/accounts per slot.
    if let Some(accs) = inputs
        .account_snapshot
        .as_ref()
        .and_then(|s| s.get("accounts"))
        .and_then(Value::as_array)
    {
        let _ = inputs
            .account_index
            .get_or_init(|| super::view::AccountIndex::new(accs));
    }
    if let Some(proxies) = inputs
        .proxy_pool
        .as_ref()
        .and_then(|s| s.get("proxies"))
        .and_then(Value::as_array)
    {
        let _ = inputs
            .proxy_index
            .get_or_init(|| super::view::ProxyIndex::new(proxies));
    }
    // Each slot's view is independent: project medium/large lists on scoped threads (order kept).
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, 8);
    let mut items: Vec<Value> = if listed.len() >= 16 && workers > 1 {
        let chunk = listed.len().div_ceil(workers);
        std::thread::scope(|scope| {
            let handles: Vec<_> = listed
                .chunks(chunk)
                .map(|part| scope.spawn(move || part.iter().map(project).collect::<Vec<Value>>()))
                .collect();
            handles
                .into_iter()
                .flat_map(|h| h.join().unwrap_or_default())
                .collect()
        })
    } else {
        listed.iter().map(project).collect()
    };
    super::billing::stamp_vm_billing(&mut items, inputs.billing.as_ref(), now);
    super::billing::stamp_billing_since_change(&mut items, inputs, now);
    let pq = inputs.pool.get("pool_queue");
    let mut pool_queue = Map::new();
    pool_queue.insert(
        "global_queue_depth".into(),
        num(super::js::number_or0(
            pq.and_then(|p| p.get("global_queue_depth")),
        )),
    );
    if let Some(c) = pq
        .and_then(|p| p.get("claude_queue_depth"))
        .filter(|v| !v.is_null())
    {
        pool_queue.insert(
            "claude_queue_depth".into(),
            num(super::js::number_or0(Some(c))),
        );
    }
    let queue_max = match pq.and_then(|p| p.get("queue_max")) {
        Some(v) if !v.is_null() => v.clone(),
        _ => {
            let raw = vm2_core::routing::vendors::scheduler(&inputs.routing, "anthropic")
                .and_then(|p| p.get("queue_max"));
            let n = number(raw);
            if raw.is_none_or(|r| r.is_null() || r.as_str() == Some("")) || !n.is_finite() {
                json!(50)
            } else {
                num(super::js::round(n).clamp(1.0, 999.0))
            }
        }
    };
    pool_queue.insert("queue_max".into(), queue_max);
    let total = items.len();
    let mut data = Map::new();
    if inputs.runtime_unavailable || total != listed.len() {
        data.insert("stale".into(), Value::Bool(true));
    }
    data.insert("items".into(), Value::Array(items));
    data.insert(
        "active_vm".into(),
        inputs
            .active_vm
            .clone()
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
    data.insert("total".into(), json!(total));
    data.insert(
        "proxy_pool".into(),
        summarize_proxy_pool(inputs.proxy_pool.as_ref()),
    );
    data.insert("pool_queue".into(), Value::Object(pool_queue));
    let main = inputs
        .live_main_pools
        .clone()
        .filter(|v| truthy(Some(v)))
        .or_else(|| {
            inputs
                .pool
                .get("main_pools")
                .filter(|v| truthy(Some(v)))
                .cloned()
        });
    if matches!(role, PanelRole::Admin | PanelRole::Super) {
        if let Some(m) = main {
            data.insert("main_pools".into(), m);
        }
    }
    json!({ "ok": true, "data": Value::Object(data) })
}

pub(crate) fn query_param(search: &str, name: &str) -> Option<String> {
    let q = search.strip_prefix('?').unwrap_or(search);
    url::form_urlencoded::parse(q.as_bytes())
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.into_owned())
}

/// `sendCachedJson(req, res, 200, payload, { etag, cacheStatus })` with pre-serialized bytes.
fn send_cached(meta: &RequestMeta, body: bytes::Bytes, etag: &str, cache_status: &str) -> Response {
    let inm = meta.headers.get("if-none-match");
    if inm.is_some_and(|v| !v.is_empty() && matches_etag(v, etag)) {
        let mut res = Response::new(Body::empty());
        *res.status_mut() = StatusCode::NOT_MODIFIED;
        let h = res.headers_mut();
        if let Ok(v) = HeaderValue::from_str(etag) {
            h.insert(header::ETAG, v);
        }
        h.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-cache"),
        );
        if let Ok(v) = HeaderValue::from_str(cache_status) {
            h.insert("x-snapshot-cache", v);
        }
        h.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
        return res;
    }
    let mut res = Response::new(Body::from(body));
    *res.status_mut() = StatusCode::OK;
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    if let Ok(v) = HeaderValue::from_str(etag) {
        h.insert(header::ETAG, v);
    }
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-cache"),
    );
    if let Ok(v) = HeaderValue::from_str(cache_status) {
        h.insert("x-snapshot-cache", v);
    }
    res.extensions_mut().insert(JsonBody);
    res
}

pub fn service(state: &PanelState) -> Option<Arc<SlotsService>> {
    state.slots.clone()
}

pub(crate) fn unavailable() -> Response {
    json(
        StatusCode::SERVICE_UNAVAILABLE,
        &json!({ "ok": false, "error": { "code": "slot_data_unavailable", "message": "slot data source not configured" } }),
    )
}

/// `GET /api/panel/vms`.
pub async fn list_vms(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    let Some(svc) = service(&state) else {
        return unavailable();
    };
    let ident = auth.identity();
    let role = ident.role;
    let owner_user_id = if role == PanelRole::User {
        auth.user_id.clone()
    } else {
        None
    };
    let filter_owner = if role == PanelRole::Admin {
        normalize_owner(
            query_param(&meta.search, "owner_user_id")
                .map(Value::String)
                .as_ref(),
        )
    } else {
        None
    };
    let filter_supplier = if role == PanelRole::Admin {
        let s = trim(&query_param(&meta.search, "supplier_id").unwrap_or_default()).to_owned();
        (!s.is_empty()).then_some(s)
    } else {
        None
    };
    let bypass = query_param(&meta.search, "refresh").as_deref() == Some("1");
    let loaded = load_list(&svc, role, owner_user_id.clone(), bypass).await;
    let (built, status) = match loaded {
        Ok(v) => v,
        Err(_) => return crate::response::internal_error(),
    };
    let status = if built.refresh_failed && matches!(auth.kind, AuthKind::Integration) {
        "stale-error"
    } else {
        status
    };
    if filter_owner.is_none() && filter_supplier.is_none() {
        return send_cached(&meta, built.body.clone(), &built.etag, status);
    }
    let fo = filter_owner.clone();
    let fs = filter_supplier.clone();
    let filtered = filter_built(&built, fo.as_deref(), fs.as_deref());
    let etag = derive_etag(
        &built.etag,
        "f",
        &[fo.as_deref().unwrap_or(""), fs.as_deref().unwrap_or("")],
    )
    .unwrap_or_else(|| filtered.etag.clone());
    send_cached(&meta, filtered.body, &etag, status)
}

/// The SWR key of one `/vms` list (`{ ep:'vms', scope, project, role, ownerUserId }`).
fn list_key(svc: &SlotsService, role: PanelRole, owner_user_id: Option<&str>) -> String {
    let key_params = json!({
        "ep": "vms",
        "scope": svc.data.cache_scope(),
        "project": svc.data.project(),
        "role": role.as_str(),
        "ownerUserId": normalize_owner(owner_user_id.map(|s| Value::String(s.to_owned())).as_ref()),
    });
    super::cache::stable_stringify(&key_params)
}

/// A cold `/vms` build slower than this logs its phase timings (PANELGAPS: production saw a
/// 4.5 s first open; the log names the slow input without changing what is built).
const SLOW_BUILD_MS: u128 = 1_000;

/// `getOrSetSWRWithMeta('panel', { ep:'vms', ... }, () => buildVmList(...))`.
async fn load_list(
    svc: &Arc<SlotsService>,
    role: PanelRole,
    owner_user_id: Option<String>,
    bypass: bool,
) -> Result<(Built, &'static str), String> {
    let key = list_key(svc, role, owner_user_id.as_deref());
    let data = svc.data.clone();
    let clock = svc.clock.clone();
    let policy = svc
        .lifecycle
        .as_ref()
        .and_then(|lc| lc.policy.get())
        .cloned();
    svc.list_cache
        .get_or_load(&key, bypass, move || {
            Box::pin(async move {
                let t0 = std::time::Instant::now();
                let (records, complete) = data.records_snapshot().await;
                let t_records = t0.elapsed();
                let mut inputs = data.inputs(&records, bypass).await;
                let mine = filter_for_role(&records, role, owner_user_id.as_deref());
                narrow_to_tenant(data.as_ref(), role, &mine, &mut inputs, bypass).await;
                let t_inputs = t0.elapsed();
                // PANELPERF: per-input timings for the slow-build log (`lifecycles=12 ...`).
                let phases = inputs
                    .phase_ms
                    .iter()
                    .map(|(k, ms)| format!("{k}={ms}"))
                    .collect::<Vec<_>>()
                    .join(" ");
                let now = clock() as f64;
                let n = records.len();
                let built = crate::swr::spawn_blocking_load(move || {
                    let mut list =
                        build_vm_list(&records, &inputs, role, owner_user_id.as_deref(), now);
                    if !complete {
                        list["data"]["stale"] = Value::Bool(true);
                    }
                    if let Some(policy) = policy
                        && let Some(items) = list["data"]["items"].as_array_mut()
                    {
                        for (item, record) in items.iter_mut().zip(filter_for_role(
                            &records,
                            role,
                            owner_user_id.as_deref(),
                        )) {
                            if let vm2_slot::jscompat_local::json::JsValue::Object(raw) =
                                vm2_slot::json_bridge::from_serde(record)
                                && let Some(state) = policy.state(&raw)
                            {
                                item["lifecycle"] = vm2_slot::json_bridge::to_serde(
                                    &vm2_slot::jscompat_local::json::JsValue::Object(state),
                                );
                            }
                        }
                    }
                    list
                })
                .await
                .map_err(|e| e.to_string());
                let total = t0.elapsed();
                if total.as_millis() >= SLOW_BUILD_MS {
                    tracing::warn!(
                        slots = n,
                        role = role.as_str(),
                        bypass,
                        records_ms = t_records.as_millis() as u64,
                        inputs_ms = (t_inputs - t_records).as_millis() as u64,
                        build_ms = (total - t_inputs).as_millis() as u64,
                        total_ms = total.as_millis() as u64,
                        inputs_phases_ms = %phases,
                        "[panel] slow GET /api/panel/vms build"
                    );
                }
                built
            })
        })
        .await
}

/// PANELGAPS: build the admin `/vms` list into its SWR entry (the same key and loader as the
/// route, `bypass` off), so the first panel open after a start is served from the cache under
/// the route's own freshness rules (5 s fresh, stale-while-revalidate to 15 s). Returns whether
/// the build succeeded.
pub async fn prewarm_admin_list(svc: &Arc<SlotsService>) -> bool {
    load_list(svc, PanelRole::Admin, None, false).await.is_ok()
}

fn filter_built(built: &Built, owner: Option<&str>, supplier: Option<&str>) -> Built {
    let mut v = (*built.value).clone();
    if let Some(Value::Array(items)) = v.get_mut("data").and_then(|d| d.get_mut("items")) {
        items.retain(|it| {
            if let Some(o) = owner {
                if normalize_owner(it.get("owner_user_id")).as_deref() != Some(o) {
                    return false;
                }
            }
            if let Some(s) = supplier {
                let sid = it
                    .get("supplier_id")
                    .filter(|x| truthy(Some(x)))
                    .or_else(|| it.get("supplier").and_then(|x| x.get("supplier_id")))
                    .filter(|x| truthy(Some(x)))
                    .map(|x| string(Some(x)));
                if sid.as_deref() != Some(s) {
                    return false;
                }
            }
            true
        });
        let n = items.len();
        if let Some(d) = v.get_mut("data") {
            d["total"] = json!(n);
        }
    }
    Built::new(v)
}

/// The detail build task panicked or was cancelled.
#[derive(Debug)]
pub struct DetailBuildFailed;

/// `buildVmDetail` for `id` as `(status, body)` (used by the drawer and PATCH's answer).
pub async fn detail_response(
    _state: &PanelState,
    svc: &Arc<SlotsService>,
    id: &str,
    role: PanelRole,
    auth: &AuthContext,
) -> Result<(StatusCode, Value), DetailBuildFailed> {
    detail_inner(svc, id.to_owned(), role, auth, false).await
}

async fn detail_inner(
    svc: &Arc<SlotsService>,
    id: String,
    role: PanelRole,
    auth: &AuthContext,
    bypass: bool,
) -> Result<(StatusCode, Value), DetailBuildFailed> {
    let owner = if role == PanelRole::User {
        normalize_owner(auth.user_id.clone().map(Value::String).as_ref())
    } else {
        None
    };
    let raw = svc.data.record(&id).await;
    let now = (svc.clock)() as f64;
    let tracker = svc.data.has_lifecycle_tracker();
    let (inputs, facts) = match &raw {
        Some(r) => {
            // The list inputs and the drawer's own facts are independent reads (Node awaits them
            // one after another; together they bound the drawer's latency).
            let (mut inputs, mut facts) = tokio::join!(
                svc.data.detail_inputs(std::slice::from_ref(r), bypass),
                svc.data.detail_facts(&id, r, bypass)
            );
            narrow_to_tenant(svc.data.as_ref(), role, &[r], &mut inputs, bypass).await;
            // PANELSLOT: the usage-log reads need the matched account (billing scope).
            let scope = super::detail::detail_billing_scope(
                r,
                &inputs,
                &facts,
                role.as_str(),
                owner.as_deref(),
                tracker,
                now,
            );
            if scope.vm_id.is_some() || scope.account_id.is_some() {
                svc.data.detail_usage(&scope, &mut facts).await;
            }
            (inputs, facts)
        }
        None => (ListInputs::default(), super::detail::DetailFacts::default()),
    };
    let out = tokio::task::spawn_blocking(move || {
        super::detail::build_vm_detail(
            &id,
            raw.as_ref(),
            &[],
            &inputs,
            &facts,
            role.as_str(),
            owner.as_deref(),
            tracker,
            now,
        )
    })
    .await
    .map_err(|_| DetailBuildFailed)?;
    Ok(match out {
        Ok(body) => (StatusCode::OK, body),
        Err((status, body)) => (
            StatusCode::from_u16(status).unwrap_or(StatusCode::NOT_FOUND),
            body,
        ),
    })
}

/// `GET /api/panel/vms/:id` (panel-routes.mjs:6416-6441).
pub async fn get_vm(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    let Some(svc) = service(&state) else {
        return unavailable();
    };
    let id = super::detail::last_segment(&meta.path).to_owned();
    let role = auth.identity().role;
    let bypass = query_param(&meta.search, "refresh").as_deref() == Some("1");
    match detail_inner(&svc, id, role, &auth, bypass).await {
        Ok((code, body)) => json(code, &body),
        Err(DetailBuildFailed) => crate::response::internal_error(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::slots::detail::{DetailFacts, build_vm_detail};

    #[test]
    fn codex_warm_policy_shows_plan_target_and_tightest_limit() {
        let inputs = ListInputs {
            routing: json!({"codex":{"ws_limits":{"warm_target":30},"quota":{"max_sessions":5}}}),
            ..Default::default()
        };
        for (own, requested, effective) in [(None, 15, 5), (Some(9), 9, 5), (Some(0), 0, 0)] {
            let raw = json!({"id":"vm-test","platform":"openai","codex":{"plan_type":"promax"},"policy":{"wsWarmTarget":own}});
            let list = build_vm_list(
                std::slice::from_ref(&raw),
                &inputs,
                PanelRole::Admin,
                None,
                0.,
            );
            let detail = build_vm_detail(
                "vm-test",
                Some(&raw),
                &[],
                &inputs,
                &DetailFacts::default(),
                "admin",
                None,
                false,
                0.,
            )
            .unwrap();
            for vm in [&list["data"]["items"][0], &detail["data"]["vm"]] {
                assert_eq!(vm["scheduling_inherited"]["ws_warm_target"], 15);
                assert_eq!(vm["ws_warm_target_override"], own.is_some());
                assert_eq!(vm["ws_warm_target"], requested);
                assert_eq!(vm["ws_warm_effective"], effective);
                assert_eq!(
                    vm["ws_warm_reasons"],
                    if effective == 5 {
                        json!(["quota_sessions"])
                    } else {
                        json!([])
                    }
                );
            }
        }
    }

    #[test]
    fn list_and_detail_report_the_saved_warmup_even_when_auto_start_is_off() {
        let inputs = ListInputs {
            routing: json!({"warmup": {"enabled": false, "fatal_window_hours": 2}}),
            ..Default::default()
        };
        let check = |raw: &Value, now: f64, expected: &Value| {
            let list = build_vm_list(
                std::slice::from_ref(raw),
                &inputs,
                PanelRole::Admin,
                None,
                now,
            );
            let detail = build_vm_detail(
                "vm-test",
                Some(raw),
                &[],
                &inputs,
                &DetailFacts::default(),
                "admin",
                None,
                false,
                now,
            )
            .unwrap();
            for vm in [&list["data"]["items"][0], &detail["data"]["vm"]] {
                assert_eq!(vm.get("warmup"), Some(expected));
                assert!(vm.get("policy").is_none());
            }
        };
        let started = "1970-01-01T00:00:00.000Z";
        let one_hour = 3_600_000.0;
        let mut record = json!({
            "id": "vm-test", "platform": "anthropic",
            "policy": {
                "maxRpm": 12, "rpmOverride": true,
                "warmup": {
                    "started_at": started, "target_rpm": 12, "accumulated_minutes": 10,
                    "events": [{"kind": "start"}], "base_success_requests": 42
                }
            }
        });
        let mut expected = json!({
            "phase": "warming", "started_at": started, "target_rpm": 12,
            "accumulated_minutes": 10, "last_fatal_at": null
        });
        check(&record, one_hour, &expected);
        record["schedulable"] = json!(false);
        expected["phase"] = json!("paused");
        check(&record, one_hour, &expected);
        record["schedulable"] = json!(true);
        record["policy"]["warmup"]["last_fatal_at"] = json!(started);
        expected["phase"] = json!("abnormal");
        expected["last_fatal_at"] = json!(started);
        check(&record, one_hour, &expected);
        expected["phase"] = json!("warming");
        check(&record, 2.0 * one_hour, &expected);
        record["platform"] = json!("openai");
        check(&record, one_hour, &Value::Null);
        record["platform"] = json!("anthropic");
        record["policy"] = json!({});
        check(&record, one_hour, &Value::Null);
    }

    /// The list and the drawer of the operators, and of a tenant whose slots had another one.
    #[tokio::test]
    async fn a_tenant_is_shown_only_what_their_slots_spent_since_they_changed_hands() {
        use crate::handlers::slots::detail::BillingScope;
        type Log<T> = std::sync::Mutex<Vec<T>>;

        const NOW: i64 = 1_800_000_003_000; // 2027-01-15T08:00:03Z
        const LATE: i64 = NOW - 3_600_000;
        const EARLY: i64 = NOW - 86_400_000;

        struct Fleet {
            lifecycles_read: bool,
            since_read: bool,
            asked: Log<Vec<String>>,
            scopes: Log<Option<Option<i64>>>,
        }
        fn billing(cost: impl Fn(&str) -> i64) -> Value {
            let rows = ["kept", "late", "early", "unknown", "empty", "other"].map(|id| {
                let c = cost(id);
                json!({"account_id": format!("acct-{id}"), "vm_id": id, "total_cost": c,
                    "today_cost": c, "today_requests": c, "requests": c, "window_5h_cost": c,
                    "window_5h_start": "2027-01-15T05:00:00.000Z", "window_7d_cost": c,
                    "health_24h": [[c, 0]]})
            });
            json!({"accounts": rows, "log_coverage_start": "2026-12-01T00:00:00.000Z"})
        }
        #[async_trait]
        impl SlotDataSource for Fleet {
            async fn records(&self) -> Vec<Value> {
                ["kept", "late", "early", "unknown", "empty", "other"]
                    .map(|id| {
                        json!({"id": id, "owner_user_id": if id == "other" { "a" } else { "b" },
                            "claude": {"has_access": id != "empty", "account_uuid": format!("acct-{id}")}})
                    })
                    .into()
            }
            async fn inputs(&self, records: &[Value], _: bool) -> ListInputs {
                let accounts: Vec<Value> = records
                    .iter()
                    .map(|r| {
                        json!({"account_id": r["claude"]["account_uuid"], "vm_id": r["id"],
                            "requests": 900, "tokens_in": 900, "tokens_out": 900,
                            "last_probe": {"ok": true},
                            "unified": {"headers": {"5h": {"utilization": 0.5, "sampled_at": NOW - 1_000,
                                "reset": "2027-01-15T10:00:00Z"}}}})
                    })
                    .collect();
                ListInputs {
                    account_snapshot: Some(json!({ "accounts": accounts })),
                    billing: Some(billing(|_| 100)),
                    lifecycles: self.lifecycles_read.then(Default::default),
                    billing_restarted: if self.lifecycles_read {
                        [
                            ("late".to_owned(), Some(LATE)),
                            ("early".to_owned(), Some(EARLY)),
                            ("unknown".to_owned(), None),
                            ("empty".to_owned(), Some(LATE)),
                            ("other".to_owned(), Some(LATE)),
                        ]
                        .into()
                    } else {
                        Default::default()
                    },
                    ..Default::default()
                }
            }
            async fn detail_usage(&self, scope: &BillingScope, _: &mut DetailFacts) {
                self.scopes.lock().unwrap().push(scope.owner_change);
            }
            async fn billing_since_change(
                &self,
                records: &[Value],
                inputs: &ListInputs,
                _: bool,
            ) -> Option<Value> {
                let ids: Vec<String> = records.iter().map(|r| string(r.get("id"))).collect();
                self.asked.lock().unwrap().push(ids.clone());
                let mut out = billing(|_| 7);
                out["accounts"].as_array_mut().unwrap().retain(|r| {
                    let id = string(r.get("vm_id"));
                    ids.contains(&id) && inputs.billing_restarted[&id].is_some()
                });
                self.since_read.then_some(out)
            }
            fn has_lifecycle_tracker(&self) -> bool {
                true
            }
        }

        let all = ["kept", "late", "early", "unknown", "empty"];
        let changed = ["late", "early", "unknown", "empty"];
        let shared = [100, 100, 100, 100, 0];
        for (role, lifecycles_read, since_read, costs, asked) in [
            (PanelRole::Admin, true, true, shared, &[][..]),
            (PanelRole::Super, true, true, shared, &[]),
            (PanelRole::Admin, false, true, shared, &[]),
            (PanelRole::User, true, true, [100, 7, 7, 0, 0], &changed),
            // The database failed: nothing is shown rather than the previous tenant's spend.
            (PanelRole::User, true, false, [100, 0, 0, 0, 0], &changed),
            (PanelRole::User, false, true, [0; 5], &all),
        ] {
            let case = format!("{role:?} {lifecycles_read} {since_read}");
            let fleet = Arc::new(Fleet {
                lifecycles_read,
                since_read: since_read && lifecycles_read,
                asked: Default::default(),
                scopes: Default::default(),
            });
            let svc = Arc::new(SlotsService::new(fleet.clone(), Arc::new(|| NOW)));
            let auth = AuthContext {
                kind: AuthKind::Session,
                role: Some(role.as_str().to_owned()),
                user_id: Some("b".to_owned()),
                ..AuthContext::master()
            };
            let (list, _) = load_list(&svc, role, auth.user_id.clone(), true)
                .await
                .unwrap();
            let expected: Vec<Vec<String>> = if asked.is_empty() {
                vec![]
            } else {
                vec![asked.iter().map(|s| s.to_string()).collect()]
            };
            // One read for all of the tenant's slots, and of nobody else's.
            assert_eq!(*fleet.asked.lock().unwrap(), expected, "{case}");
            for (id, cost) in all.into_iter().zip(costs) {
                fleet.asked.lock().unwrap().clear();
                fleet.scopes.lock().unwrap().clear();
                let (_, detail) = detail_inner(&svc, id.to_owned(), role, &auth, true)
                    .await
                    .unwrap();
                let own = asked.contains(&id);
                assert_eq!(
                    fleet.asked.lock().unwrap().len(),
                    usize::from(own),
                    "{case}"
                );
                let at = match id {
                    _ if !own => None,
                    "late" | "empty" if lifecycles_read => Some(Some(LATE)),
                    "early" if lifecycles_read => Some(Some(EARLY)),
                    _ => Some(None),
                };
                assert_eq!(*fleet.scopes.lock().unwrap(), [at], "{case} {id}");
                let items = list.value["data"]["items"].as_array().unwrap();
                let item = items.iter().find(|v| v["id"] == id).unwrap();
                for vm in [item, &detail["data"]["vm"]] {
                    for k in [
                        "total_cost",
                        "today_cost",
                        "today_requests",
                        "window_5h_cost",
                        "window_7d_cost",
                    ] {
                        assert_eq!(vm[k], json!(cost), "{case} {id} {k}");
                    }
                    let health = if cost == 0 {
                        Value::Null
                    } else {
                        json!([[cost, 0]])
                    };
                    assert_eq!(vm["health_24h"], health, "{case} {id}");
                    let counted = if own { 0 } else { 900 };
                    assert_eq!(vm["requests"], counted, "{case} {id}");
                    // The quota is the account's; its price is only known for a whole window.
                    assert_eq!(vm["utilization_5h"], 0.5, "{case} {id}");
                    let estimate = match (id, cost) {
                        ("late", 7) | (_, 0) => "log_gap",
                        _ => "ok",
                    };
                    assert_eq!(vm["estimate_5h"]["status"], estimate, "{case} {id}");
                }
                let billing = &detail["data"]["billing"];
                assert_eq!(
                    billing["total_cost"].as_i64().unwrap_or(0),
                    cost,
                    "{case} {id}: {billing}"
                );
            }
        }
    }
}
