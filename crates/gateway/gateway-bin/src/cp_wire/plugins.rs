//! Built-in panel plugins (`openai-degraded`, `claude-translation`) wired into `kin-gateway`.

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
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::to_serde;
use vm2_slotjobs::world::BoxFut;
use vm2_store::repos::plugins::{PluginRecord, PluginRunRecord, PluginSlotStateRecord};

use crate::cp_routes::CpRoutesState;
use crate::cp_wire::monitors::Shared as MonitorShared;
use crate::cp_wire::slots::{ResyncCallback, SlotPlane};

pub(crate) type DegradedUpdate = Arc<dyn Fn(scheduler_proto::NodeKey, bool) + Send + Sync>;

/// Production [`OpenAiDegradedWorld`] over `SlotPlane`, `MonitorShared`, `SlotPatchRuntime`,
/// `CpRoutesState`, and `vm2_store::Store`.
#[derive(Clone)]
pub struct GatewayOpenAiDegradedWorld {
    pub slots: Arc<SlotPlane>,
    pub(crate) update_degraded: DegradedUpdate,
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

/// GPT slots, except those signed in with ChatGPT: their token is not valid for the Codex backend
/// the audio probe talks to.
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

/// The healthy non-local rows a degraded slot may be switched to. A non-empty `degraded_pool_ids`
/// limits them to that list, with no fallback to the rest of the pool. A row without a free Codex
/// seat is left out: the switch would be refused.
fn switch_candidates(
    pool: &vm2_slot::proxy_pool::Pool,
    running_by_proxy: &HashMap<String, u32>,
) -> Vec<ProxyCandidate> {
    let config = &pool.config;
    let ipv6_enabled = config.get("ipv6_enabled") == Some(&JsValue::Bool(true));
    let bind_limit =
        vm2_panel::handlers::proxy_view::clamp_bind_limit(config.get("bind_limit"), 5.0).max(0.0)
            as u32;
    let dedicated = vm2_slot::proxy_pool::degraded_pool_ids_of(config);
    let mut out = Vec::new();
    for row in pool.rows() {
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
        if !dedicated.is_empty() && !dedicated.contains(&id) {
            continue;
        }
        if pool
            .pool
            .open_seats(Some(&id), vm2_slot::exit::BindPlatform::Codex)
            == 0
        {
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
    out.sort_by(|a, b| (a.running_vms, a.host.as_str()).cmp(&(b.running_vms, b.host.as_str())));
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
                    // The list may have changed since the candidates were read.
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
        let update_degraded = Arc::clone(&self.update_degraded);
        let on_resync = Arc::clone(&self.on_resync);
        Box::pin(async move {
            update_degraded(node_key, restricted);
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

/// World of the active-probe plugins (`pelican-bicycle`, `dubias-fingerprint`). Their verdicts
/// reach the `openai-degraded` slot state only through its monitor, which owns the state lock.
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

/// Production [`TranslationWorld`] over `vm2_store::Store`: the `plugins` table and its column
/// cipher.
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

/// Build the `claude-translation` engine for the data plane. It starts disabled; the control
/// plane loads the stored settings once the database is reachable.
pub fn new_translation_engine() -> Arc<Engine> {
    // `VM2API_TRANSLATION_VALIDATOR`: `legacy` | `shadow` (default) | `v2`.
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

/// What the plugin sent, in the gateway's cache Redis.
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

/// The `claude-translation` engine as Step 2 of the data plane sees it.
pub struct GatewayPromptTranslator(pub Arc<Engine>);

/// The engine's reply handle as the gateway's response path sees it: the segment shape
/// (annotation + translation) stays in the plugin crate, the injection points stay in the
/// gateway, and this newtype is the only seam between them (the orphan rule makes a direct
/// impl impossible: the trait and the type live in different crates than this one).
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
        // The handle bounds itself: its own timeout, its per-request attempt budget, and a
        // passthrough (empty) on failure — the gateway's answer never waits on the provider.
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
        // Nothing around Step 2 enforces the request's deadline, so the engine is given it and
        // stops there by itself; the token covers a cancellation of this future only.
        let cancel = Cancel::new();
        let now = gateway_translation::cancel::now_ms();
        let left_ms = budget
            .deadline
            .saturating_duration_since(Instant::now())
            .as_secs_f64()
            * 1000.0;
        // The slot's redaction boundary crosses into the engine as a plain borrow: what the
        // deployment's redactor would mask never leaves to the provider. The future the engine
        // returns is awaited inside this method, so the borrow never outlives `redaction`.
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
                // 工具回合可能只需翻译最终答复，是否保留句柄由引擎决定。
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

/// Registry of built-in panel plugins: `openai-degraded`, `pelican-bicycle`,
/// `dubias-fingerprint` and `claude-translation`.
pub struct GatewayPlugins {
    pub openai_degraded: Arc<OpenAiDegradedMonitor>,
    pub pelican_bicycle: Arc<PelicanBicycleMonitor>,
    pub dubias_fingerprint: Arc<DubiasFingerprintMonitor>,
    pub claude_translation: Arc<TranslationPlugin>,
    /// The deployment's routing document, as of now. A panel preview is bound by the same
    /// redaction rules a real request meets: the boundary is rebuilt per preview from this.
    routing: Arc<dyn Fn() -> serde_json::Value + Send + Sync>,
}

impl GatewayPlugins {
    pub fn new(
        world: Arc<GatewayOpenAiDegradedWorld>,
        translation_world: Arc<GatewayTranslationWorld>,
        translation: Arc<Engine>,
        routing: Arc<dyn Fn() -> serde_json::Value + Send + Sync>,
    ) -> Self {
        let now: Arc<dyn Fn() -> i64 + Send + Sync> =
            Arc::new(|| vm2_jscompat::time::now_millis() as i64);
        let degraded = Arc::new(OpenAiDegradedMonitor::new(
            Arc::clone(&world) as Arc<dyn OpenAiDegradedWorld>,
            Arc::clone(&now),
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
            routing,
        }
    }

    /// The redaction boundary of the deployment's current routing: `true` means the text may
    /// not leave. A deployment that has not switched redaction on has no boundary — `false`,
    /// matching the data plane, where `NativeRedactor::sanitize` is a no-op until
    /// `redaction_enabled` (review 3.3).
    fn translation_redaction(&self) -> impl Fn(&str) -> bool + '_ {
        move |text: &str| {
            let routing = (self.routing)();
            let policy = routing.pointer("/vendors/anthropic").unwrap_or(&routing);
            let (enabled, redactor) = gateway_upstream::build_redactor_from_routing(policy);
            enabled && redactor.would_redact(text)
        }
    }

    /// Read the stored translation settings into the engine; run once the store is reachable.
    /// Every read carries a 5 s timeout. At a promotion the read goes through the plugin's
    /// `changes` lock, serialized with panel saves (review 6.2): a read cannot land on
    /// pre-save data, and a failure marks stale under the same lock. The stale failure mode
    /// is review 4.1's: the last-known `on_failure` applies, nothing leaves for the
    /// provider, and the background loop retries until a reload succeeds. At boot the
    /// failure is milder (review 5.1): the engine still holds its defaults — the plugin is
    /// off, requests pass through untranslated — while the same loop retries.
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
                // `locked_load` marks stale itself on a read error; a *timeout* outside it
                // needs the mark too — straight to the engine, without waiting on the
                // `changes` lock: a wedged panel save must not hold up the promotion
                // (review #4905). Worst case a just-saved setting waits one 30 s retry
                // cycle before taking effect.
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

    /// Retry the stored settings every 30 s until a read succeeds. The retried `load` is
    /// serialized with panel saves through the plugin's `changes` lock, and carries the
    /// same 5 s timeout so a stuck database cannot wedge the lock.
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
        let pelican = self.pelican_bicycle.summary().await.map_err(map_err)?;
        let dubias = self.dubias_fingerprint.summary().await.map_err(map_err)?;
        Ok(plugins_list_payload(vec![
            degraded,
            pelican,
            dubias,
            translation,
        ]))
    }

    async fn get_plugin(&self, id: &str, runs_limit: i64) -> Result<Value, PluginApiError> {
        if id == TRANSLATION_PLUGIN_ID {
            // No slots and no runs: the summary is the whole detail.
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
        if id == TRANSLATION_PLUGIN_ID {
            // "Run" is a preview with the settings of the request; nothing is stored. The
            // preview meets the same redaction boundary a real request does.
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
        if id == TRANSLATION_PLUGIN_ID {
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

/// Register the Leader-only scheduled job for built-in plugins on [`JobRunner`].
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
}

#[cfg(test)]
mod slot_identity_tests {
    use super::*;
    use vm2_slot::{exit::BindPlatform, proxy_pool::Pool};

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
        // Unprobed or deleted: nothing to switch to, and no fallback to the whole pool.
        assert!(ids(&["px-new"]).is_empty());
        assert!(ids(&["px-deleted"]).is_empty());

        // A listed IPv6 row is a candidate only while the pool allows IPv6.
        let rows = [row("px-v6", "2001:db8::1", "ok")];
        for ipv6 in [false, true] {
            let config = JsObject::new()
                .with("degraded_pool_ids", vec![JsValue::from("px-v6")])
                .with("ipv6_enabled", ipv6);
            let found = switch_candidates(&Pool::load(&rows, Some(&config), 0), &HashMap::new());
            assert_eq!(found.len(), usize::from(ipv6));
        }

        // The seat is counted the way the bind counts it: a Codex slot fills a row, a Claude
        // slot does not, and a Codex limit of 0 leaves no row at all.
        let bound = |id: &str, host: &str, vm: &str| {
            row(id, host, "ok").with("bound_vm_ids", vec![JsValue::from(vm)])
        };
        let rows = [
            bound("px-codex", "192.0.2.4", "vm-codex"),
            bound("px-claude", "192.0.2.5", "vm-claude"),
        ];
        for (limit, open) in [(1.0, vec!["px-claude"]), (0.0, vec![])] {
            let config = JsObject::new().with("bind_limit_codex", limit);
            let mut pool = Pool::load(&rows, Some(&config), 0);
            pool.pool.vm_platform_of = Box::new(|id| {
                Some(match id {
                    "vm-codex" => BindPlatform::Codex,
                    _ => BindPlatform::Claude,
                })
            });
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

#[cfg(test)]
mod translation_tests {
    use super::*;
    use gateway_translation::{
        config::{OnFailure, TranslationConfig},
        engine::Secret,
        provider::{Answer, Body, Endpoint, Failure, Transport},
    };

    /// A provider that never answers.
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
        // Review 3.3 (kept green through round 4): a deployment that has not switched
        // redaction on has no boundary — not even the built-in detectors apply.
        let redaction_off = serde_json::json!({});
        let (_, redactor) = gateway_upstream::build_redactor_from_routing(&redaction_off);
        assert!(redactor.would_redact("我的电话 13800138000"));
        // The gate the panel uses: `enabled` decides, not the detectors.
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
            // Far beyond the gateway's time: only the deadline can end the attempt.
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
        // Time is paused, so the clock only moves to a timer that fired: 300 ms, not 30 s.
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
        // A pool no test connects to: only the column codec runs here.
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
        // The secret was changed, or is gone after a restart: the stored key stays closed.
        for other in [world(Some("another-secret")), world(None)] {
            assert_eq!(
                other.open(&secret).unwrap_err().code,
                "translation_key_locked"
            );
        }
    }

    #[test]
    fn without_a_database_secret_no_key_is_stored_in_the_clear() {
        // `maybe_encrypt` would pass the clear key through: the plugin refuses instead.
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
    //! The plugin row against a real PostgreSQL: the repository, the column cipher and a reload.
    //! Like the other database-backed tests this needs `VM2API_TEST_PG_URL`, and
    //! returns at once without one.

    use super::*;
    use gateway_translation::prompt::Validator;
    use gateway_translation::provider::{Answer, Body, Endpoint, Failure, Transport};
    use parking_lot::Mutex;
    use std::collections::VecDeque;
    use vm2_jscompat::json;

    /// A `finish_reason: "stop"` answer with the given translation.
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

    /// Answers from a script and records the bearer token of every request.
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

    /// The gateway's own DDL for the plugin tables.
    const PLUGIN_TABLES: &str = include_str!("../../../../../migrations/039_plugins.sql");

    /// A throwaway schema holding the plugin tables.
    async fn pg_pool() -> Option<(String, deadpool_postgres::Pool)> {
        let base_url = gateway_store::test_pg_url()?;
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_micros() % 1_000_000)
            .unwrap_or_default();
        let schema = format!("xt_plugins_{}_{unique}", std::process::id());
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

    /// The store as the control plane builds it, cache included, with the given database secret.
    fn store(pool: &deadpool_postgres::Pool, secret: Option<&str>) -> vm2_store::Store {
        vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool.clone()),
            vm2_store::time::ManualClock::new(0),
            vm2_store::config::CacheConfig::from_env(),
            vm2_store::secure::SecretBox::new(secret.map(str::to_owned)),
        )
    }

    /// Start the plugin the way the control plane does: the stored settings are read into the engine.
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
        // A fresh installation is off, and switching it on takes a key.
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

        // Saving a key: the row keeps the ciphertext, the panel sees neither form of it.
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

        // A restart: the stored key is decrypted and used, with no key in the environment.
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

        // A later change keeps the key: the stored settings and the key load together again.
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

        // The database secret is gone after a restart: the key stays closed, an environment key
        // does not quietly replace it, and the panel says so.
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
}
