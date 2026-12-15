//! Full Gemini control-plane wiring (`GeminiPanel`, `GeminiPlane`, `PgOwners`,
//! `DispatchSchedulerView`, `GeminiPackageTrust`, `GeminiShopSubscription`, `GeminiBilling`,
//! `StateTerminalTickets`, `ServiceProxyView`, `GeminiSlotSync`, `GeminiEnvCatalog`, and all 4
//! Leader-gated background jobs), ported from `vm2d/src/wire/gemini.rs` onto `kin-gateway`'s
//! shared runtime with zero `vm2-gemini` dependency.

use crate::cp_wire::gemini_loopback::{InProcessGeminiLoopback, loopback_target};
use crate::cp_wire::host::HostPlane;
use crate::cp_wire::panel::ShopPgUsers;
use crate::cp_wire::slots::{ResyncCallback, SlotPlane};
use async_trait::async_trait;
use gateway_store::GatewayStore;
use scheduler_core::SchedulerEngine;
use scheduler_proto::{LiveNodeSnapshot, NodeKey, UnrestRequest};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use vm2_catalog::PolicyStore;
use vm2_catalog::gemini_policy::js as gjs;
use vm2_gemini_admin::PanelError;
use vm2_gemini_admin::collab::{
    BillingStats, EnvCatalog, GeoDetect, ModelProjection, OwnersStore, PanelUsers, PoolMembership,
    ProxyPoolView, SchedulerView, SlotSync, TerminalTickets,
};
use vm2_gemini_admin::gemini_host::error::GeminiError;
use vm2_gemini_admin::gemini_host::host::{DEFAULT_GEMINI_HOST_SOCKET, HostClient};
use vm2_gemini_admin::gemini_host::maintenance::{DEFAULT_MAINTENANCE_SOCKET, MaintenanceClient};
use vm2_gemini_admin::host_api::HostApi;
use vm2_gemini_admin::panel::{GeminiPanel, GeminiPanelDeps, UnportedCatalog};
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
}

pub type ServiceView = ServiceProxyView;

fn to_serde_obj(o: &vm2_slot::jscompat_local::json::JsObject) -> Value {
    vm2_slot::json_bridge::to_serde(&vm2_slot::jscompat_local::json::JsValue::Object(o.clone()))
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
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| {
                h.block_on(async {
                    tokio::time::timeout(PROXY_VIEW_WAIT, svc.ctl.lock())
                        .await
                        .ok()
                })
            })
        }
        _ => None,
    }
}

impl ServiceProxyView {
    fn ctl(&self) -> Option<ExitCtlGuard<'_>> {
        exit_ctl(&self.svc)
    }
}

impl ProxyPoolView for ServiceProxyView {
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
        let ctl = self.ctl()?;
        let v = ctl
            .pool
            .config
            .get("bind_limit_gemini")
            .cloned()
            .unwrap_or(vm2_slot::jscompat_local::json::JsValue::Null);
        Some(vm2_slot::exit::clamp_bind_limit(
            &v,
            vm2_slot::proxy_pool::GEMINI_BIND_LIMIT_DEFAULT,
        ))
    }
}

// ----------------------------------------------------------------------------- env owners

/// `gemini_environment_owners` with a synchronous read cache; writes persist to PG and publish
/// cache invalidation to both `vm2_store` and `GatewayStore`.
pub struct PgOwners {
    pub store: vm2_store::Store,
    pub gateway_store: Arc<GatewayStore>,
    pub cache: Arc<parking_lot::RwLock<BTreeMap<String, String>>>,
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
        let (store, gw, id, o) = (
            self.store.clone(),
            Arc::clone(&self.gateway_store),
            env_id.to_owned(),
            owner.map(str::to_owned),
        );
        tokio::spawn(async move {
            match store.gemini_owners().set_owner(&id, o.as_deref()).await {
                Ok(c) => {
                    let _ = c.publish(store.cache().as_ref());
                    let prefixes =
                        vec!["gemini".to_owned(), "gemini_environment_owners".to_owned()];
                    let _ = gw
                        .cache
                        .invalidate_prefixes_async(&prefixes, Some("gemini_owner_set"))
                        .await;
                    gw.cache.publish_invalidation(&prefixes, Some(&gw.db)).await;
                }
                Err(e) => tracing::warn!(error = %e, "[gemini] owner write failed"),
            }
        });
    }

    fn remove(&self, env_id: &str) {
        self.cache.write().remove(env_id);
        let (store, gw, id) = (
            self.store.clone(),
            Arc::clone(&self.gateway_store),
            env_id.to_owned(),
        );
        tokio::spawn(async move {
            if let Ok(c) = store.gemini_owners().remove(&id).await {
                let _ = c.publish(store.cache().as_ref());
                let prefixes = vec!["gemini".to_owned(), "gemini_environment_owners".to_owned()];
                let _ = gw
                    .cache
                    .invalidate_prefixes_async(&prefixes, Some("gemini_owner_remove"))
                    .await;
                gw.cache.publish_invalidation(&prefixes, Some(&gw.db)).await;
            }
        });
    }
}

// ----------------------------------------------------------------------------- scheduler view

/// Embedded `SchedulerEngine` + topology resync view for the Gemini control plane.
pub struct DispatchSchedulerView {
    pub engine: Arc<SchedulerEngine>,
    pub on_resync: ResyncCallback,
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
        "max_sessions": n.max_sessions,
        "sessions": serde_json::to_value(&n.sessions).unwrap_or(json!([])),
        "source": "rust-live",
    });
    if n.permanent_unschedulable {
        let reason = s(&n.permanent_reason)
            .or_else(|| s(&n.unschedulable_reason))
            .unwrap_or_else(|| "permanent_unschedulable".into());
        let text = if matches!(
            reason.as_str(),
            "permanent_ban" | "account_suspended" | "account_tos_disabled"
        ) {
            "账号永久不可调度"
        } else {
            "不可调度"
        };
        return json!({
            "restriction": { "reason": reason, "text": text, "until": null, "permanent": true },
            "circuit": null,
            "liveUnschedulable": { "reason": reason, "permanent": true },
            "modelCooldowns": model_cooldowns,
            "liveNode": live,
        });
    }
    if in_cooldown {
        let reason = s(&n.node_cooldown_reason);
        let text = if matches!(reason.as_deref(), Some("quota" | "quota_exhausted")) {
            "额度冷却"
        } else {
            "冷却中"
        };
        let until_v = live["cooldown_until_ms"].as_u64().filter(|v| *v > 0);
        return json!({
            "restriction": { "reason": reason.unwrap_or_else(|| "cooldown".into()), "text": text, "until": until_v },
            "circuit": null,
            "liveUnschedulable": null,
            "modelCooldowns": model_cooldowns,
            "liveNode": live,
        });
    }
    if n.probe_in_flight {
        return json!({
            "restriction": { "reason": "probe_in_flight", "text": "探测恢复中", "until": null },
            "circuit": null,
            "liveUnschedulable": null,
            "modelCooldowns": model_cooldowns,
            "liveNode": live,
        });
    }
    json!({
        "restriction": null,
        "circuit": null,
        "liveUnschedulable": null,
        "modelCooldowns": model_cooldowns,
        "liveNode": live
    })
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

    async fn clear_restriction(&self, env_id: &str) {
        self.unrest_env(env_id, false).await;
    }

    async fn unrest_env(&self, env_id: &str, clear_ban: bool) {
        let node_key = format!("gemini_env:{env_id}");
        let _ = self.engine.unrest(UnrestRequest {
            node_key: NodeKey::from(node_key.as_str()),
            model_scope: None,
            permanent_only: false,
            clear_ban,
            credential_replaced: false,
        });
    }

    async fn clear_permanent_ban(&self, env_id: &str) {
        self.unrest_env(env_id, true).await;
    }

    async fn sync_config_now(&self, reason: &str) {
        (self.on_resync)(reason);
    }
}

// ----------------------------------------------------------------------------- slot_sync / catalog / collab

/// `SlotSync` bridging Gemini environments to PG `slot_identities`, `credential_lifecycles`,
/// and the process's `LifecycleTracker`.
pub struct GeminiSlotSync {
    pub store: vm2_store::Store,
    pub tracker: Arc<vm2_oauth::lifecycle::LifecycleTracker>,
}

fn canonical_gemini_slot_id(env_id: &str) -> String {
    let trimmed = env_id.trim();
    if trimmed.starts_with("gemini:") {
        trimmed.to_owned()
    } else {
        format!("gemini:{trimmed}")
    }
}

fn opt_non_empty_str(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

impl GeminiSlotSync {
    async fn ensure_gemini_slot_identity(
        store: &vm2_store::Store,
        raw_id: &str,
        email: Option<&str>,
        display_name: Option<&str>,
        created_at: Option<&str>,
    ) {
        let slot_id = canonical_gemini_slot_id(raw_id);
        let raw = raw_id
            .trim()
            .strip_prefix("gemini:")
            .unwrap_or(raw_id.trim());
        let repo = store.slot_identities();
        if repo.get(&slot_id).await.ok().flatten().is_some() {
            if email.is_some() || display_name.is_some() {
                let mut patch = Map::new();
                if let Some(e) = email {
                    patch.insert("email".into(), json!(e));
                }
                if let Some(d) = display_name {
                    patch.insert("display_name".into(), json!(d));
                }
                let _ = repo.update_metadata(&slot_id, &patch).await;
            }
            return;
        }
        let next_seq = repo
            .max_seq_by_provider()
            .await
            .ok()
            .and_then(|m| m.get("gemini").copied())
            .unwrap_or(0)
            + 1;
        let slot_code = vm2_slot::slot_code::format_slot_code("gemini", next_seq as f64)
            .unwrap_or_else(|| format!("G{next_seq:03}"));
        let mut rec = Map::new();
        rec.insert("slot_id".into(), json!(slot_id));
        rec.insert("raw_id".into(), json!(raw));
        rec.insert("provider".into(), json!("gemini"));
        rec.insert("slot_code".into(), json!(slot_code));
        rec.insert("slot_seq".into(), json!(next_seq));
        rec.insert("active".into(), json!(1));
        if let Some(e) = email {
            rec.insert("email".into(), json!(e));
        }
        if let Some(d) = display_name {
            rec.insert("display_name".into(), json!(d));
        }
        if let Some(c) = created_at {
            rec.insert("created_at".into(), json!(c));
        }
        let _ = repo.upsert(&rec, false).await;
    }
}

impl SlotSync for GeminiSlotSync {
    fn sync_for_read(&self, envs: &[Value], _full_list: bool) -> bool {
        struct EnsureRow {
            raw_id: String,
            email: Option<String>,
            display: Option<String>,
            created: Option<String>,
        }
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
            for row in to_ensure {
                Self::ensure_gemini_slot_identity(
                    &store,
                    &row.raw_id,
                    row.email.as_deref(),
                    row.display.as_deref(),
                    row.created.as_deref(),
                )
                .await;
            }
        });
        false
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
        let now = vm2_jscompat::time::now_millis();
        block_on_cp(async move {
            let row = store
                .credential_lifecycles()
                .get_active_by_slot(&canonical)
                .await
                .ok()??;
            let raw = serde_json::to_value(row).ok()?;
            vm2_panel::handlers::slots::lifecycle_view::format_lifecycle_summary(&raw, now)
        })
        .flatten()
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
                    let _ = store.slot_identities().mark_inactive(&slot_id, None).await;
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
        let model_efforts = vm2_catalog::gemini_policy::loopback::env_model_efforts(&policy, env);
        ModelProjection {
            raw_enabled,
            visible,
            call_visible,
            model_efforts,
        }
    }

    fn quota_status(&self, account: Option<&Value>, enabled: &[String], now_ms: i64) -> Value {
        UnportedCatalog.quota_status(account, enabled, now_ms)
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
            let _ = store.vm_pools().remove_vm(&id).await;
            let _ = store.vm_pools().remove_vm(&format!("gemini:{id}")).await;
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

    fn read(&self) -> Option<PackageAuthority> {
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
        self.0.get(&[], bypass).await.ok().map(|v| (*v).clone())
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
    async fn issue_ticket(&self, env_id: &str) -> Result<Value, PanelError> {
        let Some(state) = self.state.get() else {
            return self.bridge.issue_ticket(env_id).await;
        };
        self.bridge.check_ticket(env_id).await?;
        match state.tickets.issue(
            vm2_panel::ws::WsKind::GeminiTerminal,
            env_id,
            Value::Null,
            None,
            vm2_jscompat::time::now_millis() as i64,
        ) {
            Ok((ticket, expires_in)) => Ok(json!({
                "ticket": ticket,
                "expires_in": expires_in,
            })),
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

/// Inputs of [`build`].
pub struct GeminiInputs<'a> {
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

    let mut deps = GeminiPanelDeps::new(Arc::clone(&host), maintenance);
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
    deps.supplier_tags = Some(Arc::new(vm2_hostports::stores::GeminiSupplierTags(
        Arc::clone(&i.host.tags),
    )));
    let proxy_view = Arc::new(ServiceProxyView {
        svc: Arc::clone(&i.slots.proxies),
    });
    deps.proxy_pool = Some(Arc::clone(&proxy_view) as Arc<dyn ProxyPoolView>);

    let clock: vm2_gemini_admin::panel::Clock =
        Arc::new(|| vm2_jscompat::time::now_millis() as i64);
    let prefs = Arc::new(SlotPrefs::new(Some(kv_dyn), clock.clone()));
    deps.prefs = Arc::clone(&prefs);
    deps.owners = Some(Arc::new(PgOwners {
        store: i.store.clone(),
        gateway_store: Arc::clone(&i.gateway_store),
        cache: Arc::clone(&owners_cache),
    }));
    deps.scheduler = Arc::new(DispatchSchedulerView {
        engine: Arc::clone(&i.engine),
        on_resync: Arc::clone(&i.on_resync),
    });
    deps.slot_sync = Arc::new(GeminiSlotSync {
        store: i.store.clone(),
        tracker: Arc::clone(&i.slots.tracker),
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
        panel,
        host_client,
        host,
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
    async fn resolve(&self, id: &str) -> Result<Map<String, Value>, PanelError> {
        let Some(p) = self.0.get() else {
            return Err(PanelError::host("gemini_host_unavailable", 503));
        };
        PanelTargets(Arc::clone(p)).resolve(id).await
    }
}

/// Register all 4 Leader-gated Gemini background jobs (`gemini_subscription_maintain`,
/// `gemini_prewarm`, `gemini_account_check`, `gemini_usage_probe`).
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
