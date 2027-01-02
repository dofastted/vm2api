use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use gateway_translation::{
    cancel::Cancel,
    config::PLUGIN_ID as TRANSLATION_PLUGIN_ID,
    engine::{Engine, OutboundFilter, OwnedFilter, Request},
    plugin::{
        Plugin as TranslationPlugin, PluginError as TranslationError, Stored,
        World as TranslationWorld,
    },
    prompt::Validator,
    provider::HttpTransport,
};
use gateway_upstream::prompt_translation::{
    PromptTranslation, PromptTranslationBudget, PromptTranslationScope, PromptTranslator,
    RedactionFilter,
};
use serde_json::{Value, json};
use vm2_jobs::{JobOutcome, JobRunner, JobSpec, job};
use vm2_monitors::dubias_fingerprint::{
    DubiasFingerprintMonitor, DubiasFingerprintWorld, PLUGIN_ID as DUBIAS_PLUGIN_ID,
};
use vm2_monitors::openai_degraded::{
    CUSTOM_AUDIO_ID, OpenAiDegradedMonitor, OpenAiDegradedWorld, OpenAiSlotInfo, PLUGIN_ID,
    PluginRunError, ProxyCandidate,
};
use vm2_monitors::pelican_bicycle::{
    PLUGIN_ID as PELICAN_PLUGIN_ID, PelicanBicycleMonitor, PelicanBicycleWorld,
};
use vm2_panel::handlers::plugins::{PluginApiError, PluginRuntime, plugins_list_payload};
use vm2_panel::handlers::slots::cache::ListCache;
use vm2_panel::handlers::slots::patch::SlotPatchRuntime;
#[cfg(test)]
use vm2_slot::jscompat_local::json::JsObject;
use vm2_slot::jscompat_local::json::JsValue;
use vm2_slot::json_bridge::to_serde;
use vm2_slotjobs::world::BoxFut;
use vm2_store::repos::plugins::{PluginRecord, PluginRunRecord, PluginSlotStateRecord};

use crate::cp_routes::CpRoutesState;
use crate::cp_wire::monitors::Shared as MonitorShared;
use crate::cp_wire::slots::{ResyncCallback, SlotPlane};
use crate::cp_wire::thinking_sig_plugin::ThinkingSignaturePlugin;
use gateway_proto::thinking_sig_cipher::PLUGIN_ID as THINKING_SIG_PLUGIN_ID;

pub(crate) type DegradedUpdate = Arc<dyn Fn(&PluginSlotStateRecord) + Send + Sync>;

#[derive(Clone)]
pub struct GatewayOpenAiDegradedWorld {
    pub slots: Arc<SlotPlane>,
    pub(crate) update_degraded: DegradedUpdate,
    pub(crate) update_image_policy: Arc<dyn Fn(bool) + Send + Sync>,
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

fn slot_identity(
    vm: &Value,
    runtime: Option<&Value>,
    live_reset: Option<u64>,
) -> (Option<String>, Option<String>, u8) {
    let now = crate::cp_routes::CpRoutesState::now_ms() as f64;
    let view = vm2_schedcfg::codex::merge_codex_runtime_into_vm(vm, runtime, now);
    let codex = view.get("codex").cloned().unwrap_or(Value::Null);
    let email = str_field(&codex, "email").or_else(|| str_field(&view, "email"));
    let plan = ["plan_type", "chatgpt_plan_type"]
        .into_iter()
        .find_map(|k| str_field(&codex, k));
    let (level, _) =
        vm2_schedcfg::codex::codex_schedule_level(&view, now, true, live_reset.map(|ms| ms as f64));
    (email, plan, level as u8)
}

/// Exclude ChatGPT SIWC slots: their token is not valid for the Codex audio-probe backend.
fn is_audio_probe_slot(vm: &Value) -> bool {
    vm2_schedcfg::codex::is_codex_vm(vm) && !vm.pointer("/codex/siwc").is_some_and(Value::is_object)
}

pub(super) fn probe_binding(vm: &Value) -> Option<(String, Option<u64>)> {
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

fn switch_candidates(
    pool: &vm2_slot::proxy_pool::Pool,
    running_by_proxy: &HashMap<String, u32>,
) -> Vec<ProxyCandidate> {
    let mut out = Vec::new();
    for row in pool.rows() {
        let Ok(seats) = pool.degraded_switch_seats(row) else {
            continue;
        };
        let id = row.get("id").map(JsValue::to_js_string).unwrap_or_default();
        let host = row
            .get("host")
            .map(JsValue::to_js_string)
            .map(|s| s.trim().to_owned())
            .unwrap_or_default();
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
        let running_vms = running_by_proxy.get(&id).copied().unwrap_or(0);
        out.push(ProxyCandidate {
            id,
            host,
            port,
            label,
            geo_country_code,
            running_vms,
            bound_count: seats.used as u32,
            bind_limit: seats.limit as u32,
        });
    }
    out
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
                if !is_audio_probe_slot(&val) {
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
                let live_reset = self
                    .cp_routes
                    .engine
                    .node_live_quota_reset_7d_at_ms(&format!("codex_vm:{id}"));
                let (email, plan_type, level) = slot_identity(&val, runtime.as_ref(), live_reset);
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
                    schedule_level: Some(level),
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
            switch_candidates(&ctl.pool, &running_by_proxy)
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
        prompt: &'a str,
        audio: Option<&'a Value>,
    ) -> BoxFut<'a, Value> {
        Box::pin(async move {
            self.monitors_shared
                .probe_codex_degradation(vm_id, model, session_id, timeout_ms, prompt, audio)
                .await
        })
    }

    fn load_custom_audio(&self) -> BoxFut<'_, Result<Option<PluginRecord>, String>> {
        Box::pin(async move {
            self.store
                .plugins()
                .get_plugin(CUSTOM_AUDIO_ID)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn set_schedule_level<'a>(
        &'a self,
        _vm_id: &'a str,
        _level: Option<u8>,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async { Err("Codex schedule level is managed automatically".into()) })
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
                    patch_rt
                        .rebind_exit(&target.id, Some(pid.as_str()), true)
                        .await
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
                    if rec.restricted != expected.as_ref().is_some_and(|r| r.restricted)
                        || vm2_monitors::openai_degraded::needs_recovery(&rec)
                            != expected
                                .as_ref()
                                .is_some_and(vm2_monitors::openai_degraded::needs_recovery)
                        || vm2_monitors::openai_degraded::parse_recovery_warmup(
                            rec.last_signals.as_ref(),
                        ) != expected.as_ref().and_then(|r| {
                            vm2_monitors::openai_degraded::parse_recovery_warmup(
                                r.last_signals.as_ref(),
                            )
                        })
                    {
                        world.publish_degradation(&rec);
                    }
                    Ok(())
                })
                .await
                .map_err(|e| e.to_string())?
        })
    }

    fn publish_degradation(&self, rec: &PluginSlotStateRecord) {
        (self.update_degraded)(rec);
        (self.on_resync)("plugin_openai_degraded_restrict");
    }

    fn publish_image_policy(&self, pause: bool) {
        (self.update_image_policy)(pause);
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

struct ProbePluginWorld {
    base: Arc<GatewayOpenAiDegradedWorld>,
    degraded: Arc<OpenAiDegradedMonitor>,
}

impl PelicanBicycleWorld for ProbePluginWorld {
    fn list_openai_slots(&self) -> BoxFut<'_, Vec<OpenAiSlotInfo>> {
        OpenAiDegradedWorld::list_openai_slots(self.base.as_ref())
    }

    fn probe_slot_pelican<'a>(
        &'a self,
        vm_id: &'a str,
        model: &'a str,
        prompt: &'a str,
        reasoning_effort: &'a str,
        session_id: &'a str,
        timeout_ms: u64,
    ) -> BoxFut<'a, Value> {
        Box::pin(async move {
            self.base
                .monitors_shared
                .probe_codex_pelican(
                    vm_id,
                    model,
                    prompt,
                    reasoning_effort,
                    session_id,
                    timeout_ms,
                )
                .await
        })
    }

    fn load_plugin(&self) -> BoxFut<'_, Result<Option<PluginRecord>, String>> {
        Box::pin(async move {
            self.base
                .store
                .plugins()
                .get_plugin(PELICAN_PLUGIN_ID)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn save_plugin<'a>(&'a self, rec: &'a PluginRecord) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            let committed = self
                .base
                .store
                .plugins()
                .upsert_plugin(rec)
                .await
                .map_err(|e| e.to_string())?;
            committed.publish(self.base.store.cache().as_ref());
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
                .base
                .store
                .plugins()
                .update_plugin_last_run(
                    PELICAN_PLUGIN_ID,
                    default_enabled,
                    default_config,
                    last_run_at,
                    summary,
                )
                .await
                .map_err(|e| e.to_string())?;
            committed.publish(self.base.store.cache().as_ref());
            Ok(())
        })
    }

    fn load_slot_states(
        &self,
    ) -> BoxFut<'_, Result<HashMap<String, PluginSlotStateRecord>, String>> {
        Box::pin(async move {
            self.base
                .store
                .plugins()
                .slot_state_map(PELICAN_PLUGIN_ID)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn get_slot_state<'a>(
        &'a self,
        vm_id: &'a str,
    ) -> BoxFut<'a, Result<Option<PluginSlotStateRecord>, String>> {
        Box::pin(async move {
            self.base
                .store
                .plugins()
                .get_slot_state(PELICAN_PLUGIN_ID, vm_id)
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
                .base
                .store
                .plugins()
                .upsert_slot_state(rec)
                .await
                .map_err(|e| e.to_string())?;
            committed.publish(self.base.store.cache().as_ref());
            Ok(())
        })
    }

    fn insert_run<'a>(
        &'a self,
        run: &'a PluginRunRecord,
    ) -> BoxFut<'a, Result<PluginRunRecord, String>> {
        Box::pin(async move {
            let committed = self
                .base
                .store
                .plugins()
                .insert_run(run)
                .await
                .map_err(|e| e.to_string())?;
            let out = committed.value().clone();
            committed.publish(self.base.store.cache().as_ref());
            Ok(out)
        })
    }

    fn list_runs(&self, limit: i64) -> BoxFut<'_, Result<Vec<PluginRunRecord>, String>> {
        Box::pin(async move {
            self.base
                .store
                .plugins()
                .list_runs(PELICAN_PLUGIN_ID, limit)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn load_openai_degraded_states(
        &self,
    ) -> BoxFut<'_, Result<HashMap<String, PluginSlotStateRecord>, String>> {
        OpenAiDegradedWorld::load_slot_states(self.base.as_ref())
    }

    fn apply_manual_degraded_sync<'a>(
        &'a self,
        vm_id: &'a str,
        degraded: bool,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(self.degraded.apply_manual_review(vm_id, degraded))
    }

    fn on_state_changed(&self) {
        OpenAiDegradedWorld::on_state_changed(self.base.as_ref());
    }
}

impl DubiasFingerprintWorld for ProbePluginWorld {
    fn list_openai_slots(&self) -> BoxFut<'_, Vec<OpenAiSlotInfo>> {
        OpenAiDegradedWorld::list_openai_slots(self.base.as_ref())
    }

    fn fingerprint_sample<'a>(&'a self, vm_id: &'a str, args: &'a Value) -> BoxFut<'a, Value> {
        Box::pin(self.base.monitors_shared.fingerprint_sample(vm_id, args))
    }

    fn load_plugin(&self) -> BoxFut<'_, Result<Option<PluginRecord>, String>> {
        Box::pin(async move {
            self.base
                .store
                .plugins()
                .get_plugin(DUBIAS_PLUGIN_ID)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn save_plugin<'a>(&'a self, rec: &'a PluginRecord) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            let committed = self
                .base
                .store
                .plugins()
                .upsert_plugin(rec)
                .await
                .map_err(|e| e.to_string())?;
            committed.publish(self.base.store.cache().as_ref());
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
                .base
                .store
                .plugins()
                .update_plugin_last_run(
                    DUBIAS_PLUGIN_ID,
                    default_enabled,
                    default_config,
                    last_run_at,
                    summary,
                )
                .await
                .map_err(|e| e.to_string())?;
            committed.publish(self.base.store.cache().as_ref());
            Ok(())
        })
    }

    fn load_slot_states(
        &self,
    ) -> BoxFut<'_, Result<HashMap<String, PluginSlotStateRecord>, String>> {
        Box::pin(async move {
            self.base
                .store
                .plugins()
                .slot_state_map(DUBIAS_PLUGIN_ID)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn get_slot_state<'a>(
        &'a self,
        vm_id: &'a str,
    ) -> BoxFut<'a, Result<Option<PluginSlotStateRecord>, String>> {
        Box::pin(async move {
            self.base
                .store
                .plugins()
                .get_slot_state(DUBIAS_PLUGIN_ID, vm_id)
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
                .base
                .store
                .plugins()
                .upsert_slot_state(rec)
                .await
                .map_err(|e| e.to_string())?;
            committed.publish(self.base.store.cache().as_ref());
            Ok(())
        })
    }

    fn insert_run<'a>(
        &'a self,
        rec: &'a PluginRunRecord,
    ) -> BoxFut<'a, Result<PluginRunRecord, String>> {
        Box::pin(async move {
            let committed = self
                .base
                .store
                .plugins()
                .insert_run(rec)
                .await
                .map_err(|e| e.to_string())?;
            let saved = committed.value().clone();
            committed.publish(self.base.store.cache().as_ref());
            Ok(saved)
        })
    }

    fn list_runs(&self, limit: i64) -> BoxFut<'_, Result<Vec<PluginRunRecord>, String>> {
        Box::pin(async move {
            self.base
                .store
                .plugins()
                .list_runs(DUBIAS_PLUGIN_ID, limit)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn load_openai_degraded_states(
        &self,
    ) -> BoxFut<'_, Result<HashMap<String, PluginSlotStateRecord>, String>> {
        OpenAiDegradedWorld::load_slot_states(self.base.as_ref())
    }

    fn apply_manual_degraded_sync<'a>(
        &'a self,
        vm_id: &'a str,
        degraded: bool,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(self.degraded.apply_manual_review(vm_id, degraded))
    }

    fn note_manual_suspected_recovery<'a>(
        &'a self,
        vm_id: &'a str,
        model: &'a str,
        detail: &'a str,
        fingerprint: &'a Value,
        at: &'a str,
    ) -> BoxFut<'a, Result<bool, String>> {
        Box::pin(
            self.degraded
                .note_suspected_recovery(vm_id, model, detail, fingerprint, at),
        )
    }

    fn on_state_changed(&self) {
        OpenAiDegradedWorld::on_state_changed(self.base.as_ref());
    }
}

fn map_err(err: PluginRunError) -> PluginApiError {
    PluginApiError {
        status: err.status,
        code: err.code,
        message: err.message,
    }
}

pub struct GatewayTranslationWorld {
    pub store: vm2_store::Store,
}

#[async_trait::async_trait]
impl TranslationWorld for GatewayTranslationWorld {
    async fn load(&self) -> Result<Option<Stored>, String> {
        let record = self
            .store
            .plugins()
            .get_plugin(TRANSLATION_PLUGIN_ID)
            .await
            .map_err(|e| e.to_string())?;
        Ok(record.map(|record| Stored {
            enabled: record.enabled,
            config: record.config,
            updated_at: Some(record.updated_at),
        }))
    }

    async fn save(&self, stored: &Stored) -> Result<(), String> {
        let committed = self
            .store
            .plugins()
            .upsert_plugin(&PluginRecord {
                id: TRANSLATION_PLUGIN_ID.to_owned(),
                enabled: stored.enabled,
                config: stored.config.clone(),
                last_run_at: None,
                last_run_summary: None,
                updated_at: String::new(),
            })
            .await
            .map_err(|e| e.to_string())?;
        committed.publish(self.store.cache().as_ref());
        Ok(())
    }

    fn can_seal(&self) -> bool {
        self.store.secret().enabled()
    }

    fn seal(&self, key: &str) -> Result<String, gateway_translation::TranslationError> {
        // `maybe_encrypt` would store the clear key without a database secret: refuse instead.
        if !self.can_seal() {
            return Err(gateway_translation::TranslationError::new(
                "translation_encryption_required",
            ));
        }
        self.store.secret().maybe_encrypt(Some(key)).ok_or_else(|| {
            gateway_translation::TranslationError::new("translation_encryption_required")
        })
    }

    fn open(&self, secret: &str) -> Result<String, gateway_translation::TranslationError> {
        self.store
            .secret()
            .maybe_decrypt(Some(secret))
            .ok()
            .flatten()
            .ok_or_else(|| gateway_translation::TranslationError::new("translation_key_locked"))
    }
}

pub fn new_translation_engine() -> Arc<Engine> {
    let validator = std::env::var("VM2API_TRANSLATION_VALIDATOR")
        .ok()
        .and_then(|v| v.parse::<Validator>().ok())
        .unwrap_or_default();
    let transport: Arc<dyn gateway_translation::provider::Transport> = match HttpTransport::new() {
        Ok(transport) => Arc::new(transport),
        Err(error) => {
            tracing::error!(%error, "[plugin:claude-translation] HTTP client unavailable; every translation degrades");
            Arc::new(gateway_translation::provider::Offline)
        }
    };
    Arc::new(Engine::new(transport, validator))
}

pub struct GatewaySentStore(pub Arc<gateway_store::GatewayCache>);

#[async_trait::async_trait]
impl gateway_translation::memory::SentStore for GatewaySentStore {
    async fn get(&self, keys: &[String]) -> Vec<Option<String>> {
        self.0.sent_translations(keys).await
    }

    async fn put(&self, entries: &[(String, String)]) {
        self.0.put_sent_translations(entries).await;
    }
}

pub struct GatewayPromptTranslator(pub Arc<Engine>);

pub struct GatewayReplyInjection(pub std::sync::Arc<gateway_translation::engine::ReplyHandle>);

#[async_trait::async_trait]
impl gateway_upstream::prompt_translation::ReplyInjection for GatewayReplyInjection {
    fn final_only(&self) -> bool {
        self.0.final_only()
    }

    fn echo(&self) -> String {
        self.0.echo().to_owned()
    }

    async fn translate(&self, text: &str, cancelled: bool) -> String {
        if cancelled {
            return String::new();
        }
        let cancel = gateway_translation::cancel::Cancel::new();
        self.0.translate_block(text, &cancel).await
    }

    fn segment(&self, shown: &str, translated: &str) -> String {
        self.0.segment(shown, translated)
    }
}
#[async_trait::async_trait]
impl PromptTranslator for GatewayPromptTranslator {
    fn enabled(&self) -> bool {
        self.0.enabled()
    }

    fn direction(&self, scope: PromptTranslationScope<'_>) -> Option<&'static str> {
        let settings = self.0.settings();
        let config = &settings.config;
        config
            .enabled
            .then(|| config.mode_for(scope.api_key_id, scope.account_id))
            .flatten()
            .map(|mode| mode.as_str())
    }

    async fn translate(
        &self,
        items: &mut [gateway_ir::FlatItem],
        scope: PromptTranslationScope<'_>,
        budget: PromptTranslationBudget,
        redaction: RedactionFilter<'_>,
        reply_filter: Option<OwnedFilter>,
    ) -> PromptTranslation {
        // Step 2 has no outer request-deadline guard; pass remaining budget directly to the engine.
        let cancel = Cancel::new();
        let now = gateway_translation::cancel::now_ms();
        let left_ms = budget
            .deadline
            .saturating_duration_since(Instant::now())
            .as_secs_f64()
            * 1000.0;
        let outbound_filter = redaction.map(|blocks| blocks as OutboundFilter<'_>);
        let outcome = self
            .0
            .translate(
                items,
                Request {
                    cancel: Some(&cancel),
                    deadline_ms: Some(now + left_ms),
                    received_at_ms: Some(now + left_ms - budget.total_ms as f64),
                    answers: scope.anthropic_inbound,
                    api_key_id: scope.api_key_id,
                    account_id: scope.account_id,
                    outbound_filter,
                    reply_filter,
                },
            )
            .await;
        match outcome {
            Ok(outcome) => {
                tracing::debug!(
                    status = outcome.meta.as_ref().map(|meta| meta.status),
                    "[plugin:claude-translation] prompt"
                );
                if let Some(reply) = outcome.reply {
                    let translator = Arc::new(GatewayReplyInjection(reply));
                    if outcome.changed {
                        PromptTranslation::ChangedWithReply { translator }
                    } else {
                        PromptTranslation::ReplyOnly { translator }
                    }
                } else if outcome.changed {
                    PromptTranslation::Changed
                } else {
                    PromptTranslation::Untouched
                }
            }
            Err(failure) => {
                tracing::warn!(
                    code = failure.error.code,
                    reason = failure.error.reason,
                    "[plugin:claude-translation] request rejected"
                );
                PromptTranslation::Rejected {
                    code: failure.error.code,
                    reason: failure.error.reason,
                }
            }
        }
    }
}

fn map_translation(error: TranslationError) -> PluginApiError {
    PluginApiError {
        status: error.status,
        code: error.code,
        message: error.message,
    }
}

fn unknown_plugin(id: &str) -> PluginApiError {
    PluginApiError::not_found("plugin_not_found", format!("未知插件: {id}"))
}

pub struct GatewayPlugins {
    pub openai_degraded: Arc<OpenAiDegradedMonitor>,
    pub pelican_bicycle: Arc<PelicanBicycleMonitor>,
    pub dubias_fingerprint: Arc<DubiasFingerprintMonitor>,
    pub claude_translation: Arc<TranslationPlugin>,
    pub thinking_signature: Arc<ThinkingSignaturePlugin>,
    routing: Arc<dyn Fn() -> serde_json::Value + Send + Sync>,
}

impl GatewayPlugins {
    pub fn new(
        world: Arc<GatewayOpenAiDegradedWorld>,
        translation_world: Arc<GatewayTranslationWorld>,
        translation: Arc<Engine>,
        thinking_sig_cipher: Arc<gateway_proto::thinking_sig_cipher::ThinkingSigCipher>,
        data_dir: std::path::PathBuf,
        routing: Arc<dyn Fn() -> serde_json::Value + Send + Sync>,
    ) -> Self {
        let now: Arc<dyn Fn() -> i64 + Send + Sync> =
            Arc::new(|| vm2_jscompat::time::now_millis() as i64);
        let degraded = Arc::new(OpenAiDegradedMonitor::new(
            Arc::clone(&world) as Arc<dyn OpenAiDegradedWorld>,
            Arc::clone(&now),
        ));
        let thinking_signature = Arc::new(ThinkingSignaturePlugin::new(
            thinking_sig_cipher,
            world.store.clone(),
            data_dir,
            Arc::clone(&routing),
        ));
        let probe_world = Arc::new(ProbePluginWorld {
            base: world,
            degraded: Arc::clone(&degraded),
        });
        Self {
            openai_degraded: degraded,
            pelican_bicycle: Arc::new(PelicanBicycleMonitor::new(
                Arc::clone(&probe_world) as Arc<dyn PelicanBicycleWorld>,
                Arc::clone(&now),
            )),
            dubias_fingerprint: Arc::new(DubiasFingerprintMonitor::new(probe_world, now)),
            claude_translation: Arc::new(TranslationPlugin::new(
                translation,
                translation_world,
                std::env::var("DEEPSEEK_API_KEY").ok(),
            )),
            thinking_signature,
            routing,
        }
    }

    pub async fn load_thinking_signature(&self, at_promotion: bool) {
        let plugin = Arc::clone(&self.thinking_signature);
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), plugin.load()).await;
        match outcome {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                self.thinking_signature.mark_load_failed();
                tracing::warn!(
                    %error,
                    at_promotion,
                    "[plugin:anthropic-thinking-signature] settings load failed; fail-safe disabled until reload succeeds"
                );
                self.spawn_thinking_signature_reload_loop();
            }
            Err(_) => {
                self.thinking_signature.mark_load_failed();
                tracing::warn!(
                    at_promotion,
                    "[plugin:anthropic-thinking-signature] settings load timed out after 5s; fail-safe disabled until reload succeeds"
                );
                self.spawn_thinking_signature_reload_loop();
            }
        }
    }

    fn spawn_thinking_signature_reload_loop(&self) {
        if !self.thinking_signature.try_start_reload_loop() {
            return;
        }
        let plugin = Arc::clone(&self.thinking_signature);
        tokio::spawn(async move {
            struct LoopReset(Arc<ThinkingSignaturePlugin>);
            impl Drop for LoopReset {
                fn drop(&mut self) {
                    self.0.finish_reload_loop();
                }
            }
            let _reset = LoopReset(Arc::clone(&plugin));
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                if !plugin.cipher().snapshot().load_error {
                    break;
                }
                let reloaded = matches!(
                    tokio::time::timeout(std::time::Duration::from_secs(5), plugin.load()).await,
                    Ok(Ok(()))
                );
                if reloaded {
                    tracing::info!(
                        "[plugin:anthropic-thinking-signature] settings re-read; stored settings back in force"
                    );
                    break;
                }
            }
        });
    }

    pub async fn flush_thinking_signature_stats(&self) {
        match tokio::time::timeout(
            std::time::Duration::from_secs(5),
            self.thinking_signature.flush_stats(),
        )
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                tracing::warn!(
                    %error,
                    "[plugin:anthropic-thinking-signature] stats flush failed"
                );
            }
            Err(_) => {
                tracing::warn!(
                    "[plugin:anthropic-thinking-signature] stats flush timed out after 5s"
                );
            }
        }
    }

    fn translation_redaction(&self) -> impl Fn(&str) -> bool + '_ {
        move |text: &str| {
            let routing = (self.routing)();
            let policy = routing.pointer("/vendors/anthropic").unwrap_or(&routing);
            let (enabled, redactor) = gateway_upstream::build_redactor_from_routing(policy);
            enabled && redactor.would_redact(text)
        }
    }

    pub async fn load_translation(&self, at_promotion: bool) {
        let plugin = Arc::clone(&self.claude_translation);
        let load = async move {
            if at_promotion {
                plugin.locked_load().await
            } else {
                plugin.load().await
            }
        };
        let outcome = match tokio::time::timeout(std::time::Duration::from_secs(5), load).await {
            Ok(outcome) => outcome,
            Err(_) => Err("translation settings load timed out after 5s".to_owned()),
        };
        match outcome {
            Ok(()) => {}
            Err(error) if at_promotion => {
                // Mark stale directly on timeout without acquiring `changes` so a wedged panel save
                // cannot block promotion.
                self.claude_translation.engine().mark_stale();
                tracing::warn!(
                    %error,
                    "[plugin:claude-translation] settings could not be re-read at promotion; marked stale: last-known on_failure applies, nothing is sent to the provider until a reload succeeds"
                );
                self.spawn_translation_reload_loop();
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    "[plugin:claude-translation] settings not loaded at boot; plugin stays off and requests pass through untranslated until the retry succeeds"
                );
                self.spawn_translation_reload_loop();
            }
        }
    }

    fn spawn_translation_reload_loop(&self) {
        let plugin = Arc::clone(&self.claude_translation);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                let reloaded =
                    tokio::time::timeout(std::time::Duration::from_secs(5), plugin.retry_load())
                        .await
                        .unwrap_or(false);
                if reloaded {
                    tracing::info!(
                        "[plugin:claude-translation] settings re-read; stored settings back in force"
                    );
                    break;
                }
            }
        });
    }
}

#[async_trait::async_trait]
impl PluginRuntime for GatewayPlugins {
    async fn list_plugins(&self) -> Result<Value, PluginApiError> {
        let degraded = self.openai_degraded.summary().await.map_err(map_err)?;
        let translation = self
            .claude_translation
            .summary()
            .await
            .map_err(map_translation)?;
        let thinking_sig = self.thinking_signature.summary().await?;
        let pelican = self.pelican_bicycle.summary().await.map_err(map_err)?;
        let dubias = self.dubias_fingerprint.summary().await.map_err(map_err)?;
        Ok(plugins_list_payload(vec![
            degraded,
            pelican,
            dubias,
            translation,
            thinking_sig,
        ]))
    }

    async fn get_plugin(&self, id: &str, runs_limit: i64) -> Result<Value, PluginApiError> {
        if id == THINKING_SIG_PLUGIN_ID {
            return self.thinking_signature.summary().await;
        }
        if id == TRANSLATION_PLUGIN_ID {
            return self
                .claude_translation
                .summary()
                .await
                .map_err(map_translation);
        }
        if id == PELICAN_PLUGIN_ID {
            return self
                .pelican_bicycle
                .detail(runs_limit)
                .await
                .map_err(map_err);
        }
        if id == DUBIAS_PLUGIN_ID {
            return self
                .dubias_fingerprint
                .detail(runs_limit)
                .await
                .map_err(map_err);
        }
        if id != PLUGIN_ID {
            return Err(unknown_plugin(id));
        }
        self.openai_degraded
            .detail(runs_limit)
            .await
            .map_err(map_err)
    }

    async fn update_plugin(&self, id: &str, body: &Value) -> Result<Value, PluginApiError> {
        if id == THINKING_SIG_PLUGIN_ID {
            return self.thinking_signature.update(body).await;
        }
        if id == TRANSLATION_PLUGIN_ID {
            return self
                .claude_translation
                .update(body)
                .await
                .map_err(map_translation);
        }
        if id == PELICAN_PLUGIN_ID {
            return self.pelican_bicycle.update(body).await.map_err(map_err);
        }
        if id == DUBIAS_PLUGIN_ID {
            return self.dubias_fingerprint.update(body).await.map_err(map_err);
        }
        if id != PLUGIN_ID {
            return Err(unknown_plugin(id));
        }
        self.openai_degraded.update(body).await.map_err(map_err)
    }

    async fn run_plugin(&self, id: &str, body: &Value) -> Result<Value, PluginApiError> {
        if id == THINKING_SIG_PLUGIN_ID {
            return self.thinking_signature.run_self_test().await;
        }
        if id == TRANSLATION_PLUGIN_ID {
            let redaction = self.translation_redaction();
            return self
                .claude_translation
                .preview(body, &redaction)
                .await
                .map_err(map_translation);
        }
        if id == DUBIAS_PLUGIN_ID {
            let vm_id = body
                .get("vm_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let only_untested = body
                .get("only_untested")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            return self
                .dubias_fingerprint
                .start_manual_run(vm_id, only_untested)
                .await
                .map_err(map_err);
        }
        if id == PELICAN_PLUGIN_ID {
            let vm_id = body
                .get("vm_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let out = self.pelican_bicycle.run_now(vm_id).await.map_err(map_err)?;
            return Ok(json!({
                "plugin_id": PELICAN_PLUGIN_ID,
                "run": out.run,
                "results": out.results,
            }));
        }
        if id != PLUGIN_ID {
            return Err(unknown_plugin(id));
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
        if id == TRANSLATION_PLUGIN_ID || id == THINKING_SIG_PLUGIN_ID {
            return Err(PluginApiError::bad_request(
                "unsupported",
                "该插件没有槽位可恢复",
            ));
        }
        if id == PELICAN_PLUGIN_ID {
            let vm_id = body
                .get("vm_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| PluginApiError::bad_request("invalid_vm_id", "缺少 vm_id"))?;
            return self
                .pelican_bicycle
                .set_manual_verdict(vm_id, "clear", true)
                .await
                .map_err(map_err);
        }
        if id != PLUGIN_ID {
            return Err(unknown_plugin(id));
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

    async fn get_plugin_audio(&self, id: &str, kind: &str) -> Result<Value, PluginApiError> {
        if id != PLUGIN_ID {
            return Err(unknown_plugin(id));
        }
        self.openai_degraded.audio_clip(kind).await.map_err(map_err)
    }

    async fn put_plugin_audio(&self, id: &str, body: &Value) -> Result<Value, PluginApiError> {
        if id != PLUGIN_ID {
            return Err(unknown_plugin(id));
        }
        self.openai_degraded
            .put_custom_audio(body)
            .await
            .map_err(map_err)
    }

    async fn delete_plugin_audio(&self, id: &str) -> Result<Value, PluginApiError> {
        if id != PLUGIN_ID {
            return Err(unknown_plugin(id));
        }
        self.openai_degraded
            .delete_custom_audio()
            .await
            .map_err(map_err)
    }
}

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

    async fn get_plugin_audio(&self, id: &str, kind: &str) -> Result<Value, PluginApiError> {
        self.get()
            .ok_or_else(plugins_not_ready)?
            .get_plugin_audio(id, kind)
            .await
    }

    async fn put_plugin_audio(&self, id: &str, body: &Value) -> Result<Value, PluginApiError> {
        self.get()
            .ok_or_else(plugins_not_ready)?
            .put_plugin_audio(id, body)
            .await
    }

    async fn delete_plugin_audio(&self, id: &str) -> Result<Value, PluginApiError> {
        self.get()
            .ok_or_else(plugins_not_ready)?
            .delete_plugin_audio(id)
            .await
    }
}

pub fn register_jobs(runner: &Arc<JobRunner>, plugins: Arc<GatewayPlugins>) {
    // No job timeout: every sample is time-bounded, and a pool-wide abort would lose the round.
    let dubias = Arc::clone(&plugins.dubias_fingerprint);
    runner.register(
        JobSpec::leader("plugin-dubias-fingerprint", Duration::from_secs(60))
            .initial_delay(Duration::from_secs(60)),
        job(move |_ctx| {
            let dubias = Arc::clone(&dubias);
            async move {
                match dubias.maybe_run_scheduled().await {
                    Some(_) => Ok(JobOutcome::Done),
                    None => Ok(JobOutcome::Skipped("not_due_or_disabled".into())),
                }
            }
        }),
    );
    let pelican = Arc::clone(&plugins.pelican_bicycle);
    runner.register(
        JobSpec::leader("plugin-pelican-bicycle", Duration::from_secs(60))
            .initial_delay(Duration::from_secs(45)),
        job(move |_ctx| {
            let pelican = Arc::clone(&pelican);
            async move {
                match pelican.maybe_run_scheduled().await {
                    Some(_) => Ok(JobOutcome::Done),
                    None => Ok(JobOutcome::Skipped("not_due_or_disabled".into())),
                }
            }
        }),
    );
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
    let sig_plugin = Arc::clone(&plugins.thinking_signature);
    runner.register(
        JobSpec::leader("plugin-thinking-signature-stats", Duration::from_secs(15))
            .initial_delay(Duration::from_secs(15))
            .timeout(Duration::from_secs(10)),
        job(move |_ctx| {
            let sig_plugin = Arc::clone(&sig_plugin);
            async move {
                match sig_plugin.flush_stats().await {
                    Ok(true) => Ok(JobOutcome::Done),
                    Ok(false) => Ok(JobOutcome::Skipped("clean".into())),
                    Err(e) => Err(e),
                }
            }
        }),
    );
}

#[cfg(test)]
mod slot_identity_tests {
    use super::*;
    use vm2_slot::proxy_pool::Pool;

    #[test]
    fn the_audio_probe_skips_slots_signed_in_with_chatgpt() {
        let gpt = json!({"id": "vm-c-01", "platform": "openai", "status": "running", "codex": {}});
        assert!(is_audio_probe_slot(&gpt));
        let mut siwc = gpt.clone();
        siwc["codex"]["siwc"] = json!({"subject": "user-1"});
        assert!(!is_audio_probe_slot(&siwc));
        assert!(!is_audio_probe_slot(&json!({"id": "vm-01"})));
    }

    #[test]
    fn switch_candidates_stay_inside_the_dedicated_pool() {
        let row = |id: &str, host: &str, status: &str| {
            JsObject::new()
                .with("id", id)
                .with("scheme", "socks5")
                .with("host", host)
                .with("port", 1080.0)
                .with("enabled", true)
                .with("status", status)
        };
        let rows = [
            row("px-local", "local", "ok"),
            row("px-a", "192.0.2.1", "ok"),
            row("px-b", "192.0.2.2", "ok"),
            row("px-new", "192.0.2.3", "unknown"),
            row("px-fail", "fail.example", "fail"),
            row("px-dead", "dead.example", "dead"),
            row("px-off", "off.example", "ok").with("enabled", false),
            row("px-empty", "", "ok"),
        ];
        let ids = |list: &[&str]| {
            let list = list.iter().map(|id| JsValue::from(*id)).collect();
            let config = JsObject::new().with("degraded_pool_ids", JsValue::Array(list));
            switch_candidates(&Pool::load(&rows, Some(&config), 0), &HashMap::new())
                .into_iter()
                .map(|p| p.id)
                .collect::<Vec<_>>()
        };
        let whole = ids(&[]);
        assert_eq!(whole, ["px-a", "px-b"]);
        assert_eq!(ids(&["px-b", "px-new"]), ["px-b"]);
        assert!(ids(&["px-new"]).is_empty());
        assert!(ids(&["px-fail", "px-dead", "px-off"]).is_empty());
        assert!(ids(&["px-deleted"]).is_empty());

        let rows = [row("px-v6", "2001:db8::1", "ok")];
        for ipv6 in [false, true] {
            let config = JsObject::new()
                .with("degraded_pool_ids", vec![JsValue::from("px-v6")])
                .with("ipv6_enabled", ipv6);
            let found = switch_candidates(&Pool::load(&rows, Some(&config), 0), &HashMap::new());
            assert_eq!(found.len(), usize::from(ipv6));
        }

        let bound = |id: &str, host: &str, vm: &str| {
            row(id, host, "ok").with("bound_vm_ids", vec![JsValue::from(vm)])
        };
        let rows = [
            bound("px-codex", "192.0.2.4", "vm-codex"),
            bound("px-claude", "192.0.2.5", "vm-claude"),
        ];
        for (limit, open) in [
            (0.0, vec![]),
            (1.0, vec![]),
            (2.0, vec!["px-codex", "px-claude"]),
        ] {
            let config = JsObject::new()
                .with("bind_limit", limit)
                .with("bind_limit_codex", 1.0);
            let pool = Pool::load(&rows, Some(&config), 0);
            let found = switch_candidates(&pool, &HashMap::new());
            let found: Vec<&str> = found.iter().map(|p| p.id.as_str()).collect();
            assert_eq!(found, open);
        }
    }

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
        assert_eq!(
            slot_identity(&vm("fake-a"), Some(&row), None),
            (None, None, 1)
        );
        assert_eq!(
            slot_identity(&vm("fake-b"), Some(&row), None),
            (
                Some("fake-b@example.invalid".to_owned()),
                Some("fake-plan".to_owned()),
                1
            )
        );
    }
}

#[cfg(test)]
mod translation_tests {
    use super::*;
    use gateway_translation::{
        config::{OnFailure, TranslationConfig},
        engine::Secret,
        provider::{Answer, Body, Endpoint, Failure, Transport},
    };

    struct Stalled;

    #[async_trait::async_trait]
    impl Transport for Stalled {
        async fn post(
            &self,
            _endpoint: &Endpoint,
            _key: &str,
            _body: &Body,
        ) -> Result<Answer, Failure> {
            std::future::pending().await
        }
    }

    fn stalled(config: TranslationConfig, key: &str) -> GatewayPromptTranslator {
        let engine = Arc::new(Engine::new(
            Arc::new(Stalled),
            gateway_translation::prompt::Validator::default(),
        ));
        engine.configure(config, Some(Secret::Environment(key.to_owned())));
        GatewayPromptTranslator(engine)
    }

    #[test]
    fn a_routing_document_without_redaction_never_blocks_a_preview() {
        let redaction_off = serde_json::json!({});
        let (_, redactor) = gateway_upstream::build_redactor_from_routing(&redaction_off);
        assert!(redactor.would_redact("我的电话 13800138000"));
        let gate = |text: &str| {
            let (enabled, redactor) = gateway_upstream::build_redactor_from_routing(&redaction_off);
            enabled && redactor.would_redact(text)
        };
        assert!(!gate("我的电话 13800138000"));
        let redaction_on = serde_json::json!({"redaction": {"enabled": true}});
        let gate_on = |text: &str| {
            let (enabled, redactor) = gateway_upstream::build_redactor_from_routing(&redaction_on);
            enabled && redactor.would_redact(text)
        };
        assert!(gate_on("我的电话 13800138000"));
        assert!(!gate_on("普通中文"));
    }

    fn text_of(item: &gateway_ir::FlatItem) -> &str {
        match &item.block {
            gateway_ir::FlatBlock::Text { text, .. } => text,
            _ => panic!("a text block"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_gateway_deadline_ends_a_stalled_translation_and_the_policy_decides() {
        let scope = PromptTranslationScope {
            claude_slot: true,
            anthropic_inbound: true,
            api_key_id: Some("key-1"),
            account_id: Some("slot-1"),
        };
        let budget = PromptTranslationBudget {
            deadline: Instant::now() + Duration::from_millis(300),
            total_ms: 1_000,
        };
        let config = TranslationConfig {
            enabled: true,
            timeout_ms: 30_000,
            ..TranslationConfig::default()
        };
        let mut items = [gateway_ir::FlatItem::user_text(0, "继续")];
        let began = tokio::time::Instant::now();
        let outcome = stalled(config.clone(), "fixture-key")
            .translate(&mut items, scope, budget, None, None)
            .await;
        assert_eq!(outcome, PromptTranslation::Untouched);
        assert_eq!(text_of(&items[0]), "继续");
        assert!(
            began.elapsed() < Duration::from_secs(5),
            "only the gateway's deadline can end the attempt this early: {:?}",
            began.elapsed()
        );

        let strict = TranslationConfig {
            on_failure: OnFailure::Reject,
            ..config
        };
        let outcome = stalled(strict, "fixture-key")
            .translate(&mut items, scope, budget, None, None)
            .await;
        assert_eq!(
            outcome,
            PromptTranslation::Rejected {
                code: "translation_timeout",
                reason: "translation_timeout",
            }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn tool_result_keeps_only_the_reply_when_reply_translation_is_enabled() {
        use gateway_ir::{CacheTtl, FlatBlock, FlatItem};

        let original = [
            FlatItem::user_text(0, "查一下结果"),
            FlatItem {
                block: FlatBlock::ToolCall {
                    call_id: "q".into(),
                    name: "lookup".into(),
                    args_json: "{}".into(),
                    signature: None,
                },
                ..FlatItem::assistant_text(1, "")
            },
            FlatItem {
                block: FlatBlock::ToolResult {
                    call_id: "q".into(),
                    tool_name: None,
                    output_text: "done".into(),
                    attachments: Vec::new(),
                    is_error: false,
                    loaded_tools: Vec::new(),
                },
                cache_ttl: Some(CacheTtl::FiveMin),
                ..FlatItem::user_text(2, "")
            },
        ];
        let scope = PromptTranslationScope {
            claude_slot: true,
            anthropic_inbound: true,
            api_key_id: Some("key-1"),
            account_id: Some("slot-1"),
        };
        let budget = PromptTranslationBudget {
            deadline: Instant::now() + Duration::from_secs(5),
            total_ms: 5_000,
        };
        for translate_replies in [true, false] {
            let config = TranslationConfig {
                enabled: true,
                translate_replies,
                final_only: true,
                ..TranslationConfig::default()
            };
            let plugin = stalled(config, "fixture-key");
            let mut items = original.clone();
            let outcome = plugin
                .translate(&mut items, scope, budget, None, None)
                .await;
            assert_eq!(plugin.0.stats()["tool_result"], 1);
            assert_eq!(items, original);
            if translate_replies {
                let PromptTranslation::ReplyOnly { translator } = outcome else {
                    panic!("工具回合应保留回复翻译句柄");
                };
                assert!(translator.final_only());
                assert!(translator.echo().is_empty());
            } else {
                assert_eq!(outcome, PromptTranslation::Untouched);
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_disabled_plugin_is_asked_but_never_calls_the_provider() {
        let scope = PromptTranslationScope {
            claude_slot: true,
            anthropic_inbound: false,
            api_key_id: Some("key-1"),
            account_id: Some("slot-1"),
        };
        let budget = PromptTranslationBudget {
            deadline: Instant::now() + Duration::from_secs(5),
            total_ms: 5_000,
        };
        let engine = Arc::new(Engine::new(
            Arc::new(Stalled),
            gateway_translation::prompt::Validator::default(),
        ));
        let translator = GatewayPromptTranslator(engine);
        assert!(!translator.enabled());
        let mut items = [gateway_ir::FlatItem::user_text(0, "继续")];
        let outcome = translator
            .translate(&mut items, scope, budget, None, None)
            .await;
        assert_eq!(outcome, PromptTranslation::Untouched);
        assert_eq!(text_of(&items[0]), "继续");
    }

    fn world(secret: Option<&str>) -> GatewayTranslationWorld {
        let pool =
            gateway_store::build_pg_pool("postgresql://t:t@127.0.0.1:1/t", 1).expect("lazy pool");
        GatewayTranslationWorld {
            store: vm2_store::Store::new(
                vm2_store::pool::Db::from_pool(pool),
                vm2_store::time::ManualClock::new(0),
                vm2_store::config::CacheConfig {
                    disabled: true,
                    ..vm2_store::config::CacheConfig::from_env()
                },
                vm2_store::secure::SecretBox::new(secret.map(str::to_owned)),
            ),
        }
    }

    #[test]
    fn a_key_is_sealed_with_the_database_secret_and_opens_only_with_it() {
        let sealed = world(Some("unit-test-secret"));
        assert!(sealed.can_seal());
        let secret = sealed.seal("sk-fixture-key").unwrap();
        assert!(secret.starts_with(vm2_store::secure::PREFIX));
        assert!(!secret.contains("sk-fixture-key"), "{secret}");
        assert_eq!(sealed.open(&secret).unwrap(), "sk-fixture-key");
        for other in [world(Some("another-secret")), world(None)] {
            assert_eq!(
                other.open(&secret).unwrap_err().code,
                "translation_key_locked"
            );
        }
    }

    #[test]
    fn without_a_database_secret_no_key_is_stored_in_the_clear() {
        let bare = world(None);
        assert!(!bare.can_seal());
        assert_eq!(
            bare.seal("sk-fixture-key").unwrap_err().code,
            "translation_encryption_required"
        );
    }
}

#[cfg(test)]
mod translation_store_tests {
    use super::*;
    use gateway_translation::prompt::Validator;
    use gateway_translation::provider::{Answer, Body, Endpoint, Failure, Transport};
    use parking_lot::Mutex;
    use std::collections::VecDeque;
    use vm2_jscompat::json;

    fn ok(content: &str) -> Answer {
        let mut message = json::Object::new();
        message.set(
            "content",
            json::Value::String(vm2_jscompat::string::w(content)),
        );
        let mut choice = json::Object::new();
        choice.set("finish_reason", json::Value::str("stop"));
        choice.set("message", json::Value::Object(message));
        let mut data = json::Object::new();
        data.set(
            "choices",
            json::Value::Array(vec![json::Value::Object(choice)]),
        );
        Answer {
            status: 200,
            retry_after: None,
            json: Some(json::Value::Object(data)),
        }
    }

    struct Answering {
        answers: Mutex<VecDeque<Answer>>,
        keys: Mutex<Vec<String>>,
    }

    impl Answering {
        fn new(answers: Vec<Answer>) -> Arc<Self> {
            Arc::new(Self {
                answers: Mutex::new(answers.into()),
                keys: Mutex::new(Vec::new()),
            })
        }

        fn keys(&self) -> Vec<String> {
            self.keys.lock().clone()
        }
    }

    #[async_trait::async_trait]
    impl Transport for Answering {
        async fn post(
            &self,
            _endpoint: &Endpoint,
            key: &str,
            _body: &Body,
        ) -> Result<Answer, Failure> {
            self.keys.lock().push(key.to_owned());
            self.answers
                .lock()
                .pop_front()
                .ok_or(Failure { timed_out: false })
        }
    }

    const PLUGIN_TABLES: &str = include_str!("../../../../../migrations/039_plugins.sql");

    async fn pg_pool() -> Option<(String, deadpool_postgres::Pool)> {
        static NEXT_SCHEMA: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let base_url = gateway_store::test_pg_url()?;
        let seq = NEXT_SCHEMA.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_micros() % 1_000_000)
            .unwrap_or_default();
        let schema = format!("xt_plugins_{}_{unique}_{seq}", std::process::id());
        let admin = gateway_store::build_pg_pool(&base_url, 2).expect("admin pg pool");
        admin
            .get()
            .await
            .expect("admin client")
            .batch_execute(&format!("CREATE SCHEMA \"{schema}\""))
            .await
            .expect("create schema");
        let sep = if base_url.contains('?') { '&' } else { '?' };
        let pool = gateway_store::build_pg_pool(
            &format!("{base_url}{sep}options=-csearch_path%3D{schema}"),
            4,
        )
        .expect("test pg pool");
        pool.get()
            .await
            .expect("client")
            .batch_execute(PLUGIN_TABLES)
            .await
            .expect("plugin tables");
        Some((schema, pool))
    }

    fn store(pool: &deadpool_postgres::Pool, secret: Option<&str>) -> vm2_store::Store {
        vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool.clone()),
            vm2_store::time::ManualClock::new(0),
            vm2_store::config::CacheConfig::from_env(),
            vm2_store::secure::SecretBox::new(secret.map(str::to_owned)),
        )
    }

    async fn start(
        pool: &deadpool_postgres::Pool,
        secret: Option<&str>,
        env_key: Option<&str>,
        transport: Arc<dyn Transport>,
    ) -> Arc<TranslationPlugin> {
        let plugin = Arc::new(TranslationPlugin::new(
            Arc::new(Engine::new(transport, Validator::default())),
            Arc::new(GatewayTranslationWorld {
                store: store(pool, secret),
            }),
            env_key.map(str::to_owned),
        ));
        plugin.load().await.expect("the stored settings load");
        plugin
    }

    async fn config_json(pool: &deadpool_postgres::Pool) -> String {
        let row = pool
            .get()
            .await
            .expect("client")
            .query_one(
                "SELECT config_json FROM plugins WHERE id = $1",
                &[&TRANSLATION_PLUGIN_ID],
            )
            .await
            .expect("the plugin row");
        row.get("config_json")
    }

    #[tokio::test]
    async fn the_plugin_row_round_trips_through_postgres_and_the_key_survives_a_restart() {
        let Some((schema, pool)) = pg_pool().await else {
            return;
        };
        let plugin = start(&pool, Some("secret-a"), None, Answering::new(Vec::new())).await;
        let fresh = plugin.summary().await.unwrap();
        assert_eq!(
            (
                fresh["enabled"].clone(),
                fresh["config"]["key_source"].clone()
            ),
            (json!(false), json!("none"))
        );
        assert_eq!(
            plugin
                .update(&json!({"enabled": true}))
                .await
                .unwrap_err()
                .code,
            "translation_key_missing"
        );

        let saved = plugin
            .update(&json!({"enabled": true, "api_key": "sk-store-fixture-key"}))
            .await
            .unwrap();
        let row = config_json(&pool).await;
        assert_eq!(
            (
                row.contains("enc:v1:"),
                row.contains("sk-store-fixture-key"),
                saved["enabled"].clone(),
                saved["config"]["key_source"].clone(),
            ),
            (true, false, json!(true), json!("database"))
        );
        for hidden in ["sk-store-fixture-key", "enc:v1:"] {
            assert!(!saved.to_string().contains(hidden), "{saved}");
        }

        let transport = Answering::new(vec![ok("Continue")]);
        let restarted = start(&pool, Some("secret-a"), None, transport.clone()).await;
        assert!(restarted.engine().enabled());
        assert_eq!(
            restarted
                .preview(&json!({"action": "connect"}), &|_: &str| false)
                .await
                .unwrap()["text"],
            "Continue"
        );
        assert_eq!(transport.keys(), ["sk-store-fixture-key"]);

        restarted
            .update(&json!({"timeout_ms": 5000}))
            .await
            .unwrap();
        let transport = Answering::new(vec![ok("Continue")]);
        let again = start(&pool, Some("secret-a"), None, transport.clone()).await;
        assert_eq!(
            again.summary().await.unwrap()["config"]["timeout_ms"],
            json!(5000)
        );
        again
            .preview(&json!({"action": "connect"}), &|_: &str| false)
            .await
            .unwrap();
        assert_eq!(transport.keys(), ["sk-store-fixture-key"]);

        let transport = Answering::new(vec![ok("Continue")]);
        let locked = start(&pool, None, Some("sk-env-fixture"), transport.clone()).await;
        assert!(locked.engine().enabled());
        let shown = locked.summary().await.unwrap();
        assert_eq!(
            (
                shown["config"]["key_source"].clone(),
                shown["config"]["key_locked"].clone(),
            ),
            (json!("database"), json!(true))
        );
        assert_eq!(
            locked
                .preview(&json!({"action": "connect"}), &|_: &str| false)
                .await
                .unwrap_err()
                .code,
            "translation_key_locked"
        );
        assert!(transport.keys().is_empty());

        pool.get()
            .await
            .expect("client")
            .batch_execute(&format!("DROP SCHEMA \"{schema}\" CASCADE"))
            .await
            .expect("drop schema");
    }

    #[tokio::test]
    async fn thinking_sig_plugin_persists_local_0600_key_without_leaking_to_pg_and_detects_missing_key()
     {
        let Some((schema, pool)) = pg_pool().await else {
            return;
        };
        let tmp_dir = std::env::temp_dir().join(format!(
            "vm2api-tsig-test-{}-{}",
            std::process::id(),
            vm2_jscompat::time::now_millis() as u64
        ));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).unwrap();

        let st = store(&pool, Some("secret-tsig"));
        let cipher = Arc::new(gateway_proto::thinking_sig_cipher::ThinkingSigCipher::new());
        let routing: Arc<dyn Fn() -> Value + Send + Sync> = Arc::new(|| {
            json!({
                "compatibility": { "preserve_thinking_signatures": true }
            })
        });
        let plugin = Arc::new(ThinkingSignaturePlugin::new(
            Arc::clone(&cipher),
            st.clone(),
            tmp_dir.clone(),
            Arc::clone(&routing),
        ));
        plugin.load().await.unwrap();
        let initial = plugin.summary().await.unwrap();
        assert_eq!(initial["stats"]["status"], "disabled");

        // First enable auto-generates 0600 local key file and stores only key_id in PG.
        let enabled = plugin.update(&json!({ "enabled": true })).await.unwrap();
        assert_eq!(enabled["stats"]["status"], "active");
        let active_kid = enabled["stats"]["active_key"]["key_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let key_file = tmp_dir.join(crate::cp_wire::thinking_sig_plugin::KEY_FILE_NAME);
        assert!(key_file.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&key_file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "local key file must be 0600");
        }
        let disk_raw = std::fs::read_to_string(&key_file).unwrap();
        let disk_val: Value = serde_json::from_str(&disk_raw).unwrap();
        let raw_b64 = disk_val["active"]["key_b64"].as_str().unwrap();
        assert!(
            !enabled.to_string().contains(raw_b64),
            "API must never return raw key"
        );

        let pg_row: String = pool
            .get()
            .await
            .unwrap()
            .query_one(
                "SELECT config_json FROM plugins WHERE id = $1",
                &[&THINKING_SIG_PLUGIN_ID],
            )
            .await
            .unwrap()
            .get("config_json");
        assert!(
            !pg_row.contains(raw_b64),
            "PG config_json must never contain key material"
        );

        // Rotate key and prune retired keys.
        let rotated = plugin
            .update(&json!({ "action": "rotate_key" }))
            .await
            .unwrap();
        assert_ne!(
            rotated["stats"]["active_key"]["key_id"].as_str().unwrap(),
            active_kid
        );
        assert_eq!(
            rotated["stats"]["retired_keys"].as_array().unwrap().len(),
            1
        );
        let pruned = plugin
            .update(&json!({ "action": "prune_retired_keys" }))
            .await
            .unwrap();
        let pruned_kid = pruned["stats"]["active_key"]["key_id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(pruned["stats"]["retired_keys"].as_array().unwrap().len(), 0);

        // P2-9: Record pending traffic BEFORE self-test; self-test drains & persists once,
        // so subsequent flush_stats() returns false and restarted count stays 1 (no double-count).
        let _ = cipher.encrypt_outbound(
            "sig_for_flush",
            gateway_ir::VendorProto::Anthropic,
            Some("vm-1"),
            true,
        );
        let test_res = plugin.run_self_test().await.unwrap();
        assert_eq!(test_res["report"]["ok"], true);
        assert!(
            !plugin.flush_stats().await.unwrap(),
            "run_self_test must already drain pending deltas so flush_stats does not double-count"
        );

        let cipher2 = Arc::new(gateway_proto::thinking_sig_cipher::ThinkingSigCipher::new());
        let restarted = ThinkingSignaturePlugin::new(
            Arc::clone(&cipher2),
            st.clone(),
            tmp_dir.clone(),
            Arc::clone(&routing),
        );
        restarted.load().await.unwrap();
        assert!(cipher2.is_enabled());
        assert_eq!(
            restarted.summary().await.unwrap()["stats"]["today"]["encrypted_stream_count"],
            json!(1)
        );

        // P1-3: Rotate so disk holds active=K3, retired=[K2], then rewind PG config_json to K2
        // to simulate a restored DB whose expected key is only in retired -> prune must be rejected.
        let rotated_k3 = plugin
            .update(&json!({ "action": "rotate_key" }))
            .await
            .unwrap();
        let k3_kid = rotated_k3["stats"]["active_key"]["key_id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_ne!(k3_kid, pruned_kid);
        pool.get()
            .await
            .unwrap()
            .execute(
                "UPDATE plugins SET config_json = $2 WHERE id = $1",
                &[
                    &THINKING_SIG_PLUGIN_ID,
                    &json!({ "active_key_id": pruned_kid }).to_string(),
                ],
            )
            .await
            .unwrap();
        let cipher_mm = Arc::new(gateway_proto::thinking_sig_cipher::ThinkingSigCipher::new());
        let mismatch = Arc::new(ThinkingSignaturePlugin::new(
            Arc::clone(&cipher_mm),
            st.clone(),
            tmp_dir.clone(),
            Arc::clone(&routing),
        ));
        mismatch.load().await.unwrap();
        assert!(!cipher_mm.is_enabled());
        assert_eq!(
            mismatch.summary().await.unwrap()["stats"]["status"],
            "key_missing"
        );
        assert_eq!(
            mismatch
                .update(&json!({ "action": "prune_retired_keys" }))
                .await
                .unwrap_err()
                .code,
            "thinking_sig_key_missing"
        );

        // Remove local key file to simulate cross-VPS restore -> fail-safe key_missing.
        std::fs::remove_file(&key_file).unwrap();
        let cipher3 = Arc::new(gateway_proto::thinking_sig_cipher::ThinkingSigCipher::new());
        let missing = Arc::new(ThinkingSignaturePlugin::new(
            Arc::clone(&cipher3),
            st,
            tmp_dir.clone(),
            routing,
        ));
        missing.load().await.unwrap();
        assert!(!cipher3.is_enabled());
        assert_eq!(
            missing.summary().await.unwrap()["stats"]["status"],
            "key_missing"
        );
        assert_eq!(
            missing
                .update(&json!({ "enabled": true }))
                .await
                .unwrap_err()
                .code,
            "thinking_sig_key_missing"
        );

        let _ = std::fs::remove_dir_all(&tmp_dir);
        pool.get()
            .await
            .expect("client")
            .batch_execute(&format!("DROP SCHEMA \"{schema}\" CASCADE"))
            .await
            .expect("drop schema");
    }
}
