//! Full Gemini control-plane wiring (`GeminiPanel`, `GeminiPlane`, `PgOwners`,
//! `DispatchSchedulerView`, `GeminiPackageTrust`, `GeminiShopSubscription`, `GeminiBilling`,
//! `StateTerminalTickets`, `ServiceProxyView`, `GeminiSlotSync`, `GeminiEnvCatalog`, and all 4
//! Leader-gated background jobs), ported from `vm2d/src/wire/gemini.rs` onto `kin-gateway`'s
//! shared runtime with zero `vm2-gemini` dependency.

use crate::cp_wire::gemini_loopback::{InProcessGeminiLoopback, loopback_target};
use crate::cp_wire::host::HostPlane;
use crate::cp_wire::owner_change::owned_by_another;
use crate::cp_wire::panel::ShopPgUsers;
use crate::cp_wire::slots::{ResyncCallback, SlotPlane};
use async_trait::async_trait;
use gateway_store::GatewayStore;
use scheduler_core::SchedulerEngine;
use scheduler_proto::{
    HealthCredentialReplacedRequest, HealthObserveRequest, LiveNodeSnapshot, NodeKey, UnrestRequest,
};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use vm2_catalog::PolicyStore;
use vm2_catalog::gemini_policy::js as gjs;
use vm2_gemini_admin::PanelError;
use vm2_gemini_admin::collab::{
    BillingStats, EnvCatalog, GeoDetect, ModelProjection, OwnersStore, PanelUsers, PoolMembership,
    ProxyPoolView, SchedulerView, SlotReadBatch, SlotSync, TerminalTickets,
};
use vm2_gemini_admin::gemini_host::error::GeminiError;
use vm2_gemini_admin::gemini_host::host::{DEFAULT_GEMINI_HOST_SOCKET, HostClient};
use vm2_gemini_admin::gemini_host::maintenance::{DEFAULT_MAINTENANCE_SOCKET, MaintenanceClient};
use vm2_gemini_admin::host_api::HostApi;
use vm2_gemini_admin::panel::{GeminiPanel, GeminiPanelDeps, MaintenanceApi};
use vm2_gemini_admin::prefs::{GEMINI_CONFIG_KEY, GEMINI_SLOT_PREFS_KEY, SettingsKv, SlotPrefs};
use vm2_gemini_admin::subscription::{
    GResult, GeminiCragSubscription, PackageAuthority, PackageTrust, gfail,
};
use vm2_gemini_admin::terminal::{PanelTargets, TargetResolver, TerminalBridge};
use vm2_gemini_admin::testchat::PolicyTestChatModels;
use vm2_oauth::lifecycle::{
    CredentialEnded, CredentialLoaded, LifecycleEvent, LifecycleSink as _, TrackerCall,
};

/// Everything the Gemini control plane shares between the panel, the gateway, and background jobs.
pub struct GeminiPlane {
    pub panel: Arc<GeminiPanel>,
    pub host_client: Arc<HostClient>,
    pub host: Arc<dyn HostApi>,
    pub prefs: Arc<SlotPrefs>,
    pub kv: Option<Arc<vm2_hostports::settings::PgSettingsKv>>,
    pub owners_cache: Arc<parking_lot::RwLock<BTreeMap<String, String>>>,
    pub terminal: Arc<TerminalBridge>,
    pub subscription: Option<Arc<GeminiCragSubscription>>,
    pub shop: Option<Arc<vm2_crag::shop::ShopService>>,
    pub proxy_view: Arc<ServiceView>,
    pub loopback: Arc<InProcessGeminiLoopback>,
}

impl GeminiPlane {
    /// Standby → Leader: reload PG-backed Gemini prefs and env owner cache.
    pub async fn reload_stores(&self, store: &vm2_store::Store) {
        if let Some(kv) = &self.kv {
            if let Err(e) = kv.reload().await {
                tracing::warn!(error = %e, "[gemini] settings kv reload failed");
            }
        }
        if let Ok(map) = store.gemini_owners().owner_map().await {
            *self.owners_cache.write() = map;
        }
    }

    /// Before lock release / at shutdown: flush buffered Gemini prefs.
    pub async fn flush_stores(&self) {
        if let Some(kv) = &self.kv {
            kv.flush().await;
        }
    }
}

fn block_on_cp<T: Send>(f: impl std::future::Future<Output = T> + Send) -> Option<T> {
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            Some(tokio::task::block_in_place(|| h.block_on(f)))
        }
        _ => None,
    }
}

// ----------------------------------------------------------------------------- proxy pool view

/// Proxy pool view for the Gemini panel over the shared `ProxyService`.
pub struct ServiceProxyView {
    pub svc: Arc<vm2_panel::handlers::proxies::ProxyService>,
    /// The view over the last pool copy: while the rows are unchanged
    /// ([`vm2_panel::handlers::proxies::ProxyService::pool_copy`] answered the same copy), the
    /// next load reuses its public views instead of building them again.
    last_copy: parking_lot::Mutex<Option<Arc<PoolCopy>>>,
}

impl ServiceProxyView {
    pub fn new(svc: Arc<vm2_panel::handlers::proxies::ProxyService>) -> Self {
        Self {
            svc,
            last_copy: parking_lot::Mutex::new(None),
        }
    }
}

/// One inventory request's copy of the proxy pool (`createInventoryProxyLookup`): the raw rows and
/// config are cloned under ONE pool lock; every public view, owner list and credential lookup is
/// then answered from memory. The public views are built lazily, once per owner, off the lock.
pub struct PoolCopy {
    src: Arc<vm2_panel::handlers::proxies::PoolRowsCopy>,
    by_id: HashMap<String, usize>,
    public: OnceLock<Vec<Value>>,
}

impl PoolCopy {
    fn new(src: Arc<vm2_panel::handlers::proxies::PoolRowsCopy>) -> Self {
        let mut by_id = HashMap::with_capacity(src.rows.len());
        for (i, r) in src.rows.iter().enumerate() {
            let id = r
                .get("id")
                .map(vm2_slot::jscompat_local::json::JsValue::to_js_string)
                .unwrap_or_default();
            by_id.entry(id).or_insert(i);
        }
        Self {
            src,
            by_id,
            public: OnceLock::new(),
        }
    }

    fn row(&self, id: &str) -> Option<&vm2_slot::jscompat_local::json::JsObject> {
        self.by_id.get(id).map(|&i| &self.src.rows[i])
    }

    fn public_rows(&self) -> &[Value] {
        self.public.get_or_init(|| {
            let facts = vm2_panel::handlers::proxy_view::SlotFacts {
                vms: &[],
                nodes: &[],
            };
            self.src
                .rows
                .iter()
                .map(|r| {
                    vm2_panel::handlers::proxy_view::public_proxy(r, &self.src.config, &facts, None)
                })
                .collect()
        })
    }
}

impl ProxyPoolView for PoolCopy {
    fn proxies(&self, owner: Option<&str>) -> Vec<Value> {
        let target = owner.map(str::to_owned);
        self.public_rows()
            .iter()
            .filter(|p| owner_of_row(p) == target)
            .cloned()
            .collect()
    }

    fn with_auth(&self, id: &str) -> Option<Value> {
        let row = self.row(id)?;
        Some(to_serde_obj(&vm2_slot::exit_control::with_auth(row)))
    }

    fn bind_limit_gemini(&self) -> Option<f64> {
        Some(vm2_slot::proxy_pool::bind_limit_of(&self.src.config))
    }

    fn degraded_pool_ids(&self) -> Option<Vec<String>> {
        Some(vm2_slot::proxy_pool::degraded_pool_ids_of(&self.src.config))
    }

    fn label_of(&self, id: &str) -> Option<Option<String>> {
        Some(self.row(id).and_then(|r| {
            r.get("label")
                .filter(|v| v.truthy())
                .map(vm2_slot::jscompat_local::json::JsValue::to_js_string)
        }))
    }
}

pub type ServiceView = ServiceProxyView;

fn to_serde_obj(o: &vm2_slot::jscompat_local::json::JsObject) -> Value {
    vm2_slot::json_bridge::to_serde(&vm2_slot::jscompat_local::json::JsValue::Object(o.clone()))
}

fn to_js_obj(v: &Value) -> Option<vm2_slot::jscompat_local::json::JsObject> {
    match vm2_slot::json_bridge::from_serde(v) {
        vm2_slot::jscompat_local::json::JsValue::Object(o) => Some(o),
        _ => None,
    }
}

fn proxy_spec_obj(v: &Value) -> Option<vm2_slot::jscompat_local::json::JsObject> {
    let mut o = to_js_obj(v)?;
    if !o.get("scheme").is_some_and(|s| s.truthy())
        && let Some(kind) = o.get("kind").filter(|k| k.truthy()).cloned()
    {
        o.set("scheme", kind);
    }
    Some(o)
}

fn run_cp<T: Send>(f: impl std::future::Future<Output = T> + Send) -> Option<T> {
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            Some(tokio::task::block_in_place(|| h.block_on(f)))
        }
        _ => std::thread::scope(|sc| {
            sc.spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .ok()
                    .map(|rt| rt.block_on(f))
            })
            .join()
            .ok()
            .flatten()
        }),
    }
}

fn owner_of_row(p: &Value) -> Option<String> {
    p.get("owner_user_id")
        .filter(|v| gjs::truthy(v))
        .map(gjs::to_js_string)
        .map(|s| gjs::trim(&s).to_owned())
        .filter(|s| !s.is_empty())
}

const PROXY_VIEW_WAIT: Duration = Duration::from_secs(5);

type ExitCtlGuard<'a> = tokio::sync::MutexGuard<
    'a,
    vm2_slot::exit_control::ExitController<vm2_panel::handlers::proxies::SharedSlots>,
>;

pub(crate) fn exit_ctl(
    svc: &vm2_panel::handlers::proxies::ProxyService,
) -> Option<ExitCtlGuard<'_>> {
    if let Ok(g) = svc.ctl.try_lock() {
        return Some(g);
    }
    wait_for_controller(svc.ctl.lock())
}

fn wait_for_controller<T>(lock: impl std::future::Future<Output = T>) -> Option<T> {
    let h = tokio::runtime::Handle::try_current().ok()?;
    if h.runtime_flavor() != tokio::runtime::RuntimeFlavor::MultiThread {
        return None;
    }
    tokio::task::block_in_place(|| {
        h.block_on(async { tokio::time::timeout(PROXY_VIEW_WAIT, lock).await.ok() })
    })
}

impl ServiceProxyView {
    fn ctl(&self) -> Option<ExitCtlGuard<'_>> {
        exit_ctl(&self.svc)
    }

    fn write(&self) -> Option<vm2_panel::handlers::proxies::PoolWrite<'_>> {
        self.svc
            .try_write_pool()
            .or_else(|| wait_for_controller(self.svc.write_pool()))
    }

    fn persist_if_changed(&self, ctl: &vm2_panel::handlers::proxies::PoolWrite<'_>) {
        if ctl.rows_changed() {
            let rows = ctl.pool.rows();
            let config = &ctl.pool.config;
            if let Some(Err(e)) = run_cp(self.svc.persistence.save(rows, config)) {
                tracing::warn!(error = %e, "[gemini] proxy pool save failed");
            }
        }
    }
}

impl ProxyPoolView for ServiceProxyView {
    fn proxy_row(&self, owner: Option<&str>, id: &str) -> Option<Value> {
        let ctl = self.ctl()?;
        let row = ctl.pool.pool.row(id)?;
        let public = vm2_panel::handlers::proxy_view::public_proxy(
            row,
            &ctl.pool.config,
            &vm2_panel::handlers::proxy_view::SlotFacts {
                vms: &[],
                nodes: &[],
            },
            None,
        );
        (owner_of_row(&public).as_deref() == owner).then_some(public)
    }

    fn proxies(&self, owner: Option<&str>) -> Vec<Value> {
        let Some(ctl) = self.ctl() else {
            return Vec::new();
        };
        let config = ctl.pool.config.clone();
        let facts = vm2_panel::handlers::proxy_view::SlotFacts {
            vms: &[],
            nodes: &[],
        };
        let target = owner.map(str::to_owned);
        ctl.pool
            .rows()
            .iter()
            .map(|r| vm2_panel::handlers::proxy_view::public_proxy(r, &config, &facts, None))
            .filter(|p| owner_of_row(p) == target)
            .collect()
    }

    fn with_auth(&self, id: &str) -> Option<Value> {
        let ctl = self.ctl()?;
        let row = ctl.pool.pool.row(id)?;
        Some(to_serde_obj(&vm2_slot::exit_control::with_auth(row)))
    }

    fn bind_limit_gemini(&self) -> Option<f64> {
        Some(vm2_slot::proxy_pool::bind_limit_of(
            &self.ctl()?.pool.config,
        ))
    }

    fn degraded_pool_ids(&self) -> Option<Vec<String>> {
        let ctl = self.ctl()?;
        Some(vm2_slot::proxy_pool::degraded_pool_ids_of(&ctl.pool.config))
    }

    fn snapshot(
        &self,
        wait: Duration,
    ) -> futures_util::future::BoxFuture<'_, Option<Arc<dyn ProxyPoolView>>> {
        Box::pin(async move {
            // One bounded pool read for the whole load (no `block_in_place`, no per-environment
            // lock); a busy pool answers the previous copy. Every view is built off the lock.
            let src = self.svc.pool_copy(wait).await;
            let mut last = self.last_copy.lock();
            if let Some(cur) = last.as_ref().filter(|c| Arc::ptr_eq(&c.src, &src)) {
                return Some(cur.clone() as Arc<dyn ProxyPoolView>);
            }
            let copy = Arc::new(PoolCopy::new(src));
            *last = Some(copy.clone());
            Some(copy as Arc<dyn ProxyPoolView>)
        })
    }

    fn label_of(&self, id: &str) -> Option<Option<String>> {
        let ctl = self.ctl()?;
        let label = ctl.pool.pool.row(id).and_then(|r| {
            r.get("label")
                .filter(|v| v.truthy())
                .map(vm2_slot::jscompat_local::json::JsValue::to_js_string)
        });
        Some(label)
    }

    fn find_socks(&self, spec: &Value) -> Option<Value> {
        let spec_obj = proxy_spec_obj(spec)?;
        let key = vm2_slot::proxy_pool::parse_socks5_fields(&spec_obj)?.key();
        let ctl = self.ctl()?;
        let config = ctl.pool.config.clone();
        let facts = vm2_panel::handlers::proxy_view::SlotFacts {
            vms: &[],
            nodes: &[],
        };
        let row = ctl
            .pool
            .rows()
            .iter()
            .find(|r| vm2_slot::proxy_pool::row_dedup_key(r) == key)?;
        Some(vm2_panel::handlers::proxy_view::public_proxy(
            row, &config, &facts, None,
        ))
    }

    fn ensure_socks(
        &self,
        spec: &Value,
        owner: Option<&str>,
        label: Option<&str>,
    ) -> Option<Value> {
        let Some(spec_obj) = proxy_spec_obj(spec) else {
            return Some(json!({ "ok": false, "error": "invalid_proxy" }));
        };
        let mut ctl = self.write()?;
        let owner_v = owner.map(vm2_slot::jscompat_local::json::JsValue::from);
        let out = match ctl.pool.ensure_socks(&spec_obj, owner_v.as_ref(), label) {
            Ok((created, row)) => {
                self.persist_if_changed(&ctl);
                let mut proxy = vm2_slot::exit_control::with_auth(&row);
                if let Some(bound) = row.get("bound_vm_ids").cloned() {
                    proxy.set("bound_vm_ids", bound);
                }
                json!({
                    "ok": true,
                    "created": created,
                    "proxy": to_serde_obj(&proxy),
                })
            }
            Err(e) => json!({
                "ok": false,
                "error": e.code_str(),
            }),
        };
        Some(out)
    }

    fn update(&self, id: &str, patch: &Value) -> bool {
        let Some(patch_obj) = to_js_obj(patch) else {
            return false;
        };
        let Some(mut ctl) = self.write() else {
            return false;
        };
        if ctl.pool.update(id, &patch_obj).is_err() {
            return false;
        }
        self.persist_if_changed(&ctl);
        true
    }

    fn remove(&self, id: &str) {
        let Some(mut ctl) = self.write() else {
            return;
        };
        if ctl.pool.remove(id).is_ok() {
            self.persist_if_changed(&ctl);
        }
    }
}

// ----------------------------------------------------------------------------- env owners

/// `gemini_environment_owners` with a synchronous read cache; writes persist to PG and publish
/// cache invalidation to both `vm2_store` and `GatewayStore`.
pub struct PgOwners {
    pub store: vm2_store::Store,
    pub gateway_store: Arc<GatewayStore>,
    pub cache: Arc<parking_lot::RwLock<BTreeMap<String, String>>>,
    pub changes: Arc<crate::cp_wire::owner_change::OwnerChanges>,
}

impl OwnersStore for PgOwners {
    fn get_owner(&self, env_id: &str) -> Option<String> {
        self.cache.read().get(env_id).cloned()
    }

    fn set_owner(&self, env_id: &str, owner: Option<&str>) {
        {
            let mut c = self.cache.write();
            match owner.map(str::trim).filter(|s| !s.is_empty()) {
                Some(o) => {
                    c.insert(env_id.to_owned(), o.to_owned());
                }
                None => {
                    c.remove(env_id);
                }
            }
        }
        let (store, id, o) = (
            self.store.clone(),
            env_id.to_owned(),
            owner.map(str::to_owned),
        );
        tokio::spawn(async move {
            match store.gemini_owners().set_owner(&id, o.as_deref()).await {
                // The hub is bridged to the data-plane cache: the `gemini_environment_owners`
                // routing (owners + scheduler revision) reaches it and peers.
                Ok(c) => {
                    let _ = c.publish(store.cache().as_ref());
                }
                Err(e) => tracing::warn!(error = %e, "[gemini] owner write failed"),
            }
        });
    }

    fn remove(&self, env_id: &str) {
        self.cache.write().remove(env_id);
        let (store, id) = (self.store.clone(), env_id.to_owned());
        tokio::spawn(async move {
            if let Ok(c) = store.gemini_owners().remove(&id).await {
                let _ = c.publish(store.cache().as_ref());
            }
        });
    }

    fn change_owner(&self, env_id: &str, owner: Option<&str>) {
        let prev = self.get_owner(env_id);
        self.set_owner(env_id, owner);
        let next = self.get_owner(env_id);
        if prev != next {
            self.changes.apply(&vm2_oauth::lifecycle::OwnerChanged {
                slot_id: canonical_gemini_slot_id(env_id),
                provider: "gemini".into(),
                prev,
                next,
                actor: "admin".into(),
            });
        }
    }
}

// ----------------------------------------------------------------------------- scheduler view

/// Embedded `SchedulerEngine` + topology resync view for the Gemini control plane.
pub struct DispatchSchedulerView {
    pub engine: Arc<SchedulerEngine>,
    pub on_resync: ResyncCallback,
    pub routing: Arc<dyn Fn() -> Value + Send + Sync>,
}

/// `environmentRestriction(envId, now)` over the live `SchedulerEngine` node snapshot.
pub fn environment_restriction_of(node: Option<&LiveNodeSnapshot>, now: u64) -> Value {
    let Some(n) = node else {
        return json!({
            "restriction": null,
            "circuit": null,
            "liveUnschedulable": null,
            "modelCooldowns": [],
            "liveNode": null
        });
    };
    let until = n.node_cooldown_until_ms;
    let left = if n.cooldown_left_ms > 0 {
        n.cooldown_left_ms
    } else {
        until.saturating_sub(now)
    };
    let in_cooldown = left > 0 || until > now;
    let model_cooldowns: Vec<Value> = n
        .model_cooldowns
        .iter()
        .filter(|m| m.cooldown_until_ms > now || m.cooldown_left_ms > 0)
        .map(|m| serde_json::to_value(m).unwrap_or(Value::Null))
        .collect();
    fn s<T: AsRef<str>>(v: &Option<T>) -> Option<String> {
        v.as_ref()
            .map(|x| x.as_ref().to_owned())
            .filter(|x| !x.is_empty())
    }
    let live = json!({
        "node_key": n.node_key.to_string(),
        "main_pool": n.main_pool.map(|m| serde_json::to_value(m).unwrap_or(Value::Null)),
        "availability_state": serde_json::to_value(n.availability_state).unwrap_or(Value::Null),
        "restricted": n.restricted,
        "restrict_reasons": serde_json::to_value(&n.restrict_reasons).unwrap_or(json!([])),
        "unavailable_reasons": serde_json::to_value(&n.unavailable_reasons).unwrap_or(json!([])),
        "restriction_until_ms": n.restriction_until_ms.filter(|v| *v > 0),
        "effective_sub_weight": Some(n.effective_sub_weight).filter(|v| *v > 0),
        "schedulable": n.schedulable && !n.permanent_unschedulable,
        "permanent_unschedulable": n.permanent_unschedulable,
        "permanent_reason": s(&n.permanent_reason),
        "unschedulable_reason": s(&n.permanent_reason).or_else(|| s(&n.unschedulable_reason)),
        "in_cooldown": in_cooldown,
        "cooldown_until_ms": if until > now { until } else if left > 0 { now + left } else { 0 },
        "cooldown_left_ms": left,
        "cooldown_reason": s(&n.node_cooldown_reason),
        "model_cooldowns": model_cooldowns.clone(),
        "consecutive_failures": n.consecutive_failures,
        "probe_in_flight": n.probe_in_flight,
        "in_flight": n.in_flight,
        "max_concurrency": n.max_concurrency,
        "effective_max_concurrency": n.effective_max_concurrency,
        "sticky_overflow": n.sticky_overflow,
        "sticky_overflow_usable": n.sticky_overflow_usable,
        "sticky_overflow_limit": n.sticky_overflow_limit,
        "active_sessions": n.active_sessions,
        "max_sessions": n.max_sessions,
        "session_queue_depth": n.session_queue_depth,
        "recent_rpm": n.recent_rpm,
        "weight_tier": n.weight_tier,
        "quota_reset_7d_at_ms": n.quota_reset_7d_at_ms.filter(|v| *v > 0),
        "sessions": serde_json::to_value(&n.sessions).unwrap_or(json!([])),
        "health_verdict": n.health_verdict.clone(),
        "health_mode": n.health_mode.map(|m| serde_json::to_value(m).unwrap_or(Value::Null)),
        "source": "rust-live",
    });
    let health = &live["health_verdict"]["gemini"];
    let restriction = (health["status"] == "restricted").then(|| {
        json!({
            "reason":health["reason"],"until":health["next_probe_at_ms"],"text":health["reason"]
        })
    });
    json!({"restriction":restriction,"circuit":null,"modelCooldowns":model_cooldowns,"liveNode":live})
}

#[async_trait]
impl SchedulerView for DispatchSchedulerView {
    fn invalidate_catalog_cache(&self) {
        (self.on_resync)("gemini_catalog_invalidate");
    }

    fn inflight_of(&self, env_id: &str) -> Option<Value> {
        Some(Value::from(
            self.engine.node_inflight(&format!("gemini_env:{env_id}")),
        ))
    }

    fn environment_restriction(&self, env_id: &str) -> Value {
        if env_id.is_empty() {
            return json!({
                "restriction": null,
                "circuit": null,
                "liveUnschedulable": null,
                "modelCooldowns": [],
                "liveNode": null
            });
        }
        let key = format!("gemini_env:{env_id}");
        let snap = self.engine.live_snapshot();
        let now = vm2_jscompat::time::now_millis().max(0.0) as u64;
        environment_restriction_of(snap.nodes.iter().find(|n| n.node_key.as_str() == key), now)
    }

    fn environment_restrictions(&self, env_ids: &[String]) -> HashMap<String, Value> {
        // One live snapshot per inventory request (`indexLiveNodesByKey`), not one per row.
        let snap = self.engine.live_snapshot();
        let now = vm2_jscompat::time::now_millis().max(0.0) as u64;
        let by_key: HashMap<&str, &LiveNodeSnapshot> = snap
            .nodes
            .iter()
            .map(|n| (n.node_key.as_str(), n))
            .collect();
        env_ids
            .iter()
            .map(|id| {
                let v = if id.is_empty() {
                    environment_restriction_of(None, now)
                } else {
                    environment_restriction_of(
                        by_key.get(format!("gemini_env:{id}").as_str()).copied(),
                        now,
                    )
                };
                (id.clone(), v)
            })
            .collect()
    }

    async fn credential_replaced(&self, env_id: &str) {
        self.engine
            .credential_replaced(HealthCredentialReplacedRequest {
                node_key: NodeKey::from(format!("gemini_env:{env_id}")),
                ..Default::default()
            });
    }

    fn recheck_model(&self, id: &str) -> Option<String> {
        self.engine
            .gemini_recheck_model(&format!("gemini_env:{id}"))
            .map(|m| m.to_string())
    }

    fn quota_group(&self, model: &str) -> Option<String> {
        gateway_upstream::gemini_test_group(model)
    }

    fn model_test_started(&self, id: &str, model: &str) {
        self.engine.begin_gemini_model_test(
            &format!("gemini_env:{id}"),
            model,
            self.quota_group(model).as_deref(),
        );
    }

    fn model_result(&self, id: &str, model: &str, result: &Value) {
        let status = result["http_status"]
            .as_u64()
            .and_then(|v| u16::try_from(v).ok());
        let group = if status == Some(200) {
            self.quota_group(model)
        } else {
            result["group"].as_str().map(str::to_owned)
        };
        let retry = result["retry_at_ms"].as_u64().or_else(|| {
            result["retry_after_sec"].as_u64().map(|sec| {
                self.engine
                    .now_ms()
                    .saturating_add(sec.saturating_mul(1000))
            })
        });
        let url = result.get("action_url");
        self.engine.observe_health(HealthObserveRequest {
            node_key: format!("gemini_env:{id}").into(),
            source: if model.is_empty() {
                "refresh"
            } else {
                "model_test"
            }
            .into(),
            raw_json: Some(serde_json::json!({
                "model": model,
                "credential_generation": result["credential_generation"],
            })),
            http_status: status,
            error_code: result["error_code"]
                .as_str()
                .or_else(|| result["code"].as_str())
                .map(Into::into),
            upstream_reason: result["upstream_reason"].as_str().map(Into::into),
            retry_at_ms: retry,
            message: result["message"]
                .as_str()
                .filter(|_| status.is_none())
                .map(str::to_owned),
            validation_url: vm2_gemini_admin::prefs::safe_google_validation_url(
                result.get("validation_url").or(url),
            ),
            appeal_url: vm2_gemini_admin::prefs::safe_google_appeal_url(
                result.get("appeal_url").or(url),
            ),
            html_or_edge_403: result["html_or_edge_403"] == true,
            quota_scope_kind: group.as_ref().map(|_| "quota_group".into()),
            quota_scope_id: group.map(Into::into),
            ..Default::default()
        });
    }

    async fn sync_config_now(&self, reason: &str) {
        (self.on_resync)(reason);
    }

    fn reset_priority(&self) -> bool {
        let r = (self.routing)();
        vm2_core::routing::vendors::scheduler(&r, "google")
            .and_then(|s| s.get("reset_priority"))
            .or_else(|| r.pointer("/pool/reset_priority"))
            != Some(&Value::Bool(false))
    }
}

// ----------------------------------------------------------------------------- slot_sync / catalog / collab

/// `SlotSync` bridging Gemini environments to PG `slot_identities`, `credential_lifecycles`,
/// and the process's `LifecycleTracker`.
pub struct GeminiSlotSync {
    pub store: vm2_store::Store,
    pub engine: Arc<SchedulerEngine>,
    pub tracker: Arc<vm2_oauth::lifecycle::LifecycleTracker>,
    pub owners: Arc<parking_lot::RwLock<BTreeMap<String, String>>>,
}

fn canonical_gemini_slot_id(env_id: &str) -> String {
    let trimmed = env_id.trim();
    if trimmed.starts_with("gemini:") {
        trimmed.to_owned()
    } else {
        format!("gemini:{trimmed}")
    }
}

fn owner_of<'a>(owners: &'a BTreeMap<String, String>, env_id: &str) -> Option<&'a str> {
    let id = env_id.trim();
    owners
        .get(id.strip_prefix("gemini:").unwrap_or(id))
        .map(String::as_str)
}

fn opt_non_empty_str(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

impl GeminiSlotSync {
    fn format_gemini_slot_code(seq: i64) -> String {
        vm2_slot::slot_code::format_slot_code("gemini", seq as f64)
            .unwrap_or_else(|| format!("G{seq:03}"))
    }

    async fn ensure_gemini_slot_identity(
        store: &vm2_store::Store,
        raw_id: &str,
        email: Option<&str>,
        display_name: Option<&str>,
        created_at: Option<&str>,
    ) -> bool {
        let slot_id = canonical_gemini_slot_id(raw_id);
        let raw = raw_id
            .trim()
            .strip_prefix("gemini:")
            .unwrap_or(raw_id.trim());
        let repo = store.slot_identities();
        let entry = vm2_store::repos::slot_identities::NewSlotIdentity {
            slot_id: slot_id.clone(),
            raw_id: raw.to_owned(),
            email: email.map(str::to_owned),
            display_name: display_name.map(str::to_owned),
            created_at: created_at.map(str::to_owned),
        };
        match repo
            .ensure_missing_for_provider("gemini", &[entry], Self::format_gemini_slot_code)
            .await
        {
            Ok(c) => {
                let inserted = *c.value();
                let _ = c.publish(store.cache().as_ref());
                if inserted > 0 {
                    return true;
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, slot_id = %slot_id, "[gemini] slot identity insert failed");
                return false;
            }
        }
        if email.is_some() || display_name.is_some() {
            let mut patch = Map::new();
            if let Some(e) = email {
                patch.insert("email".into(), json!(e));
            }
            if let Some(d) = display_name {
                patch.insert("display_name".into(), json!(d));
            }
            if let Ok(c) = repo.update_metadata(&slot_id, &patch).await {
                let _ = c.publish(store.cache().as_ref());
            }
        }
        false
    }
}

/// What one inventory row would write to `slot_identities`.
struct EnsureRow {
    raw_id: String,
    email: Option<String>,
    display: Option<String>,
    created: Option<String>,
}

impl GeminiSlotSync {
    /// `syncEnvsForRead` over a whole list: one read of the existing identities, serialized
    /// transaction insert only for truly missing slots (returning exact inserted count), and one
    /// diff-only metadata update (zero writes when nothing changed).
    async fn sync_rows(store: &vm2_store::Store, rows: Vec<EnsureRow>) -> (usize, u64) {
        let repo = store.slot_identities();
        let ids: Vec<String> = rows
            .iter()
            .map(|r| canonical_gemini_slot_id(&r.raw_id))
            .collect();
        let existing = match repo.list_by_ids(&ids).await {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!(error = %e, "[gemini] slot identity batch read failed");
                return (0, 0);
            }
        };
        let mut updates = Vec::new();
        let mut missing = Vec::new();
        for (row, slot_id) in rows.into_iter().zip(ids) {
            match existing.get(&slot_id).filter(|i| i.slot_id == slot_id) {
                Some(cur) => {
                    let differs = |want: &Option<String>, have: &Option<String>| {
                        want.as_ref()
                            .is_some_and(|w| have.as_deref() != Some(w.trim()))
                    };
                    if differs(&row.email, &cur.email) || differs(&row.display, &cur.display_name) {
                        updates.push((slot_id, row.email, row.display));
                    }
                }
                None => {
                    let raw = row
                        .raw_id
                        .trim()
                        .strip_prefix("gemini:")
                        .unwrap_or(row.raw_id.trim())
                        .to_owned();
                    missing.push(vm2_store::repos::slot_identities::NewSlotIdentity {
                        slot_id,
                        raw_id: raw,
                        email: row.email,
                        display_name: row.display,
                        created_at: row.created,
                    });
                }
            }
        }
        let inserted = if missing.is_empty() {
            0
        } else {
            match repo
                .ensure_missing_for_provider("gemini", &missing, Self::format_gemini_slot_code)
                .await
            {
                Ok(c) => {
                    let n = *c.value();
                    let _ = c.publish(store.cache().as_ref());
                    n
                }
                Err(e) => {
                    tracing::warn!(error = %e, "[gemini] slot identity batch insert failed");
                    0
                }
            }
        };
        let updated = match repo.sync_metadata_many(&updates).await {
            Ok(c) => {
                let n = *c.value();
                let _ = c.publish(store.cache().as_ref());
                n
            }
            Err(e) => {
                tracing::warn!(error = %e, "[gemini] slot identity metadata sync failed");
                0
            }
        };
        (inserted, updated)
    }
}

impl SlotSync for GeminiSlotSync {
    fn manual_enabled<'a>(&'a self, env_id: &'a str) -> futures_util::future::BoxFuture<'a, ()> {
        Box::pin(async move {
            match self
                .store
                .remediation()
                .finish_manual_enable("gemini_env", env_id, None)
                .await
            {
                Ok(c) => {
                    if c.publish(self.store.cache().as_ref()) {
                        self.engine.unrest(UnrestRequest {
                            node_key: NodeKey::from(format!("gemini_env:{env_id}")),
                            clear_ban: true,
                            ..Default::default()
                        });
                    }
                }
                Err(e) => {
                    tracing::warn!(env_id, error = %e, "manual enable was not recorded")
                }
            }
        })
    }

    fn sync_for_read(&self, envs: &[Value], _full_list: bool) -> bool {
        let store = self.store.clone();
        let mut to_ensure: Vec<EnsureRow> = Vec::new();
        for env in envs {
            let Some(id) = opt_non_empty_str(env.get("id")) else {
                continue;
            };
            let email = opt_non_empty_str(env.pointer("/account/email"))
                .or_else(|| opt_non_empty_str(env.get("email")));
            let display =
                opt_non_empty_str(env.get("label")).or_else(|| opt_non_empty_str(env.get("name")));
            let created = opt_non_empty_str(env.get("created_at"));
            to_ensure.push(EnsureRow {
                raw_id: id,
                email,
                display,
                created,
            });
        }
        if to_ensure.is_empty() {
            return false;
        }
        tokio::spawn(async move {
            Self::sync_rows(&store, to_ensure).await;
        });
        false
    }

    fn read_batch<'a>(
        &'a self,
        env_ids: &'a [String],
    ) -> futures_util::future::BoxFuture<'a, Option<SlotReadBatch>> {
        Box::pin(async move {
            let canonical: Vec<String> = env_ids
                .iter()
                .map(|id| canonical_gemini_slot_id(id))
                .collect();
            let (ident_repo, lifecycle_repo) = (
                self.store.slot_identities(),
                self.store.credential_lifecycles(),
            );
            let (idents, lifecycles, changes) = tokio::join!(
                ident_repo.list_by_ids(&canonical),
                lifecycle_repo.list_active_by_slots(&canonical),
                lifecycle_repo.owner_changes_by_slot(&canonical),
            );
            let (idents, lifecycles, changes) = match (idents, lifecycles, changes) {
                (Ok(i), Ok(l), Ok(c)) => (i, l, c),
                (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => {
                    tracing::warn!(error = %e, "[gemini] slot batch read failed");
                    return None;
                }
            };
            let mut batch = SlotReadBatch {
                identities: HashMap::new(),
                lifecycles: HashMap::new(),
                billing_restarted: Default::default(),
                format_lifecycle: |row, now| {
                    vm2_panel::handlers::slots::lifecycle_view::format_lifecycle_summary(
                        row, now as f64,
                    )
                },
                queries: 3,
            };
            let owners = self.owners.read().clone();
            for (id, slot_id) in env_ids.iter().zip(&canonical) {
                // Exact `slot_id` match, as the per-row `get` was (the batch also keys raw ids).
                if let Some(v) = idents
                    .get(slot_id)
                    .filter(|r| r.slot_id == *slot_id)
                    .and_then(|r| serde_json::to_value(r).ok())
                {
                    batch.identities.insert(id.clone(), v);
                }
                let row = lifecycles.get(slot_id);
                let foreign = row.is_some_and(|r| {
                    owned_by_another(r.owner_user_id.as_deref(), owner_of(&owners, id))
                });
                if foreign || changes.contains_key(slot_id) {
                    batch.billing_restarted.insert(id.clone());
                }
                if let Some(v) = row
                    .filter(|_| !foreign)
                    .and_then(|r| serde_json::to_value(r).ok())
                {
                    batch.lifecycles.insert(id.clone(), v);
                }
            }
            Some(batch)
        })
    }

    fn slot_identity(&self, env_id: &str) -> Option<Value> {
        let canonical = canonical_gemini_slot_id(env_id);
        let store = self.store.clone();
        block_on_cp(async move {
            let row = store.slot_identities().get(&canonical).await.ok()??;
            serde_json::to_value(row).ok()
        })
        .flatten()
    }

    fn has_lifecycle(&self) -> bool {
        true
    }

    fn lifecycle_summary(&self, env_id: &str) -> Option<Value> {
        let canonical = canonical_gemini_slot_id(env_id);
        let store = self.store.clone();
        let owner = owner_of(&self.owners.read(), env_id).map(str::to_owned);
        let now = vm2_jscompat::time::now_millis();
        block_on_cp(async move {
            let row = store
                .credential_lifecycles()
                .get_active_by_slot(&canonical)
                .await
                .ok()??;
            if owned_by_another(row.owner_user_id.as_deref(), owner.as_deref()) {
                return None;
            }
            let raw = serde_json::to_value(row).ok()?;
            vm2_panel::handlers::slots::lifecycle_view::format_lifecycle_summary(&raw, now)
        })
        .flatten()
    }

    fn billing_restarted(&self, env_id: &str) -> bool {
        let slot = [canonical_gemini_slot_id(env_id)];
        let store = self.store.clone();
        let owner = owner_of(&self.owners.read(), env_id).map(str::to_owned);
        block_on_cp(async move {
            let repo = store.credential_lifecycles();
            // An unanswered question must not show another tenant's spend.
            let (Ok(changes), Ok(row)) = tokio::join!(
                repo.owner_changes_by_slot(&slot),
                repo.get_active_by_slot(&slot[0]),
            ) else {
                return true;
            };
            !changes.is_empty()
                || row
                    .is_some_and(|r| owned_by_another(r.owner_user_id.as_deref(), owner.as_deref()))
        })
        .unwrap_or(false)
    }

    fn lifecycle_event(&self, event: Value) {
        let fn_name = event.get("fn").and_then(Value::as_str).unwrap_or("");
        if fn_name == "migrateGeminiSlot" {
            let from_raw = opt_non_empty_str(event.get("fromEnvId"))
                .or_else(|| opt_non_empty_str(event.get("fromSlotId")));
            let to_raw = opt_non_empty_str(event.get("toEnvId"))
                .or_else(|| opt_non_empty_str(event.get("toSlotId")));
            if let (Some(from_id), Some(to_id)) = (from_raw, to_raw) {
                let from = canonical_gemini_slot_id(&from_id);
                let to = canonical_gemini_slot_id(&to_id);
                let raw_to = to_id
                    .trim()
                    .strip_prefix("gemini:")
                    .unwrap_or(to_id.trim())
                    .to_owned();
                let store = self.store.clone();
                tokio::spawn(async move {
                    let _ = store
                        .slot_identities()
                        .retarget_slot_id(&from, &to, Some(&raw_to), None)
                        .await;
                    let _ = store
                        .credential_lifecycles()
                        .retarget_slot_id(&from, &to, None, None)
                        .await;
                });
            }
            return;
        }
        let raw_slot = opt_non_empty_str(event.get("slotId"))
            .or_else(|| opt_non_empty_str(event.get("slot_id")))
            .or_else(|| opt_non_empty_str(event.get("envId")))
            .unwrap_or_default();
        if raw_slot.is_empty() {
            return;
        }
        let slot_id = canonical_gemini_slot_id(&raw_slot);
        match fn_name {
            "onCredentialRefresh" => {
                let ok = event.get("ok") != Some(&Value::Bool(false));
                self.tracker.call(TrackerCall::CredentialRefresh {
                    slot_id,
                    provider: "gemini".into(),
                    ok,
                });
            }
            "onCredentialEnded" => {
                self.tracker
                    .call(TrackerCall::CredentialEnded(CredentialEnded {
                        slot_id,
                        provider: "gemini".into(),
                        status: opt_non_empty_str(event.get("status"))
                            .unwrap_or_else(|| "ended".into()),
                        reason: opt_non_empty_str(event.get("reason"))
                            .unwrap_or_else(|| "removed".into()),
                        end_detail: opt_non_empty_str(event.get("endDetail"))
                            .or_else(|| opt_non_empty_str(event.get("detail"))),
                        actor: opt_non_empty_str(event.get("actor"))
                            .unwrap_or_else(|| "system".into()),
                    }));
            }
            "recordEvent" => {
                self.tracker.call(TrackerCall::RecordEvent(LifecycleEvent {
                    slot_id,
                    provider: "gemini".into(),
                    slot_code: event.get("slotCode").cloned().filter(|v| !v.is_null()),
                    email: event.get("email").cloned().filter(|v| !v.is_null()),
                    owner_user_id: event.get("ownerUserId").cloned().filter(|v| !v.is_null()),
                    event_type: opt_non_empty_str(event.get("eventType"))
                        .unwrap_or_else(|| "event".into()),
                    reason: opt_non_empty_str(event.get("reason")),
                    detail: opt_non_empty_str(event.get("detail")),
                    actor: opt_non_empty_str(event.get("actor")).unwrap_or_else(|| "system".into()),
                    meta: event.get("meta").cloned().unwrap_or_else(|| json!({})),
                    idempotency_key: opt_non_empty_str(event.get("idempotencyKey"))
                        .unwrap_or_default(),
                }));
            }
            "syncSlotMetadata" => {
                let store = self.store.clone();
                let email = opt_non_empty_str(event.get("email"));
                let display = opt_non_empty_str(event.get("displayName"))
                    .or_else(|| opt_non_empty_str(event.get("label")));
                tokio::spawn(async move {
                    Self::ensure_gemini_slot_identity(
                        &store,
                        &raw_slot,
                        email.as_deref(),
                        display.as_deref(),
                        None,
                    )
                    .await;
                });
            }
            "markSlotInactive" => {
                let store = self.store.clone();
                tokio::spawn(async move {
                    if let Err(e) = store.slot_identities().mark_inactive(&slot_id, None).await {
                        tracing::warn!(
                            slot_id = %slot_id,
                            error = %e,
                            "[gemini] mark_inactive failed"
                        );
                    }
                });
            }
            _ => {
                tracing::debug!(fn_name, slot_id = %slot_id, "[gemini] lifecycle_event");
            }
        }
    }

    fn sync_slot_and_lifecycle(&self, env: &Value, opts: &Value) {
        let Some(raw_id) = opt_non_empty_str(env.get("id")) else {
            return;
        };
        let slot_id = canonical_gemini_slot_id(&raw_id);
        let email = opt_non_empty_str(env.pointer("/account/email"))
            .or_else(|| opt_non_empty_str(env.get("email")));
        let display =
            opt_non_empty_str(env.get("label")).or_else(|| opt_non_empty_str(env.get("name")));
        let created = opt_non_empty_str(env.get("created_at"));
        let store = self.store.clone();
        let raw_bg = raw_id.clone();
        let email_bg = email.clone();
        tokio::spawn(async move {
            Self::ensure_gemini_slot_identity(
                &store,
                &raw_bg,
                email_bg.as_deref(),
                display.as_deref(),
                created.as_deref(),
            )
            .await;
        });
        if opts.get("loaded") == Some(&Value::Bool(true)) {
            let ext_id = opt_non_empty_str(env.pointer("/account/sub"))
                .or_else(|| opt_non_empty_str(env.pointer("/account/id")))
                .or_else(|| email.clone());
            let cred_key = ext_id.clone().unwrap_or_else(|| slot_id.clone());
            self.tracker
                .call(TrackerCall::CredentialLoaded(CredentialLoaded {
                    slot_id,
                    provider: "gemini".into(),
                    credential_key: cred_key,
                    auth_method: "oauth".into(),
                    external_account_id: ext_id,
                    email,
                    owner_user_id: opt_non_empty_str(opts.get("ownerUserId")),
                    load_source: opt_non_empty_str(opts.get("loadSource")),
                    actor: opt_non_empty_str(opts.get("actor")),
                    slot_code: None,
                    healthy: true,
                }));
        }
    }
}

/// `EnvCatalog` backed by `vm2_catalog::PolicyStore::gemini` + `vm2_catalog::gemini_policy`.
pub struct GeminiEnvCatalog {
    pub policy: Arc<vm2_catalog::Live<vm2_catalog::gemini_policy::policy::ModelPolicy>>,
}

impl EnvCatalog for GeminiEnvCatalog {
    fn project_models(&self, env: &Value) -> ModelProjection {
        let policy = self.policy.load();
        let idx =
            vm2_catalog::gemini_policy::catalog::index_account_model_catalog(env.get("account"));
        let extract = |k: &str| -> Vec<String> {
            vm2_gemini_admin::view::items(env.get(k), 128, |m| {
                vm2_gemini_admin::view::model_name(Some(m)).map(Value::from)
            })
            .into_iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect()
        };
        let raw_models = extract("models");
        let raw_enabled: Vec<String> = raw_models
            .iter()
            .filter(|m| {
                !vm2_catalog::gemini_policy::model_ids::is_blocked_upstream_gemini_model(m)
                    && vm2_catalog::gemini_policy::catalog::is_gemini_catalog_model_enabled(
                        &policy, m,
                    )
            })
            .cloned()
            .collect();
        let visible: Vec<String> =
            vm2_catalog::gemini_policy::catalog::collapse_antigravity_models(&raw_enabled, &idx)
                .into_iter()
                .map(|c| c.public_id)
                .collect();
        let call_visible = env.get("call_models").and_then(Value::as_array).map(|_| {
            let raw_call: Vec<String> = extract("call_models")
                .into_iter()
                .filter(|m| {
                    !vm2_catalog::gemini_policy::model_ids::is_blocked_upstream_gemini_model(m)
                        && vm2_catalog::gemini_policy::catalog::is_gemini_catalog_model_enabled(
                            &policy, m,
                        )
                })
                .collect();
            vm2_catalog::gemini_policy::catalog::collapse_antigravity_models(&raw_call, &idx)
                .into_iter()
                .map(|c| c.public_id)
                .collect()
        });
        // Blocked upstream ids are dropped by the collapse itself. An empty list is no probe result.
        let probed = env
            .get("call_models")
            .and_then(Value::as_array)
            .filter(|list| !list.is_empty())
            .map_or(raw_models, |_| extract("call_models"));
        let testable =
            vm2_catalog::gemini_policy::catalog::collapse_antigravity_models(&probed, &idx)
                .into_iter()
                .map(|c| c.public_id)
                .filter(|id| vm2_catalog::gemini::is_syncable(id))
                .collect();
        let model_efforts = vm2_catalog::gemini_policy::loopback::env_model_efforts(&policy, env);
        ModelProjection {
            raw_enabled,
            testable,
            visible,
            call_visible,
            model_efforts,
        }
    }

    fn quota_status(&self, account: Option<&Value>, enabled: &[String], now_ms: i64) -> Value {
        vm2_catalog::gemini_policy::quota_admission::summarize_gemini_quota(
            account, enabled, now_ms, None,
        )
    }
}

/// `PanelUsers` backed by PG `users` table (`ShopPgUsers`).
pub struct GeminiPanelUsers(pub ShopPgUsers);

impl PanelUsers for GeminiPanelUsers {
    fn exists(&self, user_id: &str) -> bool {
        self.0.exists_by_id(user_id)
    }
}

/// `PoolMembership` removing deleted Gemini environments from `vm_pools`.
pub struct GeminiPoolMembership(pub vm2_store::Store);

impl PoolMembership for GeminiPoolMembership {
    fn remove_vm(&self, env_id: &str) {
        let store = self.0.clone();
        let id = env_id.to_owned();
        tokio::spawn(async move {
            if let Err(e) = store.vm_pools().remove_vm(&id).await {
                tracing::warn!(
                    env_id = %id,
                    error = %e,
                    "[gemini] vm_pools.remove_vm failed"
                );
            }
            let prefixed = format!("gemini:{id}");
            if let Err(e) = store.vm_pools().remove_vm(&prefixed).await {
                tracing::warn!(
                    env_id = %prefixed,
                    error = %e,
                    "[gemini] vm_pools.remove_vm failed"
                );
            }
        });
    }
}

/// `GeoDetect` backed by `SlotPlane.probe` (`ProbeLoop`).
pub struct GeminiGeoDetect(pub Arc<SlotPlane>);

#[async_trait]
impl GeoDetect for GeminiGeoDetect {
    async fn detect_geo(&self, proxy_id: &str) -> Option<Value> {
        let probe = self.0.probe.get()?;
        let out = probe.probe_by_id(proxy_id).await;
        out.get("geo").filter(|g| g.is_object()).cloned()
    }
}

// ----------------------------------------------------------------------------- CRAG Gemini subscription & shop

/// `readCragGeminiPackageAuthority(payloadDir, pem, { expectedPublicKeySha256 })` +
/// `readPinnedCragGeminiPublicKeySha256(projectRoot)`.
pub struct GeminiPackageTrust {
    pub project_root: PathBuf,
    pub payload_dir: PathBuf,
    pub public_key_file: Option<PathBuf>,
}

fn read_regular(file: &Path, limit: usize) -> Option<Vec<u8>> {
    let meta = std::fs::symlink_metadata(file).ok()?;
    if !meta.is_file() || meta.len() < 1 || meta.len() as usize > limit {
        return None;
    }
    std::fs::read(file)
        .ok()
        .filter(|b| !b.is_empty() && b.len() <= limit)
}

impl GeminiPackageTrust {
    fn pinned_sha(&self) -> Option<String> {
        let raw = read_regular(
            &self.project_root.join("deploy").join("payload.json"),
            256 * 1024,
        )?;
        let v: Value = serde_json::from_slice(&raw).ok()?;
        let sha = v
            .pointer("/geminiPublicKeyPin/crag-license-public.pem/sha256")
            .or_else(|| v.pointer("/geminiDefaultLinuxAmd64/assets/crag-license-public.pem/sha256"))
            .and_then(Value::as_str)?;
        vm2_crag::license::token::is_hex64(sha).then(|| sha.to_owned())
    }

    /// The issuer pinned in `deploy/payload.json`, for a host without the closed-source package:
    /// a subscription needs the issuer and its payload key, not the package itself.
    fn pinned_authority(&self) -> Option<PackageAuthority> {
        use vm2_crag::license::token::{ed25519_from_pem, is_hex64, sha_hex};
        let raw = read_regular(
            &self.project_root.join("deploy").join("payload.json"),
            256 * 1024,
        )?;
        let v: Value = serde_json::from_slice(&raw).ok()?;
        let pin = v.get("geminiPublicKeyPin")?;
        let s = |k: &str| pin.get(k).and_then(Value::as_str);
        let file = pin.get("crag-license-public.pem")?;
        let pem = s("issuer_public_key_pem")?;
        if file.get("size").and_then(Value::as_u64) != Some(pem.len() as u64)
            || file.get("sha256").and_then(Value::as_str) != Some(sha_hex(pem.as_bytes()).as_str())
        {
            return None;
        }
        let key = ed25519_from_pem(pem)?;
        let issuer = sha_hex(key.as_bytes());
        if s("issuer_public_key_id") != Some(issuer.as_str()) {
            return None;
        }
        let payload_key_id = s("payload_key_id").filter(|k| is_hex64(k))?;
        Some(PackageAuthority {
            public_key: key,
            issuer_id: issuer,
            payload_key_id: payload_key_id.to_owned(),
        })
    }

    /// Only a missing manifest means "not installed". One that is there but unreadable, or any
    /// other error, is a damaged package and must not fall back to the pin.
    fn package_absent(&self) -> bool {
        std::fs::symlink_metadata(self.payload_dir.join("manifest.json"))
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    }

    fn read(&self) -> Option<PackageAuthority> {
        if self.public_key_file.is_none() && self.package_absent() {
            return self.pinned_authority();
        }
        let trusted_pem = match &self.public_key_file {
            Some(f) => Some(String::from_utf8(read_regular(f, 4096)?).ok()?)
                .filter(|s| !s.trim().is_empty()),
            None => None,
        };
        if self.public_key_file.is_some() && trusted_pem.is_none() {
            return None;
        }
        let pinned = if trusted_pem.is_none() {
            Some(self.pinned_sha()?)
        } else {
            None
        };
        let manifest_bytes = read_regular(&self.payload_dir.join("manifest.json"), 65536)?;
        let manifest: Value = serde_json::from_slice(&manifest_bytes).ok()?;
        if manifest.get("family").and_then(Value::as_str) != Some("crag")
            || manifest.get("encrypted") != Some(&Value::Bool(true))
        {
            return None;
        }
        let bundled = read_regular(&self.payload_dir.join("crag-license-public.pem"), 4096)?;
        let bundled_sha = vm2_crag::license::token::sha_hex(&bundled);
        if pinned.as_deref().is_some_and(|p| p != bundled_sha) {
            return None;
        }
        let bundled_pem = String::from_utf8(bundled).ok()?;
        let verification_pem = trusted_pem.as_deref().unwrap_or(&bundled_pem);
        let key = vm2_crag::license::token::ed25519_from_pem(verification_pem)?;
        let authority = parse_crag_gemini_manifest(&manifest, &key)?;
        if trusted_pem.is_some() {
            let bk = vm2_crag::license::token::ed25519_from_pem(&bundled_pem)?;
            if bk.as_bytes() != key.as_bytes() {
                return None;
            }
        }
        if manifest
            .pointer("/sha256/crag-license-public.pem")
            .and_then(Value::as_str)
            != Some(bundled_sha.as_str())
        {
            return None;
        }
        Some(authority)
    }
}

fn parse_crag_gemini_manifest(
    m: &Value,
    key: &vm2_crag::license::token::VerifyingKey,
) -> Option<PackageAuthority> {
    let s = |p: &str| m.pointer(p).and_then(Value::as_str);
    let version_ok = s("/software_version").is_some_and(|v| {
        !v.is_empty()
            && v.len() <= 64
            && v.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
    });
    if s("/runtime") != Some("native")
        || s("/entrypoint") != Some("craggemini")
        || s("/arch") != Some("amd64")
        || !version_ok
        || s("/authorization/scheme") != Some("ed25519-x25519-v1")
        || s("/authorization/product") != Some("craggemini")
    {
        return None;
    }
    let raw = key.as_bytes();
    let issuer = vm2_crag::license::token::sha_hex(raw);
    let mpub =
        vm2_crag::license::token::decode_license_bytes(s("/authorization/public_key")?, Some(32))
            .ok()?;
    if s("/authorization/public_key_id") != Some(issuer.as_str()) || mpub.as_slice() != raw {
        return None;
    }
    let p = |k: &str| s(&format!("/payload/{k}"));
    if p("path") != Some("craggemini.payload.enc")
        || p("format") != Some("CRAGV2E1")
        || p("algorithm") != Some("aes-256-gcm")
        || !["key_id", "plaintext_sha256", "ciphertext_sha256"]
            .iter()
            .all(|k| p(k).is_some_and(vm2_crag::license::token::is_hex64))
    {
        return None;
    }
    let statement = json!({
        "product": "craggemini",
        "format": p("format"),
        "algorithm": p("algorithm"),
        "key_id": p("key_id"),
        "plaintext_sha256": p("plaintext_sha256"),
        "ciphertext_sha256": p("ciphertext_sha256"),
    });
    let sig = vm2_crag::license::token::decode_license_bytes(p("signature")?, Some(64)).ok()?;
    let mut msg = b"CRAG-PAYLOAD-V1\0".to_vec();
    msg.extend_from_slice(statement.to_string().as_bytes());
    if !vm2_crag::license::token::verify_ed25519(key, &msg, &sig) {
        return None;
    }
    Some(PackageAuthority {
        public_key: *key,
        issuer_id: issuer,
        payload_key_id: p("key_id")?.to_owned(),
    })
}

#[async_trait]
impl PackageTrust for GeminiPackageTrust {
    fn authority(&self) -> GResult<PackageAuthority> {
        self.read()
            .ok_or_else(|| gfail("gemini_subscription_package_unready", 409))
    }

    async fn supports_wrap_v2(&self) -> bool {
        let bin = self.payload_dir.join("craggemini");
        let out = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::process::Command::new(&bin)
                .arg("--license-capabilities")
                .stdin(std::process::Stdio::null())
                .output(),
        )
        .await;
        let Ok(Ok(o)) = out else { return false };
        let Ok(v) = serde_json::from_slice::<Value>(&o.stdout) else {
            return false;
        };
        v.get("product").and_then(Value::as_str) == Some("craggemini")
            && v.get("wrap_profiles")
                .and_then(Value::as_array)
                .is_some_and(|a| a.iter().any(|x| x.as_f64() == Some(2.0)))
    }
}

/// Gemini subscription adapted to `vm2_crag::shop::ShopSubscription`.
pub struct GeminiShopSubscription(pub Arc<GeminiCragSubscription>);

fn crag_err(e: PanelError) -> vm2_crag::error::CragError {
    let mut c = vm2_crag::error::CragError::new(e.code(), e.status().unwrap_or(503))
        .with_message(&e.inner.message);
    c.recovery = e.recovery.clone();
    c.authority_request_id = e.authority_request_id.clone();
    c
}

impl vm2_crag::shop::ShopSubscription for GeminiShopSubscription {
    fn purchase_device_id(&self) -> vm2_crag::error::CragResult<String> {
        self.0.purchase_device_id().map_err(crag_err)
    }
    fn status(&self) -> vm2_crag::shop::BoxFut<'_, vm2_crag::error::CragResult<Value>> {
        Box::pin(async move { self.0.status(true).await.map_err(crag_err) })
    }
    fn sync_credit(&self) -> vm2_crag::shop::BoxFut<'_, vm2_crag::error::CragResult<()>> {
        Box::pin(async move { self.0.sync_credit().await.map_err(crag_err) })
    }
    fn renewal_proof(&self) -> vm2_crag::shop::BoxFut<'_, vm2_crag::error::CragResult<String>> {
        Box::pin(async move { self.0.renewal_proof().await.map_err(crag_err) })
    }
    fn pin_order_target<'a>(
        &'a self,
        _vm_id: &'a str,
    ) -> vm2_crag::shop::BoxFut<'a, vm2_crag::error::CragResult<String>> {
        Box::pin(async { Err(vm2_crag::error::CragError::unavailable()) })
    }
    fn list_order_targets(
        &self,
    ) -> Option<vm2_crag::shop::BoxFut<'_, vm2_crag::error::CragResult<Vec<String>>>> {
        None
    }
    fn is_redemption_applied(
        &self,
        _host_id: &str,
        _digest: &str,
    ) -> vm2_crag::error::CragResult<bool> {
        Err(vm2_crag::error::CragError::unavailable())
    }
    fn redeem_device_order<'a>(
        &'a self,
        _host_id: &'a str,
        _voucher: &'a str,
        _order_id: &'a str,
    ) -> vm2_crag::shop::BoxFut<'a, vm2_crag::error::CragResult<()>> {
        Box::pin(async { Err(vm2_crag::error::CragError::unavailable()) })
    }
    fn redeem_renewal<'a>(
        &'a self,
        voucher: &'a str,
    ) -> vm2_crag::shop::BoxFut<'a, vm2_crag::error::CragResult<Value>> {
        Box::pin(async move {
            self.0
                .redeem(Some(&Value::from(voucher)))
                .await
                .map_err(crag_err)
        })
    }
    fn activate_order(
        &self,
        _req: vm2_crag::shop::ActivateOrder,
    ) -> vm2_crag::shop::BoxFut<'_, vm2_crag::error::CragResult<Value>> {
        Box::pin(async { Err(vm2_crag::error::CragError::unavailable()) })
    }
}

// ----------------------------------------------------------------------------- billing & terminal

/// `requestLog` for the Gemini panel (`billingStatsAsync`, `healthBuckets`, `topErrors`,
/// `costByModel`, `vmUsageStats`).
pub struct GeminiBilling(pub Arc<vm2_panel::billing_stats::BillingStats>);

impl GeminiBilling {
    fn stats(&self) -> vm2_panel::usage_stats::UsageStats {
        vm2_panel::usage_stats::UsageStats::new(self.0.usage.store.clone())
    }
}

#[async_trait]
impl BillingStats for GeminiBilling {
    async fn billing_stats(&self, bypass: bool) -> Option<Value> {
        self.0
            .get_rolling_unfolded(bypass)
            .await
            .ok()
            .map(|v| (*v).clone())
    }

    fn has_health_buckets(&self) -> bool {
        true
    }

    fn health_buckets(&self, vm_id: &str, now_ms: i64, slots: i64, slot_min: i64) -> Option<Value> {
        let reader = vm2_store::usage_health::UsageHealth::new(self.0.usage.store.clone());
        let id = vm_id.to_owned();
        let slots = slots.max(1) as u32;
        let slot_min = slot_min.max(1) as u32;
        block_on_cp(async move {
            let buckets = reader
                .health_buckets(now_ms, Some(&id), slots, slot_min)
                .await
                .ok()?;
            buckets
                .iter()
                .find(|(k, _)| *k == id)
                .map(|(_, b)| vm2_store::usage_health::buckets_json(b))
        })
        .flatten()
    }

    fn top_errors(&self, vm_id: &str, since: &str) -> Option<Value> {
        let reader = vm2_store::usage_health::UsageHealth::new(self.0.usage.store.clone());
        let id = vm_id.to_owned();
        let since = since.to_owned();
        block_on_cp(async move { reader.top_errors(&id, &since, 5.0).await.ok() }).flatten()
    }

    async fn cost_by_model(&self, vm_id: &str) -> Option<Value> {
        let f = vm2_panel::usage_stats::Filter {
            vm_id: Some(vm_id),
            ..Default::default()
        };
        match self.stats().cost_by_model(&f).await {
            Ok(v) => Some(v),
            Err(e) => {
                tracing::warn!(error = %e, vm_id, "[gemini] costByModel failed");
                None
            }
        }
    }

    async fn vm_usage_stats(&self, vm_id: &str, days: i64) -> Option<Value> {
        match self.stats().vm_usage_stats(Some(vm_id), days as f64).await {
            Ok(v) => Some(v),
            Err(e) => {
                tracing::warn!(error = %e, vm_id, "[gemini] vmUsageStats failed");
                None
            }
        }
    }
}

/// `POST /environments/:id/terminal-ticket` minting into `PanelState.tickets` after bridge checks.
pub struct StateTerminalTickets {
    pub bridge: Arc<TerminalBridge>,
    pub state: Arc<OnceLock<vm2_panel::PanelState>>,
}

#[async_trait]
impl TerminalTickets for StateTerminalTickets {
    async fn issue_ticket(&self, env_id: &str, login: bool) -> Result<Value, PanelError> {
        let Some(state) = self.state.get() else {
            return self.bridge.issue_ticket(env_id, login).await;
        };
        self.bridge.check_ticket(env_id, login).await?;
        match state.tickets.issue(
            vm2_panel::ws::WsKind::GeminiTerminal,
            env_id,
            vm2_gemini_admin::terminal::ticket_data(login),
            None,
            vm2_jscompat::time::now_millis() as i64,
        ) {
            Ok((ticket, expires_in)) => Ok(vm2_gemini_admin::terminal::ticket_answer(
                ticket, expires_in, login,
            )),
            Err(_) => {
                let mut e = GeminiError::coded("gemini_terminal_limit", 0);
                e.status = None;
                Err(e.into())
            }
        }
    }
}

/// `<project>/data/computers` unless `KIN_GEMINI_COMPUTERS_DIR`.
pub fn computers_dir(env: &vm2_core::EnvMap, project_root: &Path) -> String {
    env.get("KIN_GEMINI_COMPUTERS_DIR")
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            project_root
                .join("data")
                .join("computers")
                .to_string_lossy()
                .into_owned()
        })
}

fn computer_env(env: &vm2_core::EnvMap) -> vm2_slot::env::SlotEnv {
    let mut s = crate::cp_wire::slots::slot_env(env);
    if let Some(b) = env.get("KIN_COMPUTER_BIN") {
        s = s.with("KIN_COMPUTER_BIN", b);
    }
    s
}

/// Panel deps carrying the release this image ships (Dockerfile copies VERSION into the project
/// root; Compose never mounts it). The host's own VERSION can lag behind an image-only upgrade,
/// so the host sync command names this one (#4773).
/// Whether this image is the formal release `version` of the official repository. release.yml
/// writes `OFFICIAL_RELEASE` for tag builds only (see Dockerfile); a source, fork, edge or
/// release candidate build leaves the host to its operator.
fn is_official_release(project_root: &Path, version: &str) -> bool {
    let formal = version.split('.').count() == 3
        && version
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
    formal
        && std::fs::read_to_string(project_root.join("OFFICIAL_RELEASE")).is_ok_and(|built| {
            built.trim() == format!("{}@v{version}", vm2_panel::handlers::release::GITHUB_REPO)
        })
}

fn panel_deps(
    host: Arc<dyn HostApi>,
    maintenance: Arc<dyn MaintenanceApi>,
    project_root: &Path,
) -> GeminiPanelDeps {
    let mut deps = GeminiPanelDeps::new(host, maintenance);
    deps.control_plane_version = std::fs::read_to_string(project_root.join("VERSION"))
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty());
    deps.official_release = deps
        .control_plane_version
        .clone()
        .filter(|version| is_official_release(project_root, version));
    deps.install_dir = Some(project_root.to_path_buf());
    deps
}

/// Inputs of [`build`].
pub struct GeminiInputs<'a> {
    pub supplier_tags: Option<Arc<dyn vm2_gemini_admin::collab::SupplierTags>>,
    pub env: &'a vm2_core::EnvMap,
    pub project_root: PathBuf,
    pub data_dir: PathBuf,
    pub listen_host: String,
    pub listen_port: u16,
    pub public_base_url: Option<String>,
    pub api_key: Option<String>,
    pub store: vm2_store::Store,
    pub gateway_store: Arc<GatewayStore>,
    pub slots: Arc<SlotPlane>,
    pub host: Arc<HostPlane>,
    pub engine: Arc<SchedulerEngine>,
    pub on_resync: ResyncCallback,
    pub routing: Arc<dyn Fn() -> Value + Send + Sync>,
    pub policy_store: Arc<PolicyStore>,
    pub loopback_router: axum::Router,
    pub panel_state: Arc<OnceLock<vm2_panel::PanelState>>,
    pub billing: Arc<vm2_panel::billing_stats::BillingStats>,
    pub shop_auth: Option<Arc<dyn vm2_crag::shop::ShopAuth>>,
}

/// Assemble the full [`GeminiPlane`] (PG prefs + owners + proxy pool + slot sync + identity +
/// loopback + CRAG Gemini subscription & shop + terminal tickets).
pub async fn build(i: GeminiInputs<'_>) -> GeminiPlane {
    let project_root = &i.project_root;
    let host_sock = i
        .env
        .get("KIN_GEMINI_HOST_SOCKET")
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| DEFAULT_GEMINI_HOST_SOCKET.to_owned());
    let maint_sock = i
        .env
        .get("KIN_GEMINI_MAINTENANCE_SOCKET")
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| DEFAULT_MAINTENANCE_SOCKET.to_owned());
    let host_client: Arc<HostClient> = Arc::new(
        HostClient::new(host_sock)
            .with_platform_check(i.env.get("VM2D_TEST_GEMINI_ANY_PLATFORM") != Some("1")),
    );
    let host: Arc<dyn HostApi> = Arc::clone(&host_client) as Arc<dyn HostApi>;
    let maintenance = Arc::new(MaintenanceClient::new(maint_sock));

    let (kv_pg, kv_dyn): (
        Option<Arc<vm2_hostports::settings::PgSettingsKv>>,
        Arc<dyn SettingsKv>,
    ) = match vm2_hostports::settings::PgSettingsKv::load(
        i.store.clone(),
        &[GEMINI_SLOT_PREFS_KEY, GEMINI_CONFIG_KEY],
    )
    .await
    {
        Ok(kv) => (Some(Arc::clone(&kv)), kv as Arc<dyn SettingsKv>),
        Err(e) => {
            tracing::warn!(error = %e, "[gemini] settings kv load failed; prefs run in memory");
            (
                None,
                Arc::new(vm2_hostports::settings::MemorySettingsKv::new()),
            )
        }
    };
    let owners_cache = Arc::new(parking_lot::RwLock::new(
        i.store
            .gemini_owners()
            .owner_map()
            .await
            .unwrap_or_default(),
    ));

    let mut deps = panel_deps(Arc::clone(&host), maintenance, project_root);
    deps.billing = Some(Arc::new(GeminiBilling(Arc::clone(&i.billing))));

    // Unified computer identity (SlotComputerIdentity + KinComputer).
    let senv = computer_env(i.env);
    let root_s = project_root.to_string_lossy().into_owned();
    let identity = Arc::new(
        vm2_gemini_admin::slot_identity::SlotComputerIdentity::new(
            computers_dir(i.env, project_root),
            Arc::new(vm2_slot::machine_spec::SystemRandom),
            Arc::new(vm2_slot::util::SystemClock),
        )
        .with_computer(
            Arc::new(vm2_slot::identity::computer::KinComputer::from_env(
                &senv, &root_s,
            )),
            senv,
        ),
    );
    deps.profiles = Arc::new(vm2_gemini_admin::slot_identity::SlotProfileSanitizer);
    deps.identity = Some(Arc::clone(&identity) as Arc<dyn vm2_gemini_admin::collab::IdentityPort>);
    deps.computers = identity;

    deps.routing = Arc::clone(&i.routing);
    deps.supplier_tags = i.supplier_tags.or_else(|| {
        Some(Arc::new(
            vm2_hostports::stores::GeminiSupplierTags::with_afo(
                Arc::clone(&i.host.tags),
                Arc::clone(&i.host.afo),
            ),
        ))
    });
    let proxy_view = Arc::new(ServiceProxyView::new(Arc::clone(&i.slots.proxies)));
    deps.proxy_pool = Some(Arc::clone(&proxy_view) as Arc<dyn ProxyPoolView>);

    let clock: vm2_gemini_admin::panel::Clock =
        Arc::new(|| vm2_jscompat::time::now_millis() as i64);
    let prefs = Arc::new(SlotPrefs::new(Some(kv_dyn)));
    deps.prefs = Arc::clone(&prefs);
    deps.owners = Some(Arc::new(PgOwners {
        store: i.store.clone(),
        gateway_store: Arc::clone(&i.gateway_store),
        cache: Arc::clone(&owners_cache),
        changes: Arc::clone(&i.slots.owner_changes),
    }));
    deps.scheduler = Arc::new(DispatchSchedulerView {
        engine: Arc::clone(&i.engine),
        on_resync: Arc::clone(&i.on_resync),
        routing: Arc::clone(&i.routing),
    });
    deps.slot_sync = Arc::new(GeminiSlotSync {
        store: i.store.clone(),
        engine: Arc::clone(&i.engine),
        tracker: Arc::clone(&i.slots.tracker),
        owners: Arc::clone(&owners_cache),
    });
    deps.catalog = Arc::new(GeminiEnvCatalog {
        policy: Arc::clone(&i.policy_store.gemini),
    });
    deps.panel_users = Some(Arc::new(GeminiPanelUsers(ShopPgUsers(
        i.store.db().pool(vm2_store::pool::PoolRole::Write).clone(),
    ))));
    deps.pools = Some(Arc::new(GeminiPoolMembership(i.store.clone())));
    deps.geo = Some(Arc::new(GeminiGeoDetect(Arc::clone(&i.slots))));
    deps.public_base_url = i.public_base_url.clone();
    deps.dns_upstream = None;

    // Gemini environment test-chat in-process loopback.
    let loopback = Arc::new(InProcessGeminiLoopback::default());
    loopback.bind(i.loopback_router, Arc::clone(&i.policy_store.gemini));
    deps.loopback = loopback_target(&i.listen_host, i.listen_port, i.api_key.as_deref());
    deps.loopback_post =
        Some(Arc::clone(&loopback) as Arc<dyn vm2_gemini_admin::testchat::LoopbackPost>);
    let policy_of = Arc::clone(&loopback);
    deps.test_chat_models = Some(Arc::new(PolicyTestChatModels {
        policy: Arc::new(move || policy_of.policy()),
    }));

    // CRAG Gemini subscription.
    let payload_dir = i
        .env
        .get("KIN_GEMINI_PAYLOAD_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| project_root.join("share").join("gemini").join("current"));
    let trust = Arc::new(GeminiPackageTrust {
        project_root: project_root.clone(),
        payload_dir,
        public_key_file: i
            .env
            .get("KIN_GEMINI_PUBLIC_KEY_FILE")
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from),
    });
    let subscription = match GeminiCragSubscription::new(
        &i.data_dir,
        i.env.get("KIN_CRAG_GEMINI_AUTHORITY_URL"),
        Arc::clone(&i.host.fetch),
        trust,
        Arc::clone(&host),
        i.env
            .get("KIN_CRAG_HOST_ID_FILE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from),
        clock.clone(),
    ) {
        Ok(s) => Some(Arc::new(s)),
        Err(e) => {
            tracing::warn!(code = %e.code(), "[gemini] CRAG subscription unconfigured");
            None
        }
    };
    if let Some(s) = &subscription {
        deps.crag = Some(Arc::clone(s));
        deps.subscription =
            Some(Arc::clone(s) as Arc<dyn vm2_gemini_admin::collab::GeminiSubscriptionApi>);
    }

    // Terminal bridge + ticket minter wired to `PanelState.tickets`.
    let deferred: Arc<OnceLock<Arc<GeminiPanel>>> = Arc::new(OnceLock::new());
    let targets = Arc::new(DeferredTargets(Arc::clone(&deferred)));
    let terminal = TerminalBridge::new(Arc::clone(&host), targets, clock);
    deps.terminal = Some(Arc::new(StateTerminalTickets {
        bridge: Arc::clone(&terminal),
        state: i.panel_state,
    }));

    let panel = Arc::new(GeminiPanel::new(deps));
    let _ = deferred.set(Arc::clone(&panel));
    // A committed terminal login starts the post-login onboarding (gate stays up until it passes).
    terminal.set_on_login_complete(Some(panel.login_complete_hook()));

    // Gemini CRAG shop.
    let shop = match (&subscription, &i.shop_auth) {
        (Some(sub), Some(auth)) => {
            let host_env = vm2_crag::env::HostEnv::system();
            let root = i
                .env
                .get("VM2D_CRAG_SHOP_SUPPLIER_ROOT")
                .filter(|v| !v.is_empty())
                .unwrap_or(vm2_crag::shop::supplier::ROOT)
                .to_owned();
            match vm2_crag::shop::supplier::Supplier::new(
                Arc::clone(&i.host.fetch),
                &root,
                "/gemini",
                &host_env,
            ) {
                Ok(supplier) => Some(vm2_crag::shop::ShopService::new(
                    vm2_crag::shop::ShopConfig::gemini(
                        i.data_dir.clone(),
                        i.public_base_url.clone(),
                    ),
                    host_env,
                    vm2_crag::shop::repo::ShopRepo::new(
                        i.store.db().pool(vm2_store::pool::PoolRole::Write).clone(),
                    ),
                    supplier,
                    Arc::new(GeminiShopSubscription(Arc::clone(sub))),
                    Arc::clone(auth),
                )),
                Err(e) => {
                    tracing::warn!(error = %e, "[gemini-shop] supplier unavailable");
                    None
                }
            }
        }
        _ => None,
    };

    GeminiPlane {
        host: panel.host_api(),
        panel,
        host_client,
        prefs,
        kv: kv_pg,
        owners_cache,
        terminal,
        subscription,
        shop,
        proxy_view,
        loopback,
    }
}

struct DeferredTargets(Arc<OnceLock<Arc<GeminiPanel>>>);

#[async_trait]
impl TargetResolver for DeferredTargets {
    async fn resolve(&self, id: &str, login: bool) -> Result<Map<String, Value>, PanelError> {
        let Some(p) = self.0.get() else {
            return Err(PanelError::host("gemini_host_unavailable", 503));
        };
        PanelTargets(Arc::clone(p)).resolve(id, login).await
    }
}

/// Register the Leader-gated Gemini background jobs (`gemini_subscription_maintain`,
/// `gemini_prewarm`, `gemini_account_check`, `gemini_usage_probe`, `gemini_host_sync`).
pub fn register_jobs(runner: &Arc<vm2_jobs::JobRunner>, plane: &GeminiPlane, crs_mock: bool) {
    let monitor = plane.panel.attach_usage_probe();
    vm2_gemini_admin::background::register(
        runner,
        vm2_gemini_admin::background::Background {
            panel: Arc::clone(&plane.panel),
        },
        plane
            .subscription
            .clone()
            .map(|s| s as Arc<dyn vm2_gemini_admin::background::SubscriptionMaintenance>),
        monitor,
        crs_mock,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt as _;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use vm2_panel::auth::{AuthContext, AuthKind};
    use vm2_panel::handlers::RequestMeta;
    use vm2_panel::handlers::proxies::{
        EgressRunner, NodeList, ProxyNet, ProxyPersistence, ProxyService, SharedSlots,
    };
    use vm2_panel::node_headers::NodeHeaders;
    use vm2_slot::exit_control::SlotRecords;
    use vm2_slot::jscompat_local::json::{JsObject, JsValue};
    use vm2_slot::proxy_pool::Pool;

    #[derive(Default)]
    struct MemSlots;
    impl SlotRecords for MemSlots {
        fn get(&self, _id: &str) -> Option<JsObject> {
            None
        }
        fn ids(&self) -> Vec<String> {
            Vec::new()
        }
        fn put(&mut self, _id: &str, _vm: JsObject) {}
        fn remove(&mut self, _id: &str) {}
    }

    #[derive(Default)]
    struct RecordingPersistence {
        saves: parking_lot::Mutex<Vec<Vec<JsObject>>>,
    }

    #[async_trait]
    impl ProxyPersistence for RecordingPersistence {
        async fn save(&self, rows: &[JsObject], _config: &JsObject) -> Result<(), String> {
            self.saves.lock().push(rows.to_vec());
            Ok(())
        }
    }

    struct StubEgress;
    #[async_trait]
    impl EgressRunner for StubEgress {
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

    struct StubProxyNet;
    #[async_trait]
    impl ProxyNet for StubProxyNet {
        async fn probe(&self, _svc: &ProxyService, _id: &str) -> Value {
            json!({})
        }
        async fn probe_all(&self, _svc: &ProxyService) -> Value {
            json!({})
        }
        async fn anthropic(&self, _svc: &ProxyService, _id: &str) -> Value {
            json!({})
        }
        async fn geo(&self, _svc: &ProxyService, _id: &str, _force: bool) -> Value {
            json!({})
        }
        async fn geo_all(&self, _svc: &ProxyService, _only_enabled: bool, _force: bool) -> Value {
            json!({})
        }
    }

    struct StubNodes;
    impl NodeList for StubNodes {
        fn nodes(&self) -> Vec<Value> {
            Vec::new()
        }
    }

    struct StubMaintenance;
    #[async_trait]
    impl MaintenanceApi for StubMaintenance {
        async fn call(
            &self,
            _op: vm2_gemini_admin::gemini_host::maintenance::MaintenanceOp,
            _body: Value,
        ) -> Result<Value, GeminiError> {
            Ok(json!({}))
        }
    }

    struct FakeGeminiHost {
        env: Option<Value>,
        credential: Option<Value>,
        fail_create: bool,
        created_payloads: parking_lot::Mutex<Vec<Value>>,
    }

    #[async_trait]
    impl HostApi for FakeGeminiHost {
        async fn call(&self, op: &str, payload: Value) -> Result<Value, PanelError> {
            match op {
                "get" => self
                    .env
                    .clone()
                    .ok_or_else(|| PanelError::host("gemini_env_not_found", 404)),
                "credential-json" => self
                    .credential
                    .clone()
                    .ok_or_else(|| PanelError::host("gemini_credential_not_found", 404)),
                "list" => Ok(json!({ "environments": [] })),
                "create" => {
                    self.created_payloads.lock().push(payload.clone());
                    if self.fail_create {
                        return Err(PanelError::host("gemini_host_unavailable", 503));
                    }
                    let id = payload
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("gemini-imported-01")
                        .to_owned();
                    let name = payload
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("g-01")
                        .to_owned();
                    let proxy_id = payload
                        .get("proxy_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let auth_method = payload
                        .get("auth_method")
                        .and_then(Value::as_str)
                        .unwrap_or("oauth")
                        .to_owned();
                    Ok(json!({
                        "id": id,
                        "name": name,
                        "proxy_id": proxy_id,
                        "auth_state": "authorized",
                        "auth_method": auth_method,
                        "runtime_ready": true,
                        "account": { "email": "gem@example.com" },
                        "models": [],
                    }))
                }
                other => Err(PanelError::host(&format!("unexpected_op:{other}"), 500)),
            }
        }
    }

    fn make_proxy_service(
        initial_rows: Vec<JsObject>,
    ) -> (Arc<ProxyService>, Arc<RecordingPersistence>) {
        let mut pool = Pool::load(&initial_rows, None, 1_700_000_000_000);
        let seq = Arc::new(AtomicUsize::new(1));
        pool.new_id = Box::new(move || format!("px-new-{}", seq.fetch_add(1, Ordering::Relaxed)));
        let persistence = Arc::new(RecordingPersistence::default());
        let svc = Arc::new(ProxyService::new(
            pool,
            SharedSlots::new(Box::new(MemSlots), Arc::new(|| 1_700_000_000_000)),
            persistence.clone(),
            Arc::new(StubEgress),
            Arc::new(StubProxyNet),
            Arc::new(StubNodes),
        ));
        (svc, persistence)
    }

    /// Off is the answer of a pool that stays busy; the caller is never held up for longer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ipv6_switch_read_gives_up_on_a_busy_pool() {
        fn read(svc: &Arc<ProxyService>) -> tokio::task::JoinHandle<bool> {
            let svc = svc.clone();
            tokio::spawn(async move {
                crate::cp_wire::refresh_record::pool_ipv6_enabled(Some(svc.as_ref()))
            })
        }
        let (svc, _) = make_proxy_service(Vec::new());
        svc.ctl.lock().await.pool.config.set("ipv6_enabled", true);
        assert!(read(&svc).await.unwrap());
        let held = svc.ctl.lock().await;
        let busy = tokio::time::timeout(Duration::from_secs(7), read(&svc)).await;
        // Before the asserts: a reader still waiting would keep the runtime from stopping.
        drop(held);
        assert!(
            !busy
                .expect("the read must end while the pool is busy")
                .unwrap()
        );
        assert!(read(&svc).await.unwrap());
    }

    #[allow(clippy::too_many_arguments)]
    fn make_proxy_row(
        id: &str,
        scheme: &str,
        host: &str,
        port: f64,
        username: Option<&str>,
        password: Option<&str>,
        label: Option<&str>,
        domain_forward: bool,
        dns_disable_svcb_https: bool,
        owner: Option<&str>,
        bound_vm_ids: &[&str],
    ) -> JsObject {
        let mut r = JsObject::new();
        r.set("id", id);
        r.set("scheme", scheme);
        r.set("host", host);
        r.set("port", port);
        r.set("username", username.map_or(JsValue::Null, JsValue::from));
        r.set("password", password.map_or(JsValue::Null, JsValue::from));
        r.set("label", label.map_or(JsValue::Null, JsValue::from));
        r.set("status", "ok");
        r.set("enabled", true);
        r.set("domain_forward", domain_forward);
        r.set("dns_disable_svcb_https", dns_disable_svcb_https);
        r.set("owner_user_id", owner.map_or(JsValue::Null, JsValue::from));
        r.set(
            "bound_vm_ids",
            JsValue::Array(bound_vm_ids.iter().map(|s| JsValue::from(*s)).collect()),
        );
        r
    }

    fn make_gemini_panel(svc: Arc<ProxyService>, host: Arc<FakeGeminiHost>) -> Arc<GeminiPanel> {
        let mut deps = GeminiPanelDeps::new(host, Arc::new(StubMaintenance));
        deps.proxy_pool = Some(Arc::new(ServiceProxyView::new(svc)));
        Arc::new(GeminiPanel::new(deps))
    }

    /// One environment whose `auth_state` follows `disable` / `enable`.
    struct StoppableHost(parking_lot::Mutex<&'static str>);

    #[async_trait]
    impl HostApi for StoppableHost {
        async fn call(&self, op: &str, _payload: Value) -> Result<Value, PanelError> {
            match op {
                "disable" => *self.0.lock() = "disabled",
                "enable" => *self.0.lock() = "authorized",
                _ => {}
            }
            Ok(json!({ "environments": [{ "id": "g1", "auth_state": *self.0.lock() }] }))
        }
    }

    /// Needs `VM2API_TEST_PG_URL`.
    async fn gemini_test_db() -> Option<(deadpool_postgres::Pool, String, deadpool_postgres::Pool)>
    {
        let Some(base_url) = gateway_store::test_pg_url() else {
            eprintln!("skip: VM2API_TEST_PG_URL not set");
            return None;
        };
        let schema = format!("gemini_{}", uuid::Uuid::new_v4().simple());
        let admin = gateway_store::build_pg_pool(&base_url, 1).expect("admin pool");
        admin
            .get()
            .await
            .expect("admin conn")
            .batch_execute(&format!("CREATE SCHEMA \"{schema}\""))
            .await
            .expect("create schema");
        let sep = if base_url.contains('?') { '&' } else { '?' };
        let url = format!("{base_url}{sep}options=-csearch_path%3D{schema}");
        vm2_store::migrations::apply_migrations(
            &gateway_store::StoreConfig {
                database_url: Some(url.clone()),
                ..Default::default()
            },
            &vm2_store::migrations::MigrateOptions {
                source: vm2_store::migrations::MigrationSource::Embedded,
                lock_scope: vm2_store::migrations::LockScope::Schema,
                ..Default::default()
            },
        )
        .await
        .expect("migrate");
        let pool = gateway_store::build_pg_pool(&url, 4).expect("pool");
        Some((admin, schema, pool))
    }

    #[tokio::test]
    async fn pg_auto_stop_yields_to_a_manual_enable_until_new_evidence() {
        let Some((admin, schema, pool)) = gemini_test_db().await else {
            return;
        };
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool.clone()),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        );

        let host: Arc<dyn HostApi> = Arc::new(StoppableHost(parking_lot::Mutex::new("authorized")));
        let prefs = Arc::new(SlotPrefs::in_memory());
        let proxy_view = Arc::new(ServiceProxyView::new(make_proxy_service(Vec::new()).0));
        let mut deps = GeminiPanelDeps::new(Arc::clone(&host), Arc::new(StubMaintenance));
        deps.prefs = Arc::clone(&prefs);
        let clock: vm2_gemini_admin::panel::Clock =
            Arc::new(|| vm2_jscompat::time::now_millis() as i64);
        let plane = Arc::new(GeminiPlane {
            panel: Arc::new(GeminiPanel::new(deps)),
            host_client: Arc::new(HostClient::new("/nonexistent/gemini.sock")),
            host: Arc::clone(&host),
            prefs: Arc::clone(&prefs),
            kv: None,
            owners_cache: Default::default(),
            terminal: TerminalBridge::new(
                Arc::clone(&host),
                Arc::new(DeferredTargets(Arc::new(OnceLock::new()))),
                clock,
            ),
            subscription: None,
            shop: None,
            proxy_view,
            loopback: Arc::new(InProcessGeminiLoopback::default()),
        });
        let engine = Arc::new(SchedulerEngine::new(Default::default()));
        let on_resync: ResyncCallback = Arc::new(|_| {});
        let reconciler = crate::cp_wire::remediation::RemediationRuntime::new(
            store.clone(),
            Arc::clone(&engine),
            plane,
            Arc::new(vm2_panel::notify::NotifyService::new(store.clone(), None)),
            crate::cp_wire::notify::ProcessNotify::new(&vm2_core::EnvMap::from_pairs([(
                "TZ", "UTC",
            )])),
            on_resync,
            None,
            Arc::new(|| json!({ "failover": { "account_auto_stop": true } })),
        );
        let gemini_sync = GeminiSlotSync {
            store: store.clone(),
            engine,
            tracker: Arc::new(vm2_oauth::lifecycle::LifecycleTracker::new()),
            owners: Default::default(),
        };

        // `reused` ran `gone` until `fresh` was imported a moment ago. `c2` and `c3` know their
        // organization, but `c3` still has only the row from before accounts were split by it.
        let now = store.now_ms();
        let conn = pool.get().await.expect("conn");
        conn.batch_execute(&format!(
            "INSERT INTO vms (id, vm_json, status, account_uuid, org_uuid, created_at) VALUES
                ('c1', '{{}}', 'running', 'acc1', NULL, '2026-01-01T00:00:00.000Z'),
                ('c2', '{{}}', 'running', 'acc2', 'org2', '2026-01-01T00:00:00.000Z'),
                ('c3', '{{}}', 'running', 'acc3', 'org3', '2026-01-01T00:00:00.000Z'),
                ('reused', '{{}}', 'running', 'fresh', NULL, '2026-01-01T00:00:00.000Z'),
                ('x1', '{{}}', 'running', NULL, NULL, '2026-01-01T00:00:00.000Z');
             INSERT INTO accounts (id, vm_id, created_at) VALUES
                ('acc1', 'c1', '2026-01-01T00:00:00.000Z'),
                ('claude:acc2:org1', 'c2', '2026-01-01T00:00:00.000Z'),
                ('claude:acc2:org2', 'c2', '2026-01-01T00:00:00.000Z'),
                ('acc3', 'c3', '2026-01-01T00:00:00.000Z'),
                ('gone', 'reused', '2026-01-01T00:00:00.000Z'),
                ('fresh', 'reused', '{}');",
            store.now_iso()
        ))
        .await
        .expect("fixtures");
        let ban = |at: i64| {
            let conn = &conn;
            async move {
                conn.batch_execute(&format!(
                    "INSERT INTO scheduler_credential_health_states
                        (node_type, node_id, axis, channel, code, source, observed_at_ms, updated_at)
                     SELECT t, n, 'credential', 'test', 'account_banned', 'inference', {at}, ''
                     FROM (VALUES ('claude_vm', 'c1'), ('codex_vm', 'x1'), ('gemini_env', 'g1')) x(t, n)
                     ON CONFLICT (node_type, node_id, axis, scope_kind, scope_id)
                     DO UPDATE SET observed_at_ms = EXCLUDED.observed_at_ms"
                ))
                .await
                .expect("evidence");
            }
        };
        ban(now - 60_000).await;
        conn.batch_execute(&format!(
            "INSERT INTO scheduler_credential_health_states
                (node_type, node_id, axis, channel, code, source, observed_at_ms, updated_at)
             SELECT t, n, 'credential', c, k, 'inference', {}, ''
             FROM (VALUES ('claude_vm', 'reused', 'test', 'account_banned'),
                          ('claude_vm', 'c2', 'test', 'account_banned'),
                          ('claude_vm', 'c3', 'test', 'account_banned'),
                          ('gemini_env', 'g-old', 'gemini_host', 'client_unsupported')) x(t, n, c, k)",
            now - 60_000
        ))
        .await
        .expect("old slot evidence");
        // An earlier build could save `g-old`; that state is retested hourly, never stopped.
        let google = store
            .remediation()
            .list_gemini_terminal_candidates()
            .await
            .expect("google candidates");
        assert_eq!(google.len(), 1);
        assert_eq!(google[0].node_id, "g1");

        // (Claude, Codex, Gemini) still enabled.
        let enabled = || {
            let (conn, prefs) = (&conn, &prefs);
            async move {
                let row = conn
                    .query_one(
                        "SELECT (SELECT status = 'active' AND schedulable = 1 FROM accounts WHERE id = 'acc1'),
                                (SELECT status = 'running' AND schedulable = 1 FROM vms WHERE id = 'x1')",
                        &[],
                    )
                    .await
                    .expect("state");
                (
                    row.get::<_, bool>(0),
                    row.get::<_, bool>(1),
                    prefs.resolved("g1")["schedulable"] != false,
                )
            }
        };

        // (`c2` in its current organization, in an earlier one, `c3`) still enabled.
        let by_org = || {
            let conn = &conn;
            async move {
                let row = conn
                    .query_one(
                        "SELECT bool_and(status = 'active') FILTER (WHERE id = 'claude:acc2:org2'),
                                bool_and(status = 'active') FILTER (WHERE id = 'claude:acc2:org1'),
                                bool_and(status = 'active') FILTER (WHERE id = 'acc3')
                         FROM accounts",
                        &[],
                    )
                    .await
                    .expect("organization rows");
                (
                    row.get::<_, bool>(0),
                    row.get::<_, bool>(1),
                    row.get::<_, bool>(2),
                )
            }
        };

        reconciler.run_reconciler_once().await.expect("first pass");
        assert_eq!(by_org().await, (false, true, false));
        let resolved = store
            .remediation()
            .resolve_claude_account_ids("c2")
            .await
            .expect("slot account")
            .expect("slot account row");
        assert_eq!(resolved.0, "claude:acc2:org2");
        assert_eq!(
            enabled().await,
            (false, false, false),
            "banned accounts stop"
        );
        let fresh: String = conn
            .query_one("SELECT status FROM accounts WHERE id = 'fresh'", &[])
            .await
            .expect("fresh")
            .get(0);
        assert_eq!(fresh, "active", "evidence of the slot's previous account");

        for (node_type, id, account) in [
            ("claude_vm", "c1", None),
            ("claude_vm", "c2", Some("claude:acc2:org2")),
            ("claude_vm", "c3", None),
            ("codex_vm", "x1", None),
        ] {
            let undone = store
                .remediation()
                .finish_manual_enable(node_type, id, account)
                .await
                .expect("manual enable")
                .publish(store.cache().as_ref());
            assert!(undone, "{id}");
        }
        host.call("enable", json!({ "id": "g1" })).await.unwrap();
        gemini_sync.manual_enabled("g1").await;
        prefs
            .patch(
                "g1",
                &Map::from_iter([("schedulable".to_owned(), json!(true))]),
            )
            .unwrap();
        assert_eq!(enabled().await, (true, true, true));

        reconciler.run_reconciler_once().await.expect("second pass");
        assert_eq!(
            enabled().await,
            (true, true, true),
            "old evidence must not undo a manual enable"
        );
        assert_eq!(by_org().await, (true, true, true));

        ban(store.now_ms() + 1_000).await;
        reconciler.run_reconciler_once().await.expect("third pass");
        assert_eq!(
            enabled().await,
            (false, false, false),
            "new evidence stops again"
        );

        drop(conn);
        let _ = admin
            .get()
            .await
            .expect("admin conn")
            .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
            .await;
    }

    fn admin_auth() -> AuthContext {
        AuthContext {
            scope: None,
            kind: AuthKind::Master,
            user: Some("master".into()),
            role: Some("admin".into()),
            user_id: None,
            vm_create_quota: None,
            buyer_owner: None,
            token: String::new(),
        }
    }

    fn panel_meta(method: &str, path: &str) -> RequestMeta {
        RequestMeta {
            method: method.into(),
            raw_url: path.into(),
            path: path.into(),
            search: String::new(),
            headers: NodeHeaders::default(),
            remote_addr: None,
            encrypted: false,
        }
    }

    fn proxy_list_app(
        svc: Arc<ProxyService>,
        gemini: Arc<dyn vm2_panel::p7::GeminiInventory>,
    ) -> axum::Router {
        use vm2_panel::p7::{DefaultRouting, NoSchedulerHooks, NoSlotViews, P7Deps};
        use vm2_panel::store::{MemorySessions, MemorySettings, MemoryUsers};
        let pool = gateway_store::build_pg_pool("postgresql://localhost/unused", 1).unwrap();
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig::from_env(),
            vm2_store::secure::SecretBox::new(None),
        );
        let state = vm2_panel::PanelStateBuilder::new(
            vm2_panel::PanelConfig::default(),
            Arc::new(MemorySettings::new()),
            Arc::new(MemoryUsers::new()),
            Arc::new(MemorySessions::new()),
        )
        .p7(Arc::new(P7Deps {
            store,
            slots: Arc::new(NoSlotViews),
            gemini,
            scheduler: Arc::new(NoSchedulerHooks),
            routing: Arc::new(DefaultRouting),
            proxies: Some(svc),
            cluster: None,
            cluster_cache: Default::default(),
            machines: None,
        }))
        .build();
        let (_, path, handler) = vm2_panel::handlers::proxies::handlers()
            .into_iter()
            .find(|(_, path, _)| *path == "/api/panel/proxies")
            .unwrap();
        axum::Router::new().route(path, handler).with_state(state)
    }

    async fn get_proxies(
        app: &axum::Router,
        auth: AuthContext,
        search: &str,
    ) -> axum::response::Response {
        use tower::ServiceExt;
        let path = "/api/panel/proxies";
        let mut meta = panel_meta("GET", path);
        meta.search = search.to_owned();
        let req = http::Request::get(format!("{path}{search}"))
            .extension(meta)
            .extension(auth)
            .body(axum::body::Body::empty())
            .unwrap();
        app.clone().oneshot(req).await.unwrap()
    }

    fn proxy_row_for_list(id: &str) -> JsObject {
        JsObject::new()
            .with("id", id)
            .with("host", "relay.example")
            .with("port", 1080.0)
            .with("scheme", "socks5")
            .with("enabled", true)
            .with("status", "ok")
    }

    #[tokio::test]
    async fn proxy_list_without_inventory_preserves_vm_binding_and_hides_unknown_gemini_usage() {
        let (svc, _) = make_proxy_service(vec![proxy_row_for_list("px-one")]);
        svc.ctl
            .lock()
            .await
            .pool
            .update_config(&JsObject::new().with("bind_limit", 1.0))
            .unwrap();
        let app = proxy_list_app(svc.clone(), Arc::new(vm2_panel::p7::NoGemini));
        svc.ctl.lock().await.slots = SharedSlots::new(
            Box::new(vm2_slot::exit_control::MemSlots::default()),
            Arc::new(|| 0),
        );
        for (id, platform) in [("vm-a", "claude"), ("vm-b", "codex")] {
            let (status, body) = resp_json(get_proxies(&app, admin_auth(), "").await).await;
            assert_eq!(status, http::StatusCode::OK);
            let row = &body["data"]["proxies"][0];
            assert_eq!(row["seats"]["gemini"], json!({"used":null,"limit":1}));
            assert_eq!(row["eligibility"]["gemini"]["selectable"], false);
            assert!(
                row["eligibility"]["gemini"]["reason"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty())
            );
            assert_eq!(row["seats"]["claude_codex"], json!({"used":0,"limit":1}));
            assert_eq!(
                row["eligibility"][platform],
                json!({"selectable":true,"reason":null})
            );
            let mut ctl = svc.write_pool().await;
            let slot =
                |name: &str, family: &str| JsObject::new().with("id", name).with("family", family);
            ctl.slots.put(id, slot(id, platform));
            ctl.explicit_bind("px-one", id, "admin").unwrap();
            drop(ctl);
            let (_, body) = resp_json(get_proxies(&app, admin_auth(), "").await).await;
            let full = &body["data"]["proxies"][0];
            assert_eq!(full["seats"]["claude_codex"]["used"], 1);
            for other in ["claude", "codex"] {
                assert_eq!(full["eligibility"][other]["selectable"], false);
                let mut ctl = svc.write_pool().await;
                ctl.slots.put(other, slot(other, other));
                assert_eq!(
                    ctl.explicit_bind("px-one", other, "admin")
                        .unwrap_err()
                        .to_string(),
                    "proxy_bind_limit"
                );
            }
            svc.write_pool().await.pool.pool.unbind_vm(id);
        }
    }

    #[tokio::test]
    async fn proxy_list_matches_gemini_create_with_independent_seats() {
        let (svc, _) = make_proxy_service(vec![
            proxy_row_for_list("px-free").with("bound_vm_id", "vm-first"),
            proxy_row_for_list("px-fail").with("status", "fail"),
            proxy_row_for_list("px-dead").with("status", "dead"),
            proxy_row_for_list("px-off").with("enabled", false),
            proxy_row_for_list("px-v6").with("host", std::net::Ipv6Addr::LOCALHOST.to_string()),
            proxy_row_for_list("px-local").with("scheme", "local"),
            proxy_row_for_list("px-http")
                .with("scheme", "http")
                .with("status", "unknown"),
        ]);
        svc.ctl
            .lock()
            .await
            .pool
            .update_config(
                &JsObject::new()
                    .with("bind_limit", 1.0)
                    .with("ipv6_enabled", true),
            )
            .unwrap();
        let host = Arc::new(FakeGeminiHost {
            env: None,
            credential: None,
            fail_create: false,
            created_payloads: Default::default(),
        });
        let panel = make_gemini_panel(svc.clone(), host.clone());
        let app = proxy_list_app(svc, panel.clone());
        let (_, body) = resp_json(get_proxies(&app, admin_auth(), "").await).await;
        let rows = body["data"]["proxies"].as_array().unwrap();
        assert_eq!(rows.len(), 7);
        for row in rows {
            let id = row["id"].as_str().unwrap();
            let choice = &row["eligibility"]["gemini"];
            assert_eq!(row["seats"]["gemini"], json!({"used":0,"limit":1}));
            let allowed = matches!(id, "px-free" | "px-http");
            assert_eq!(choice["selectable"], allowed, "{id}");
            assert_eq!(choice["reason"].is_null(), allowed);
            let path = "/api/panel/gemini/environments";
            let res = vm2_gemini_admin::axum_routes::dispatch_buffered(
                &panel,
                &panel_meta("POST", path),
                Some(&admin_auth()),
                "POST",
                path,
                serde_json::to_vec(&json!({"name":"test", "proxy_id":id})).unwrap(),
            )
            .await;
            assert_eq!(res.status().is_success(), allowed, "{id} {}", res.status());
        }
        assert_eq!(host.created_payloads.lock().len(), 2);
        assert_eq!(rows[0]["eligibility"]["claude"]["selectable"], false);
        assert_eq!(rows[0]["eligibility"]["codex"]["selectable"], false);
        assert_eq!(rows[1]["eligibility"]["claude"]["selectable"], true);
        assert_eq!(rows[1]["eligibility"]["codex"]["selectable"], false);
        assert_eq!(rows[4]["eligibility"]["codex"]["selectable"], true);
    }

    #[tokio::test]
    async fn proxy_list_scopes_tenant_rows_and_binding_details_before_paging() {
        let (svc, _) = make_proxy_service(vec![
            proxy_row_for_list("px-other").with("owner_user_id", "other"),
            proxy_row_for_list("px-mine")
                .with("owner_user_id", "mine")
                .with("bound_vm_id", "foreign-vm"),
        ]);
        svc.ctl
            .lock()
            .await
            .pool
            .update_config(&JsObject::new().with("bind_limit", 1.0))
            .unwrap();
        let app = proxy_list_app(svc, Arc::new(vm2_panel::p7::NoGemini));
        let tenant = AuthContext {
            kind: AuthKind::Session,
            role: Some("user".into()),
            user_id: Some("mine".into()),
            ..admin_auth()
        };
        let (_, body) = resp_json(get_proxies(&app, tenant.clone(), "?limit=1").await).await;
        assert_eq!(body["data"]["pagination"]["total"], 1);
        assert_eq!(body["data"]["proxies"][0]["id"], "px-mine");
        let text = body.to_string();
        for forbidden in ["px-other", "foreign-vm", "username", "password", "\"url\""] {
            assert!(!text.contains(forbidden), "{forbidden}");
        }
        let mine = &body["data"]["proxies"][0];
        assert_eq!(mine["seats"]["claude_codex"], json!({"used":1,"limit":1}));
        assert_eq!(mine["eligibility"]["codex"]["selectable"], false);
        let (_, hidden) = resp_json(get_proxies(&app, tenant, "?q=foreign-vm&limit=1").await).await;
        assert_eq!(hidden["data"]["pagination"]["total"], 0);
        let (_, all) = resp_json(get_proxies(&app, admin_auth(), "").await).await;
        assert_eq!(all["data"]["proxies"][1]["bound_vm_id"], "foreign-vm");
    }

    async fn check_slow_proxy_inventory(delay_ms: u64) {
        struct DelayedList(Duration, AtomicUsize);
        #[async_trait]
        impl HostApi for DelayedList {
            async fn call(&self, op: &str, _: Value) -> Result<Value, PanelError> {
                assert_eq!(op, "list");
                self.1.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(self.0).await;
                Ok(json!({"environments":[{"id":"active","proxy_id":"px-used"}]}))
            }
        }
        let host = Arc::new(DelayedList(
            Duration::from_millis(delay_ms),
            AtomicUsize::new(0),
        ));
        let (svc, _) = make_proxy_service(vec![
            proxy_row_for_list("px-used"),
            proxy_row_for_list("px-free"),
        ]);
        svc.ctl
            .lock()
            .await
            .pool
            .update_config(&JsObject::new().with("bind_limit", 1.0))
            .unwrap();
        let panel = Arc::new(GeminiPanel::new(GeminiPanelDeps::new(
            host.clone(),
            Arc::new(StubMaintenance),
        )));
        let app = proxy_list_app(svc, panel);
        let start = tokio::time::Instant::now();
        for at in [0, 60, delay_ms + 5, delay_ms + 100, delay_ms + 500] {
            tokio::time::sleep_until(start + Duration::from_millis(at)).await;
            let opened = tokio::time::Instant::now();
            let (status, body) = resp_json(get_proxies(&app, admin_auth(), "").await).await;
            assert_eq!(status, http::StatusCode::OK);
            assert!(opened.elapsed() <= Duration::from_millis(55));
            let rows = &body["data"]["proxies"];
            assert_eq!(rows[0]["eligibility"]["claude"]["selectable"], true);
            if at < delay_ms {
                assert_eq!(rows[0]["seats"]["gemini"]["used"], Value::Null);
                assert_eq!(rows[1]["eligibility"]["gemini"]["selectable"], false);
                continue;
            }
            assert_eq!(
                rows[0]["seats"]["gemini"]["used"], 1,
                "delay={delay_ms} at={at}"
            );
            assert_eq!(rows[0]["eligibility"]["gemini"]["selectable"], false);
            assert_eq!(rows[1]["seats"]["gemini"]["used"], 0);
            assert_eq!(
                rows[1]["eligibility"]["gemini"],
                json!({"selectable":true,"reason":null})
            );
        }
        assert_eq!(host.1.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn proxy_list_retains_150ms_inventory() {
        check_slow_proxy_inventory(150).await;
    }

    #[tokio::test(start_paused = true)]
    async fn proxy_list_retains_450ms_inventory() {
        check_slow_proxy_inventory(450).await;
    }

    #[tokio::test(start_paused = true)]
    async fn proxy_list_bounds_slow_inventory_and_recovers_without_leaking_env_ids() {
        struct SlowList(AtomicUsize);
        #[async_trait]
        impl HostApi for SlowList {
            async fn call(&self, op: &str, _: Value) -> Result<Value, PanelError> {
                assert_eq!(op, "list");
                if self.0.fetch_add(1, Ordering::Relaxed) == 0 {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                }
                Ok(json!({"environments":[
                    {"id":"hidden-a", "auth_state":"authorized", "proxy_id":"px-used"},
                    {"id":"hidden-b", "auth_state":"disabled", "proxy_id":"px-free"}
                ]}))
            }
        }
        let host = Arc::new(SlowList(AtomicUsize::new(0)));
        let first = std::net::Ipv4Addr::LOCALHOST;
        let second = std::net::Ipv4Addr::from_bits(first.to_bits() + 1);
        let (svc, _) = make_proxy_service(vec![
            proxy_row_for_list("px-used").with("geo_ip", first.to_string()),
            proxy_row_for_list("px-free"),
            proxy_row_for_list("px-same").with("geo_ip", second.to_string()),
        ]);
        svc.ctl
            .lock()
            .await
            .pool
            .update_config(&JsObject::new().with("bind_limit", 1.0))
            .unwrap();
        let mut deps = GeminiPanelDeps::new(host.clone(), Arc::new(StubMaintenance));
        deps.proxy_pool = Some(Arc::new(ServiceProxyView::new(svc.clone())));
        let panel = Arc::new(GeminiPanel::new(deps));
        let app = proxy_list_app(svc, panel.clone());
        let now = tokio::time::Instant::now();
        let responses =
            futures_util::future::join_all((0..16).map(|_| get_proxies(&app, admin_auth(), "")))
                .await;
        assert!(now.elapsed() < Duration::from_millis(100));
        for response in responses {
            let (status, body) = resp_json(response).await;
            assert_eq!(status, http::StatusCode::OK);
            let row = &body["data"]["proxies"][0];
            assert_eq!(row["seats"]["gemini"], json!({"used":null,"limit":1}));
            assert_eq!(row["eligibility"]["claude"]["selectable"], true);
            assert_eq!(row["eligibility"]["gemini"]["selectable"], false);
        }
        assert_eq!(host.0.load(Ordering::Relaxed), 1);
        tokio::time::advance(Duration::from_secs(2)).await;
        let (_, body) = resp_json(get_proxies(&app, admin_auth(), "").await).await;
        assert!(!body.to_string().contains("hidden-"));
        let rows = &body["data"]["proxies"];
        assert_eq!(rows[0]["seats"]["gemini"]["used"], 1);
        assert_eq!(rows[0]["eligibility"]["gemini"]["selectable"], false);
        assert_eq!(rows[1]["seats"]["gemini"]["used"], 0);
        assert_eq!(rows[1]["eligibility"]["gemini"]["selectable"], true);
        let (_, body) =
            resp_json(get_proxies(&app, admin_auth(), "?q=px-same&limit=1").await).await;
        let conflict = &body["data"]["proxies"][0];
        assert_eq!(conflict["seats"]["gemini"]["used"], 0);
        assert_eq!(conflict["eligibility"]["gemini"]["selectable"], false);
        let path = "/api/panel/gemini/environments";
        let (_, body) = resp_json(
            vm2_gemini_admin::axum_routes::dispatch_buffered(
                &panel,
                &panel_meta("POST", path),
                Some(&admin_auth()),
                "POST",
                path,
                br#"{"name":"test","proxy_id":"px-same"}"#.to_vec(),
            )
            .await,
        )
        .await;
        assert_eq!(body["error"]["code"], "gemini_proxy_slash24_conflict");
    }

    async fn resp_json(resp: axum::response::Response) -> (axum::http::StatusCode, Value) {
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    fn sample_oauth_package(proxy: Value) -> Value {
        json!({
            "type": "vm2api-vm-package",
            "version": 2,
            "stateless": true,
            "vm": {
                "name": "gem-test",
                "platform": "gemini",
                "family": "gemini",
                "runtime_type": "host",
                "auth_method": "oauth",
                "schedulable": true
            },
            "account": {
                "email": "gem@example.com"
            },
            "proxy": proxy,
            "environment": null,
            "credential": {
                "platform": "gemini",
                "auth_method": "oauth",
                "data": {
                    "refresh_token": "1//0test-refresh-token-value",
                    "email": "gem@example.com"
                }
            }
        })
    }

    #[tokio::test]
    async fn gemini_creation_uses_its_own_seats_on_a_full_vm_proxy() {
        let row = make_proxy_row(
            "px-mixed",
            "socks5",
            "relay.example.org",
            1080.0,
            None,
            None,
            None,
            false,
            false,
            None,
            &[],
        );
        let (svc, _) = make_proxy_service(vec![row]);
        {
            let mut ctl = svc.write_pool().await;
            ctl.pool
                .update_config(&JsObject::new().with("bind_limit", 2.0))
                .unwrap();
            ctl.pool.pool.bind("px-mixed", "claude", false).unwrap();
            ctl.pool.pool.bind("px-mixed", "codex", false).unwrap();
            assert_eq!(ctl.pool.pool.open_seats(None), 0);
        }
        let host = Arc::new(FakeGeminiHost {
            env: None,
            credential: None,
            fail_create: false,
            created_payloads: Default::default(),
        });
        let panel = make_gemini_panel(svc.clone(), host.clone());
        let req = vm2_gemini_admin::PanelRequest::new("POST", "/api/panel/gemini/environments")
            .with_body(r#"{"name":"mixed","auto_allocate_proxy":true}"#);
        let answer = panel.handle(&req).await.unwrap();
        assert_eq!(answer.status, 200);
        assert_eq!(host.created_payloads.lock()[0]["proxy_id"], "px-mixed");
        let view = ServiceProxyView::new(svc);
        let public = view.proxy_row(None, "px-mixed").unwrap();
        assert_eq!(public["bound_vm_ids"], json!(["claude", "codex"]));
        assert!(view.proxy_row(Some("other"), "px-mixed").is_none());
        for field in ["username", "password", "url", "raw"] {
            assert!(public.get(field).is_none());
        }
    }

    #[tokio::test]
    async fn gemini_live_and_snapshot_limits_ignore_legacy_config() {
        let (svc, _) = make_proxy_service(Vec::new());
        let view = ServiceProxyView::new(svc.clone());
        for (limit, expected) in [
            (None, vm2_slot::exit::MAX_VMS_PER_PROXY),
            (Some(7.0), 7.0),
            (Some(1.0), 1.0),
        ] {
            let mut config = JsObject::new()
                .with("bind_limit_codex", 1.0)
                .with("bind_limit_gemini", 1.0);
            if let Some(limit) = limit {
                config.set("bind_limit", limit);
            }
            svc.ctl.lock().await.pool.config = config;
            let copy = view.snapshot(Duration::from_secs(1)).await.unwrap();
            assert_eq!(view.bind_limit_gemini(), Some(expected));
            assert_eq!(copy.bind_limit_gemini(), Some(expected));
        }
    }

    /// Blocker 1 (2.0.233 cutover): the inventory's proxy lookups each took `ProxyService.ctl`
    /// (FIFO, held by the prober and panel writes across their PostgreSQL save) through
    /// `block_in_place` + a 5 s wait, once per environment. `snapshot()` takes the lock ONCE per
    /// load; when the lock stays busy past the wait it renders from the previous copy instead of
    /// queueing, and every lookup on the copy is answered from memory.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn inventory_pool_snapshot_takes_the_lock_once_and_never_queues_behind_a_busy_save() {
        let rows: Vec<JsObject> = (0..1_085)
            .map(|i| {
                make_proxy_row(
                    &format!("px-{i}"),
                    "socks5",
                    "198.51.100.7",
                    1_000.0 + i as f64,
                    Some("u"),
                    Some("p"),
                    Some(&format!("lbl-{i}")),
                    false,
                    false,
                    (i % 2 == 0).then_some("owner-a"),
                    &[],
                )
            })
            .collect();
        let (svc, _pers) = make_proxy_service(rows);
        let view = ServiceProxyView::new(svc.clone());

        let started = std::time::Instant::now();
        let copy = view
            .snapshot(Duration::from_millis(1_500))
            .await
            .expect("copy");
        let first_ms = started.elapsed().as_millis();
        assert_eq!(copy.proxies(Some("owner-a")).len(), 543);
        assert_eq!(copy.proxies(None).len(), 542);
        let auth = copy.with_auth("px-3").expect("row");
        assert_eq!(auth["username"], json!("u"), "{auth}");
        assert_eq!(copy.label_of("px-3"), Some(Some("lbl-3".to_owned())));
        assert_eq!(copy.label_of("px-missing"), Some(None));
        assert!(copy.bind_limit_gemini().is_some());

        // A prober / panel write holds the pool lock across a slow save: the next load waits at
        // most its bound and renders from the previous copy; it does not queue behind the save.
        let held = svc.ctl.lock().await;
        let started = std::time::Instant::now();
        let again = view
            .snapshot(Duration::from_millis(100))
            .await
            .expect("previous copy");
        let busy_ms = started.elapsed().as_millis();
        assert!(
            busy_ms < 1_000,
            "queued behind the held pool lock: {busy_ms} ms"
        );
        assert_eq!(again.proxies(Some("owner-a")).len(), 543);
        drop(held);
        eprintln!(
            "BENCH gemini pool snapshot proxies=1085: first copy={first_ms}ms, lock held -> \
             previous copy in {busy_ms}ms (bound 100ms)"
        );
    }

    #[tokio::test]
    async fn p1_list_overlaps_save_and_never_reuses_a_revoked_owner() {
        let rows = ["old", "new"].map(|id| {
            make_proxy_row(
                id,
                "socks5",
                "198.51.100.7",
                1080.0,
                None,
                None,
                None,
                false,
                false,
                Some(id),
                &[],
            )
        });
        let (svc, _) = make_proxy_service(rows.to_vec());
        let mut first = svc.write_pool().await;
        first.pool.remove("old").unwrap();
        assert!(first.rows_changed());
        let read = || async {
            tokio::time::timeout(Duration::from_secs(1), svc.list_copy())
                .await
                .expect("list queued behind persistence")
        };
        let (a, b) = tokio::join!(read(), read());
        assert!(Arc::ptr_eq(&a, &b));
        assert_eq!(a.rows.len(), 2);
        drop(first);

        let (ready, started) = tokio::sync::oneshot::channel();
        let writer = tokio::spawn({
            let svc = svc.clone();
            async move {
                let _guard = svc.write_pool().await;
                ready.send(()).unwrap();
                std::future::pending::<()>().await;
            }
        });
        started.await.unwrap();
        let during = read().await;
        assert_eq!(during.rows.len(), 1);
        assert_eq!(
            during.rows[0].get("id").and_then(JsValue::as_str),
            Some("new")
        );
        writer.abort();
        assert!(writer.await.unwrap_err().is_cancelled());
        svc.ctl.lock().await.pool.remove("new").unwrap();
        assert!(read().await.rows.is_empty());
    }

    /// R25 P2-2: `last_copy` only moves forward. A reader that copied the pool, then lost the
    /// CPU while a write and a newer read landed, cannot bring the older rows back when it resumes.
    #[tokio::test]
    async fn r25_p2_2_a_preempted_stale_reader_cannot_overwrite_a_newer_pool_copy() {
        let rows: Vec<JsObject> = (0..3)
            .map(|i| {
                make_proxy_row(
                    &format!("px-{i}"),
                    "socks5",
                    "198.51.100.7",
                    1_000.0 + i as f64,
                    None,
                    None,
                    None,
                    false,
                    false,
                    None,
                    &[],
                )
            })
            .collect();
        let (svc, _pers) = make_proxy_service(rows);
        // The stale reader copies under `ctl`, then is preempted before publishing.
        let stale = {
            let ctl = svc.ctl.lock().await;
            svc.copy_locked(&ctl)
        };
        assert_eq!(stale.rows.len(), 3);
        // Meanwhile a write removes a row and a newer reader publishes its copy.
        svc.ctl.lock().await.pool.remove("px-0").expect("remove");
        let newer = svc.pool_copy(Duration::from_millis(500)).await;
        assert_eq!(newer.rows.len(), 2);
        // The stale reader resumes: its older copy is refused.
        assert!(
            !svc.publish_copy(stale),
            "an older copy must not replace a newer one"
        );
        // A contended read answers the newer copy.
        let held = svc.ctl.lock().await;
        let fallback = svc.pool_copy(Duration::from_millis(20)).await;
        drop(held);
        assert!(Arc::ptr_eq(&fallback, &newer));
        assert_eq!(fallback.rows.len(), 2);
    }

    struct EmptySlotData;
    #[async_trait]
    impl vm2_panel::handlers::slots::SlotDataSource for EmptySlotData {
        async fn records(&self) -> Vec<Value> {
            Vec::new()
        }
        async fn inputs(
            &self,
            _records: &[Value],
            _bypass: bool,
        ) -> vm2_panel::handlers::slots::view::ListInputs {
            vm2_panel::handlers::slots::view::ListInputs::default()
        }
    }

    /// Blocker 2 (2.0.233 cutover, `/vms` `pool=` 1.1-17.8 s, slot diagnose 5.5-6 s): the `/vms`
    /// pool phase and `diagnose` read the pool through `ProxyService::pool_copy`, which waits at
    /// most its bound for `ctl` (held by the prober / exit writes across their PostgreSQL save)
    /// and then answers the last copy, and the 1085 public views are built off the lock.
    #[tokio::test(start_paused = true)]
    async fn vms_pool_phase_reads_the_pool_without_queueing_behind_a_held_pool_lock() {
        let rows: Vec<JsObject> = (0..1_085)
            .map(|i| {
                make_proxy_row(
                    &format!("px-{i}"),
                    "socks5",
                    "198.51.100.7",
                    1_000.0 + i as f64,
                    None,
                    None,
                    None,
                    false,
                    false,
                    None,
                    &[],
                )
            })
            .collect();
        let (svc, _pers) = make_proxy_service(rows);
        let facts = Arc::new(crate::cp_wire::p10live::ProcessDashboardFacts {
            proxies: svc.clone(),
            slots: Arc::new(vm2_panel::services::NoSlots),
            cluster_nodes: Arc::new(StubNodes),
            started: std::time::Instant::now(),
            slot_data: Arc::new(EmptySlotData),
            host_memory: None,
        });

        let cold = facts.pool_snapshot_async().await.expect("pool snapshot");
        assert_eq!(cold["totals"]["total"], json!(1_085));

        // Make the in-progress write distinguishable from the last published copy.
        let wait = vm2_panel::handlers::proxies::POOL_READ_WAIT;
        let previous = svc.pool_copy(wait).await;
        let mut held = svc.ctl.lock().await;
        held.pool.remove("px-0").expect("remove px-0");

        // Tokio advances the lock timers together, excluding CPU time spent rendering
        // 8 x 1085 public views in spawn_blocking. An unbounded lock wait must fail here.
        let phases = futures_util::future::join_all((0..8).map(|_| {
            let f = facts.clone();
            tokio::spawn(async move { f.pool_snapshot_async().await })
        }));
        let (phases, ipv6_cfg) = tokio::time::timeout(wait * 2, async {
            tokio::join!(phases, svc.pool_copy(wait))
        })
        .await
        .expect("pool reads queued behind the held lock");
        for p in phases {
            let p = p.expect("join").expect("pool snapshot");
            assert_eq!(p["totals"]["total"], json!(1_085));
        }
        assert_eq!(ipv6_cfg.rows.len(), 1_085);
        assert!(Arc::ptr_eq(&ipv6_cfg, &previous));

        // A write the reader did not see while the lock was held shows up on the next free read.
        drop(held);
        let after = facts.pool_snapshot_async().await.expect("pool snapshot");
        assert_eq!(after["totals"]["total"], json!(1_084));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gemini_package_export_and_import_round_trip_preserves_proxy_and_label() {
        // 1. Export from source pool carrying SOCKS5 auth, label, and egress flags.
        let src_row = make_proxy_row(
            "px-src-1",
            "socks5",
            "203.0.113.10",
            1080.0,
            Some("u1"),
            Some("p1"),
            Some("us-gem-01"),
            true,
            true,
            None,
            &[],
        );
        let (src_svc, _src_persist) = make_proxy_service(vec![src_row]);
        let src_host = Arc::new(FakeGeminiHost {
            env: Some(json!({
                "id": "gemini-src-01",
                "name": "gem-src",
                "proxy_id": "px-src-1",
                "auth_state": "authorized",
                "auth_method": "oauth",
                "account": { "email": "gem@example.com" },
            })),
            credential: Some(json!({
                "auth_method": "oauth",
                "format": "antigravity_rt",
                "credential": {
                    "refresh_token": "1//0test-refresh-token-value",
                    "email": "gem@example.com",
                }
            })),
            fail_create: false,
            created_payloads: parking_lot::Mutex::new(Vec::new()),
        });
        let src_panel = make_gemini_panel(src_svc, src_host);
        let auth = admin_auth();
        let export_path = "/api/panel/gemini/environments/gemini-src-01/package";
        let (status, exported) = resp_json(
            vm2_gemini_admin::axum_routes::dispatch_buffered(
                &src_panel,
                &panel_meta("GET", export_path),
                Some(&auth),
                "GET",
                export_path,
                Vec::new(),
            )
            .await,
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
        let pkg = exported["data"].clone();
        assert_eq!(pkg["type"], "vm2api-vm-package");
        assert_eq!(pkg["proxy"]["kind"], "socks5");
        assert_eq!(pkg["proxy"]["host"], "203.0.113.10");
        assert_eq!(pkg["proxy"]["port"], 1080);
        assert_eq!(pkg["proxy"]["username"], "u1");
        assert_eq!(pkg["proxy"]["password"], "p1");
        assert_eq!(pkg["proxy"]["label"], "us-gem-01");
        assert_eq!(pkg["proxy"]["domain_forward"], true);
        assert_eq!(pkg["proxy"]["dns_disable_svcb_https"], true);

        // 2. Import that exact exported package into an empty target pool via the same buffered
        //    dispatcher that `POST /api/panel/vms/package` delegates to.
        let (dst_svc, dst_persist) = make_proxy_service(Vec::new());
        let dst_host = Arc::new(FakeGeminiHost {
            env: None,
            credential: None,
            fail_create: false,
            created_payloads: parking_lot::Mutex::new(Vec::new()),
        });
        let dst_panel = make_gemini_panel(Arc::clone(&dst_svc), Arc::clone(&dst_host));
        let (status, imported) = resp_json(
            vm2_gemini_admin::axum_routes::dispatch_buffered(
                &dst_panel,
                &panel_meta("POST", "/api/panel/vms/package"),
                Some(&auth),
                "POST",
                "/api/panel/gemini/package",
                serde_json::to_vec(&pkg).unwrap(),
            )
            .await,
        )
        .await;
        assert_eq!(
            status,
            axum::http::StatusCode::CREATED,
            "unexpected import response: {imported}"
        );
        assert_eq!(imported["data"]["platform"], "gemini");
        assert_eq!(imported["data"]["proxy_created"], true);

        // Verify in-memory pool row and persisted snapshot both carry proxy + label + flags.
        let ctl = dst_svc.ctl.lock().await;
        assert_eq!(ctl.pool.rows().len(), 1);
        let row = &ctl.pool.rows()[0];
        let created_id = row.get("id").unwrap().to_js_string();
        assert_eq!(row.get("scheme").unwrap().to_js_string(), "socks5");
        assert_eq!(row.get("host").unwrap().to_js_string(), "203.0.113.10");
        assert_eq!(row.get("port").and_then(JsValue::as_f64), Some(1080.0));
        assert_eq!(row.get("username").unwrap().to_js_string(), "u1");
        assert_eq!(row.get("password").unwrap().to_js_string(), "p1");
        assert_eq!(row.get("label").unwrap().to_js_string(), "us-gem-01");
        assert_eq!(row.get("domain_forward"), Some(&JsValue::Bool(true)));
        assert_eq!(
            row.get("dns_disable_svcb_https"),
            Some(&JsValue::Bool(true))
        );
        drop(ctl);

        {
            let saves = dst_persist.saves.lock();
            assert!(!saves.is_empty(), "proxy pool mutations must persist");
            let last_saved = saves.last().unwrap();
            assert_eq!(last_saved.len(), 1);
            assert_eq!(
                last_saved[0].get("domain_forward"),
                Some(&JsValue::Bool(true))
            );
            assert_eq!(
                last_saved[0].get("dns_disable_svcb_https"),
                Some(&JsValue::Bool(true))
            );
        }

        {
            let creates = dst_host.created_payloads.lock();
            assert_eq!(creates.len(), 1);
            assert_eq!(creates[0]["proxy_id"], created_id);
            assert_eq!(creates[0]["proxy_url"], "socks5h://u1:p1@203.0.113.10:1080");
        }

        // 3. HTTP inline proxy also creates and binds cleanly.
        let http_pkg = sample_oauth_package(json!({
            "kind": "http",
            "host": "198.51.100.20",
            "port": 8080,
            "label": "jp-http-01"
        }));
        let (status, http_res) = resp_json(
            vm2_gemini_admin::axum_routes::dispatch_buffered(
                &dst_panel,
                &panel_meta("POST", "/api/panel/gemini/package"),
                Some(&auth),
                "POST",
                "/api/panel/gemini/package",
                serde_json::to_vec(&http_pkg).unwrap(),
            )
            .await,
        )
        .await;
        assert_eq!(
            status,
            axum::http::StatusCode::CREATED,
            "unexpected http import response: {http_res}"
        );
        assert_eq!(http_res["data"]["proxy_created"], true);
        let creates = dst_host.created_payloads.lock();
        assert_eq!(creates.len(), 2);
        assert_eq!(creates[1]["proxy_url"], "http://198.51.100.20:8080");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gemini_package_import_reuses_existing_proxy_and_protects_bound_flags() {
        let existing = make_proxy_row(
            "px-exist",
            "socks5",
            "203.0.113.20",
            1080.0,
            Some("u2"),
            Some("p2"),
            Some("shared-exit"),
            false,
            false,
            None,
            &["vm-01"],
        );
        let (svc, persist) = make_proxy_service(vec![existing]);
        let host = Arc::new(FakeGeminiHost {
            env: None,
            credential: None,
            fail_create: false,
            created_payloads: parking_lot::Mutex::new(Vec::new()),
        });
        let panel = make_gemini_panel(Arc::clone(&svc), Arc::clone(&host));
        let auth = admin_auth();

        let pkg = sample_oauth_package(json!({
            "kind": "socks5",
            "host": "203.0.113.20",
            "port": 1080,
            "username": "u2",
            "password": "p2",
            "domain_forward": true,
            "dns_disable_svcb_https": true
        }));
        let (status, body) = resp_json(
            vm2_gemini_admin::axum_routes::dispatch_buffered(
                &panel,
                &panel_meta("POST", "/api/panel/gemini/package"),
                Some(&auth),
                "POST",
                "/api/panel/gemini/package",
                serde_json::to_vec(&pkg).unwrap(),
            )
            .await,
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::CREATED, "{body}");
        assert_eq!(body["data"]["proxy_created"], false);
        assert_eq!(host.created_payloads.lock()[0]["proxy_id"], "px-exist");

        let ctl = svc.ctl.lock().await;
        assert_eq!(ctl.pool.rows().len(), 1);
        assert_eq!(
            ctl.pool.rows()[0].get("domain_forward"),
            Some(&JsValue::Bool(false))
        );
        assert_eq!(
            ctl.pool.rows()[0].get("dns_disable_svcb_https"),
            Some(&JsValue::Bool(false))
        );
        assert!(persist.saves.lock().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gemini_package_import_enforces_proxy_tenant_ownership_via_find_socks() {
        let tenant_row = make_proxy_row(
            "px-tenant-a",
            "socks5",
            "203.0.113.30",
            1080.0,
            None,
            None,
            None,
            false,
            false,
            Some("tenant-a"),
            &[],
        );
        let (svc, _persist) = make_proxy_service(vec![tenant_row]);
        let host = Arc::new(FakeGeminiHost {
            env: None,
            credential: None,
            fail_create: false,
            created_payloads: parking_lot::Mutex::new(Vec::new()),
        });
        let panel = make_gemini_panel(Arc::clone(&svc), Arc::clone(&host));
        let auth = admin_auth();

        let pkg = sample_oauth_package(json!({
            "kind": "socks5",
            "host": "203.0.113.30",
            "port": 1080
        }));
        let (status, body) = resp_json(
            vm2_gemini_admin::axum_routes::dispatch_buffered(
                &panel,
                &panel_meta("POST", "/api/panel/gemini/package"),
                Some(&auth),
                "POST",
                "/api/panel/gemini/package",
                serde_json::to_vec(&pkg).unwrap(),
            )
            .await,
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"]["code"], "proxy_forbidden");
        assert!(host.created_payloads.lock().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gemini_auto_allocation_skips_the_degraded_pool() {
        let row = |id: &str, host: &str| {
            make_proxy_row(
                id,
                "socks5",
                host,
                1080.0,
                None,
                None,
                None,
                false,
                false,
                None,
                &[],
            )
        };
        let (svc, _persist) =
            make_proxy_service(vec![row("px-a", "192.0.2.1"), row("px-b", "192.0.2.2")]);
        let host = Arc::new(FakeGeminiHost {
            env: None,
            credential: None,
            fail_create: false,
            created_payloads: parking_lot::Mutex::new(Vec::new()),
        });
        let panel = make_gemini_panel(Arc::clone(&svc), Arc::clone(&host));
        let auth = admin_auth();
        let mut pkg = sample_oauth_package(Value::Null);
        pkg.as_object_mut().unwrap().remove("proxy");
        let body = json!({ "package": pkg, "auto_allocate_proxy": true });
        for (listed, picked) in [(vec!["px-a", "px-b"], None), (vec!["px-a"], Some("px-b"))] {
            let ids: Vec<JsValue> = listed.into_iter().map(JsValue::from).collect();
            svc.ctl
                .lock()
                .await
                .pool
                .update_config(&JsObject::new().with("degraded_pool_ids", ids))
                .unwrap();
            let (status, answer) = resp_json(
                vm2_gemini_admin::axum_routes::dispatch_buffered(
                    &panel,
                    &panel_meta("POST", "/api/panel/gemini/package"),
                    Some(&auth),
                    "POST",
                    "/api/panel/gemini/package",
                    serde_json::to_vec(&body).unwrap(),
                )
                .await,
            )
            .await;
            assert_eq!(status.is_success(), picked.is_some(), "{answer}");
            let created = host.created_payloads.lock();
            let used = created.first().and_then(|p| p["proxy_id"].as_str());
            assert_eq!(used, picked);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gemini_package_import_rolls_back_created_proxy_on_host_create_failure() {
        let (svc, persist) = make_proxy_service(Vec::new());
        let host = Arc::new(FakeGeminiHost {
            env: None,
            credential: None,
            fail_create: true,
            created_payloads: parking_lot::Mutex::new(Vec::new()),
        });
        let panel = make_gemini_panel(Arc::clone(&svc), Arc::clone(&host));
        let auth = admin_auth();

        let pkg = sample_oauth_package(json!({
            "kind": "socks5",
            "host": "203.0.113.40",
            "port": 1080,
            "label": "rollback-me"
        }));
        let (status, _body) = resp_json(
            vm2_gemini_admin::axum_routes::dispatch_buffered(
                &panel,
                &panel_meta("POST", "/api/panel/gemini/package"),
                Some(&auth),
                "POST",
                "/api/panel/gemini/package",
                serde_json::to_vec(&pkg).unwrap(),
            )
            .await,
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::SERVICE_UNAVAILABLE);

        let ctl = svc.ctl.lock().await;
        assert!(
            ctl.pool.rows().is_empty(),
            "failed import must remove newly created proxy from pool"
        );
        let saves = persist.saves.lock();
        assert!(saves.len() >= 2, "expected save on create and on rollback");
        assert!(
            saves.last().unwrap().is_empty(),
            "rollback removal must be persisted"
        );
    }

    #[test]
    fn live_node_and_seat_snapshot_and_catalog_quota_status_fix_4343() {
        use scheduler_proto::{
            LiveNodeSnapshot, MainPoolKind, NodeKey, NodeType, PoolAvailabilityState,
            RestrictReason,
        };
        use vm2_panel::streams::{SeatSnapshot, build_seat_frame};

        let mut node = LiveNodeSnapshot {
            node_key: NodeKey::new("gemini_env:gemini-001"),
            node_type: NodeType::GeminiEnv,
            node_id: "gemini-001".into(),
            enabled: true,
            schedulable: true,
            unschedulable_reason: None,
            in_flight: 2,
            external_in_flight: 0,
            effective_in_flight: 2,
            max_concurrency: 20,
            effective_max_concurrency: 8,
            sticky_overflow: 0,
            sticky_overflow_usable: 0,
            sticky_overflow_limit: None,
            kernel_busy: false,
            kernel_ready_slots: None,
            active_sessions: 0,
            max_sessions: 20,
            active_primary_sessions: 0,
            max_primary_sessions: 0,
            online_sessions: Some(0),
            held_sessions: Some(0),
            max_subagents_per_session: None,
            sessions: Vec::new(),
            session_queue_depth: 0,
            recent_rpm: 0,
            weight_tier: 5,
            openai_degraded: None,
            sub_weight: 0,
            quota_util_5h_pct: 0.0,
            quota_util_7d_pct: 0.0,
            quota_reset_7d_at_ms: None,
            sink_seq: 0,
            consecutive_failures: 0,
            probe_in_flight: false,
            permanent_unschedulable: false,
            permanent_reason: None,
            node_cooldown_until_ms: 0,
            cooldown_left_ms: 0,
            node_cooldown_reason: None,
            active_model_cooldowns: 0,
            model_cooldowns: Vec::new(),
            availability_state: PoolAvailabilityState::Available,
            restricted: false,
            restrict_reasons: Vec::new(),
            unavailable_reasons: Vec::new(),
            effective_sub_weight: 0,
            main_pool: Some(MainPoolKind::Google),
            restriction_until_ms: None,
            health_verdict: None,
            health_mode: None,
        };
        let rest = environment_restriction_of(Some(&node), 1_000);
        assert_eq!(rest["liveNode"]["effective_max_concurrency"], json!(8));
        assert_eq!(rest["liveNode"]["max_concurrency"], json!(20));

        node.in_flight = 1;
        node.max_concurrency = 4;
        node.effective_max_concurrency = 1;
        node.restricted = true;
        node.restrict_reasons = vec![RestrictReason::SeatsFull];
        let live_json = json!({
            "global_queue_depth": 0,
            "queue_max": 50,
            "pools": [
                {
                    "pool_id": "google-main",
                    "main_pool": "google",
                    "enabled": true,
                    "queue_depth": 0,
                    "ranked_nodes": [
                        { "node_key": "gemini_env:gemini-001", "rank": 1 }
                    ]
                }
            ],
            "nodes": [serde_json::to_value(&node).unwrap()]
        });
        let seat_map = crate::cp_wire::p10live::seat_snapshot(Some(&live_json), 50.0);
        let gemini_seat = seat_map["gemini_seats"]["gemini-001"].clone();
        assert_eq!(gemini_seat["seats_used"], json!(1));
        assert_eq!(gemini_seat["seats_max"], json!(1));
        assert_eq!(gemini_seat["inflight"], json!(1));
        assert_eq!(gemini_seat["schedule_rank"], json!(1));
        assert_eq!(gemini_seat["schedule_rank_reason"], json!("eligible"));
        assert_eq!(gemini_seat["main_pool"], json!("google"));
        assert_eq!(gemini_seat["restrict_reasons"], json!(["concurrency_full"]));

        let snap = SeatSnapshot::from_value(&Value::Object(seat_map));
        let admin_frame = build_seat_frame(&snap, None, 1_000);
        assert_eq!(admin_frame["gemini_seats"]["gemini-001"], gemini_seat);
        let tenant_visible = std::collections::HashSet::from(["gemini-001".to_owned()]);
        let tenant_frame = build_seat_frame(&snap, Some(&tenant_visible), 1_000);
        assert!(tenant_frame.get("gemini_seats").is_none());

        let catalog = GeminiEnvCatalog {
            policy: Arc::new(vm2_catalog::Live::new(
                vm2_catalog::gemini_policy::policy::ModelPolicy::seed(),
            )),
        };
        let now_ms = 1_765_000_000_000_i64;
        let account = json!({
            "state": "ok",
            "usage_source": "agy_usage",
            "usage_probed_at": "2025-12-06T05:45:40.000Z",
            "models": ["gemini-4-neon-low", "gemini-4-neon-high"],
            "quota_groups": [
                {
                    "name": "Gemini",
                    "windows": [
                        { "id": "gemini-5h", "period": "5h", "remaining_fraction": 0.9, "reset_at": "2025-12-06T06:46:40.000Z" }
                    ]
                }
            ]
        });
        let qs = catalog.quota_status(
            Some(&account),
            &["gemini-4-neon-low".into(), "gemini-4-neon-high".into()],
            now_ms,
        );
        assert_eq!(qs["state"], json!("available"));
        assert_eq!(qs["model_count"], json!(1));
        assert_eq!(qs["available_count"], json!(1));

        let mut locked = node.clone();
        locked.schedulable = false;
        locked.health_verdict = Some(
            json!({"gemini":{"status":"restricted", "reason":"VALIDATION_REQUIRED", "next_probe_at_ms":4000}}),
        );
        let restriction = environment_restriction_of(Some(&locked), 2_000);
        assert_eq!(restriction["restriction"]["reason"], "VALIDATION_REQUIRED");
        assert_eq!(restriction["restriction"]["until"], 4000);
    }

    #[test]
    fn policy_switch_never_changes_which_models_an_account_is_tested_with() {
        use vm2_gemini_admin::testchat::{PolicyTestChatModels, TestChatModels};
        let env = json!({"models": [
            "gemini-4-neon-low", "gemini-3.8-flash-high", "gemini-9-unseen", "tab_flash",
        ]});
        let project = |policy: &vm2_catalog::gemini_policy::policy::ModelPolicy| {
            GeminiEnvCatalog {
                policy: Arc::new(vm2_catalog::Live::new(policy.clone())),
            }
            .project_models(&env)
        };
        let seed = vm2_catalog::gemini_policy::policy::ModelPolicy::seed();
        let mut off = seed.clone();
        off.allow_third_party_models = false;
        for row in &mut off.rows {
            row.enabled = false;
        }
        let expected = ["gemini-4-neon", "gemini-3.8-flash", "gemini-9-unseen"];
        assert_eq!(project(&seed).testable, expected);
        let disabled = project(&off);
        assert_eq!(disabled.testable, expected);
        assert!(disabled.visible.is_empty());

        let off = Arc::new(off);
        let models = PolicyTestChatModels {
            policy: Arc::new(move || off.clone()),
        };
        assert_eq!(
            models.resolve("gemini-3.8-flash", None, false, &env, &Value::Null),
            Some(("gemini-3.8-flash".into(), Some("high".into())))
        );
        for id in expected {
            assert!(
                models
                    .resolve(id, None, false, &env, &Value::Null)
                    .is_some(),
                "{id}"
            );
        }
    }

    #[tokio::test]
    async fn gemini_quota_retest_manual_recover() {
        check_gemini_quota_retest(Retest::Manual).await;
    }

    #[tokio::test]
    async fn gemini_quota_retest_background_during_cooldown() {
        check_gemini_quota_retest(Retest::Background).await;
    }

    #[tokio::test]
    async fn gemini_quota_retest_success_cannot_erase_concurrent_429() {
        check_gemini_quota_retest(Retest::Concurrent429).await;
    }

    #[tokio::test]
    async fn gemini_quota_retest_429_persists_new_deadline() {
        check_gemini_quota_retest(Retest::Limited).await;
    }

    enum Retest {
        Manual,
        Background,
        Concurrent429,
        Limited,
    }

    async fn check_gemini_quota_retest(case: Retest) {
        use gateway_store::{SchedulerPersistenceStore, StoreDatabase};
        use scheduler_proto::*;

        struct Host;
        #[async_trait]
        impl HostApi for Host {
            async fn call(&self, op: &str, _: Value) -> Result<Value, PanelError> {
                let env = json!({
                    "id":"gem-test", "proxy_id":"proxy-test", "auth_state":"authorized",
                    "auth_method":"oauth", "models_discovered":true, "models":["gemini-4-neon"]
                });
                Ok(match op {
                    "list" => json!({"environments":[env]}),
                    "get" => env,
                    _ => panic!("unexpected host call {op}"),
                })
            }
        }

        let Some((admin, schema, pool)) = gemini_test_db().await else {
            return;
        };
        let store = SchedulerPersistenceStore::new(StoreDatabase::Postgres(pool.clone()));
        let clock = Arc::new(scheduler_core::ManualClock::new(
            vm2_jscompat::time::now_millis() as u64,
        ));
        let engine = Arc::new(SchedulerEngine::with_clock(
            Default::default(),
            clock.clone(),
        ));
        let node = json!({"node_type":"gemini_env", "node_key":"gemini_env:gem-test",
            "node_id":"gem-test", "provider":"google", "capacity":{"max_concurrency":4}});
        let boot = BootstrapRequest {
            controller_epoch: "retest".into(),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: serde_json::from_value(json!({
                "config_version":1, "nodes":[node], "gemini_turn_bindings":{"gemini_env:gem-test":{}},
                "pools":[{"id":"google", "provider_scope":"google", "members":[node]}]
            })).unwrap(),
            ..Default::default()
        };
        engine.bootstrap(boot.clone());
        let request = |id: &str| AcquireRequest {
            request_id: id.into(),
            session_id: id.into(),
            origin_pool_id: "google".into(),
            api_key_scope: ApiKeyScope {
                api_key_id: "test".into(),
                allowed_pool_ids: vec!["google".into()],
                ..Default::default()
            },
            model: "gemini-2.5-pro".into(),
            model_family: ModelFamily::Gemini,
            protocol: "gemini".into(),
            quota_group: Some("gemini".into()),
            no_queue: true,
            ..Default::default()
        };
        let view = Arc::new(DispatchSchedulerView {
            engine: engine.clone(),
            on_resync: Arc::new(|_| {}),
            routing: Arc::new(|| json!({})),
        });
        view.model_result("gem-test", "gemini-2.5-pro", &json!({"http_status":200}));
        clock.advance_ms(1);
        let background = matches!(case, Retest::Background);
        let mut initial = request("first");
        if background {
            initial.model = "gemini-4-neon".into();
        }
        let first = engine.acquire(initial).await.unwrap();
        let concurrent = if matches!(case, Retest::Concurrent429) {
            Some(
                engine
                    .acquire(request("concurrent"))
                    .await
                    .unwrap()
                    .lease_id,
            )
        } else {
            None
        };
        let quota = |lease_id| ReleaseRequest {
            lease_id,
            outcome: ReleaseOutcome::Error,
            http_status: Some(429),
            error_class: Some(ErrorClass::QuotaExhausted),
            retry_after_sec: Some(200_000),
            ..Default::default()
        };
        assert!(engine.release(quota(first.lease_id)).ok);
        assert!(engine.acquire(request("blocked")).await.is_err());
        let persist = || async {
            let batch = engine.drain_persistence(DrainRequest::default()).unwrap();
            store.persist_drain_batch(&batch).await.unwrap();
            engine
                .drain_persistence(DrainRequest {
                    ack_batch_id: batch.batch_id,
                    ack_only: true,
                    ..Default::default()
                })
                .unwrap();
        };
        persist().await;
        let penalties = store
            .load_active_node_penalties(engine.now_ms())
            .await
            .unwrap();
        assert_eq!(penalties.len(), 1);
        assert_eq!(penalties[0].model_scope, "group:gemini");
        assert_eq!(penalties[0].reason, "quota_exhausted");

        let mut deps = GeminiPanelDeps::new(Arc::new(Host), Arc::new(StubMaintenance));
        let proxy = make_proxy_row(
            "proxy-test",
            "http",
            "proxy.invalid",
            8080.,
            None,
            None,
            None,
            false,
            true,
            None,
            &[],
        );
        deps.proxy_pool = Some(Arc::new(ServiceProxyView::new(
            make_proxy_service(vec![proxy]).0,
        )));
        deps.scheduler = view.clone();
        let loopback = Arc::new(InProcessGeminiLoopback::default());
        let during_test = engine.clone();
        let limited = matches!(case, Retest::Limited);
        let retry_at = engine.now_ms() + 90_000;
        let router = axum::Router::new().route("/v1beta/models/gemini-4-neon:streamGenerateContent",
            axum::routing::post(move || async move {
                if let Some(lease) = concurrent {
                    assert!(during_test.release(quota(lease)).ok);
                }
                if limited {
                    gateway_upstream::GEMINI_MODEL_TEST.with(|facts| {
                        facts.replace(Some(json!({"http_status":429, "group":"gemini", "retry_at_ms":retry_at})));
                    });
                    return (axum::http::StatusCode::TOO_MANY_REQUESTS, [("content-type", "application/json")], r#"{"error":{"code":429}}"#);
                }
                (axum::http::StatusCode::OK, [("content-type", "text/event-stream")], "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"OK\"}]},\"finishReason\":\"STOP\"}]}\n\n")
            }));
        loopback.bind(
            router,
            Arc::new(vm2_catalog::Live::new(
                vm2_catalog::gemini_policy::policy::ModelPolicy::seed(),
            )),
        );
        deps.loopback = loopback_target("localhost", 8080, Some("test"));
        deps.loopback_post = Some(loopback.clone());
        deps.test_chat_models = Some(Arc::new(PolicyTestChatModels {
            policy: Arc::new(move || loopback.policy()),
        }));
        let panel = Arc::new(GeminiPanel::new(deps));
        if background {
            vm2_gemini_admin::background::Background { panel }
                .check_models()
                .await
                .unwrap();
        } else {
            let path = "/api/panel/gemini/environments/gem-test/recover";
            let (status, body) = resp_json(
                vm2_gemini_admin::axum_routes::dispatch_buffered(
                    &panel,
                    &panel_meta("POST", path),
                    Some(&admin_auth()),
                    "POST",
                    path,
                    b"{}".to_vec(),
                )
                .await,
            )
            .await;
            assert_eq!(status, 200, "{body}");
            let expected = if limited { "failed" } else { "completed" };
            assert_eq!(body["data"]["result"]["state"], expected, "{body}");
        }
        let resumed = engine.acquire(request("resumed")).await;
        persist().await;
        let rows: i64 = pool
            .get()
            .await
            .unwrap()
            .query_one("SELECT count(*) FROM scheduler_node_penalties", &[])
            .await
            .unwrap()
            .get(0);
        let active_penalties = store
            .load_active_node_penalties(engine.now_ms())
            .await
            .unwrap();
        if limited {
            assert_eq!(active_penalties.len(), 1);
            assert_eq!(active_penalties[0].cooldown_until_ms, retry_at);
        }
        let restarted = SchedulerEngine::new(Default::default());
        restarted.bootstrap(BootstrapRequest {
            active_penalties,
            credential_health_states: store
                .load_credential_health_states(engine.now_ms())
                .await
                .unwrap(),
            ..boot
        });
        let after_restart = restarted.acquire(request("restart")).await;
        admin
            .get()
            .await
            .unwrap()
            .batch_execute(&format!("DROP SCHEMA \"{schema}\" CASCADE"))
            .await
            .unwrap();
        if matches!(case, Retest::Concurrent429) {
            assert_eq!((resumed.is_err(), rows), (true, 1));
            assert_eq!(
                view.recheck_model("gem-test").as_deref(),
                Some("gemini-2.5-pro")
            );
            return;
        }
        let live = view.environment_restriction("gem-test");
        let last = &live["liveNode"]["health_verdict"]["gemini"]["last_test"];
        assert_eq!(last["model"], "gemini-4-neon", "{live}");
        if limited {
            assert_eq!(last["http_status"], 429);
            assert_eq!(
                engine.model_cooldown_until_ms("gemini_env:gem-test", "group:gemini"),
                retry_at
            );
            assert_eq!(
                (resumed.is_err(), rows, after_restart.is_err()),
                (true, 1, true)
            );
            return;
        }
        assert_eq!(last["http_status"], 200);
        assert_eq!(
            (resumed.is_ok(), rows, after_restart.is_ok()),
            (true, 0, true)
        );
        assert_eq!(
            resumed.unwrap().selected_node.node_key,
            first.selected_node.node_key
        );
    }

    #[tokio::test]
    async fn gemini_review_replacement_deletes_existing_refresh_lock() {
        let engine = Arc::new(SchedulerEngine::new(
            scheduler_core::EngineOptions::default(),
        ));
        let view = DispatchSchedulerView {
            engine: engine.clone(),
            on_resync: Arc::new(|_| {}),
            routing: Arc::new(|| json!({})),
        };
        let response = engine.observe_health(scheduler_proto::HealthObserveRequest {
            node_key: "gemini_env:replaced".into(),
            source: "refresh".into(),
            http_status: Some(400),
            error_code: Some("invalid_grant".into()),
            ..Default::default()
        });
        assert_eq!(response.accepted, 1);
        view.credential_replaced("replaced").await;
        let batch = engine
            .drain_persistence(scheduler_proto::DrainRequest::default())
            .unwrap();
        assert_eq!(
            batch.credential_health_deletes.len(),
            1,
            "old credential must not replay"
        );
        assert!(batch.credential_health_upserts.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn large_150_env_gemini_host_list_over_real_uds_succeeds_for_panel_and_suppliers() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::UnixListener;

        let tmp = std::path::PathBuf::from(format!("/tmp/kin-gem150-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        // Build a realistic >1.5 MiB (150-env) `/list` payload with representative
        // top-level keys and 23 per-environment keys.
        let pad = "x".repeat(9_600);
        let envs: Vec<Value> = (0..150)
            .map(|i| {
                json!({
                    "id": format!("gem-{i:03}"),
                    "name": format!("Gemini Env {i:03}"),
                    "account": { "email": format!("gem-{i:03}@example.com"), "project": format!("proj-{i:03}") },
                    "active_slots": 0,
                    "auth_method": "oauth",
                    "auth_state": "authorized",
                    "capabilities": { "tools": true, "images": true, "note": pad },
                    "computer_profile": { "os": "linux", "arch": "x86_64" },
                    "crag_license": { "valid": true, "seat": format!("seat-{i:03}") },
                    "created_at": "2026-12-01T00:00:00Z",
                    "credential_state": "ready",
                    "inference_binding": { "mode": "crag_subscription" },
                    "kernel_version": "6.0.33",
                    "last_inference": null,
                    "max_concurrency": 4,
                    "max_sessions": 8,
                    "models": ["gemini-2.5-pro", "gemini-2.5-flash", "gemini-4-neon-low", "gemini-4-neon-high", "gemini-3.1-pro-high", "gemini-3.1-pro-low", "gemini-3-flash", "gemini-3.1-flash-image"],
                    "models_discovered": ["gemini-2.5-pro", "gemini-2.5-flash"],
                    "proxy_id": format!("px-{:02}", i % 10),
                    "runtime_ready": true,
                    "slot": { "status": "running" },
                    "telemetry_enabled": true,
                    "updated_at": "2026-12-19T10:00:00Z"
                })
            })
            .collect();
        let payload_bytes = serde_json::to_vec(&json!({
            "environments": envs,
            "oauth_runtime_issue": null,
            "payload_issue": null,
            "payload_mode": "crag_subscription",
            "payload_state": "ready",
            "release_activated": "6.0.33"
        }))
        .unwrap();
        assert!(
            payload_bytes.len() > 1_500_000,
            "fixture must exceed 1.5 MiB (was {} bytes)",
            payload_bytes.len()
        );

        let sock = tmp.join("control.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let body_for_srv = payload_bytes.clone();
        let srv = tokio::spawn(async move {
            // Serve 3 requests: (1) Content-Length for GET /api/panel/gemini,
            // (2) Transfer-Encoding: chunked for suppliers HostApi::call("list", {}),
            // (3) Connection: close for extra verification.
            for req_idx in 0..3usize {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut req_buf = [0u8; 4096];
                let _ = stream.read(&mut req_buf).await;
                if req_idx == 1 {
                    let head = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                    let _ = stream.write_all(head.as_bytes()).await;
                    for chunk in body_for_srv.chunks(65_536) {
                        let hdr = format!("{:x}\r\n", chunk.len());
                        let _ = stream.write_all(hdr.as_bytes()).await;
                        let _ = stream.write_all(chunk).await;
                        let _ = stream.write_all(b"\r\n").await;
                    }
                    let _ = stream.write_all(b"0\r\n\r\n").await;
                } else {
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body_for_srv.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&body_for_srv).await;
                }
                let _ = stream.shutdown().await;
            }
        });

        let host_client = Arc::new(
            HostClient::new(&sock)
                .with_platform_check(false)
                .with_retry_delays(Vec::new()),
        );
        let (svc, _pers) = make_proxy_service(Vec::new());
        let mut deps = GeminiPanelDeps::new(host_client.clone(), Arc::new(StubMaintenance));
        deps.proxy_pool = Some(Arc::new(ServiceProxyView::new(svc)));
        deps.catalog = Arc::new(GeminiEnvCatalog {
            policy: Arc::new(vm2_catalog::Live::new(
                vm2_catalog::gemini_policy::policy::ModelPolicy::seed(),
            )),
        });
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&reads);
        let io_thread = std::thread::current().id();
        deps.scheduler = Arc::new(DispatchSchedulerView {
            engine: Arc::new(SchedulerEngine::new(
                scheduler_core::EngineOptions::default(),
            )),
            on_resync: Arc::new(|_| {}),
            routing: Arc::new(move || {
                assert_ne!(
                    std::thread::current().id(),
                    io_thread,
                    "inventory projection must leave the admission I/O thread"
                );
                counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                json!({"pool":{"reset_priority":true}})
            }),
        });
        let panel = Arc::new(GeminiPanel::new(deps));

        // 1. Real `GET /api/panel/gemini` over >1.5 MiB UDS response -> available=true, 150 envs!
        let started = std::time::Instant::now();
        let auth = admin_auth();
        let (status, doc) = resp_json(
            vm2_gemini_admin::axum_routes::dispatch_buffered(
                &panel,
                &panel_meta("GET", "/api/panel/gemini"),
                Some(&auth),
                "GET",
                "/api/panel/gemini",
                Vec::new(),
            )
            .await,
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert_eq!(doc["ok"], json!(true));
        assert_eq!(
            doc["data"]["available"],
            json!(true),
            "must NOT fail with gemini_host_protocol_error: {doc}"
        );
        assert_eq!(
            doc["data"]["environments"].as_array().map(Vec::len),
            Some(150),
            "GET /api/panel/gemini must return all 150 environments"
        );

        eprintln!("150-env UDS inventory {:?}", started.elapsed());
        assert_eq!(reads.load(std::sync::atomic::Ordering::Relaxed), 1);
        // 2. Real chunked >1.5 MiB `/list` -> `GET /api/panel/suppliers` aggregation includes all 150 Gemini suppliers!
        let listed = HostApi::call(host_client.as_ref(), "list", json!({}))
            .await
            .expect("chunked >1.5 MiB /list must succeed");
        let listed_envs = listed["environments"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert_eq!(listed_envs.len(), 150);
        let gemini_tags: Vec<(String, Value)> = (0..150)
            .map(|i| {
                (
                    format!("gem-{i:03}"),
                    json!({
                        "supplier_id": format!("sup-gem-{i:03}"),
                        "supplier_name": format!("Supplier {i:03}"),
                        "updated_at": "2026-12-19T10:00:00Z"
                    }),
                )
            })
            .collect();
        let suppliers = vm2_panel::handlers::slots::ops::aggregate_catalog(
            &[],
            &[],
            &listed_envs,
            &gemini_tags,
        );
        assert_eq!(
            suppliers.len(),
            150,
            "GET /api/panel/suppliers must include all 150 Gemini suppliers"
        );

        srv.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pg_sync_for_read_writes_nothing_when_slot_identities_already_match() {
        let Some(base_url) = gateway_store::test_pg_url() else {
            eprintln!("skip: VM2API_TEST_PG_URL not set");
            return;
        };
        let schema = format!(
            "gem_sync_{}_{}",
            std::process::id(),
            vm2_jscompat::time::now_millis() as u64 % 1_000_000
        );
        let admin = gateway_store::build_pg_pool(&base_url, 2).expect("admin pool");
        admin
            .get()
            .await
            .expect("admin conn")
            .batch_execute(&format!("CREATE SCHEMA \"{schema}\""))
            .await
            .expect("create schema");
        let sep = if base_url.contains('?') { '&' } else { '?' };
        let url = format!("{base_url}{sep}options=-csearch_path%3D{schema}");
        vm2_store::migrations::apply_migrations(
            &gateway_store::StoreConfig {
                database_url: Some(url.clone()),
                ..Default::default()
            },
            &vm2_store::migrations::MigrateOptions {
                source: vm2_store::migrations::MigrationSource::Embedded,
                lock_scope: vm2_store::migrations::LockScope::Schema,
                ..Default::default()
            },
        )
        .await
        .expect("migrate");
        let pool = gateway_store::build_pg_pool(&url, 4).expect("pool");
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool.clone()),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        );
        let rows = |rename: Option<usize>| -> Vec<EnsureRow> {
            (0..60)
                .map(|i| EnsureRow {
                    raw_id: format!("gemini-sync-{i:02}"),
                    email: Some(format!("g{i}@example.com")),
                    display: Some(if rename == Some(i) {
                        format!("renamed-{i}")
                    } else {
                        format!("g-{i:02}")
                    }),
                    created: None,
                })
                .collect()
        };
        // Row-level write counters of this schema's slot_identities (stats flush per statement).
        let writes = || async {
            let c = pool.get().await.expect("conn");
            c.batch_execute("SELECT pg_stat_force_next_flush()")
                .await
                .ok();
            let r = c
                .query_one(
                    "SELECT n_tup_ins, n_tup_upd FROM pg_stat_user_tables \
                     WHERE schemaname = current_schema() AND relname = 'slot_identities'",
                    &[],
                )
                .await
                .expect("stats");
            (r.get::<_, i64>(0), r.get::<_, i64>(1))
        };
        assert_eq!(GeminiSlotSync::sync_rows(&store, rows(None)).await, (60, 0));
        let after_insert = writes().await;
        assert_eq!(after_insert.0, 60, "{after_insert:?}");
        // The next inventory loads see the same names: no INSERT, no UPDATE.
        for _ in 0..3 {
            assert_eq!(GeminiSlotSync::sync_rows(&store, rows(None)).await, (0, 0));
        }
        assert_eq!(writes().await, after_insert);
        // One renamed environment updates exactly that row.
        assert_eq!(
            GeminiSlotSync::sync_rows(&store, rows(Some(7))).await,
            (0, 1)
        );
        let ident = store
            .slot_identities()
            .get("gemini:gemini-sync-07")
            .await
            .expect("get")
            .expect("row");
        assert_eq!(ident.display_name.as_deref(), Some("renamed-7"));
        assert_eq!(writes().await.1, after_insert.1 + 1);
        // Concurrent sync_rows calls adding overlapping & disjoint new environments must
        // serialize slot_seq allocation (zero duplicate slot_seq/slot_code) and report the exact
        // count of rows actually inserted.
        let batch_a: Vec<EnsureRow> = (60..70)
            .map(|i| EnsureRow {
                raw_id: format!("gemini-sync-{i:02}"),
                email: Some(format!("g{i}@example.com")),
                display: Some(format!("g-{i:02}")),
                created: None,
            })
            .collect();
        let batch_b: Vec<EnsureRow> = (65..75)
            .map(|i| EnsureRow {
                raw_id: format!("gemini-sync-{i:02}"),
                email: Some(format!("g{i}@example.com")),
                display: Some(format!("g-{i:02}")),
                created: None,
            })
            .collect();
        let ((ins_a, _), (ins_b, _)) = tokio::join!(
            GeminiSlotSync::sync_rows(&store, batch_a),
            GeminiSlotSync::sync_rows(&store, batch_b),
        );
        assert_eq!(ins_a + ins_b, 15, "exact count of unique new rows inserted");
        let all = store
            .slot_identities()
            .list(Some("gemini"), false)
            .await
            .expect("list");
        assert_eq!(all.len(), 75);
        let seqs: std::collections::HashSet<i64> = all.iter().map(|r| r.slot_seq).collect();
        assert_eq!(
            seqs.len(),
            75,
            "every gemini slot must have a unique slot_seq"
        );
        // Login can create a slot before init learns the email. Even a failed init
        // must fill that row without merging it with another slot for the same user.
        let ensure = |email| {
            GeminiSlotSync::ensure_gemini_slot_identity(&store, "gemini-new", email, None, None)
        };
        assert!(ensure(None).await);
        assert!(!ensure(Some("g7@example.com")).await);
        let new_slot = store
            .slot_identities()
            .get("gemini:gemini-new")
            .await
            .expect("get new slot")
            .expect("new slot");
        assert_eq!(new_slot.email, ident.email);
        assert_eq!(new_slot.email.as_deref(), Some("g7@example.com"));
        assert_ne!(new_slot.slot_seq, ident.slot_seq);
        drop(pool);
        admin
            .get()
            .await
            .expect("admin conn")
            .batch_execute(&format!("DROP SCHEMA \"{schema}\" CASCADE"))
            .await
            .expect("drop schema");
    }

    #[test]
    fn environment_restrictions_batch_matches_per_environment_reads() {
        let engine = Arc::new(SchedulerEngine::new(
            scheduler_core::EngineOptions::default(),
        ));
        let nodes: Vec<Value> = (0..3)
            .map(|i| {
                json!({
                    "node_key": format!("gemini_env:gemini-batch-{i}"),
                    "node_type": "gemini_env",
                    "node_id": format!("gemini-batch-{i}"),
                    "provider": "google",
                    "protocol": "gemini",
                    "capacity": { "max_concurrency": 4 }
                })
            })
            .collect();
        engine.bootstrap(scheduler_proto::BootstrapRequest {
            controller_epoch: compact_str::CompactString::const_new("ep-gemini-batch"),
            role: scheduler_proto::Role::Leader,
            config_version: Some(1),
            config_snapshot: serde_json::from_value(json!({
                "config_version": 1,
                "nodes": nodes,
                "pools": []
            }))
            .unwrap(),
            ..Default::default()
        });
        let view = DispatchSchedulerView {
            engine,
            on_resync: Arc::new(|_| {}),
            routing: Arc::new(|| json!({})),
        };
        let ids: Vec<String> = ["gemini-batch-0", "gemini-batch-2", "gemini-absent", ""]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let batch = view.environment_restrictions(&ids);
        assert_eq!(batch.len(), ids.len());
        for id in &ids {
            assert_eq!(batch[id], view.environment_restriction(id), "{id}");
        }
        assert!(batch["gemini-batch-0"]["liveNode"]["node_key"].is_string());
        assert!(batch["gemini-absent"]["liveNode"].is_null());
    }

    // #4773: only the image was upgraded, so the host bundle and the host VERSION both still say
    // 2.0.231. The payload job is refused, and the panel must name the image's VERSION as the
    // release to sync the host to.
    #[tokio::test]
    async fn maintenance_status_names_the_image_version_not_the_host_version() {
        use vm2_gemini_admin::gemini_host::maintenance::MaintenanceOp;
        struct HostOnOldRelease(parking_lot::Mutex<Vec<MaintenanceOp>>);
        #[async_trait]
        impl MaintenanceApi for HostOnOldRelease {
            async fn call(&self, op: MaintenanceOp, _body: Value) -> Result<Value, GeminiError> {
                self.0.lock().push(op);
                Ok(json!({
                    "available": true,
                    "service": {"installed": true, "active": true},
                    "payload": {"state": "installed"},
                    "releases": [],
                    "checks": [],
                    "rollback": {"available": false},
                    "host_bundle_version": "2.0.231",
                    "control_plane_version": "2.0.231",
                }))
            }
        }
        let root =
            std::env::temp_dir().join(format!("vm2-gemini-image-version-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("VERSION"), "2.0.238\n").unwrap();
        let maint = Arc::new(HostOnOldRelease(parking_lot::Mutex::new(Vec::new())));
        let host = Arc::new(FakeGeminiHost {
            env: None,
            credential: None,
            fail_create: false,
            created_payloads: parking_lot::Mutex::new(Vec::new()),
        });
        let panel = Arc::new(GeminiPanel::new(panel_deps(
            host,
            Arc::clone(&maint) as Arc<dyn MaintenanceApi>,
            &root,
        )));
        let _ = std::fs::remove_dir_all(&root);
        let path = "/api/panel/gemini/maintenance/jobs";
        let (status, body) = resp_json(
            vm2_gemini_admin::axum_routes::dispatch_buffered(
                &panel,
                &panel_meta("POST", path),
                Some(&admin_auth()),
                "POST",
                path,
                br#"{"action":"update_native"}"#.to_vec(),
            )
            .await,
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::CONFLICT, "{body}");
        assert_eq!(*maint.0.lock(), vec![MaintenanceOp::Status]);
        let path = "/api/panel/gemini/maintenance";
        let (_, body) = resp_json(
            vm2_gemini_admin::axum_routes::dispatch_buffered(
                &panel,
                &panel_meta("GET", path),
                Some(&admin_auth()),
                "GET",
                path,
                Vec::new(),
            )
            .await,
        )
        .await;
        assert_eq!(body["data"]["control_plane_version"], "2.0.238", "{body}");
    }

    #[test]
    fn only_a_formal_official_release_may_sync_the_host() {
        let root = std::env::temp_dir().join(format!("vm2-gemini-official-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let official = |built: &str, version: &str| {
            std::fs::write(root.join("OFFICIAL_RELEASE"), built).unwrap();
            is_official_release(&root, version)
        };
        assert!(official("dofastted/vm2api@v2.0.274\n", "2.0.274"));
        for (built, version) in [
            ("\n", "2.0.274"),
            ("someone/vm2api@v2.0.274\n", "2.0.274"),
            ("dofastted/vm2api@v2.0.273\n", "2.0.274"),
            ("dofastted/vm2api@v2.0.274-rc.1\n", "2.0.274-rc.1"),
        ] {
            assert!(!official(built, version), "{built}");
        }
        std::fs::remove_file(root.join("OFFICIAL_RELEASE")).unwrap();
        assert!(!is_official_release(&root, "2.0.274"));
        let _ = std::fs::remove_dir_all(&root);
    }

    const LICENSE_NOW_S: i64 = 1_760_000_000;

    fn test_issuer() -> ring::signature::Ed25519KeyPair {
        ring::signature::Ed25519KeyPair::from_seed_unchecked(&[7; 32]).unwrap()
    }

    fn public_pem(der_prefix: &[u8]) -> String {
        use base64::Engine as _;
        use ring::signature::KeyPair as _;
        let mut der = der_prefix.to_vec();
        der.extend_from_slice(test_issuer().public_key().as_ref());
        let body = base64::engine::general_purpose::STANDARD.encode(der);
        format!("-----BEGIN PUBLIC KEY-----\n{body}\n-----END PUBLIC KEY-----\n")
    }

    const ED25519_DER: [u8; 12] = [
        0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
    ];

    /// The shape of `geminiPublicKeyPin` in `deploy/payload.json`, for the test issuer.
    fn issuer_pin(pem: &str) -> Value {
        use ring::signature::KeyPair as _;
        use vm2_crag::license::token::sha_hex;
        json!({
            "crag-license-public.pem": { "size": pem.len(), "sha256": sha_hex(pem.as_bytes()) },
            "issuer_public_key_id": sha_hex(test_issuer().public_key().as_ref()),
            "issuer_public_key_pem": pem,
            "payload_key_id": "c".repeat(64),
        })
    }

    /// An installation without the closed-source package, whose release pins `pin`.
    fn uninstalled_trust(name: &str, pin: &Value) -> GeminiPackageTrust {
        let root =
            std::env::temp_dir().join(format!("vm2-gemini-pin-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("deploy")).unwrap();
        std::fs::create_dir_all(root.join("share/gemini")).unwrap();
        std::fs::write(
            root.join("deploy/payload.json"),
            json!({ "geminiPublicKeyPin": pin }).to_string(),
        )
        .unwrap();
        GeminiPackageTrust {
            payload_dir: root.join("share/gemini/current"),
            project_root: root,
            public_key_file: None,
        }
    }

    /// No Gemini host on this machine: every call fails, and is counted.
    #[derive(Default)]
    struct UnreachableHost(AtomicUsize);

    #[async_trait]
    impl HostApi for UnreachableHost {
        async fn call(&self, _op: &str, _payload: Value) -> Result<Value, PanelError> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Err(PanelError::host("gemini_host_unavailable", 503))
        }
    }

    /// The licence authority, granting two seats to whoever asks.
    #[derive(Default)]
    struct LicenseAuthority(parking_lot::Mutex<Vec<(String, Value)>>);

    impl vm2_crag::fetch::Fetch for LicenseAuthority {
        fn fetch(
            &self,
            request: vm2_crag::fetch::FetchRequest,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            vm2_crag::fetch::FetchResponse,
                            vm2_crag::fetch::FetchError,
                        >,
                    > + Send
                    + '_,
            >,
        > {
            use base64::Engine as _;
            let b64 = |b: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
            let action = request.url.rsplit('/').next().unwrap().to_owned();
            let body: Value = serde_json::from_slice(&request.body.unwrap()).unwrap();
            let claims = json!({
                "version": 2, "product": "craggemini", "host_id": body["host_id"], "revision": 1,
                "issued_at": LICENSE_NOW_S, "expires_at": LICENSE_NOW_S + 86_400,
                "slot_limit": 2, "roster": [],
            })
            .to_string();
            let signature = test_issuer().sign(format!("CRAGH2\0{claims}").as_bytes());
            let entitlement = format!(
                "CRAGH2.{}.{}",
                b64(claims.as_bytes()),
                b64(signature.as_ref())
            );
            self.0.lock().push((action.clone(), body));
            let data = match action.as_str() {
                "renewal-proof" => json!({ "proof": "CRAGRP1.a.b" }),
                "orders" => json!({ "orders": [{ "order_id": "o-1" }], "total": 1 }),
                _ => json!({ "entitlement": entitlement }),
            };
            Box::pin(async move {
                Ok(vm2_crag::fetch::FetchResponse {
                    status: 200,
                    headers: vec![("content-type".into(), "application/json".into())],
                    body: json!({ "ok": true, "data": data }).to_string().into_bytes(),
                })
            })
        }
    }

    #[tokio::test]
    async fn a_subscription_needs_neither_the_installed_package_nor_the_gemini_host() {
        let pin = issuer_pin(&public_pem(&ED25519_DER));
        let trust = uninstalled_trust("subscribe", &pin);
        let root = trust.project_root.clone();
        std::fs::write(root.join("machine-id"), "1".repeat(32)).unwrap();
        let host = Arc::new(UnreachableHost::default());
        let authority = Arc::new(LicenseAuthority::default());
        let sub = GeminiCragSubscription::new(
            &root.join("data"),
            Some("https://authority.test"),
            authority.clone(),
            Arc::new(trust),
            host.clone(),
            Some(root.join("machine-id")),
            Arc::new(|| LICENSE_NOW_S * 1000),
        )
        .unwrap();

        let before = sub.status(false).await.unwrap();
        assert_eq!(before["configured"], true, "{before}");
        assert_eq!(before["active"], false, "{before}");

        let voucher = Value::from(format!("CRAGR1.{}", "A".repeat(43)));
        let redeemed = sub.redeem(Some(&voucher)).await.unwrap();
        assert_eq!(redeemed["active"], true, "{redeemed}");
        assert_eq!(redeemed["slot_limit"], 2, "{redeemed}");
        let (action, sent) = authority.0.lock()[0].clone();
        assert_eq!(action, "redeem");
        assert_eq!(sent["payload_key_id"], pin["payload_key_id"]);
        assert_eq!(sent["issuer_public_key_id"], pin["issuer_public_key_id"]);

        assert_eq!(sub.status(true).await.unwrap()["active"], true);
        sub.sync_credit().await.unwrap();
        assert_eq!(sub.renewal_proof().await.unwrap(), "CRAGRP1.a.b");
        assert_eq!(sub.orders(50, 0).await.unwrap()["total"], 1);
        assert_eq!(host.0.load(Ordering::Relaxed), 0, "no call to the host");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_release_pin_replaces_only_a_package_that_is_not_installed() {
        let pin = issuer_pin(&public_pem(&ED25519_DER));
        let refused = |trust: &GeminiPackageTrust, case: &str| {
            let error = trust.authority().err().unwrap_or_else(|| panic!("{case}"));
            assert_eq!(
                (error.code(), error.status()),
                ("gemini_subscription_package_unready", Some(409)),
                "{case}"
            );
        };
        let mut trust = uninstalled_trust("installed", &pin);
        let root = trust.project_root.clone();
        let authority = trust.authority().unwrap();
        assert_eq!(authority.issuer_id, pin["issuer_public_key_id"]);
        assert_eq!(authority.payload_key_id, pin["payload_key_id"]);

        // A configured key is the operator's only trust root, valid or not.
        let key = root.join("operator.pem");
        trust.public_key_file = Some(key.clone());
        refused(&trust, "configured key file is missing");
        std::fs::write(&key, public_pem(&ED25519_DER)).unwrap();
        refused(&trust, "configured key without a package");
        trust.public_key_file = None;

        // A package that is there but damaged stays refused.
        let manifest = trust.payload_dir.join("manifest.json");
        std::fs::create_dir_all(&trust.payload_dir).unwrap();
        for content in ["", "{", r#"{"family":"crag","encrypted":true}"#] {
            std::fs::write(&manifest, content).unwrap();
            refused(&trust, content);
        }
        std::fs::remove_file(&manifest).unwrap();
        std::os::unix::fs::symlink(root.join("nowhere"), &manifest).unwrap();
        refused(&trust, "manifest is a dangling link");
        std::fs::remove_dir_all(&trust.payload_dir).unwrap();
        std::fs::write(&trust.payload_dir, "not a directory").unwrap();
        refused(&trust, "manifest cannot be looked up");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_incomplete_or_inconsistent_release_pin_is_refused() {
        let accepts = |pin: &Value| {
            let trust = uninstalled_trust("fields", pin);
            let accepted = trust.authority().is_ok();
            let _ = std::fs::remove_dir_all(&trust.project_root);
            accepted
        };
        let pem = public_pem(&ED25519_DER);
        let pin = issuer_pin(&pem);
        assert!(accepts(&pin));
        for (field, wrong) in [
            ("/crag-license-public.pem/size", json!(pem.len() + 1)),
            ("/crag-license-public.pem/sha256", json!("0".repeat(64))),
            ("/issuer_public_key_id", json!("0".repeat(64))),
            ("/payload_key_id", json!("C".repeat(64))),
            ("/payload_key_id", json!("c".repeat(63))),
            ("/issuer_public_key_pem", Value::Null),
            ("/crag-license-public.pem", Value::Null),
            ("/crag-license-public.pem/size", Value::Null),
            ("/crag-license-public.pem/sha256", Value::Null),
            ("/issuer_public_key_id", Value::Null),
            ("/payload_key_id", Value::Null),
        ] {
            let mut changed = pin.clone();
            *changed.pointer_mut(field).unwrap() = wrong.clone();
            assert!(!accepts(&changed), "{field} = {wrong}");
        }
        // Size and digest match, but this is an X25519 key.
        let mut x25519 = ED25519_DER;
        x25519[8] = 0x6e;
        assert!(!accepts(&issuer_pin(&public_pem(&x25519))));
        assert!(!accepts(&Value::Null));

        // The pin this repository ships.
        let shipped = GeminiPackageTrust {
            project_root: Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.."),
            payload_dir: std::env::temp_dir().join("vm2-gemini-pin-absent"),
            public_key_file: None,
        };
        assert!(shipped.authority().is_ok());
    }

    // Only an unreachable maintenance service leaves "no Google host" and "host down" alike; the
    // install directory the panel already sees (`share/` is mounted) tells them apart.
    #[tokio::test]
    async fn unreachable_maintenance_says_whether_a_google_host_was_installed() {
        use vm2_gemini_admin::gemini_host::maintenance::MaintenanceOp;
        struct Unreachable(&'static str);
        #[async_trait]
        impl MaintenanceApi for Unreachable {
            async fn call(&self, _op: MaintenanceOp, _body: Value) -> Result<Value, GeminiError> {
                Err(GeminiError::coded(self.0, 503))
            }
        }
        async fn status(root: &Path, code: &'static str) -> Value {
            let host = Arc::new(FakeGeminiHost {
                env: None,
                credential: None,
                fail_create: false,
                created_payloads: parking_lot::Mutex::new(Vec::new()),
            });
            let panel = Arc::new(GeminiPanel::new(panel_deps(
                host,
                Arc::new(Unreachable(code)) as Arc<dyn MaintenanceApi>,
                root,
            )));
            let path = "/api/panel/gemini/maintenance";
            let (status, body) = resp_json(
                vm2_gemini_admin::axum_routes::dispatch_buffered(
                    &panel,
                    &panel_meta("GET", path),
                    Some(&admin_auth()),
                    "GET",
                    path,
                    Vec::new(),
                )
                .await,
            )
            .await;
            assert_eq!(status, axum::http::StatusCode::OK, "{body}");
            body["data"].clone()
        }
        let root =
            std::env::temp_dir().join(format!("vm2-gemini-host-presence-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let unavailable = "gemini_maintenance_unavailable";

        // Never installed: the directory is plainly absent.
        assert_eq!(status(&root, unavailable).await["host_installed"], false);

        std::fs::create_dir_all(root.join("share/gemini")).unwrap();
        let installed = status(&root, unavailable).await;
        assert_eq!(installed["host_installed"], true, "{installed}");
        assert_eq!(installed["code"], unavailable);
        assert_eq!(installed["bootstrap_required"], true);
        assert!(installed.get("install_dir").is_none(), "{installed}");

        // Any other read error is "cannot tell", never "not installed".
        std::fs::remove_dir_all(root.join("share")).unwrap();
        std::fs::write(root.join("share"), "not a directory").unwrap();
        let unreadable = status(&root, unavailable).await;
        assert_eq!(
            unreadable.get("host_installed"),
            Some(&Value::Null),
            "{unreadable}"
        );

        // Other failures keep their old shape.
        let timeout = status(&root, "gemini_maintenance_timeout").await;
        assert!(timeout.get("host_installed").is_none(), "{timeout}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
