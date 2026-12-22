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
use crate::auth::AuthContext;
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

    pub fn with_create_runtime(mut self, rt: Arc<dyn super::create::SlotCreateRuntime>) -> Self {
        self.create_runtime = Some(rt);
        self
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

    pub fn with_fleet_runtime(mut self, rt: Arc<dyn super::fleet::SlotFleetRuntime>) -> Self {
        self.fleet_runtime = Some(rt);
        self
    }

    pub fn with_sched_runtime(mut self, rt: Arc<dyn super::sched::SlotSchedRuntime>) -> Self {
        self.sched_runtime = Some(rt);
        self
    }

    pub fn with_patch_runtime(mut self, rt: Arc<dyn super::patch::SlotPatchRuntime>) -> Self {
        self.patch_runtime = Some(rt);
        self
    }

    pub fn with_switch_runtime(
        mut self,
        rt: Arc<dyn vm2_slot::lifecycle::kernel_switch::KernelSwitchRuntime>,
    ) -> Self {
        self.switch_runtime = Some(rt);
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
    if matches!(
        role,
        PanelRole::Admin | PanelRole::Super | PanelRole::GeminiViewer | PanelRole::PoolViewer
    ) {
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
    // Each slot's view is independent: project large lists on a few scoped threads (order kept).
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, 8);
    let mut items: Vec<Value> = if listed.len() >= 64 && workers > 1 {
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
            let raw = inputs.routing.get("pool").and_then(|p| p.get("queue_max"));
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
    let include_archived = matches!(role, PanelRole::Admin | PanelRole::Super)
        && query_param(&meta.search, "include").as_deref() == Some("archived");
    let loaded = load_list(&svc, role, owner_user_id.clone(), bypass).await;
    let (built, status) = match loaded {
        Ok(v) => v,
        Err(_) => return crate::response::internal_error(),
    };
    if include_archived {
        let mut payload = match serde_json::from_slice::<Value>(&built.body) {
            Ok(v) => v,
            Err(_) => return crate::response::internal_error(),
        };
        if let Some(bundle) = state.slot_lifecycle.as_ref() {
            let root = crate::slot_archive::slot_archive_root(&bundle.data_dir);
            let cutoff = (svc.clock)() - crate::slot_archive::RECENT_ARCHIVED_WINDOW_MS;
            let archived: Vec<Value> = crate::slot_archive::list_slot_archive_records(&root, true, 500)
                .into_iter()
                .filter(|a| a.at_ms >= cutoff)
                .map(|a| match &a.record {
                    Ok(rec) => json!({
                        "id": a.slot_id,
                        "name": rec.pointer("/vm/display_name").or_else(|| rec.pointer("/vm/name")).cloned().unwrap_or(Value::Null),
                        "slot_code": rec.pointer("/vm/slot_code").cloned().unwrap_or(Value::Null),
                        "email": rec.pointer("/vm/claude/email").or_else(|| rec.pointer("/vm/codex/email")).cloned().unwrap_or(Value::Null),
                        "status": "archived",
                        "schedulable": false,
                        "lifecycle": {
                            "state": "archived",
                            "since": rec.get("retired_at").cloned().unwrap_or_else(|| json!(crate::jscompat_local::iso_from_ms(a.at_ms))),
                            "reason": rec.pointer("/retire/source").cloned().unwrap_or(Value::Null),
                        }
                    }),
                    Err(err) => {
                        tracing::warn!(
                            slot_id = %a.slot_id,
                            code = err.code,
                            detail = %err.detail,
                            "[slots-list] invalid archived slot record"
                        );
                        json!({
                            "id": a.slot_id,
                            "status": "archived",
                            "invalid": true,
                            "record_error": err.code,
                            "schedulable": false,
                            "lifecycle": {
                                "state": "archived",
                                "since": crate::jscompat_local::iso_from_ms(a.at_ms),
                            }
                        })
                    }
                })
                .collect();
            if let Some(data) = payload.get_mut("data").and_then(Value::as_object_mut) {
                data.insert("archived".into(), Value::Array(archived));
            }
        }
        return json(StatusCode::OK, &payload);
    }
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
                let inputs = data.inputs(&records, bypass).await;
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

/// Admin `/vms` items snapshot (`pool-share.mjs` `readInventory`).
pub async fn load_admin_vms_snapshot(svc: &Arc<SlotsService>) -> Vec<Value> {
    let Ok((built, _)) = load_list(svc, PanelRole::Admin, None, false).await else {
        return Vec::new();
    };
    built
        .value
        .pointer("/data/items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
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
            let (inputs, mut facts) = tokio::join!(
                svc.data.detail_inputs(std::slice::from_ref(r), bypass),
                svc.data.detail_facts(&id, r, bypass)
            );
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
}
