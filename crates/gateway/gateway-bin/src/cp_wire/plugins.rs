//! Built-in panel plugin runtime (`openai-degraded`) wired into `kin-gateway`.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde_json::{Value, json};
use vm2_jobs::{JobOutcome, JobRunner, JobSpec, job};
use vm2_monitors::openai_degraded::{
    OpenAiDegradedMonitor, OpenAiDegradedWorld, OpenAiSlotInfo, PLUGIN_ID, PluginRunError,
    ProxyCandidate,
};
use vm2_panel::handlers::plugins::{PluginApiError, PluginRuntime, plugins_list_payload};
use vm2_panel::handlers::slots::cache::ListCache;
use vm2_panel::handlers::slots::patch::SlotPatchRuntime;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::to_serde;
use vm2_slotjobs::world::BoxFut;
use vm2_store::repos::plugins::{PluginRecord, PluginRunRecord, PluginSlotStateRecord};

use crate::cp_routes::CpRoutesState;
use crate::cp_wire::monitors::Shared as MonitorShared;
use crate::cp_wire::slots::{ResyncCallback, SlotPlane};

/// Production [`OpenAiDegradedWorld`] over `SlotPlane`, `MonitorShared`, `SlotPatchRuntime`,
/// `CpRoutesState`, and `vm2_store::Store`.
#[derive(Clone)]
pub struct GatewayOpenAiDegradedWorld {
    pub slots: Arc<SlotPlane>,
    pub engine: Arc<scheduler_core::SchedulerEngine>,
    pub monitors_shared: MonitorShared,
    pub patch_runtime: Option<Arc<dyn SlotPatchRuntime>>,
    pub cp_routes: Arc<CpRoutesState>,
    pub store: vm2_store::Store,
    pub on_resync: ResyncCallback,
    pub list_cache: Option<Arc<ListCache>>,
}

fn str_field(v: &Value, k: &str) -> Option<String> {
    v.get(k)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// The email and plan of the slot's current account: the runtime row's metadata only when it
/// belongs to that account, through the same overlay every other reader uses (#4663 review P2-2).
fn slot_identity(vm: &Value, runtime: Option<&Value>) -> (Option<String>, Option<String>) {
    let view = vm2_schedcfg::codex::merge_codex_runtime_into_vm(
        vm,
        runtime,
        crate::cp_routes::CpRoutesState::now_ms() as f64,
    );
    let codex = view.get("codex").cloned().unwrap_or(Value::Null);
    let email = str_field(&codex, "email").or_else(|| str_field(&view, "email"));
    let plan = ["plan_type", "chatgpt_plan_type"]
        .into_iter()
        .find_map(|k| str_field(&codex, k));
    (email, plan)
}

fn schedule_level_of(v: &Value) -> Option<u8> {
    v.pointer("/policy/priority")
        .or_else(|| v.get("schedule_level"))
        .and_then(Value::as_u64)
        .filter(|&n| (1..=10).contains(&n))
        .map(|n| n as u8)
}

fn probe_binding(vm: &Value) -> Option<(String, Option<u64>)> {
    if !vm2_schedcfg::codex::is_codex_vm(vm) {
        return None;
    }
    let version = vm2_schedcfg::codex::grant_version(vm);
    let identity = vm2_schedcfg::codex::codex_chatgpt_account_session_key(vm)
        .or_else(|| str_field(&vm["codex"], "email"))
        .or_else(|| str_field(vm, "email"))
        .or_else(|| version.map(|_| vm2_schedcfg::codex::resolve_codex_account_session_key(vm)))?;
    Some((identity, version))
}

impl OpenAiDegradedWorld for GatewayOpenAiDegradedWorld {
    fn list_openai_slots(&self) -> BoxFut<'_, Vec<OpenAiSlotInfo>> {
        Box::pin(async move {
            let records = self.slots.records();
            let proxy_map: HashMap<String, (String, u16, Option<String>)> = {
                let ctl = self.slots.proxies.ctl.lock().await;
                ctl.pool
                    .rows()
                    .iter()
                    .filter_map(|row| {
                        let id = row.get("id").map(JsValue::to_js_string).unwrap_or_default();
                        if id.is_empty() {
                            return None;
                        }
                        let host = row
                            .get("host")
                            .map(JsValue::to_js_string)
                            .unwrap_or_default();
                        let port = row.get("port").and_then(JsValue::as_f64).unwrap_or(0.0) as u16;
                        let label = row
                            .get("label")
                            .filter(|v| v.truthy())
                            .map(JsValue::to_js_string)
                            .map(|s| s.trim().to_owned())
                            .filter(|s| !s.is_empty());
                        Some((id, (host, port, label)))
                    })
                    .collect()
            };

            let mut out = Vec::new();
            for rec in records {
                let val = to_serde(&JsValue::Object(rec));
                if !vm2_schedcfg::codex::is_codex_vm(&val) {
                    continue;
                }
                let Some(id) = str_field(&val, "id") else {
                    continue;
                };
                let name = str_field(&val, "name").unwrap_or_else(|| id.clone());
                let runtime = self
                    .store
                    .codex_slot_runtime()
                    .get(&id)
                    .await
                    .ok()
                    .flatten()
                    .and_then(|r| serde_json::to_value(r).ok());
                let (email, plan_type) = slot_identity(&val, runtime.as_ref());
                let status = str_field(&val, "status").unwrap_or_else(|| "stopped".to_owned());
                let schedulable = val.get("schedulable") != Some(&Value::Bool(false));
                let proxy_id = val
                    .pointer("/proxy/id")
                    .or_else(|| val.get("proxy_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let (proxy_host, proxy_port, proxy_label) =
                    match proxy_id.as_deref().and_then(|pid| proxy_map.get(pid)) {
                        Some((h, p, l)) => (Some(h.clone()), Some(*p), l.clone()),
                        None => (
                            val.pointer("/proxy/host")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                            val.pointer("/proxy/port")
                                .and_then(Value::as_u64)
                                .map(|p| p as u16),
                            val.pointer("/proxy/label")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                        ),
                    };
                out.push(OpenAiSlotInfo {
                    id,
                    binding: probe_binding(&val),
                    name,
                    email,
                    status,
                    schedulable,
                    proxy_id,
                    proxy_host,
                    proxy_port,
                    proxy_label,
                    schedule_level: schedule_level_of(&val),
                    plan_type,
                });
            }
            out.sort_by(|a, b| a.id.cmp(&b.id));
            out
        })
    }

    fn list_healthy_proxies(&self) -> BoxFut<'_, Vec<ProxyCandidate>> {
        Box::pin(async move {
            let records = self.slots.records();
            let mut running_by_proxy: HashMap<String, u32> = HashMap::new();
            for rec in &records {
                if rec.get("status").and_then(JsValue::as_str) != Some("running") {
                    continue;
                }
                if let Some(pid) = vm2_slot::exit::bound_proxy_id(&JsValue::Object(rec.clone())) {
                    *running_by_proxy.entry(pid).or_insert(0) += 1;
                }
            }

            let ctl = self.slots.proxies.ctl.lock().await;
            let ipv6_enabled = ctl.pool.config.get("ipv6_enabled") == Some(&JsValue::Bool(true));
            let bind_limit = vm2_panel::handlers::proxy_view::clamp_bind_limit(
                ctl.pool.config.get("bind_limit"),
                5.0,
            )
            .max(0.0) as u32;
            let mut out = Vec::new();
            for row in ctl.pool.rows() {
                let row_val = JsValue::Object(row.clone());
                if vm2_slot::naming::is_local_egress_proxy(Some(&row_val)) {
                    continue;
                }
                let enabled = row.get("enabled").is_some_and(JsValue::truthy);
                let status = row.get("status").and_then(JsValue::as_str).unwrap_or("");
                if !enabled || status != "ok" {
                    continue;
                }
                if vm2_slot::socks::proxy_blocked_reason(Some(&row_val), ipv6_enabled).is_some() {
                    continue;
                }
                let id = row.get("id").map(JsValue::to_js_string).unwrap_or_default();
                let host = row
                    .get("host")
                    .map(JsValue::to_js_string)
                    .map(|s| s.trim().to_owned())
                    .unwrap_or_default();
                if id.is_empty() || host.is_empty() || host.eq_ignore_ascii_case("local") {
                    continue;
                }
                let port = row.get("port").and_then(JsValue::as_f64).unwrap_or(0.0) as u16;
                let label = row
                    .get("label")
                    .filter(|v| v.truthy())
                    .map(JsValue::to_js_string)
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty());
                let geo_country_code = row
                    .get("geo")
                    .and_then(|g| g.get("country_code"))
                    .or_else(|| row.get("geo_country_code"))
                    .filter(|v| v.truthy())
                    .map(JsValue::to_js_string)
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty());
                let bound_count = vm2_slot::exit::bound_vm_ids_of(row).len() as u32;
                let running_vms = running_by_proxy.get(&id).copied().unwrap_or(0);
                out.push(ProxyCandidate {
                    id,
                    host,
                    port,
                    label,
                    geo_country_code,
                    running_vms,
                    bound_count,
                    bind_limit,
                });
            }
            out.sort_by(|a, b| {
                (a.running_vms, a.host.as_str()).cmp(&(b.running_vms, b.host.as_str()))
            });
            out
        })
    }

    fn binding_matches(&self, slot: &OpenAiSlotInfo) -> bool {
        let Ok(Some(record)) = self.slots.vm_store.read(&slot.id) else {
            return false;
        };
        slot.binding.is_some() && slot.binding == probe_binding(&to_serde(&JsValue::Object(record)))
    }

    fn probe_slot<'a>(
        &'a self,
        vm_id: &'a str,
        model: &'a str,
        session_id: &'a str,
        timeout_ms: u64,
        question: Option<&'a str>,
    ) -> BoxFut<'a, Value> {
        Box::pin(async move {
            self.monitors_shared
                .probe_codex_degradation(vm_id, model, session_id, timeout_ms, question)
                .await
        })
    }

    fn set_schedule_level<'a>(
        &'a self,
        vm_id: &'a str,
        level: Option<u8>,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            let slots = Arc::clone(&self.slots);
            let id = vm_id.to_owned();
            let res = self
                .slots
                .lifecycle
                .exec
                .run(vm_id, move || async move {
                    let patched = slots
                        .vm_store
                        .patch(&id, |r| {
                            let mut policy = r
                                .get("policy")
                                .and_then(JsValue::as_object)
                                .cloned()
                                .unwrap_or_else(JsObject::new);
                            match level {
                                Some(lv) => {
                                    policy.set("priority", lv as f64);
                                }
                                None => {
                                    policy.remove("priority");
                                }
                            }
                            r.set("policy", policy);
                            r.set(
                                    "updated_at",
                                    vm2_slot::util::iso_from_ms(
                                        vm2_jscompat::time::now_millis() as i64
                                    ),
                                );
                            vm2_slot::vm_file::Patch::Mutated
                        })
                        .map_err(|e| e.to_string())?;
                    let Some(vm) = patched else {
                        return Err("vm_not_found".to_owned());
                    };
                    let _ =
                        vm2_slot::lifecycle::VmPgMirror::upsert(slots.mirror.as_ref(), &vm).await;
                    Ok(())
                })
                .await
                .map_err(|e| e.to_string())?;
            if res.is_ok() {
                (self.on_resync)("plugin_openai_degraded_schedule_level");
            }
            res
        })
    }

    fn switch_proxy<'a>(
        &'a self,
        slot: &'a OpenAiSlotInfo,
        _old_proxy_id: Option<&'a str>,
        new_proxy_id: &'a str,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            let Some(patch_rt) = self.patch_runtime.clone() else {
                return Err("patch_runtime_unavailable".to_owned());
            };
            let world = self.clone();
            let target = slot.clone();
            let pid = new_proxy_id.to_owned();
            let res = self
                .slots
                .lifecycle
                .exec
                .run(&slot.id, move || async move {
                    if !world.binding_matches(&target) {
                        return Err("probe_account_changed".into());
                    }
                    patch_rt.rebind_exit(&target.id, Some(pid.as_str())).await
                })
                .await
                .map_err(|e| e.to_string())?;
            if res.is_ok() {
                (self.on_resync)("plugin_openai_degraded_switch_proxy");
            }
            res
        })
    }

    fn refresh_openai_quota<'a>(&'a self, vm_id: &'a str) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            let out =
                crate::cp_routes::vm_codex::query_openai_quota_for_slot(&self.cp_routes, vm_id)
                    .await;
            if out.get("ok") == Some(&Value::Bool(true)) {
                Ok(())
            } else {
                Err(out
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("openai_quota_refresh_failed")
                    .to_owned())
            }
        })
    }

    fn load_plugin(&self) -> BoxFut<'_, Result<Option<PluginRecord>, String>> {
        Box::pin(async move {
            self.store
                .plugins()
                .get_plugin(PLUGIN_ID)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn save_plugin<'a>(&'a self, rec: &'a PluginRecord) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            let committed = self
                .store
                .plugins()
                .upsert_plugin(rec)
                .await
                .map_err(|e| e.to_string())?;
            committed.publish(self.store.cache().as_ref());
            Ok(())
        })
    }

    fn update_last_run<'a>(
        &'a self,
        default_enabled: bool,
        default_config: &'a Value,
        last_run_at: &'a str,
        summary: &'a Value,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            let committed = self
                .store
                .plugins()
                .update_plugin_last_run(
                    PLUGIN_ID,
                    default_enabled,
                    default_config,
                    last_run_at,
                    summary,
                )
                .await
                .map_err(|e| e.to_string())?;
            committed.publish(self.store.cache().as_ref());
            Ok(())
        })
    }

    fn load_slot_states(
        &self,
    ) -> BoxFut<'_, Result<HashMap<String, PluginSlotStateRecord>, String>> {
        Box::pin(async move {
            self.store
                .plugins()
                .slot_state_map(PLUGIN_ID)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn get_slot_state<'a>(
        &'a self,
        vm_id: &'a str,
    ) -> BoxFut<'a, Result<Option<PluginSlotStateRecord>, String>> {
        Box::pin(async move {
            self.store
                .plugins()
                .get_slot_state(PLUGIN_ID, vm_id)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn save_slot_state<'a>(
        &'a self,
        rec: &'a PluginSlotStateRecord,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            let committed = self
                .store
                .plugins()
                .upsert_slot_state(rec)
                .await
                .map_err(|e| e.to_string())?;
            committed.publish(self.store.cache().as_ref());
            Ok(())
        })
    }

    fn save_probe_state<'a>(
        &'a self,
        slot: &'a OpenAiSlotInfo,
        rec: &'a PluginSlotStateRecord,
        expected: Option<&'a PluginSlotStateRecord>,
    ) -> BoxFut<'a, Result<(), String>> {
        // Serialize only the final account check and write with lifecycle operations.
        let world = self.clone();
        let target = slot.clone();
        let rec = rec.clone();
        let expected = expected.cloned();
        Box::pin(async move {
            self.slots
                .lifecycle
                .exec
                .run(&slot.id, move || async move {
                    if !world.binding_matches(&target) {
                        return Err("probe_account_changed".into());
                    }
                    let committed = world
                        .store
                        .plugins()
                        .save_probe_state(&rec, expected.as_ref())
                        .await
                        .map_err(|e| e.to_string())?;
                    committed.publish(world.store.cache().as_ref());
                    if rec.restricted != expected.is_some_and(|r| r.restricted) {
                        world
                            .set_degraded_restricted(
                                &target.id,
                                rec.restricted,
                                rec.restricted_reason.as_deref(),
                            )
                            .await?;
                    }
                    Ok(())
                })
                .await
                .map_err(|e| e.to_string())?
        })
    }

    fn set_degraded_restricted<'a>(
        &'a self,
        vm_id: &'a str,
        restricted: bool,
        _reason: Option<&'a str>,
    ) -> BoxFut<'a, Result<(), String>> {
        let node_key = compact_str::CompactString::from(format!("codex_vm:{vm_id}"));
        let engine = Arc::clone(&self.engine);
        let on_resync = Arc::clone(&self.on_resync);
        Box::pin(async move {
            engine.update_telemetry(scheduler_proto::TelemetryBatchRequest {
                source: scheduler_proto::TelemetrySource::Full,
                nodes: vec![scheduler_proto::NodeTelemetryUpdate {
                    node_key,
                    openai_degraded_restricted: Some(restricted),
                    ..Default::default()
                }],
            });
            on_resync("plugin_openai_degraded_restrict");
            Ok(())
        })
    }

    fn insert_run<'a>(
        &'a self,
        rec: &'a PluginRunRecord,
    ) -> BoxFut<'a, Result<PluginRunRecord, String>> {
        Box::pin(async move {
            let committed = self
                .store
                .plugins()
                .insert_run(rec)
                .await
                .map_err(|e| e.to_string())?;
            let saved = committed.value().clone();
            committed.publish(self.store.cache().as_ref());
            Ok(saved)
        })
    }

    fn list_runs(&self, limit: i64) -> BoxFut<'_, Result<Vec<PluginRunRecord>, String>> {
        Box::pin(async move {
            self.store
                .plugins()
                .list_runs(PLUGIN_ID, limit)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn on_state_changed(&self) {
        if let Some(ref cache) = self.list_cache {
            cache.invalidate();
        }
    }
}

fn map_err(err: PluginRunError) -> PluginApiError {
    PluginApiError {
        status: err.status,
        code: err.code,
        message: err.message,
    }
}

/// Registry of built-in panel plugins (currently `openai-degraded`).
pub struct GatewayPlugins {
    pub openai_degraded: Arc<OpenAiDegradedMonitor>,
}

impl GatewayPlugins {
    pub fn new(world: Arc<GatewayOpenAiDegradedWorld>) -> Self {
        let now: Arc<dyn Fn() -> i64 + Send + Sync> =
            Arc::new(|| vm2_jscompat::time::now_millis() as i64);
        Self {
            openai_degraded: Arc::new(OpenAiDegradedMonitor::new(world, now)),
        }
    }
}

#[async_trait::async_trait]
impl PluginRuntime for GatewayPlugins {
    async fn list_plugins(&self) -> Result<Value, PluginApiError> {
        let one = self.openai_degraded.summary().await.map_err(map_err)?;
        Ok(plugins_list_payload(vec![one]))
    }

    async fn get_plugin(&self, id: &str, runs_limit: i64) -> Result<Value, PluginApiError> {
        if id != PLUGIN_ID {
            return Err(PluginApiError::not_found(
                "plugin_not_found",
                format!("未知插件: {id}"),
            ));
        }
        self.openai_degraded
            .detail(runs_limit)
            .await
            .map_err(map_err)
    }

    async fn update_plugin(&self, id: &str, body: &Value) -> Result<Value, PluginApiError> {
        if id != PLUGIN_ID {
            return Err(PluginApiError::not_found(
                "plugin_not_found",
                format!("未知插件: {id}"),
            ));
        }
        self.openai_degraded.update(body).await.map_err(map_err)
    }

    async fn run_plugin(&self, id: &str, body: &Value) -> Result<Value, PluginApiError> {
        if id != PLUGIN_ID {
            return Err(PluginApiError::not_found(
                "plugin_not_found",
                format!("未知插件: {id}"),
            ));
        }
        let vm_id = body
            .get("vm_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let out = self.openai_degraded.run_now(vm_id).await.map_err(map_err)?;
        Ok(json!({
            "plugin_id": PLUGIN_ID,
            "run": out.run,
            "results": out.results,
        }))
    }

    async fn recover_plugin_slot(&self, id: &str, body: &Value) -> Result<Value, PluginApiError> {
        if id != PLUGIN_ID {
            return Err(PluginApiError::not_found(
                "plugin_not_found",
                format!("未知插件: {id}"),
            ));
        }
        let vm_id = body
            .get("vm_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| PluginApiError::bad_request("invalid_vm_id", "缺少 vm_id"))?;
        self.openai_degraded
            .recover_slot(vm_id)
            .await
            .map_err(map_err)
    }
}

/// Late-bound plugin runtime holder attached to `PanelState` before monitors are constructed.
#[derive(Default)]
pub struct LatePlugins {
    inner: OnceLock<Arc<GatewayPlugins>>,
}

impl LatePlugins {
    pub fn attach(&self, plugins: Arc<GatewayPlugins>) {
        let _ = self.inner.set(plugins);
    }

    pub fn get(&self) -> Option<&Arc<GatewayPlugins>> {
        self.inner.get()
    }
}

fn plugins_not_ready() -> PluginApiError {
    PluginApiError {
        status: 503,
        code: "plugins_unavailable",
        message: "插件系统尚未初始化完成".into(),
    }
}

#[async_trait::async_trait]
impl PluginRuntime for LatePlugins {
    async fn list_plugins(&self) -> Result<Value, PluginApiError> {
        self.get()
            .ok_or_else(plugins_not_ready)?
            .list_plugins()
            .await
    }

    async fn get_plugin(&self, id: &str, runs_limit: i64) -> Result<Value, PluginApiError> {
        self.get()
            .ok_or_else(plugins_not_ready)?
            .get_plugin(id, runs_limit)
            .await
    }

    async fn update_plugin(&self, id: &str, body: &Value) -> Result<Value, PluginApiError> {
        self.get()
            .ok_or_else(plugins_not_ready)?
            .update_plugin(id, body)
            .await
    }

    async fn run_plugin(&self, id: &str, body: &Value) -> Result<Value, PluginApiError> {
        self.get()
            .ok_or_else(plugins_not_ready)?
            .run_plugin(id, body)
            .await
    }

    async fn recover_plugin_slot(&self, id: &str, body: &Value) -> Result<Value, PluginApiError> {
        self.get()
            .ok_or_else(plugins_not_ready)?
            .recover_plugin_slot(id, body)
            .await
    }
}

/// Register the Leader-only scheduled job for built-in plugins on [`JobRunner`].
pub fn register_jobs(runner: &Arc<JobRunner>, plugins: Arc<GatewayPlugins>) {
    let mon = Arc::clone(&plugins.openai_degraded);
    runner.register(
        JobSpec::leader("plugin-openai-degraded", Duration::from_secs(30))
            .initial_delay(Duration::from_secs(30))
            .timeout(Duration::from_secs(600)),
        job(move |_ctx| {
            let mon = Arc::clone(&mon);
            async move {
                match mon.maybe_run_scheduled().await {
                    Some(_) => Ok(JobOutcome::Done),
                    None => Ok(JobOutcome::Skipped("not_due_or_disabled".into())),
                }
            }
        }),
    );
}

#[cfg(test)]
mod slot_identity_tests {
    use super::*;

    #[test]
    fn probes_follow_account_and_credential_version() {
        let vm = |id: &str, version: u64| {
            json!({
                "id": "vm-test", "platform": "openai",
                "codex": {"chatgpt_account_id":id,"_token_version":version}
            })
        };
        let binding = probe_binding(&vm("a", 1));
        assert!(binding.is_some());
        assert_ne!(binding, probe_binding(&vm("b", 1)));
        assert_ne!(binding, probe_binding(&vm("a", 2)));
    }

    /// #4663 review P2-2: after a switch to A the row still holds B's email and plan; the plugin
    /// must not report them for A. The row of the current account is used as before.
    #[test]
    fn plugin_identity_follows_the_current_account() {
        let vm = |id: &str| {
            json!({"id": "vm-test", "platform": "openai", "status": "running",
            "codex": {"chatgpt_account_id": id}})
        };
        let b_key = vm2_schedcfg::codex::codex_chatgpt_account_session_key(&vm("fake-b"));
        let row = json!({
            "vm_id": "vm-test", "chatgpt_account_id": "fake-b",
            "email": "fake-b@example.invalid", "plan_type": "fake-plan",
            "extra": {"codex_quota_account": b_key, "codex_primary_used_percent": 30,
                      "codex_primary_window_minutes": 300},
            "updated_at": "2027-01-15T08:00:00.000Z"
        });
        assert_eq!(slot_identity(&vm("fake-a"), Some(&row)), (None, None));
        assert_eq!(
            slot_identity(&vm("fake-b"), Some(&row)),
            (
                Some("fake-b@example.invalid".to_owned()),
                Some("fake-plan".to_owned())
            )
        );
    }
}
